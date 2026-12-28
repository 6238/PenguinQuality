//! PQ Match Simulator: a fake SystemCore for testing Penguin Quality without a robot.
//!
//! It serves NT4 on `127.0.0.1:5810` (FMS attached, enabled, Utility Mode), keeps a fake robot
//! log folder, and steps through past Matches from a season folder or the Library. At the end of
//! each simulated Match it drops that Match's Log Files (renamed so the Match "just ended") and
//! detaches FMS — the same moment Penguin Quality's Sync, Postmatch auto-load, and LED publish
//! react to on a real robot.
//!
//! Penguin Quality runs in a sandbox (`PENGUIN_QUALITY_HOME`) so tests never touch the real
//! Library, settings, Silences, or the Google Drive mirror.

pub mod corpus;
mod live_sim;
pub mod nt_server;
pub mod synth;
pub mod wiring_sim;

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use eframe::egui::{self, Color32, Frame, Margin, RichText, Stroke, Ui};
use serde::{Deserialize, Serialize};

use crate::nt;
use crate::report;
use crate::settings;
use crate::ui::{AMBER, BG, CARD, GREEN, ICE, LINE, MUTED, PANEL, RED, TEXT};
use corpus::{DropDirs, Entry, EntryKind};
use nt_server::{NtServer, Val};

const NT_PORT: u16 = 5810;
const FMS_ENABLED: i64 = 1;
const FMS_AUTO: i64 = 2;
const FMS_ATTACHED: i64 = 16;
const FMS_DS_ATTACHED: i64 = 32;
const MAX_LOG_LINES: usize = 400;

pub fn run() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1020.0, 860.0])
            .with_min_inner_size([760.0, 560.0])
            .with_title("PQ Match Simulator")
            .with_icon(Arc::new(crate::icon::egui_icon(
                crate::icon::Variant::MatchSim,
            ))),
        renderer: crate::ui::RENDERER,
        wgpu_options: crate::ui::wgpu_options(),
        ..Default::default()
    };
    crate::ui::run_native_any("PQ Match Simulator", options, |cc| SimApp::new(cc))
}

/// Saved between runs in `<sandbox>/matchsim.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct SimSettings {
    corpus: Option<PathBuf>,
    deploy: Option<PathBuf>,
    queue_s: u32,
    auto_s: u32,
    teleop_s: u32,
    post_s: u32,
    utility_s: u32,
    pit_gap_s: u32,
    auto_advance: bool,
    matches_only: bool,
}

impl Default for SimSettings {
    fn default() -> Self {
        Self {
            corpus: None,
            deploy: None,
            queue_s: 4,
            auto_s: 3,
            teleop_s: 8,
            post_s: 2,
            utility_s: 6,
            pit_gap_s: 30,
            auto_advance: false,
            matches_only: true,
        }
    }
}

/// Folders the simulator owns. Everything lives under `<app data>/matchsim`.
#[derive(Clone)]
struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        Self {
            root: settings::app_data_dir().join("matchsim"),
        }
    }
    /// `PENGUIN_QUALITY_HOME` for the sandboxed app (Library, settings, Silences, deploy cache).
    fn pq_home(&self) -> PathBuf {
        self.root.join("pq-home")
    }
    fn library(&self) -> PathBuf {
        self.pq_home().join("sessions")
    }
    fn robot(&self) -> PathBuf {
        self.root.join("robot")
    }
    fn robot_logs(&self) -> PathBuf {
        self.robot().join("logs")
    }
    fn robot_deploy(&self) -> PathBuf {
        self.robot().join("src").join("main").join("deploy")
    }
    fn ds(&self) -> PathBuf {
        self.root.join("ds")
    }
    fn photon(&self) -> PathBuf {
        self.root.join("photon")
    }
    fn settings_file(&self) -> PathBuf {
        self.root.join("matchsim.json")
    }
    fn scan_cache(&self) -> PathBuf {
        self.root.join("corpus-cache.json")
    }

    fn env(&self) -> Vec<(&'static str, String)> {
        vec![
            ("PENGUIN_QUALITY_HOME", self.pq_home().display().to_string()),
            ("PENGUIN_QUALITY_ROBOT", "127.0.0.1".into()),
            (
                "PENGUIN_QUALITY_ROBOT_LOCAL_LOGS",
                self.robot_logs().display().to_string(),
            ),
            ("PENGUIN_QUALITY_DS", self.ds().display().to_string()),
            (
                "PENGUIN_QUALITY_PHOTON_FROM",
                self.photon().display().to_string(),
            ),
            ("PENGUIN_QUALITY_CLOUD", "off".into()),
            ("PENGUIN_QUALITY_SANDBOX", "1".into()),
        ]
    }

    fn ensure(&self) {
        for d in [
            self.pq_home(),
            self.robot_logs(),
            self.robot_deploy(),
            self.ds(),
            self.photon(),
        ] {
            let _ = fs::create_dir_all(d);
        }
    }

    /// Copy the Rules/Names/Checklist YAML into the fake robot deploy and the sandbox cache.
    fn seed_deploy(&self, from: &Path) -> std::io::Result<usize> {
        let mut n = 0;
        for dest in [self.robot_deploy(), self.pq_home().join("deploy-cache")] {
            fs::create_dir_all(&dest)?;
            for e in fs::read_dir(&dest)?.flatten() {
                if is_yaml(&e.path()) {
                    let _ = fs::remove_file(e.path());
                }
            }
            for e in fs::read_dir(from)?.flatten() {
                let p = e.path();
                if p.is_file() && is_yaml(&p) {
                    fs::copy(&p, dest.join(e.file_name()))?;
                    n += 1;
                }
            }
        }
        Ok(n / 2)
    }

    /// The robot's deploy differs from `from` (the Rules were edited since the last copy).
    fn deploy_stale(&self, from: &Path) -> bool {
        let Ok(read) = fs::read_dir(from) else {
            return false;
        };
        read.flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file() && is_yaml(p))
            .any(|p| {
                let theirs = fs::read(&p).ok();
                let ours = p
                    .file_name()
                    .and_then(|n| fs::read(self.robot_deploy().join(n)).ok());
                theirs != ours
            })
    }

    fn reset(&self) -> std::io::Result<()> {
        for d in [self.pq_home(), self.robot_logs(), self.ds(), self.photon()] {
            if d.exists() {
                fs::remove_dir_all(&d)?;
            }
        }
        self.ensure();
        Ok(())
    }
}

fn is_yaml(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("yaml") || e.eq_ignore_ascii_case("yml"))
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Phase {
    Pit,
    Queued,
    Auto,
    Teleop,
    PostMatch,
    Utility,
    PracticeAuto,
    PracticeTeleop,
}

impl Phase {
    fn label(self) -> &'static str {
        match self {
            Phase::Pit => "In the pit",
            Phase::Queued => "Queued · FMS attached",
            Phase::Auto => "Autonomous",
            Phase::Teleop => "Teleop",
            Phase::PostMatch => "Match over · FMS still attached",
            Phase::Utility => "Utility Mode running",
            Phase::PracticeAuto => "Practice Match · Autonomous",
            Phase::PracticeTeleop => "Practice Match · Teleop",
        }
    }

    fn color(self) -> Color32 {
        match self {
            Phase::Pit => GREEN,
            Phase::Utility => AMBER,
            _ => ICE,
        }
    }
}

type SharedLog = Arc<Mutex<Vec<String>>>;

/// The sandboxed Penguin Quality, killed when the simulator closes.
struct PqChild(Child);

impl Drop for PqChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Scan {
    running: Arc<AtomicBool>,
    progress: Arc<AtomicUsize>,
    result: Arc<Mutex<Option<Vec<Entry>>>>,
}

struct SimApp {
    sandbox: Sandbox,
    cfg: SimSettings,
    nt: NtServer,
    live_sim: live_sim::LiveSim,
    entries: Vec<Entry>,
    scan: Scan,
    /// Next entry to play.
    cursor: usize,
    selected: Option<usize>,
    /// Entry being played right now.
    playing: Option<usize>,
    phase: Phase,
    phase_until: Instant,
    pit_since: Instant,
    /// wpilog -> names dropped for it last time, so a replay replaces instead of piling up.
    ledger: HashMap<PathBuf, Vec<String>>,
    played: Vec<PathBuf>,
    /// When the last dropped robot log ends, so replays never overlap on the Timeline.
    robot_clock_end: i64,
    log: SharedLog,
    pq: Option<PqChild>,
    utility_field: String,
    manual_mode: String,
    practice_mode: String,
    /// The test Prematch / Practice Match log passes every Rule (else one field is flipped to fail).
    prematch_healthy: bool,
    /// The manual Utility Mode is a Game Piece test: it asks Penguin Quality for a Game Piece first.
    game_piece: bool,
    /// Waiting for Penguin Quality's "Game Piece loaded" before the Utility Mode timer starts.
    waiting_piece: bool,
    /// A normal (not sandboxed) Penguin Quality is connected; warned about once.
    warned_outside: bool,
    /// Last time a normal Penguin Quality was connected. It polls with short connections, so
    /// the warning holds for a while instead of flickering.
    outside_seen: Option<Instant>,
    wiring: wiring_sim::WiringSim,
}

impl SimApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        crate::ui::apply_theme(&cc.egui_ctx);
        let sandbox = Sandbox::new();
        // Every simulator run starts clean: no recent Matches, Reports, or Silences from last time.
        let fresh = sandbox.reset();
        let mut cfg: SimSettings = fs::read_to_string(sandbox.settings_file())
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        if cfg.deploy.is_none() {
            cfg.deploy = settings::resolve_deploy_dir(None);
        }
        if cfg.corpus.is_none() {
            cfg.corpus = settings::load()
                .season_directory
                .filter(|p| p.is_dir())
                .or_else(|| Some(crate::sync::library_dir()));
        }
        let nt = NtServer::start(NT_PORT);
        let live_sim = live_sim::LiveSim::new(&nt, crate::phoenix::DIAG_PORT);
        let mut app = Self {
            live_sim,
            sandbox,
            cfg,
            nt,
            entries: Vec::new(),
            scan: Scan {
                running: Arc::new(AtomicBool::new(false)),
                progress: Arc::new(AtomicUsize::new(0)),
                result: Arc::new(Mutex::new(None)),
            },
            cursor: 0,
            selected: None,
            playing: None,
            phase: Phase::Pit,
            phase_until: Instant::now(),
            pit_since: Instant::now(),
            ledger: HashMap::new(),
            played: Vec::new(),
            robot_clock_end: 0,
            log: Arc::new(Mutex::new(Vec::new())),
            pq: None,
            utility_field: report::UTILITY_MODE_FIELD.to_string(),
            manual_mode: "PitCheck".into(),
            practice_mode: report::DEFAULT_PRACTICE_MATCH_MODE.to_string(),
            prematch_healthy: true,
            game_piece: false,
            waiting_piece: false,
            warned_outside: false,
            outside_seen: None,
            wiring: wiring_sim::WiringSim::new(),
        };
        app.robot_clock_end = corpus::robot_logs_end(&app.sandbox.robot_logs());
        app.apply_deploy();
        app.publish();
        app.rescan();
        if let Err(e) = fresh {
            app.say(format!("Could not clear the last run's sandbox: {e}"));
        }
        app.say("Simulator ready (sandbox cleared). Launch Penguin Quality, then play a Match.");
        app
    }

    fn save(&self) {
        if let Ok(text) = serde_json::to_string_pretty(&self.cfg) {
            let _ = fs::write(self.sandbox.settings_file(), text);
        }
    }

    fn say(&self, line: impl AsRef<str>) {
        push_log(&self.log, format!("sim  {}", line.as_ref()));
    }

    fn ruleset(&self) -> Option<report::Ruleset> {
        let deploy = self.cfg.deploy.as_deref()?;
        let path = report::rules_path_in_deploy(deploy)?;
        report::load_ruleset(&path).ok()
    }

    fn apply_deploy(&mut self) {
        let Some(deploy) = self.cfg.deploy.clone() else {
            self.say("No Deploy Directory — pick one so Penguin Quality has Rules.");
            return;
        };
        match self.sandbox.seed_deploy(&deploy) {
            Ok(n) => self.say(format!(
                "Robot deploy ← {} ({n} YAML file(s))",
                deploy.display()
            )),
            Err(e) => self.say(format!("Deploy copy failed: {e}")),
        }
        if let Some(rs) = self.ruleset() {
            self.utility_field = report::ruleset_utility_mode_field(&rs).to_string();
            self.practice_mode = report::default_practice_match_mode(Some(&rs));
        } else {
            self.practice_mode = report::DEFAULT_PRACTICE_MATCH_MODE.to_string();
        }
        self.wiring.load(&self.sandbox.robot_deploy());
    }

    fn rescan(&mut self) {
        let Some(root) = self.cfg.corpus.clone() else {
            return;
        };
        if self.scan.running.swap(true, Ordering::SeqCst) {
            return;
        }
        self.scan.progress.store(0, Ordering::SeqCst);
        let ruleset = self.ruleset();
        let cache = self.sandbox.scan_cache();
        let running = Arc::clone(&self.scan.running);
        let progress = Arc::clone(&self.scan.progress);
        let result = Arc::clone(&self.scan.result);
        let log = Arc::clone(&self.log);
        push_log(&log, format!("sim  Scanning {} …", root.display()));
        std::thread::spawn(move || {
            let found = corpus::scan(&root, ruleset.as_ref(), &cache, &progress);
            push_log(&log, format!("sim  Found {} robot log(s)", found.len()));
            *result.lock().unwrap() = Some(found);
            running.store(false, Ordering::SeqCst);
        });
    }

    fn visible(&self) -> Vec<usize> {
        (0..self.entries.len())
            .filter(|&i| !self.cfg.matches_only || self.entries[i].kind != EntryKind::Log)
            .collect()
    }

    /// The next visible entry at or after the cursor.
    fn next_index(&self) -> Option<usize> {
        self.visible().into_iter().find(|&i| i >= self.cursor)
    }

    // ---- field state -------------------------------------------------------------------

    fn publish(&self) {
        let online = self.nt.online();
        let mut word = if online { FMS_DS_ATTACHED } else { 0 };
        let fms = matches!(
            self.phase,
            Phase::Queued | Phase::Auto | Phase::Teleop | Phase::PostMatch
        );
        let enabled = matches!(
            self.phase,
            Phase::Auto
                | Phase::Teleop
                | Phase::Utility
                | Phase::PracticeAuto
                | Phase::PracticeTeleop
        );
        if fms {
            word |= FMS_ATTACHED;
        }
        if enabled {
            word |= FMS_ENABLED;
        }
        if matches!(self.phase, Phase::Auto | Phase::PracticeAuto) {
            word |= FMS_AUTO;
        }
        let entry = self.playing.and_then(|i| self.entries.get(i));
        let span = entry.and_then(|e| e.spans.iter().rev().find(|s| s.match_number.is_some()));
        let event = span.and_then(|s| s.event.clone()).unwrap_or_default();
        let number = span
            .and_then(|s| s.match_number.as_deref())
            .map(|n| n.chars().filter(char::is_ascii_digit).collect::<String>())
            .and_then(|d| d.parse::<i64>().ok())
            .unwrap_or(0);
        let mode = match self.phase {
            Phase::Utility => entry
                .and_then(|e| e.utility_mode().map(str::to_string))
                .unwrap_or_else(|| self.manual_mode.clone()),
            Phase::PracticeAuto | Phase::PracticeTeleop => entry
                .and_then(|e| e.utility_mode().map(str::to_string))
                .unwrap_or_else(|| self.practice_mode.clone()),
            _ => String::new(),
        };
        self.nt.set("/FMSInfo/FMSControlData", Val::Int(word));
        self.nt.set(
            "/FMSInfo/EventName",
            Val::Str(if fms { event } else { String::new() }),
        );
        self.nt.set(
            "/FMSInfo/MatchNumber",
            Val::Int(if fms { number } else { 0 }),
        );
        self.nt.set("/DriverStation/FMSAttached", Val::Bool(fms));
        self.nt.set("/DriverStation/Enabled", Val::Bool(enabled));
        self.nt.set(&self.utility_field, Val::Str(mode));
        let prompt = if self.phase == Phase::Utility && self.waiting_piece {
            "Load 1 Game Piece into the intake (Match Simulator)"
        } else {
            ""
        };
        self.nt
            .set(nt::GAME_PIECE_PROMPT_FIELD, Val::Str(prompt.to_string()));
        self.nt.set(
            "/PenguinQuality/Sim/Phase",
            Val::Str(self.phase.label().into()),
        );
    }

    fn enter(&mut self, phase: Phase, secs: u32) {
        self.phase = phase;
        self.phase_until = Instant::now() + Duration::from_secs(secs as u64);
        if phase == Phase::Pit {
            self.pit_since = Instant::now();
        }
        self.publish();
    }

    fn play(&mut self, idx: usize) {
        if self.phase != Phase::Pit {
            return;
        }
        if self.entries.get(idx).is_none() {
            return;
        }
        // Pick up Rules edited since the simulator started, like deploying new robot code.
        if self
            .cfg
            .deploy
            .as_deref()
            .is_some_and(|d| self.sandbox.deploy_stale(d))
        {
            self.say("Rules changed since the last copy — redeploying to the fake robot");
            self.apply_deploy();
        }
        let entry = &self.entries[idx];
        self.playing = Some(idx);
        self.selected = Some(idx);
        let label = entry.label.clone();
        if entry.kind == EntryKind::Prematch {
            self.say(format!("Prematch: {label} — Utility Mode starts"));
            self.enter(Phase::Utility, self.cfg.utility_s);
        } else if entry.kind == EntryKind::PracticeMatch {
            self.say(format!(
                "Practice Match: {label} — Utility Mode starts (no FMS)"
            ));
            if self.cfg.auto_s > 0 {
                self.enter(Phase::PracticeAuto, self.cfg.auto_s);
            } else {
                self.enter(Phase::PracticeTeleop, self.cfg.teleop_s.max(1));
            }
        } else {
            self.say(format!("Queued: {label} — FMS attached"));
            self.enter(Phase::Queued, self.cfg.queue_s);
        }
    }

    /// Simulated Match (or Utility Mode) is over: drop the Log Files, then let go of FMS.
    fn finish(&mut self) {
        let Some(idx) = self.playing else {
            self.enter(Phase::Pit, 0);
            return;
        };
        let entry = self.entries[idx].clone();
        self.clear_previous_drop(&entry);
        let dirs = DropDirs {
            robot_logs: &self.sandbox.robot_logs(),
            ds: &self.sandbox.ds(),
            photon: &self.sandbox.photon(),
        };
        let now = now_unix();
        let (start, anchor) = corpus::place(&entry, now, self.robot_clock_end);
        if anchor > now {
            self.say(format!(
                "Robot clock runs {}s ahead so this log starts after the last one (no false reboot)",
                anchor - now
            ));
        }
        match corpus::drop_entry(&entry, &dirs, anchor) {
            Ok(names) => {
                self.say(format!(
                    "Match over: dropped {} Log File(s) for {} on the robot",
                    names.len(),
                    entry.label
                ));
                self.ledger.insert(entry.wpilog.clone(), names);
                self.robot_clock_end = start + entry.duration_s;
                if !self.played.contains(&entry.wpilog) {
                    self.played.push(entry.wpilog.clone());
                }
            }
            Err(e) => self.say(format!("Drop failed: {e}")),
        }
        self.playing = None;
        self.cursor = idx + 1;
        self.say(match entry.kind {
            EntryKind::Prematch => "Utility Mode ended — Penguin Quality should sync now",
            EntryKind::PracticeMatch => {
                "Practice Match Utility Mode ended — Penguin Quality should sync Postmatch now"
            }
            _ => "FMS detached — Penguin Quality should sync now",
        });
        self.enter(Phase::Pit, 0);
    }

    /// A Utility Mode run from the Utility Mode box ended: write its test Prematch (or Practice
    /// Match) log onto the robot, then clear the mode (that's when Penguin Quality syncs).
    fn finish_utility(&mut self) {
        let mode = self.manual_mode.trim().to_string();
        if report::is_practice_match_mode(self.ruleset().as_ref(), &mode) {
            self.finish_practice_match_with_mode(&mode);
            return;
        }
        match self.ruleset() {
            Some(rs) => {
                let len = synth::log_len_s(self.cfg.utility_s);
                let start = (now_unix() - len).max(self.robot_clock_end + 10);
                match synth::write_prematch_log(
                    &self.sandbox.robot_logs(),
                    &rs,
                    &mode,
                    start,
                    self.cfg.utility_s,
                    self.prematch_healthy,
                ) {
                    Ok(path) => {
                        self.robot_clock_end = start + len;
                        let plan = synth::plan(&rs);
                        let how = if self.prematch_healthy {
                            format!("{} Rule field(s) passing", plan.fields)
                        } else {
                            format!(
                                "broken: {} fails",
                                plan.broken_field.unwrap_or_else(|| "nothing to break".into())
                            )
                        };
                        self.say(format!(
                            "Utility Mode '{mode}' ended: wrote {} ({how})",
                            path.file_name().and_then(|n| n.to_str()).unwrap_or("log")
                        ));
                    }
                    Err(e) => self.say(format!("Writing the Prematch log failed: {e}")),
                }
            }
            None => self.say("Utility Mode ended, but there's no Deploy Directory, so no Prematch log was written"),
        }
        self.enter(Phase::Pit, 0);
    }

    fn finish_practice_match(&mut self) {
        let mode = self.practice_mode.trim().to_string();
        self.finish_practice_match_with_mode(&mode);
    }

    fn finish_practice_match_with_mode(&mut self, mode: &str) {
        match self.ruleset() {
            Some(rs) => {
                let len = synth::practice_log_len_s(self.cfg.auto_s, self.cfg.teleop_s);
                let start = (now_unix() - len).max(self.robot_clock_end + 10);
                match synth::write_practice_match_log(
                    &self.sandbox.robot_logs(),
                    &rs,
                    mode,
                    start,
                    self.cfg.auto_s,
                    self.cfg.teleop_s,
                    self.prematch_healthy,
                ) {
                    Ok(path) => {
                        self.robot_clock_end = start + len;
                        let plan = synth::postmatch_plan(&rs);
                        let how = if self.prematch_healthy {
                            format!("{} Postmatch field(s) passing", plan.fields)
                        } else {
                            format!(
                                "broken: {} fails",
                                plan.broken_field.unwrap_or_else(|| "nothing to break".into())
                            )
                        };
                        self.say(format!(
                            "Practice Match '{mode}' ended: wrote {} ({how}) — Penguin Quality should sync Postmatch now",
                            path.file_name().and_then(|n| n.to_str()).unwrap_or("log")
                        ));
                    }
                    Err(e) => self.say(format!("Writing the Practice Match log failed: {e}")),
                }
            }
            None => self.say(
                "Practice Match ended, but there's no Deploy Directory, so no Practice Match log was written",
            ),
        }
        self.enter(Phase::Pit, 0);
    }

    fn abort(&mut self) {
        if self.phase != Phase::Pit {
            self.say("Aborted — no Log Files dropped");
        }
        self.playing = None;
        self.enter(Phase::Pit, 0);
    }

    /// A replay of the same log: remove last time's copies and Reports so Penguin Quality
    /// evaluates it fresh instead of merging two copies of one Match.
    fn clear_previous_drop(&mut self, entry: &Entry) {
        let Some(old) = self.ledger.remove(&entry.wpilog) else {
            return;
        };
        for dir in [
            self.sandbox.robot_logs(),
            self.sandbox.ds(),
            self.sandbox.photon(),
        ] {
            for name in &old {
                let _ = fs::remove_file(dir.join(name));
            }
        }
        let report_names: Vec<String> = entry
            .matches()
            .into_iter()
            .map(|(e, n)| report_file("postmatch", e.as_deref(), Some(&n)))
            .collect();
        let prematch_prefix = entry.utility_mode().map(|m| {
            let prefix = if entry.kind == EntryKind::PracticeMatch {
                "postmatch"
            } else {
                "prematch"
            };
            report_file(prefix, None, Some(m))
                .trim_end_matches(".json")
                .to_string()
        });
        let Ok(days) = fs::read_dir(self.sandbox.library()) else {
            return;
        };
        let mut removed = 0;
        for day in days.flatten().map(|d| d.path()).filter(|p| p.is_dir()) {
            let Ok(files) = fs::read_dir(&day) else {
                continue;
            };
            for f in files.flatten() {
                let name = f.file_name().to_string_lossy().into_owned();
                let stale_log = old
                    .iter()
                    .any(|o| name == *o || name.ends_with(&format!("_{o}")));
                let stale_report = report_names.contains(&name)
                    || prematch_prefix
                        .as_deref()
                        .is_some_and(|p| name.starts_with(p) && name.ends_with(".json"));
                if stale_log || stale_report {
                    if fs::remove_file(f.path()).is_ok() {
                        removed += 1;
                    }
                }
            }
        }
        if removed > 0 {
            self.say(format!(
                "Replay: removed {removed} old copy/Report file(s) from the sandbox Library"
            ));
        }
    }

    fn tick(&mut self) {
        self.wiring.publish(&self.nt);
        if let Some(found) = self.scan.result.lock().unwrap().take() {
            self.entries = found;
            self.cursor = 0;
            self.selected = None;
            self.playing = None;
        }
        let now = Instant::now();
        match self.phase {
            Phase::Pit => {
                if self.cfg.auto_advance
                    && self.pit_since.elapsed() >= Duration::from_secs(self.cfg.pit_gap_s as u64)
                {
                    if let Some(i) = self.next_index() {
                        self.play(i);
                    } else {
                        self.cfg.auto_advance = false;
                        self.say("Auto-advance: no more Matches");
                    }
                }
            }
            Phase::Queued if now >= self.phase_until => {
                self.say("Autonomous — enabled");
                self.enter(Phase::Auto, self.cfg.auto_s);
            }
            Phase::Auto if now >= self.phase_until => {
                self.say("Teleop");
                self.enter(Phase::Teleop, self.cfg.teleop_s);
            }
            Phase::Teleop if now >= self.phase_until => {
                self.say("Match over — disabled, FMS still attached");
                self.enter(Phase::PostMatch, self.cfg.post_s);
            }
            Phase::PracticeAuto if now >= self.phase_until => {
                self.say("Practice Match — Teleop");
                self.enter(Phase::PracticeTeleop, self.cfg.teleop_s.max(1));
            }
            Phase::Utility if self.waiting_piece => {
                if self.nt.client_value(nt::GAME_PIECE_LOADED_FIELD).as_deref() == Some("true") {
                    self.waiting_piece = false;
                    self.say("Game Piece loaded — Utility Mode runs");
                    self.enter(Phase::Utility, self.cfg.utility_s);
                }
            }
            Phase::PostMatch | Phase::Utility | Phase::PracticeTeleop if now >= self.phase_until => {
                if self.playing.is_some() {
                    self.finish();
                } else if self.phase == Phase::PracticeTeleop {
                    self.finish_practice_match();
                } else {
                    self.finish_utility();
                }
            }
            _ => {}
        }
        if self
            .nt
            .recent_clients(Duration::from_secs(5))
            .iter()
            .any(|c| c.starts_with("PenguinQuality") && !c.ends_with("-Sandbox"))
        {
            self.outside_seen = Some(Instant::now());
        }
        let outside = self.outside_pq();
        if outside && !self.warned_outside {
            self.say("A normal Penguin Quality (Start menu / Desktop) is connected. It reads your real robot log folder, so simulated Matches won't show in it. Close it and use Launch Penguin Quality.");
        }
        self.warned_outside = outside;
        if let Some(child) = &mut self.pq {
            if let Ok(Some(status)) = child.0.try_wait() {
                self.say(format!("Penguin Quality exited ({status})"));
                self.pq = None;
            }
        }
    }

    // ---- sandboxed Penguin Quality -----------------------------------------------------

    /// Some Penguin Quality not started by the simulator is talking to the fake robot.
    fn outside_pq(&self) -> bool {
        self.outside_seen
            .is_some_and(|t| t.elapsed() < Duration::from_secs(10))
    }

    fn pq_exe() -> Option<PathBuf> {
        let exe = std::env::current_exe().ok()?;
        let dir = exe.parent()?;
        let name = if cfg!(windows) {
            "penguin-quality.exe"
        } else {
            "penguin-quality"
        };
        let beside = dir.join(name);
        if beside.is_file() {
            return Some(beside);
        }
        #[cfg(target_os = "macos")]
        {
            // When running inside `PQ Match Simulator.app/Contents/MacOS/pq-matchsim`,
            // check a sibling `Penguin Quality.app` in the same folder (e.g. /Applications),
            // then /Applications and ~/Applications.
            let mut candidates = Vec::new();
            if let Some(apps_dir) = dir.parent().and_then(|c| c.parent()).and_then(|a| a.parent()) {
                candidates.push(
                    apps_dir
                        .join("Penguin Quality.app")
                        .join("Contents")
                        .join("MacOS")
                        .join(name),
                );
            }
            candidates.push(PathBuf::from(
                "/Applications/Penguin Quality.app/Contents/MacOS/penguin-quality",
            ));
            if let Some(home) = std::env::var_os("HOME") {
                candidates.push(
                    PathBuf::from(home)
                        .join("Applications")
                        .join("Penguin Quality.app")
                        .join("Contents")
                        .join("MacOS")
                        .join(name),
                );
            }
            for c in candidates {
                if c.is_file() {
                    return Some(c);
                }
            }
        }
        None
    }

    fn launch_pq(&mut self) {
        if self.pq.is_some() {
            return;
        }
        let Some(exe) = Self::pq_exe() else {
            self.say(if cfg!(target_os = "macos") {
                "Penguin Quality.app not found — install Penguin Quality.app in /Applications (or place penguin-quality next to pq-matchsim)"
            } else {
                "penguin-quality.exe not found next to the simulator — run `cargo build --release`"
            });
            return;
        };
        self.sandbox.ensure();
        let mut cmd = Command::new(&exe);
        cmd.env_remove("PENGUIN_QUALITY_DEPLOY")
            .env_remove("PENGUIN_QUALITY_PHOTON")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in self.sandbox.env() {
            cmd.env(k, v);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        match cmd.spawn() {
            Ok(mut child) => {
                if let Some(out) = child.stdout.take() {
                    pipe_to_log(out, Arc::clone(&self.log));
                }
                if let Some(err) = child.stderr.take() {
                    pipe_to_log(err, Arc::clone(&self.log));
                }
                self.say(format!(
                    "Launched Penguin Quality (sandbox) — pid {}",
                    child.id()
                ));
                self.pq = Some(PqChild(child));
            }
            Err(e) => self.say(format!("Launch failed: {e}")),
        }
    }

    fn stop_pq(&mut self) {
        if self.pq.take().is_some() {
            self.say("Stopped Penguin Quality");
        }
    }

    fn reset_sandbox(&mut self) {
        self.stop_pq();
        self.abort();
        match self.sandbox.reset() {
            Ok(()) => {
                self.say("Sandbox reset: Library, Silences, settings, and robot logs cleared")
            }
            Err(e) => self.say(format!("Reset failed: {e}")),
        }
        self.ledger.clear();
        self.played.clear();
        self.robot_clock_end = 0;
        self.cursor = 0;
        self.nt.clear_client_values();
        self.apply_deploy();
    }
}

fn report_file(prefix: &str, event: Option<&str>, label: Option<&str>) -> String {
    let mut parts = vec![prefix.to_string()];
    for s in [event, label].into_iter().flatten() {
        let clean: String = s
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect::<String>()
            .trim_matches('-')
            .to_string();
        if !clean.is_empty() {
            parts.push(clean);
        }
    }
    format!("{}.json", parts.join("-"))
}

fn pipe_to_log(stream: impl std::io::Read + Send + 'static, log: SharedLog) {
    std::thread::spawn(move || {
        for line in BufReader::new(stream).lines().map_while(|l| l.ok()) {
            if !line.trim().is_empty() {
                push_log(&log, format!("pq   {line}"));
            }
        }
    });
}

fn push_log(log: &SharedLog, line: String) {
    let stamp = chrono::Local::now().format("%H:%M:%S");
    if let Ok(mut l) = log.lock() {
        l.push(format!("{stamp}  {line}"));
        let excess = l.len().saturating_sub(MAX_LOG_LINES);
        if excess > 0 {
            l.drain(..excess);
        }
    }
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ---- UI ----------------------------------------------------------------------------------

impl eframe::App for SimApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.tick();
        ctx.request_repaint_after(Duration::from_millis(250));

        egui::TopBottomPanel::top("top")
            .frame(
                Frame::NONE
                    .fill(PANEL)
                    .inner_margin(Margin::symmetric(20, 12)),
            )
            .show(ctx, |ui| self.header(ui));

        egui::CentralPanel::default()
            .frame(Frame::NONE.fill(BG).inner_margin(Margin::same(20)))
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        self.field_card(ui);
                        ui.add_space(14.0);
                        card(ui, LINE, |ui| self.live_sim.ui(ui, &self.nt));
                        ui.add_space(14.0);
                        self.matches_card(ui);
                        ui.add_space(14.0);
                        self.pq_card(ui);
                        ui.add_space(14.0);
                        card(ui, LINE, |ui| self.wiring.ui(ui));
                        ui.add_space(14.0);
                        self.log_card(ui);
                    });
            });
    }
}

fn card(ui: &mut Ui, stroke: Color32, body: impl FnOnce(&mut Ui)) {
    Frame::NONE
        .fill(CARD)
        .corner_radius(14)
        .inner_margin(Margin::symmetric(20, 16))
        .stroke(Stroke::new(1.0_f32, stroke))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            body(ui)
        });
}

fn chip(ui: &mut Ui, key: &str, value: &str, color: Color32) {
    Frame::NONE
        .fill(CARD)
        .corner_radius(8)
        .inner_margin(Margin::symmetric(10, 5))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(key).color(MUTED).size(12.0));
                ui.label(RichText::new(value).color(color).size(12.0).strong());
            });
        });
}

fn button(ui: &mut Ui, text: &str, primary: bool, enabled: bool) -> bool {
    let (fg, fill) = if primary { (BG, ICE) } else { (TEXT, PANEL) };
    ui.add_enabled(
        enabled,
        egui::Button::new(RichText::new(text).color(fg).strong()).fill(fill),
    )
    .clicked()
}

fn secs(ui: &mut Ui, label: &str, v: &mut u32, max: u32) -> bool {
    ui.label(RichText::new(label).color(MUTED).size(13.0));
    ui.add(egui::DragValue::new(v).range(0..=max).suffix(" s"))
        .changed()
}

impl SimApp {
    fn header(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("PQ Match Simulator")
                    .color(AMBER)
                    .size(20.0)
                    .strong(),
            );
            ui.add_space(12.0);
            // Penguin Quality connects briefly every few seconds; count who's been by lately.
            let clients = self.nt.recent_clients(Duration::from_secs(10));
            let (nt_text, nt_color) = if !self.nt.online() {
                ("offline".to_string(), MUTED)
            } else if self.nt.status().starts_with("listening") {
                (
                    format!("127.0.0.1:{} · {} client(s)", self.nt.port(), clients.len()),
                    GREEN,
                )
            } else {
                (self.nt.status(), RED)
            };
            chip(ui, "NT4", &nt_text, nt_color);
            let verdict = self.nt.client_value("/PenguinQuality/Verdict");
            let label = self
                .nt
                .client_value("/PenguinQuality/VerdictLabel")
                .unwrap_or_default();
            match verdict.as_deref() {
                Some(v) => {
                    let color = if v.eq_ignore_ascii_case("red") {
                        RED
                    } else {
                        GREEN
                    };
                    chip(
                        ui,
                        "Robot LED",
                        &format!("{} · {label}", v.to_ascii_uppercase()),
                        color,
                    );
                }
                None => chip(ui, "Robot LED", "no Verdict yet", MUTED),
            }
            let pq = if self.pq.is_some() {
                ("running", GREEN)
            } else {
                ("not running", MUTED)
            };
            chip(ui, "Penguin Quality", pq.0, pq.1);
        });
        if self.outside_pq() {
            Frame::NONE
                .fill(Color32::from_rgb(60, 24, 28))
                .corner_radius(8)
                .inner_margin(Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new("⚠ Your normal Penguin Quality is connected to this fake robot. It reads your real robot log folder, so simulated Matches won't appear in it. Close it and click Launch Penguin Quality below (its window says \"Match Simulator sandbox\").")
                            .color(TEXT)
                            .size(13.0),
                    );
                });
        }
        if let Some(summary) = self
            .nt
            .client_value("/PenguinQuality/FailureSummary")
            .filter(|s| !s.is_empty())
        {
            ui.label(RichText::new(summary).color(MUTED).size(12.0));
        }
    }

    fn field_card(&mut self, ui: &mut Ui) {
        card(ui, LINE, |ui| {
            ui.label(RichText::new("Field").color(MUTED).size(13.0));
            let entry_label = self
                .playing
                .and_then(|i| self.entries.get(i))
                .map(|e| e.label.clone());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(self.phase.label())
                        .color(self.phase.color())
                        .size(30.0)
                        .strong(),
                );
                if self.phase != Phase::Pit {
                    let left = self
                        .phase_until
                        .saturating_duration_since(Instant::now())
                        .as_secs();
                    ui.label(RichText::new(format!("{left}s")).color(MUTED).size(20.0));
                } else if self.cfg.auto_advance {
                    let left = (self.cfg.pit_gap_s as u64)
                        .saturating_sub(self.pit_since.elapsed().as_secs());
                    ui.label(
                        RichText::new(format!("next in {left}s"))
                            .color(MUTED)
                            .size(16.0),
                    );
                }
            });
            if let Some(l) = &entry_label {
                ui.label(RichText::new(l).color(TEXT).size(16.0));
            }
            ui.add_space(8.0);

            let next = self.next_index();
            let in_pit = self.phase == Phase::Pit;
            ui.horizontal_wrapped(|ui| {
                let next_text = match next.and_then(|i| self.entries.get(i)) {
                    Some(e) => format!("▶ Play next: {}", e.label),
                    None => "▶ Play next".into(),
                };
                if button(ui, &next_text, true, in_pit && next.is_some()) {
                    if let Some(i) = next {
                        self.play(i);
                    }
                }
                if button(
                    ui,
                    "▶ Play selected",
                    false,
                    in_pit && self.selected.is_some(),
                ) {
                    if let Some(i) = self.selected {
                        self.play(i);
                    }
                }
                if button(ui, "⏩ End now", false, !in_pit) {
                    if self.playing.is_some() {
                        self.finish();
                    } else if matches!(self.phase, Phase::PracticeAuto | Phase::PracticeTeleop) {
                        self.finish_practice_match();
                    } else if self.phase == Phase::Utility {
                        self.finish_utility();
                    } else {
                        self.enter(Phase::Pit, 0);
                    }
                }
                if button(ui, "⏹ Abort", false, !in_pit) {
                    self.abort();
                }
                if button(ui, "⏭ Skip", false, in_pit && next.is_some()) {
                    if let Some(i) = next {
                        self.cursor = i + 1;
                    }
                }
            });
            ui.add_space(6.0);
            let mut changed = false;
            ui.horizontal_wrapped(|ui| {
                changed |= ui
                    .checkbox(&mut self.cfg.auto_advance, "Auto-advance through Matches")
                    .changed();
                changed |= secs(ui, "pit time", &mut self.cfg.pit_gap_s, 3600);
                if changed && self.cfg.auto_advance {
                    self.pit_since = Instant::now();
                }
            });
            ui.horizontal_wrapped(|ui| {
                changed |= secs(ui, "queue", &mut self.cfg.queue_s, 600);
                changed |= secs(ui, "auto", &mut self.cfg.auto_s, 60);
                changed |= secs(ui, "teleop", &mut self.cfg.teleop_s, 600);
                changed |= secs(ui, "after match", &mut self.cfg.post_s, 600);
                changed |= secs(ui, "utility mode", &mut self.cfg.utility_s, 600);
            });
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                let mut online = self.nt.online();
                if ui
                    .checkbox(&mut online, "Robot reachable (NT4 up)")
                    .on_hover_text("Untick to unplug the robot: the NT4 port closes, like SystemCore powering off.")
                    .changed()
                {
                    self.nt.set_online(online);
                    self.say(if online { "Robot plugged back in" } else { "Robot unplugged" });
                    self.publish();
                }
                ui.add_space(12.0);
                ui.label(RichText::new("Utility Mode").color(MUTED).size(13.0));
                ui.add(egui::TextEdit::singleline(&mut self.manual_mode).desired_width(120.0));
                ui.checkbox(&mut self.prematch_healthy, "healthy")
                    .on_hover_text("Ticked: the Prematch log passes every Rule it can. Unticked: one Rule's field fails, so Prematch comes out Red.");
                ui.checkbox(&mut self.game_piece, "Game Piece")
                    .on_hover_text("Ticked: the Utility Mode first asks Penguin Quality for a Game Piece and waits for \"Game Piece loaded\".");
                if button(ui, "Run Utility Mode", false, in_pit && !self.manual_mode.trim().is_empty()) {
                    if self.cfg.deploy.as_deref().is_some_and(|d| self.sandbox.deploy_stale(d)) {
                        self.apply_deploy();
                    }
                    self.playing = None;
                    self.say(format!("Utility Mode '{}' started", self.manual_mode.trim()));
                    self.waiting_piece = self.game_piece;
                    if self.game_piece {
                        // Like the robot: reset the answer, then ask.
                        self.nt.set(nt::GAME_PIECE_LOADED_FIELD, Val::Bool(false));
                        self.say("Waiting for Penguin Quality: Game Piece loaded?");
                    }
                    self.enter(Phase::Utility, self.cfg.utility_s);
                }
                if button(
                    ui,
                    &format!("▶ Practice Match ({})", self.practice_mode),
                    false,
                    in_pit && !self.practice_mode.trim().is_empty(),
                ) {
                    if self.cfg.deploy.as_deref().is_some_and(|d| self.sandbox.deploy_stale(d)) {
                        self.apply_deploy();
                    }
                    self.playing = None;
                    self.waiting_piece = false;
                    let mode = self.practice_mode.clone();
                    self.say(format!("Practice Match '{mode}' started (no FMS)"));
                    if self.cfg.auto_s > 0 {
                        self.enter(Phase::PracticeAuto, self.cfg.auto_s);
                    } else {
                        self.enter(Phase::PracticeTeleop, self.cfg.teleop_s.max(1));
                    }
                }
            });
            if changed {
                self.save();
            }
        });
    }

    fn matches_card(&mut self, ui: &mut Ui) {
        card(ui, LINE, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Past Matches").color(ICE).size(16.0).strong());
                if self.scan.running.load(Ordering::SeqCst) {
                    ui.spinner();
                    ui.label(
                        RichText::new(format!(
                            "reading logs… {}",
                            self.scan.progress.load(Ordering::Relaxed)
                        ))
                        .color(MUTED)
                        .size(12.0),
                    );
                }
            });
            ui.horizontal_wrapped(|ui| {
                let folder = self
                    .cfg
                    .corpus
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "none".into());
                ui.label(RichText::new(folder).color(TEXT).size(12.0));
                if button(ui, "Choose folder…", false, true) {
                    let mut d = rfd::FileDialog::new()
                        .set_title("Folder of past Matches (season, event, or Library)");
                    if let Some(c) = &self.cfg.corpus {
                        d = d.set_directory(c);
                    }
                    if let Some(p) = d.pick_folder() {
                        self.cfg.corpus = Some(p);
                        self.save();
                        self.rescan();
                    }
                }
                if button(
                    ui,
                    "Rescan",
                    false,
                    !self.scan.running.load(Ordering::SeqCst),
                ) {
                    self.rescan();
                }
                if ui
                    .checkbox(&mut self.cfg.matches_only, "Matches & Prematch only")
                    .changed()
                {
                    self.save();
                }
            });
            ui.add_space(6.0);
            let visible = self.visible();
            if visible.is_empty() {
                ui.label(
                    RichText::new("No robot logs here. Pick a season/event folder or the Library. Logs need an FMS Match (or a Utility Mode) to be listed.")
                        .color(MUTED)
                        .size(13.0),
                );
                return;
            }
            let next = self.next_index();
            egui::ScrollArea::vertical()
                .id_salt("entries")
                .max_height(300.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    for i in visible {
                        let e = &self.entries[i];
                        let played = self.played.contains(&e.wpilog);
                        let is_next = Some(i) == next;
                        let is_sel = Some(i) == self.selected;
                        let is_playing = Some(i) == self.playing;
                        let marker = if is_playing {
                            "●"
                        } else if is_next {
                            "▶"
                        } else if played {
                            "✓"
                        } else {
                            " "
                        };
                        let kind = match e.kind {
                            EntryKind::Match => ("Match", ICE),
                            EntryKind::PracticeMatch => ("Practice", ICE),
                            EntryKind::Prematch => ("Prematch", AMBER),
                            EntryKind::Log => ("Log", MUTED),
                        };
                        let resp = ui
                            .horizontal(|ui| {
                                ui.label(RichText::new(marker).color(AMBER).monospace());
                                ui.label(RichText::new(kind.0).color(kind.1).size(12.0));
                                let text = RichText::new(&e.label)
                                    .color(if played { MUTED } else { TEXT })
                                    .size(14.0);
                                let r = ui.selectable_label(is_sel, text);
                                ui.label(
                                    RichText::new(format!(
                                        "{} · {} file(s) · {}",
                                        e.folder,
                                        e.robot_logs.len() + e.companions.len(),
                                        crate::timeline::stamp_label(e.start_unix)
                                    ))
                                    .color(MUTED)
                                    .size(11.0),
                                );
                                r
                            })
                            .inner;
                        if resp.clicked() {
                            self.selected = Some(i);
                        }
                        if resp.double_clicked() && self.phase == Phase::Pit {
                            self.play(i);
                        }
                        resp.context_menu(|ui| {
                            if ui.button("Play next from here").clicked() {
                                self.cursor = i;
                                ui.close_menu();
                            }
                        });
                    }
                });
            ui.label(
                RichText::new(
                    "Click to select · double-click to play · right-click to move the ▶ cursor",
                )
                .color(MUTED)
                .size(11.0),
            );
        });
    }

    fn pq_card(&mut self, ui: &mut Ui) {
        card(ui, LINE, |ui| {
            ui.label(
                RichText::new("Penguin Quality (sandbox)")
                    .color(ICE)
                    .size(16.0)
                    .strong(),
            );
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                if self.pq.is_none() {
                    if button(ui, "Launch Penguin Quality", true, true) {
                        self.launch_pq();
                    }
                } else if button(ui, "Stop Penguin Quality", false, true) {
                    self.stop_pq();
                }
                if button(ui, "Reset sandbox", false, true) {
                    self.reset_sandbox();
                }
                if button(ui, "Open sandbox folder", false, true) {
                    let _ = Command::new(if cfg!(windows) {
                        "explorer"
                    } else if cfg!(target_os = "macos") {
                        "open"
                    } else {
                        "xdg-open"
                    })
                    .arg(&self.sandbox.root)
                    .spawn();
                }
            });
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Deploy Directory").color(MUTED).size(13.0));
                let text = self
                    .cfg
                    .deploy
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "none".into());
                ui.label(RichText::new(text).color(TEXT).size(12.0));
                if button(ui, "Choose…", false, true) {
                    if let Some(p) = rfd::FileDialog::new()
                        .set_title("Robot deploy folder (rules.yaml, names.yaml, checklist.yaml)")
                        .pick_folder()
                    {
                        self.cfg.deploy = Some(p);
                        self.save();
                        self.apply_deploy();
                        self.rescan();
                    }
                }
                if button(ui, "Recopy", false, self.cfg.deploy.is_some()) {
                    self.apply_deploy();
                }
            });
            egui::CollapsingHeader::new(
                RichText::new("Run it yourself (cargo run)")
                    .color(MUTED)
                    .size(13.0),
            )
            .id_salt("env")
            .show(ui, |ui| {
                let mut text = String::new();
                for (k, v) in self.sandbox.env() {
                    text.push_str(&format!("$env:{k} = '{v}'\n"));
                }
                text.push_str("cargo run --release");
                ui.add(
                    egui::TextEdit::multiline(&mut text)
                        .font(egui::TextStyle::Monospace)
                        .desired_width(f32::INFINITY)
                        .interactive(true),
                );
            });
        });
    }

    fn log_card(&mut self, ui: &mut Ui) {
        card(ui, LINE, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Log").color(MUTED).size(13.0));
                if ui.small_button("Clear").clicked() {
                    self.log.lock().unwrap().clear();
                }
            });
            let lines = self.log.lock().unwrap().clone();
            egui::ScrollArea::vertical()
                .id_salt("log")
                .max_height(240.0)
                .stick_to_bottom(true)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    for line in lines {
                        let color = if line.contains("  pq ") { TEXT } else { ICE };
                        ui.label(RichText::new(line).color(color).monospace().size(12.0));
                    }
                });
        });
    }
}
