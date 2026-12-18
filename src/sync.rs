//! Sync: pull Log Files off SystemCore (rio), Driver Station, and PhotonVision
//! into Pacific-Time Day folders, then rebuild each Day's Timeline and write Reports.

use std::collections::HashMap;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use russh::client::{self, Handle};
use russh_sftp::client::SftpSession;
use tokio::io::AsyncWriteExt;

use crate::nt::{self, FmsState, VerdictPayload};
use crate::report::{self, PhotonHostSpec, SavedReport};
use crate::settings;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const ROBOT_USER: &str = "systemcore";
const ROBOT_PASS: &str = "systemcore";
const ROBOT_LOGS: &str = "/home/systemcore/logs";
const ROBOT_DEPLOY_DIRS: &[&str] = &["/home/systemcore/deploy", "/home/lvuser/deploy"];
const PHOTON_HOST: &str = "photonvision.local";
const PHOTON_USER: &str = "photon";
const PHOTON_PASS: &str = "vision";
const PHOTON_LEGACY_USER: &str = "pi";
const PHOTON_LEGACY_PASS: &str = "raspberry";
const PHOTON_LOGS: &str = "/opt/photonvision/photonvision_config/logs";
const CONNECT_TIMEOUT_SECS: u64 = 4;
const POLL_SECS: u64 = 4;
const IDLE_SECS: u64 = 12;
pub const DEFAULT_CLOUD: &str = r"G:\Shared drives\Popcorn Penguins\RobotLogs\2026-Offseason";

#[derive(Debug, Clone)]
pub struct LiveStatus {
    pub phase: String,
    pub active_utility_mode: Option<String>,
    pub analyzing_utility_mode: Option<String>,
    /// A Game Piece Utility Mode is waiting for the crew to load this.
    pub game_piece_prompt: Option<String>,
    pub last_led: Option<String>,
    pub last_report: Option<(PathBuf, SavedReport)>,
    /// Bumped every time a Report is written, so two Reports for the same Day, Utility Mode, or
    /// Match still count as new.
    pub report_seq: u64,
    /// Why the last Utility Mode produced no Prematch Report, if it didn't.
    pub prematch_note: Option<String>,
    /// A Match is running or just ended and its Postmatch isn't written yet.
    pub match_pending: bool,
    /// FMS was attached at the last robot read.
    pub fms_attached: bool,
    pub update_requested: bool,
    pub update_paused: bool,
    /// Why the last Match produced no Postmatch Report, if it didn't.
    pub postmatch_note: Option<String>,
    pub cloud: CloudStatus,
    /// Set by the app's "Back up now"; Sync clears it when it starts the backup.
    pub backup_now: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CloudState {
    /// Not checked yet this run.
    #[default]
    Checking,
    Off,
    BackingUp,
    UpToDate,
    Offline,
    DriveMissing,
    Failed,
}

/// One Day in the Library and how much of it is still only on this computer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudDay {
    pub day: String,
    pub files: usize,
    pub waiting: usize,
}

#[derive(Debug, Clone, Default)]
pub struct CloudStatus {
    pub state: CloudState,
    pub folder: Option<PathBuf>,
    /// When the Drive folder last matched the Library.
    pub last_ok: Option<SystemTime>,
    /// Files copied by the last backup that copied anything, and when.
    pub last_copied: Option<(usize, SystemTime)>,
    pub days: Vec<CloudDay>,
    pub error: Option<String>,
}

impl CloudStatus {
    pub fn waiting(&self) -> usize {
        self.days.iter().map(|d| d.waiting).sum()
    }
}

impl Default for LiveStatus {
    fn default() -> Self {
        Self {
            phase: "Waiting for robot".into(),
            active_utility_mode: None,
            analyzing_utility_mode: None,
            game_piece_prompt: None,
            last_led: None,
            last_report: None,
            report_seq: 0,
            prematch_note: None,
            match_pending: false,
            fms_attached: false,
            update_requested: false,
            update_paused: false,
            postmatch_note: None,
            cloud: CloudStatus::default(),
            backup_now: false,
        }
    }
}

pub fn run(args: &[String]) -> Result<ExitCode> {
    let cfg = parse_args(args)?;
    if cfg.help {
        print_usage();
        return Ok(ExitCode::SUCCESS);
    }
    let rt = tokio::runtime::Runtime::new()?;
    if cfg.once || cfg.cli_from || cfg.cli_photon_from {
        rt.block_on(sync_once(&cfg, None))?;
    } else {
        rt.block_on(watch(&cfg, None))?;
    }
    Ok(ExitCode::SUCCESS)
}

pub fn run_watch_with_status(status: Arc<Mutex<LiveStatus>>) -> Result<()> {
    let cfg = parse_args(&[])?;
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(watch(&cfg, Some(status)))
}

// Only acknowledge a restart between copies, after polling the robot. The UI
// rechecks the holds and releases this pause if the swap fails or input resumes.
async fn pause_for_update(status: Option<&Arc<Mutex<LiveStatus>>>) {
    let Some(status) = status else { return };
    while status.lock().is_ok_and(|mut st| {
        st.update_paused = st.update_requested;
        st.update_paused
    }) {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn update_status(status: Option<&Arc<Mutex<LiveStatus>>>, f: impl FnOnce(&mut LiveStatus)) {
    if let Some(s) = status {
        if let Ok(mut guard) = s.lock() {
            f(&mut guard);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PhotonTarget {
    host: String,
    label: Option<String>,
    user: Option<String>,
    password: Option<String>,
    logs: String,
}

impl PhotonTarget {
    fn from_host(host: String, logs: &str) -> Self {
        Self {
            host,
            label: None,
            user: None,
            password: None,
            logs: logs.to_string(),
        }
    }

    fn from_spec(spec: &PhotonHostSpec, default_logs: &str) -> Self {
        match spec {
            PhotonHostSpec::Host(h) => Self::from_host(h.clone(), default_logs),
            PhotonHostSpec::Detailed {
                host,
                name,
                user,
                password,
                logs,
            } => Self {
                host: host.clone(),
                label: name.clone(),
                user: user.clone(),
                password: password.clone(),
                logs: logs.clone().unwrap_or_else(|| default_logs.to_string()),
            },
        }
    }

    fn creds(&self) -> Vec<(String, String)> {
        if let Some(u) = &self.user {
            let p = self
                .password
                .clone()
                .or_else(|| std::env::var("PENGUIN_QUALITY_PHOTON_PASSWORD").ok())
                .unwrap_or_else(|| PHOTON_PASS.into());
            return vec![(u.clone(), p)];
        }
        if let Ok(u) = std::env::var("PENGUIN_QUALITY_PHOTON_USER") {
            if !u.trim().is_empty() {
                let p = env_or("PENGUIN_QUALITY_PHOTON_PASSWORD", PHOTON_PASS);
                return vec![(u, p)];
            }
        }
        vec![
            (PHOTON_USER.into(), PHOTON_PASS.into()),
            (PHOTON_LEGACY_USER.into(), PHOTON_LEGACY_PASS.into()),
        ]
    }
}

#[derive(Clone)]
struct SyncConfig {
    robot: String,
    robot_logs: String,
    robot_deploy: Option<String>,
    from: Option<PathBuf>,
    cli_from: bool,
    photons: Vec<PhotonTarget>,
    photon_logs: String,
    photon_from: Option<PathBuf>,
    /// `--photon-from` on the command line (one pass). The env var keeps watching.
    cli_photon_from: bool,
    no_photon: bool,
    cli_photons: Vec<String>,
    ds: PathBuf,
    out: PathBuf,
    cloud: Option<PathBuf>,
    deploy: Option<PathBuf>,
    cli_deploy: Option<PathBuf>,
    /// Set on the command line, so Settings changes don't replace them.
    cli_robot: bool,
    cli_ds: bool,
    cli_out: bool,
    cli_cloud: bool,
    dry_run: bool,
    once: bool,
    help: bool,
}

fn parse_args(args: &[String]) -> Result<SyncConfig> {
    let saved = settings::load();
    let photon_logs = env_or("PENGUIN_QUALITY_PHOTON_LOGS", PHOTON_LOGS);
    let local_logs = std::env::var_os("PENGUIN_QUALITY_ROBOT_LOCAL_LOGS")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or(saved.local_robot_logs);
    let robot_deploy = std::env::var("PENGUIN_QUALITY_ROBOT_DEPLOY")
        .ok()
        .filter(|v| !v.trim().is_empty());
    let mut cfg = SyncConfig {
        robot: default_robot_host(),
        robot_logs: ROBOT_LOGS.to_string(),
        robot_deploy,
        from: local_logs,
        cli_from: false,
        photons: Vec::new(),
        photon_logs,
        photon_from: std::env::var_os("PENGUIN_QUALITY_PHOTON_FROM")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from),
        cli_photon_from: false,
        no_photon: false,
        cli_photons: Vec::new(),
        ds: default_ds_dir(),
        out: default_out_dir(),
        cloud: resolve_cloud(),
        deploy: None,
        cli_deploy: None,
        cli_robot: false,
        cli_ds: false,
        cli_out: false,
        cli_cloud: false,
        dry_run: false,
        once: false,
        help: false,
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => cfg.help = true,
            "--dry-run" => cfg.dry_run = true,
            "--once" => cfg.once = true,
            "--no-photon" => cfg.no_photon = true,
            "--robot" => {
                i += 1;
                cfg.robot = args.get(i).ok_or("--robot needs a host")?.clone();
                cfg.cli_robot = true;
            }
            "--robot-logs" => {
                i += 1;
                cfg.robot_logs = args.get(i).ok_or("--robot-logs needs a path")?.clone();
            }
            "--robot-deploy" => {
                i += 1;
                cfg.robot_deploy = Some(args.get(i).ok_or("--robot-deploy needs a path")?.clone());
            }
            "--from" => {
                i += 1;
                cfg.from = Some(PathBuf::from(args.get(i).ok_or("--from needs a path")?));
                cfg.cli_from = true;
            }
            "--photon" => {
                i += 1;
                let raw = args.get(i).ok_or("--photon needs a host")?;
                for part in raw.split(',') {
                    let h = part.trim();
                    if !h.is_empty() {
                        cfg.cli_photons.push(h.to_string());
                    }
                }
            }
            "--photon-logs" => {
                i += 1;
                cfg.photon_logs = args.get(i).ok_or("--photon-logs needs a path")?.clone();
            }
            "--photon-from" => {
                i += 1;
                cfg.photon_from = Some(PathBuf::from(
                    args.get(i).ok_or("--photon-from needs a path")?,
                ));
                cfg.cli_photon_from = true;
            }
            "--deploy" => {
                i += 1;
                cfg.cli_deploy = Some(report::clean_user_path(
                    args.get(i).ok_or("--deploy needs a path")?,
                ));
            }
            "--ds" => {
                i += 1;
                cfg.ds = PathBuf::from(args.get(i).ok_or("--ds needs a path")?);
                cfg.cli_ds = true;
            }
            "--out" => {
                i += 1;
                cfg.out = PathBuf::from(args.get(i).ok_or("--out needs a path")?);
                cfg.cli_out = true;
            }
            "--cloud" => {
                i += 1;
                cfg.cloud = Some(PathBuf::from(args.get(i).ok_or("--cloud needs a path")?));
                cfg.cli_cloud = true;
            }
            "--no-cloud" => {
                cfg.cloud = None;
                cfg.cli_cloud = true;
            }
            flag if flag.starts_with('-') => {
                return Err(format!("unknown flag {flag}").into());
            }
            other => return Err(format!("unexpected argument {other}").into()),
        }
        i += 1;
    }
    if cfg.robot.chars().all(|c| c.is_ascii_digit()) {
        cfg.robot = "robot.local".into();
    }
    let resolved_deploy = settings::resolve_deploy_dir(cfg.cli_deploy.as_deref());
    cfg.deploy = resolved_deploy;
    cfg.photons = resolve_photon_targets(
        cfg.no_photon,
        &cfg.cli_photons,
        cfg.deploy.as_deref(),
        &cfg.photon_logs,
    );
    Ok(cfg)
}

fn resolve_photon_targets(
    no_photon: bool,
    cli_hosts: &[String],
    deploy: Option<&Path>,
    default_logs: &str,
) -> Vec<PhotonTarget> {
    if no_photon {
        return Vec::new();
    }
    if !cli_hosts.is_empty() {
        return cli_hosts
            .iter()
            .map(|h| PhotonTarget::from_host(h.clone(), default_logs))
            .collect();
    }
    if let Ok(env_hosts) = std::env::var("PENGUIN_QUALITY_PHOTON") {
        let parsed: Vec<PhotonTarget> = env_hosts
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|h| PhotonTarget::from_host(h.to_string(), default_logs))
            .collect();
        if !parsed.is_empty() {
            return parsed;
        }
    }
    if let Some(dir) = deploy {
        if let Some(rules_path) = report::rules_path_in_deploy(dir) {
            if let Ok(ruleset) = report::load_ruleset(&rules_path) {
                if !ruleset.photon.is_empty() {
                    return ruleset
                        .photon
                        .iter()
                        .map(|spec| PhotonTarget::from_spec(spec, default_logs))
                        .collect();
                }
            }
        }
    }
    let saved = settings::load();
    if !saved.photon_hosts.is_empty() {
        return saved
            .photon_hosts
            .into_iter()
            .map(|h| h.trim().to_string())
            .filter(|h| !h.is_empty())
            .map(|h| PhotonTarget::from_host(h, default_logs))
            .collect();
    }
    vec![PhotonTarget::from_host(PHOTON_HOST.into(), default_logs)]
}

fn print_usage() {
    eprintln!(
        "Penguin Quality — Sync\n\n\
         usage: penguin-quality sync [--robot HOST] [--photon HOST]... [--no-photon] [--deploy DIR] [--from DIR] [--photon-from DIR] [--ds DIR] [--out DIR] [--cloud DIR] [--no-cloud] [--once] [--dry-run]\n\n\
         One cycle pulls rio + Driver Station + PhotonVision Log Files into Pacific-Time Day folders.\n\
         A source that does not answer is a Gap, not a wait.\n\
         Does not sync while FMS is attached (USB tether can still reach SFTP on the field).\n\
         When internet and the Drive folder are up, mirrors Days to --cloud.\n\
         --photon may be repeated or comma-separated for multiple coprocessors (or set `photon:` in deploy rules.yaml).\n\
         --once runs a single pass and exits. --from / --photon-from read local dumps instead of SFTP."
    );
}

pub fn library_dir() -> PathBuf {
    default_out_dir()
}

/// The Library folder from Settings, or `<app data>\\sessions`.
fn default_out_dir() -> PathBuf {
    settings::load()
        .library_directory
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(builtin_library_dir)
}

/// The Library folder when Settings doesn't name one.
pub fn builtin_library_dir() -> PathBuf {
    settings::app_data_dir().join("sessions")
}

/// `PENGUIN_QUALITY_CLOUD`, when set, overrides Settings: a folder, or `off` / `none` / `0`.
pub fn cloud_env() -> Option<String> {
    std::env::var("PENGUIN_QUALITY_CLOUD")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Where the Library is backed up, or `None` when backup is off:
/// `PENGUIN_QUALITY_CLOUD` > Settings > the team Drive folder.
pub fn resolve_cloud() -> Option<PathBuf> {
    if let Some(v) = cloud_env() {
        let off = matches!(v.to_ascii_lowercase().as_str(), "off" | "none" | "0");
        return (!off).then(|| PathBuf::from(v));
    }
    let saved = settings::load();
    if saved.cloud_off {
        return None;
    }
    Some(
        saved
            .cloud_directory
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| PathBuf::from(DEFAULT_CLOUD)),
    )
}

/// The backup folder even when backup is switched off (for finding old Days).
pub fn default_cloud_dir() -> PathBuf {
    match cloud_env() {
        Some(v) if !matches!(v.to_ascii_lowercase().as_str(), "off" | "none" | "0") => {
            PathBuf::from(v)
        }
        _ => settings::load()
            .cloud_directory
            .unwrap_or_else(|| PathBuf::from(DEFAULT_CLOUD)),
    }
}

pub fn default_robot_host() -> String {
    if let Ok(v) = std::env::var("PENGUIN_QUALITY_ROBOT") {
        if !v.trim().is_empty() {
            return v;
        }
    }
    if let Some(h) = settings::load().robot_host {
        if !h.trim().is_empty() {
            return h;
        }
    }
    "robot.local".into()
}

pub fn default_ds_dir() -> PathBuf {
    if let Some(p) = std::env::var_os("PENGUIN_QUALITY_DS") {
        return PathBuf::from(p);
    }
    if let Some(p) = settings::load()
        .ds_directory
        .filter(|p| !p.as_os_str().is_empty())
    {
        return p;
    }
    builtin_ds_dir()
}

/// Where the FRC Driver Station writes its logs.
pub fn builtin_ds_dir() -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(r"C:\Users\Public\Documents\FIRSTDriverStation\Logs")
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .map(|h| PathBuf::from(h).join(".firstds"))
            .unwrap_or_else(|| PathBuf::from(".firstds"))
    }
}

fn env_or(key: &str, fallback: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| fallback.to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileKind {
    RobotWpilog,
    Hoot,
    DriverStation,
    Photon,
}

#[derive(Debug, Clone)]
struct IncomingFile {
    name: String,
    #[allow(dead_code)]
    kind: FileKind,
    start: i64,
    #[allow(dead_code)]
    stamped: bool,
    size: u64,
    source: FileSource,
}

#[derive(Debug, Clone)]
enum FileSource {
    RobotRemote(String),
    PhotonRemote { target_idx: usize, path: String },
    Local(PathBuf),
}

#[derive(Debug, Clone)]
struct DayPlan {
    day: String,
    files: Vec<IncomingFile>,
}

impl SyncConfig {
    /// The config with Settings read again, except what the command line set.
    fn refreshed(&self) -> SyncConfig {
        let mut c = self.clone();
        if !c.cli_robot {
            c.robot = default_robot_host();
        }
        if !c.cli_ds {
            c.ds = default_ds_dir();
        }
        if !c.cli_out {
            c.out = default_out_dir();
        }
        if !c.cli_cloud {
            c.cloud = resolve_cloud();
        }
        c
    }
}

async fn watch(base: &SyncConfig, status: Option<Arc<Mutex<LiveStatus>>>) -> Result<()> {
    let cfg = base;
    println!("Penguin Quality Sync");
    if let Some(cloud) = &cfg.cloud {
        println!("cloud → {}", cloud.display());
    }
    if let Err(err) = rehome_store(&cfg.out) {
        println!("rehome skipped: {err}");
    }
    let photon_summary = if cfg.photons.is_empty() {
        "none".to_string()
    } else {
        cfg.photons
            .iter()
            .map(|p| p.host.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    println!(
        "waiting for rio ({}) / PhotonVision ({photon_summary}) …",
        cfg.robot
    );
    let mut seen = false;
    let mut blocked = false;
    let mut active_utility: Option<String> = None;
    let mut last_sync = tokio::time::Instant::now() - Duration::from_secs(IDLE_SECS);
    let mut cloud_offline = false;
    let mut last_cloud = tokio::time::Instant::now() - Duration::from_secs(IDLE_SECS);
    let mut clock_synced_at: Option<tokio::time::Instant> = None;
    let mut utility_unconfirmed = false;
    loop {
        // Settings may have changed (Library, Drive folder, robot address, DS folder).
        let fresh = base.refreshed();
        let cfg = &fresh;
        let backup_now = status
            .as_ref()
            .and_then(|s| s.lock().ok())
            .is_some_and(|mut st| std::mem::take(&mut st.backup_now));
        if backup_now || last_cloud.elapsed() >= Duration::from_secs(IDLE_SECS) {
            report_cloud(push_cloud(cfg, status.as_ref()).await, &mut cloud_offline);
            last_cloud = tokio::time::Instant::now();
        }
        let rio_up = if cfg.from.is_some() {
            nt4_reachable(&cfg.robot).await
        } else {
            host_reachable(&cfg.robot).await || nt4_reachable(&cfg.robot).await
        };
        let mut any_photon_up = false;
        if !rio_up {
            for target in &cfg.photons {
                if host_reachable(&target.host).await {
                    any_photon_up = true;
                    break;
                }
            }
        }
        if !rio_up && !any_photon_up {
            clock_synced_at = None;
            if seen {
                println!("robot/coprocessor disconnected, waiting …");
                seen = false;
                blocked = false;
                active_utility = None;
            }
            update_status(status.as_ref(), |st| {
                st.phase = "Waiting for robot".into();
                st.active_utility_mode = None;
                st.game_piece_prompt = None;
                st.analyzing_utility_mode = None;
            });
            if !utility_unconfirmed {
                pause_for_update(status.as_ref()).await;
            }
            tokio::time::sleep(Duration::from_secs(POLL_SECS)).await;
            continue;
        }
        if !seen {
            println!("connected");
            seen = true;
            update_status(status.as_ref(), |st| {
                st.phase = "Connected".into();
            });
        }

        // Refresh deploy/photon targets in case the user changed Deploy Directory override or robot cache updated.
        let mut live_cfg = cfg.clone();
        live_cfg.deploy = settings::resolve_deploy_dir(live_cfg.cli_deploy.as_deref());
        live_cfg.photons = resolve_photon_targets(
            live_cfg.no_photon,
            &live_cfg.cli_photons,
            live_cfg.deploy.as_deref(),
            &live_cfg.photon_logs,
        );
        let utility_field = live_cfg
            .deploy
            .as_deref()
            .and_then(report::rules_path_in_deploy)
            .and_then(|p| report::load_ruleset(&p).ok())
            .map(|r| report::ruleset_utility_mode_field(&r).to_string())
            .unwrap_or_else(|| report::UTILITY_MODE_FIELD.to_string());

        let mut immediate_sync = false;
        let mut ended_utility: Option<String> = None;
        if rio_up {
            let state = nt::read_robot_state(&cfg.robot, &utility_field).await;
            // An event today: the app won't update itself until tomorrow (ADR 0007).
            if state.fms == FmsState::Attached || state.event_name.is_some() {
                crate::update::note_event_day();
            }
            update_status(status.as_ref(), |st| {
                if state.fms != FmsState::Unknown {
                    st.fms_attached = state.fms == FmsState::Attached;
                }
            });
            match state.fms {
                FmsState::Attached => {
                    if !blocked {
                        println!("FMS attached — not syncing until the Match ends");
                        blocked = true;
                    }
                    update_status(status.as_ref(), |st| {
                        st.phase = "In Match (FMS)".into();
                        st.active_utility_mode = None;
                        st.game_piece_prompt = None;
                        st.match_pending = true;
                        st.postmatch_note = None;
                    });
                    tokio::time::sleep(Duration::from_secs(POLL_SECS)).await;
                    continue;
                }
                FmsState::Clear => {
                    if blocked {
                        println!("FMS detached — syncing after Match");
                        immediate_sync = true;
                    }
                    blocked = false;
                }
                FmsState::Unknown => {
                    if blocked {
                        println!("FMS state unknown, waiting");
                        tokio::time::sleep(Duration::from_secs(POLL_SECS)).await;
                        continue;
                    }
                }
            }

            if state.utility_known {
                utility_unconfirmed = state.utility_mode.is_some();
            }
            if state.fms == FmsState::Clear
                && !utility_unconfirmed
                && !immediate_sync
                && active_utility.is_none()
            {
                pause_for_update(status.as_ref()).await;
            }
            match (&active_utility, state.utility_mode) {
                (None, Some(mode)) => {
                    println!("Utility Mode '{mode}' active — waiting for it to finish");
                    update_status(status.as_ref(), |st| {
                        st.phase = format!("Running {mode}");
                        st.active_utility_mode = Some(mode.clone());
                        st.game_piece_prompt = state.game_piece_prompt.clone();
                        st.analyzing_utility_mode = None;
                        st.prematch_note = None;
                    });
                    active_utility = Some(mode);
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
                (Some(_), Some(mode)) => {
                    update_status(status.as_ref(), |st| {
                        st.phase = format!("Running {mode}");
                        st.active_utility_mode = Some(mode.clone());
                        st.game_piece_prompt = state.game_piece_prompt.clone();
                    });
                    active_utility = Some(mode);
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
                (Some(prev), None) => {
                    println!("Utility Mode '{prev}' ended — syncing immediately");
                    ended_utility = Some(prev.clone());
                    active_utility = None;
                    immediate_sync = true;
                }
                (None, None) => {}
            }
        }

        if rio_up
            && !live_cfg.photons.is_empty()
            && clock_synced_at.map_or(true, |t| t.elapsed() >= CLOCK_RESYNC)
        {
            if let Err(err) = sync_photon_clocks(&cfg.robot, &live_cfg.photons).await {
                println!("PhotonVision clocks not set: {err}");
            }
            clock_synced_at = Some(tokio::time::Instant::now());
        }

        if !immediate_sync && last_sync.elapsed() < Duration::from_secs(IDLE_SECS) {
            update_status(status.as_ref(), |st| {
                st.phase = "Watching".into();
                st.active_utility_mode = None;
                st.game_piece_prompt = None;
                st.analyzing_utility_mode = None;
            });
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        }

        update_status(status.as_ref(), |st| {
            st.phase = if let Some(m) = &ended_utility {
                format!("Analyzing {m}…")
            } else {
                "Syncing…".into()
            };
            st.active_utility_mode = None;
            st.game_piece_prompt = None;
            st.analyzing_utility_mode = ended_utility.clone();
        });

        if ended_utility.is_some() {
            // Give AdvantageKit WPILOGWriter a brief moment to flush the final samples.
            tokio::time::sleep(Duration::from_millis(400)).await;
        }

        let report_before = report_key(status.as_ref());
        let result = sync_once(&live_cfg, status.as_ref()).await;
        // Only the app tracks Reports in LiveStatus; the CLI prints each Report itself.
        if let (Some(mode), Some(_)) = (&ended_utility, status.as_ref()) {
            let got_prematch = status
                .as_ref()
                .and_then(|s| s.lock().ok().and_then(|st| st.last_report.clone()))
                .is_some_and(|(_, r)| r.kind == "prematch")
                && report_key(status.as_ref()) != report_before;
            let note = if got_prematch {
                None
            } else if live_cfg.deploy.is_none() {
                Some(format!(
                    "'{mode}' ended, but there's no Deploy Directory yet, so no Rules to judge it with."
                ))
            } else {
                Some(format!(
                    "'{mode}' ended, but the synced robot logs have no Prematch for it. The robot code has to log the Utility Mode to {utility_field} for Penguin Quality to find it."
                ))
            };
            if let Some(n) = &note {
                println!("{n}");
            }
            update_status(status.as_ref(), |st| st.prematch_note = note);
        }
        // The first Sync after a Match settles it: a Postmatch, or a note saying why not.
        if let Some(st) = status
            .as_ref()
            .and_then(|s| s.lock().ok())
            .filter(|st| st.match_pending)
        {
            drop(st);
            let got_postmatch = report_key(status.as_ref()) != report_before
                && status
                    .as_ref()
                    .and_then(|s| s.lock().ok().and_then(|st| st.last_report.clone()))
                    .is_some_and(|(_, r)| r.kind == "postmatch");
            if got_postmatch || result.is_ok() {
                let note = (!got_postmatch).then(|| {
                    if live_cfg.deploy.is_none() {
                        "The Match ended, but there's no Deploy Directory yet, so no Rules to judge it with.".to_string()
                    } else {
                        "The Match ended, but the synced robot logs have no Match in them yet. Penguin Quality checks again on the next Sync.".to_string()
                    }
                });
                update_status(status.as_ref(), |st| {
                    st.match_pending = false;
                    st.postmatch_note = note;
                });
            }
        }
        match result {
            Ok(copied) if copied > 0 => {
                println!("idle — watching for new Log Files");
            }
            Ok(_) => {}
            Err(err) => println!("sync failed: {err}"),
        }
        update_status(status.as_ref(), |st| {
            st.phase = "Watching".into();
            st.analyzing_utility_mode = None;
        });
        last_sync = tokio::time::Instant::now();
        report_cloud(
            push_cloud(&live_cfg, status.as_ref()).await,
            &mut cloud_offline,
        );
        last_cloud = tokio::time::Instant::now();
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

fn report_key(status: Option<&Arc<Mutex<LiveStatus>>>) -> Option<u64> {
    let st = status?.lock().ok()?;
    st.last_report.as_ref()?;
    Some(st.report_seq)
}

async fn host_reachable(host: &str) -> bool {
    tokio::time::timeout(
        Duration::from_secs(CONNECT_TIMEOUT_SECS),
        tokio::net::TcpStream::connect((host, 22u16)),
    )
    .await
    .ok()
    .and_then(|r| r.ok())
    .is_some()
}

async fn nt4_reachable(host: &str) -> bool {
    let (host, port) = nt::split_host_port(host);
    tokio::time::timeout(
        Duration::from_millis(800),
        tokio::net::TcpStream::connect((host.as_str(), port)),
    )
    .await
    .ok()
    .and_then(|r| r.ok())
    .is_some()
}

async fn sync_once(cfg: &SyncConfig, status: Option<&Arc<Mutex<LiveStatus>>>) -> Result<usize> {
    if let Err(err) = rehome_store(&cfg.out) {
        println!("rehome skipped: {err}");
    }
    let mut incoming = Vec::new();
    let mut rio_ok = false;

    // 1. Robot / SystemCore (Log Files + Deploy Directory cache)
    let deploy_cache = settings::robot_deploy_cache_dir();
    if let Some(from) = &cfg.from {
        println!("reading robot Log Files from {}", from.display());
        match collect_local(from, LocalSourceKind::Robot) {
            Ok(files) => {
                rio_ok = true;
                incoming.extend(files);
            }
            Err(err) => println!("rio ({}) unreadable ({err}) — Gap", from.display()),
        }
        // In local Simulation mode (`<robot-repo>/logs`), also cache `<robot-repo>/src/main/deploy`.
        if !cfg.dry_run {
            if let Some(local_deploy) = from
                .parent()
                .map(|p| p.join("src").join("main").join("deploy"))
            {
                if local_deploy.is_dir() {
                    if let Ok(n) = sync_robot_deploy_local(&local_deploy, &deploy_cache) {
                        if n > 0 {
                            println!(
                                "cached {n} robot deploy file(s) → {}",
                                deploy_cache.display()
                            );
                        }
                    }
                }
            }
        }
    } else {
        println!("connecting to rio ({}) …", cfg.robot);
        match collect_remote_robot(&cfg.robot, &cfg.robot_logs).await {
            Ok(files) => {
                rio_ok = true;
                incoming.extend(files);
            }
            Err(err) => println!("rio ({}) did not answer ({err}) — Gap", cfg.robot),
        }
        if rio_ok && !cfg.dry_run {
            match sync_robot_deploy_remote(&cfg.robot, cfg.robot_deploy.as_deref(), &deploy_cache)
                .await
            {
                Ok(n) if n > 0 => {
                    println!(
                        "cached {n} robot deploy file(s) → {}",
                        deploy_cache.display()
                    );
                }
                Ok(_) => {}
                Err(err) => println!("robot deploy cache skipped ({err})"),
            }
        }
    }

    // 2. Driver Station
    if cfg.ds.is_dir() {
        match collect_local(&cfg.ds, LocalSourceKind::DriverStation) {
            Ok(files) => incoming.extend(files),
            Err(err) => println!(
                "Driver Station ({}) unreadable ({err}) — Gap",
                cfg.ds.display()
            ),
        }
    } else {
        println!("Driver Station folder missing ({}) — Gap", cfg.ds.display());
    }

    // 3. PhotonVision (one or more coprocessors)
    if let Some(photon_from) = &cfg.photon_from {
        println!(
            "reading PhotonVision Log Files from {}",
            photon_from.display()
        );
        match collect_local(photon_from, LocalSourceKind::Photon) {
            Ok(files) => incoming.extend(files),
            Err(err) => println!(
                "PhotonVision ({}) unreadable ({err}) — Gap",
                photon_from.display()
            ),
        }
    } else if !cfg.photons.is_empty() {
        let multi = cfg.photons.len() > 1;
        for (idx, target) in cfg.photons.iter().enumerate() {
            println!("connecting to PhotonVision ({}) …", target.host);
            match collect_remote_photon(target, idx, multi).await {
                Ok(files) => incoming.extend(files),
                Err(err) => println!(
                    "PhotonVision ({}) did not answer ({err}) — Gap",
                    target.host
                ),
            }
        }
    }

    if incoming.is_empty() {
        println!("no Log Files found");
        return Ok(0);
    }

    let stamped = apply_mtimes(&cfg.out, &incoming)?;
    if stamped > 0 {
        println!("restored robot clock on {stamped} Log File(s)");
        if let Err(err) = rehome_store(&cfg.out) {
            println!("rehome skipped: {err}");
        }
    }

    let days = group_days(&incoming);
    let mut copied = 0usize;

    for day in &days {
        let dest = cfg.out.join(&day.day);
        if !cfg.dry_run {
            fs::create_dir_all(&dest)?;
        }
        for file in &day.files {
            match &file.source {
                FileSource::Local(src) => {
                    if needs_copy(&dest, &file.name, file.size).is_some() {
                        if cfg.dry_run {
                            println!("    {}", file.name);
                        } else {
                            copy_local(src, &dest, &file.name, file.size)?;
                        }
                        copied += 1;
                    }
                }
                FileSource::RobotRemote(_) | FileSource::PhotonRemote { .. } => {
                    if needs_copy(&dest, &file.name, file.size).is_some() {
                        if cfg.dry_run {
                            println!("    {}", file.name);
                            copied += 1;
                        }
                    }
                }
            }
        }
    }

    if !cfg.dry_run {
        if rio_ok && cfg.from.is_none() {
            match pull_robot_remote_files(&cfg.robot, &cfg.out, &days).await {
                Ok(n) => copied += n,
                Err(err) => println!("rio download failed ({err}) — Gap"),
            }
        }
        if cfg.photon_from.is_none() && !cfg.photons.is_empty() {
            for (idx, target) in cfg.photons.iter().enumerate() {
                match pull_photon_remote_files(target, idx, &cfg.out, &days).await {
                    Ok(n) => copied += n,
                    Err(err) => println!(
                        "PhotonVision ({}) download failed ({err}) — Gap",
                        target.host
                    ),
                }
            }
        }
    }

    if !cfg.dry_run {
        // Resolve Deploy Directory AFTER caching from the robot so the very first Sync uses it.
        let active_deploy =
            settings::resolve_deploy_dir(cfg.cli_deploy.as_deref()).or_else(|| cfg.deploy.clone());
        let mut newest_report: Option<(PathBuf, SavedReport)> = None;
        // Rebuild each Day, moving robot logs into the Day their robot clock says; Days that
        // gained files get Reports too.
        let mut day_dirs: Vec<PathBuf> = days.iter().map(|d| cfg.out.join(&d.day)).collect();
        let mut i = 0;
        while i < day_dirs.len() {
            match crate::timeline::settle_day(&day_dirs[i]) {
                Ok(more) => {
                    for d in more {
                        if !day_dirs.contains(&d) {
                            day_dirs.push(d);
                        }
                    }
                }
                Err(err) => println!("timeline {}: {err}", day_dirs[i].display()),
            }
            i += 1;
        }
        day_dirs.sort();
        for day_dir in &day_dirs {
            if let Some(deploy) = &active_deploy {
                if deploy.is_dir() {
                    match report::maybe_write_day_reports(day_dir, deploy) {
                        Ok(Some(saved)) => newest_report = Some((day_dir.clone(), saved)),
                        Ok(None) => {}
                        Err(err) => println!("report {}: {err}", day_dir.display()),
                    }
                }
            }
        }
        if let Some((day_dir, saved)) = newest_report {
            update_status(status, |st| {
                st.last_report = Some((day_dir.clone(), saved.clone()));
                st.report_seq += 1;
                if saved.kind == "postmatch" {
                    st.match_pending = false;
                    st.postmatch_note = None;
                }
            });
            if rio_ok && nt4_reachable(&cfg.robot).await {
                let payload = VerdictPayload::from_saved(&saved);
                match nt::publish_verdict(&cfg.robot, &payload).await {
                    Ok(()) => {
                        let word = payload.verdict.to_ascii_uppercase();
                        println!("published {word} ({}) to {}", payload.kind, cfg.robot);
                        update_status(status, |st| {
                            st.last_led = Some(word);
                        });
                    }
                    Err(err) => {
                        println!("verdict publish skipped ({err})");
                        update_status(status, |st| {
                            st.last_led = Some("offline".into());
                        });
                    }
                }
            }
        }
    }

    if copied == 0 {
        println!("up to date ({} Log File(s) already stored)", incoming.len());
    } else {
        println!(
            "synced {copied} Log File(s) into {} Day(s) → {}",
            days.len(),
            cfg.out.display()
        );
    }
    if cfg.once {
        match push_cloud(cfg, status).await {
            Ok(CloudPush::Copied(n)) => {
                if let Some(cloud) = &cfg.cloud {
                    println!("cloud synced {n} Log File(s) → {}", cloud.display());
                }
            }
            Ok(CloudPush::Unavailable) => {
                println!("cloud skipped — no internet or Drive path missing");
            }
            Ok(_) => {}
            Err(err) => println!("cloud sync failed: {err}"),
        }
    }
    Ok(copied)
}

/// Place every Log File on its Pacific-Time Day. DS files stay even with no robot log.
fn group_days(files: &[IncomingFile]) -> Vec<DayPlan> {
    use std::collections::BTreeMap;
    let mut days: BTreeMap<String, Vec<IncomingFile>> = BTreeMap::new();
    for file in files {
        days.entry(crate::timeline::pacific_day(file.start))
            .or_default()
            .push(file.clone());
    }
    days.into_iter()
        .map(|(day, files)| DayPlan { day, files })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LocalSourceKind {
    Robot,
    DriverStation,
    Photon,
}

fn collect_local(root: &Path, source_kind: LocalSourceKind) -> Result<Vec<IncomingFile>> {
    let mut out = Vec::new();
    visit_local(root, root, source_kind, &mut out)?;
    Ok(out)
}

fn visit_local(
    root: &Path,
    dir: &Path,
    source_kind: LocalSourceKind,
    out: &mut Vec<IncomingFile>,
) -> Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(err) => return Err(format!("reading {}: {err}", dir.display()).into()),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            visit_local(root, &path, source_kind, out)?;
            continue;
        }
        let raw_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        let (name, kind) = match source_kind {
            LocalSourceKind::Photon => {
                if !is_photon_log_file(&raw_name) {
                    continue;
                }
                (photon_dest_name(None, &raw_name, false), FileKind::Photon)
            }
            LocalSourceKind::DriverStation => {
                let Some(k) = classify_name(&raw_name, true) else {
                    continue;
                };
                (raw_name, k)
            }
            LocalSourceKind::Robot => {
                let Some(k) = classify_name(&raw_name, false) else {
                    continue;
                };
                (raw_name, k)
            }
        };
        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
        if size == 0 {
            continue;
        }
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let (start, stamped) = start_from_path(&path, root, mtime);
        out.push(IncomingFile {
            name,
            kind,
            start,
            stamped,
            size,
            source: FileSource::Local(path),
        });
    }
    Ok(())
}

fn is_photon_log_file(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".log") || lower.ends_with(".wpilog")
}

fn photon_dest_name(host_label: Option<&str>, remote_name: &str, multi: bool) -> String {
    let lower = remote_name.to_ascii_lowercase();
    let has_photon = lower.contains("photon");
    if let Some(label) = host_label {
        let clean: String = label
            .trim_end_matches(".local")
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect::<String>()
            .trim_matches('-')
            .to_string();
        if !clean.is_empty() && (multi || !has_photon) {
            let prefix = if clean.to_ascii_lowercase().contains("photon") {
                clean
            } else {
                format!("photon-{clean}")
            };
            return format!("{prefix}_{remote_name}");
        }
    }
    if has_photon {
        remote_name.to_string()
    } else {
        format!("photon_{remote_name}")
    }
}

fn classify_name(name: &str, force_ds: bool) -> Option<FileKind> {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".hoot") {
        return Some(FileKind::Hoot);
    }
    if lower.ends_with(".log") && lower.contains("photon") {
        return Some(FileKind::Photon);
    }
    if !lower.ends_with(".wpilog") {
        return None;
    }
    if force_ds || lower.contains("first_ds") {
        Some(FileKind::DriverStation)
    } else if lower.contains("photon") {
        Some(FileKind::Photon)
    } else {
        Some(FileKind::RobotWpilog)
    }
}

fn start_from_path(path: &Path, root: &Path, mtime: SystemTime) -> (i64, bool) {
    if let Some(stamp) = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(crate::timeline::parse_stamp)
    {
        return (stamp, true);
    }
    if let Some(parent) = path.parent() {
        if let Some(name) = parent.file_name().and_then(|n| n.to_str()) {
            if let Some(noon) = crate::timeline::day_noon(name) {
                return (noon, true);
            }
        }
        if let Some(grand) = parent.parent() {
            if let Some(name) = grand.file_name().and_then(|n| n.to_str()) {
                if let Some(noon) = crate::timeline::day_noon(name) {
                    return (noon, true);
                }
            }
        }
    }
    if let Ok(rel) = path.strip_prefix(root) {
        for part in rel.iter() {
            if let Some(stamp) = part.to_str().and_then(crate::timeline::parse_stamp) {
                return (stamp, true);
            }
        }
    }
    let start = mtime
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    (start, false)
}

/// Like `dest_for`, but a file already settled into the Day before or after (by its robot
/// clock) also counts as stored, so Sync doesn't pull it into its filename Day again.
fn needs_copy(day_dir: &Path, name: &str, size: u64) -> Option<PathBuf> {
    let settled = crate::timeline::neighbor_days(day_dir).iter().any(|d| {
        d.join(name)
            .metadata()
            .is_ok_and(|m| m.is_file() && m.len() == size)
    });
    if settled {
        return None;
    }
    dest_for(day_dir, name, size)
}

fn dest_for(dir: &Path, name: &str, size: u64) -> Option<PathBuf> {
    let dest = dir.join(name);
    if dest.is_file() && dest.metadata().map(|m| m.len() == size).unwrap_or(false) {
        return None;
    }
    Some(dest)
}

#[derive(Debug, PartialEq, Eq)]
enum CloudPush {
    Disabled,
    Unavailable,
    UpToDate,
    Copied(usize),
}

async fn internet_up() -> bool {
    for host in ["1.1.1.1", "8.8.8.8"] {
        let ok = tokio::time::timeout(
            Duration::from_secs(2),
            tokio::net::TcpStream::connect((host, 443u16)),
        )
        .await
        .ok()
        .and_then(|r| r.ok())
        .is_some();
        if ok {
            return true;
        }
    }
    false
}

fn cloud_root_ready(cloud: &Path) -> bool {
    if cloud.is_dir() {
        return true;
    }
    cloud
        .parent()
        .is_some_and(|parent| parent.is_dir() && fs::create_dir_all(cloud).is_ok())
}

async fn push_cloud(
    cfg: &SyncConfig,
    status: Option<&Arc<Mutex<LiveStatus>>>,
) -> Result<CloudPush> {
    let set = |state: CloudState, f: &dyn Fn(&mut CloudStatus)| {
        update_status(status, |st| {
            st.cloud.state = state;
            st.cloud.folder = cfg.cloud.clone();
            f(&mut st.cloud);
        });
    };
    let Some(cloud) = &cfg.cloud else {
        set(CloudState::Off, &|c| c.error = None);
        return Ok(CloudPush::Disabled);
    };
    // Only the app shows what's waiting; skip the extra walk for the CLI.
    let days = if status.is_some() {
        mirror_backlog(&cfg.out, cloud)
    } else {
        Vec::new()
    };
    let waiting: usize = days.iter().map(|d| d.waiting).sum();
    if !cloud_root_ready(cloud) {
        set(CloudState::DriveMissing, &|c| {
            c.days = days.clone();
            c.error = None;
        });
        return Ok(CloudPush::Unavailable);
    }
    if !internet_up().await {
        set(CloudState::Offline, &|c| {
            c.days = days.clone();
            c.error = None;
        });
        return Ok(CloudPush::Unavailable);
    }
    if waiting > 0 {
        set(CloudState::BackingUp, &|c| c.days = days.clone());
    }
    match mirror_store(&cfg.out, cloud, cfg.dry_run) {
        Ok(copied) => {
            let now = SystemTime::now();
            set(CloudState::UpToDate, &|c| {
                c.days = days
                    .iter()
                    .map(|d| CloudDay {
                        waiting: 0,
                        ..d.clone()
                    })
                    .collect();
                c.last_ok = Some(now);
                if copied > 0 {
                    c.last_copied = Some((copied, now));
                }
                c.error = None;
            });
            Ok(if copied == 0 {
                CloudPush::UpToDate
            } else {
                CloudPush::Copied(copied)
            })
        }
        Err(err) => {
            let msg = err.to_string();
            set(CloudState::Failed, &|c| {
                c.days = mirror_backlog(&cfg.out, cloud);
                c.error = Some(msg.clone());
            });
            Err(err)
        }
    }
}

/// Per Day: files the backup would copy, and how many of them the Drive folder lacks.
fn mirror_backlog(from: &Path, to: &Path) -> Vec<CloudDay> {
    let mut days = Vec::new();
    let Ok(entries) = fs::read_dir(from) else {
        return days;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let day = entry.file_name().to_string_lossy().into_owned();
        let (mut files, mut waiting) = (0, 0);
        backlog_walk(from, &path, to, &mut files, &mut waiting);
        if files > 0 {
            days.push(CloudDay {
                day,
                files,
                waiting,
            });
        }
    }
    days.sort_by(|a, b| b.day.cmp(&a.day));
    days
}

fn backlog_walk(root: &Path, dir: &Path, to: &Path, files: &mut usize, waiting: &mut usize) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            backlog_walk(root, &path, to, files, waiting);
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let size = path.metadata().map(|m| m.len()).unwrap_or(0);
        if size == 0 || !should_mirror(&name) {
            continue;
        }
        *files += 1;
        let rel = path.strip_prefix(root).unwrap_or(&path);
        let dest_dir = rel.parent().map(|p| to.join(p)).unwrap_or(to.to_path_buf());
        if dest_for(&dest_dir, &name, size).is_some() {
            *waiting += 1;
        }
    }
}

fn report_cloud(result: Result<CloudPush>, offline: &mut bool) {
    match result {
        Ok(CloudPush::Copied(n)) => {
            *offline = false;
            println!("cloud synced {n} Log File(s)");
        }
        Ok(CloudPush::Unavailable) => {
            if !*offline {
                println!("cloud skipped — no internet or Drive path missing");
                *offline = true;
            }
        }
        Ok(_) => *offline = false,
        Err(err) => println!("cloud sync failed: {err}"),
    }
}

fn mirror_store(from: &Path, to: &Path, dry_run: bool) -> Result<usize> {
    if !from.is_dir() {
        return Ok(0);
    }
    mirror_walk(from, from, to, dry_run)
}

fn mirror_walk(root: &Path, dir: &Path, to: &Path, dry_run: bool) -> Result<usize> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return Ok(0),
    };
    let mut copied = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            copied += mirror_walk(root, &path, to, dry_run)?;
            continue;
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        if !should_mirror(&name) {
            continue;
        }
        let size = path.metadata().map(|m| m.len()).unwrap_or(0);
        if size == 0 {
            continue;
        }
        let rel = path.strip_prefix(root).unwrap_or(&path);
        let dest_dir = match rel.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => to.join(parent),
            _ => to.to_path_buf(),
        };
        let Some(_) = dest_for(&dest_dir, &name, size) else {
            continue;
        };
        let dest = dest_dir.join(&name);
        let rel_s = rel.display();
        if dest.exists() {
            println!("    cloud replace {rel_s}");
        } else {
            println!("    cloud {rel_s}");
        }
        if !dry_run {
            fs::create_dir_all(&dest_dir)
                .map_err(|e| format!("creating {}: {e}", dest_dir.display()))?;
            if dest.exists() {
                fs::remove_file(&dest).map_err(|e| format!("replacing {}: {e}", dest.display()))?;
            }
            fs::copy(&path, &dest)
                .map_err(|e| format!("cloud copy {} → {}: {e}", path.display(), dest.display()))?;
            if let Ok(mtime) = path.metadata().and_then(|m| m.modified()) {
                let _ = fs::File::open(&dest).and_then(|f| f.set_modified(mtime));
            }
        }
        copied += 1;
    }
    Ok(copied)
}

fn should_mirror(name: &str) -> bool {
    classify_name(name, false).is_some()
        || name == crate::timeline::TIMELINE_FILE
        || ((name.starts_with("prematch")
            || name.starts_with("postmatch")
            || name.starts_with("checklist-"))
            && name.ends_with(".json"))
}

fn copy_local(src: &Path, dest_dir: &Path, name: &str, size: u64) -> Result<()> {
    let Some(dest) = dest_for(dest_dir, name, size) else {
        return Ok(());
    };
    if dest.exists() {
        println!("    replace {name}");
    } else {
        println!("    {name}");
    }
    fs::copy(src, &dest)
        .map_err(|e| format!("copying {} → {}: {e}", src.display(), dest.display()))?;
    if let Ok(meta) = src.metadata() {
        if let Ok(mtime) = meta.modified() {
            let _ = fs::File::open(&dest).and_then(|f| f.set_modified(mtime));
        }
    }
    Ok(())
}

fn rehome_store(out: &Path) -> Result<usize> {
    if !out.is_dir() {
        return Ok(0);
    }
    drop_empty_logs(out)?;
    let mut moved = flatten_time_subdirs(out)?;
    moved += rehome_nested_sidecars(out)?;
    let files = collect_local(out, LocalSourceKind::Robot)?;
    if !files.is_empty() {
        for day in group_days(&files) {
            let dest = out.join(&day.day);
            fs::create_dir_all(&dest)?;
            for file in &day.files {
                if let FileSource::Local(src) = &file.source {
                    moved += relocate(src, &dest, &file.name)?;
                }
            }
            let _ = crate::timeline::rebuild(&dest);
        }
    }
    remove_empty_dirs(out)?;
    if moved > 0 {
        println!("rehomed {moved} Log File(s) into Day folders");
    }
    Ok(moved)
}

fn flatten_time_subdirs(out: &Path) -> Result<usize> {
    let Ok(days) = fs::read_dir(out) else {
        return Ok(0);
    };
    let mut moved = 0usize;
    for day in days.flatten() {
        let day_dir = day.path();
        if !day_dir.is_dir() {
            continue;
        }
        let Some(day_name) = day_dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !crate::timeline::is_day_name(day_name) {
            continue;
        }
        let Ok(children) = fs::read_dir(&day_dir) else {
            continue;
        };
        for child in children.flatten() {
            let nested = child.path();
            if !nested.is_dir() {
                continue;
            }
            let Ok(files) = fs::read_dir(&nested) else {
                continue;
            };
            for file in files.flatten() {
                let src = file.path();
                if !src.is_file() {
                    continue;
                }
                let name = src
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_string();
                if classify_name(&name, false).is_none() {
                    continue;
                }
                moved += relocate(&src, &day_dir, &name)?;
            }
        }
    }
    Ok(moved)
}

fn rehome_nested_sidecars(out: &Path) -> Result<usize> {
    let Ok(days) = fs::read_dir(out) else {
        return Ok(0);
    };
    let mut moved = 0usize;
    for day in days.flatten() {
        let day_dir = day.path();
        if !day_dir.is_dir() {
            continue;
        }
        let Some(day_name) = day_dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !crate::timeline::is_day_name(day_name) {
            continue;
        }
        let Ok(children) = fs::read_dir(&day_dir) else {
            continue;
        };
        for child in children.flatten() {
            let nested = child.path();
            if !nested.is_dir() {
                continue;
            }
            let time = nested
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("session");
            let Ok(files) = fs::read_dir(&nested) else {
                continue;
            };
            for file in files.flatten() {
                let src = file.path();
                if !src.is_file() {
                    continue;
                }
                let fname = src.file_name().and_then(|n| n.to_str()).unwrap_or("");
                let dest_name = if fname == "postmatch.json" {
                    format!("postmatch-{time}.json")
                } else if fname == "prematch.json" {
                    format!("prematch-{time}.json")
                } else if should_mirror(fname) && classify_name(fname, false).is_none() {
                    fname.to_string()
                } else {
                    continue;
                };
                moved += relocate(&src, &day_dir, &dest_name)?;
            }
        }
    }
    Ok(moved)
}

fn relocate(src: &Path, dest_dir: &Path, name: &str) -> Result<usize> {
    let dest = dest_dir.join(name);
    if src == dest {
        return Ok(0);
    }
    if dest.exists() {
        fs::remove_file(&dest).map_err(|e| format!("replacing {}: {e}", dest.display()))?;
    }
    fs::rename(src, &dest)
        .map_err(|e| format!("moving {} → {}: {e}", src.display(), dest.display()))?;
    Ok(1)
}

fn drop_empty_logs(root: &Path) -> Result<()> {
    let entries = match fs::read_dir(root) {
        Ok(e) => e,
        Err(_) => return Ok(()),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            drop_empty_logs(&path)?;
            continue;
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let empty = path.metadata().map(|m| m.len() == 0).unwrap_or(false);
        if empty && classify_name(name, false).is_some() {
            let _ = fs::remove_file(&path);
        }
    }
    Ok(())
}

fn remove_empty_dirs(root: &Path) -> Result<()> {
    let entries = match fs::read_dir(root) {
        Ok(e) => e,
        Err(_) => return Ok(()),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            remove_empty_dirs(&path)?;
            if fs::read_dir(&path).map(|i| i.count()).unwrap_or(1) == 0 {
                let _ = fs::remove_dir(&path);
            }
        }
    }
    Ok(())
}

struct AcceptAll;

impl client::Handler for AcceptAll {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        _key: &russh::keys::ssh_key::PublicKey,
    ) -> std::result::Result<bool, Self::Error> {
        Ok(true)
    }
}

async fn connect_sftp(
    host: &str,
    creds: &[(String, String)],
) -> Result<(Handle<AcceptAll>, SftpSession)> {
    let handle = connect_ssh(host, creds).await?;
    let channel = handle
        .channel_open_session()
        .await
        .map_err(|e| format!("ssh channel: {e}"))?;
    channel
        .request_subsystem(true, "sftp")
        .await
        .map_err(|e| format!("sftp subsystem: {e}"))?;
    let sftp = SftpSession::new(channel.into_stream())
        .await
        .map_err(|e| format!("sftp session: {e}"))?;
    Ok((handle, sftp))
}

/// Log in with the first of `creds` that works.
async fn connect_ssh(host: &str, creds: &[(String, String)]) -> Result<Handle<AcceptAll>> {
    let mut last_err: Option<String> = None;
    for (user, pass) in creds {
        let config = client::Config::default();
        let addr = (host, 22u16);
        let stream = tokio::time::timeout(
            Duration::from_secs(CONNECT_TIMEOUT_SECS),
            tokio::net::TcpStream::connect(addr),
        )
        .await
        .map_err(|_| format!("timed out connecting to {host}:22"))?
        .map_err(|e| format!("connecting to {host}:22: {e}"))?;
        let mut handle = client::connect_stream(std::sync::Arc::new(config), stream, AcceptAll)
            .await
            .map_err(|e| format!("ssh to {host}: {e}"))?;
        let ok = handle
            .authenticate_password(user, pass)
            .await
            .map_err(|e| format!("auth: {e}"))?;
        if !ok.success() {
            last_err = Some(format!("password auth failed for {user}@{host}"));
            continue;
        }
        return Ok(handle);
    }
    Err(last_err
        .unwrap_or_else(|| format!("no credentials for {host}"))
        .into())
}

/// Run `cmd` over SSH; its stdout, or an error if it exits non-zero.
async fn ssh_exec(handle: &Handle<AcceptAll>, cmd: &str) -> Result<String> {
    let mut channel = handle
        .channel_open_session()
        .await
        .map_err(|e| format!("ssh channel: {e}"))?;
    channel
        .exec(true, cmd)
        .await
        .map_err(|e| format!("ssh exec: {e}"))?;
    let mut out = Vec::new();
    let mut status = None;
    let read = async {
        while let Some(msg) = channel.wait().await {
            match msg {
                russh::ChannelMsg::Data { data } => out.extend_from_slice(&data),
                russh::ChannelMsg::ExitStatus { exit_status } => status = Some(exit_status),
                _ => {}
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS), read)
        .await
        .map_err(|_| format!("`{cmd}` timed out"))?;
    let out = String::from_utf8_lossy(&out).trim().to_string();
    match status {
        Some(0) | None => Ok(out),
        Some(code) => Err(format!("`{cmd}` exited {code}").into()),
    }
}

/// Robot clocks before this are unset (2025-01-01 UTC).
const SANE_CLOCK_UNIX: f64 = 1_735_689_600.0;
/// Coprocessor clocks closer than this to SystemCore are left alone.
const CLOCK_TOLERANCE_S: f64 = 2.0;
/// How often to re-check coprocessor clocks while connected.
const CLOCK_RESYNC: Duration = Duration::from_secs(10 * 60);

/// Set each PhotonVision coprocessor's clock to SystemCore's. Coprocessors have no clock
/// battery and no time server on the robot network, so they boot at whatever time they last
/// saved (2024 on ours) and their Log Files land in the wrong Day. SystemCore gets the real
/// time from the Driver Station, and its clock is what the robot logs use.
async fn sync_photon_clocks(robot: &str, photons: &[PhotonTarget]) -> Result<()> {
    let user = env_or("PENGUIN_QUALITY_ROBOT_USER", ROBOT_USER);
    let pass = env_or("PENGUIN_QUALITY_ROBOT_PASSWORD", ROBOT_PASS);
    let rio = connect_ssh(robot, &[(user, pass)]).await?;
    let read_at = tokio::time::Instant::now();
    let rio_now = parse_date_output(&ssh_exec(&rio, "date +%s.%N").await?)
        .ok_or("SystemCore clock: unreadable `date` output")?;
    if rio_now < SANE_CLOCK_UNIX {
        return Err("SystemCore's clock isn't set yet (connect the Driver Station)".into());
    }
    for target in photons {
        let result: Result<Option<f64>> = async {
            let pv = connect_ssh(&target.host, &target.creds()).await?;
            let pv_now = parse_date_output(&ssh_exec(&pv, "date +%s.%N").await?)
                .ok_or("unreadable `date` output")?;
            let truth = rio_now + read_at.elapsed().as_secs_f64();
            let off = pv_now - truth;
            if off.abs() < CLOCK_TOLERANCE_S {
                return Ok(None);
            }
            let truth = rio_now + read_at.elapsed().as_secs_f64();
            // Also save it, so the next boot starts from here instead of the old time.
            ssh_exec(
                &pv,
                &format!(
                    "sudo -n date -u -s @{truth:.3} >/dev/null && \
                     (sudo -n touch /var/lib/systemd/timesync/clock 2>/dev/null; true)"
                ),
            )
            .await?;
            Ok(Some(off))
        }
        .await;
        match result {
            Ok(None) => {}
            Ok(Some(off)) => println!(
                "set PhotonVision ({}) clock from SystemCore (was {})",
                target.host,
                describe_offset(off)
            ),
            Err(err) => println!("PhotonVision ({}) clock not set: {err}", target.host),
        }
    }
    Ok(())
}

/// Unix time from `date +%s.%N`. BusyBox `date` (SystemCore) has no `%N` and prints
/// `1796510686.%N`; then it's whole seconds, taken as the middle of that second.
fn parse_date_output(out: &str) -> Option<f64> {
    let out = out.trim();
    if let Ok(t) = out.parse::<f64>() {
        return Some(t);
    }
    let secs = out.split('.').next()?.parse::<u64>().ok()?;
    Some(secs as f64 + 0.5)
}

/// "3 days 4 h behind", "12 s ahead".
fn describe_offset(off_s: f64) -> String {
    let dir = if off_s < 0.0 { "behind" } else { "ahead" };
    let s = off_s.abs().round() as u64;
    let text = if s >= 86_400 {
        format!("{} days {} h", s / 86_400, s % 86_400 / 3600)
    } else if s >= 3600 {
        format!("{} h {} min", s / 3600, s % 3600 / 60)
    } else if s >= 60 {
        format!("{} min", s / 60)
    } else {
        format!("{s} s")
    };
    format!("{text} {dir}")
}

async fn connect_robot(host: &str) -> Result<(Handle<AcceptAll>, SftpSession)> {
    let user = env_or("PENGUIN_QUALITY_ROBOT_USER", ROBOT_USER);
    let pass = env_or("PENGUIN_QUALITY_ROBOT_PASSWORD", ROBOT_PASS);
    connect_sftp(host, &[(user, pass)]).await
}

async fn connect_photon(target: &PhotonTarget) -> Result<(Handle<AcceptAll>, SftpSession)> {
    let creds = target.creds();
    connect_sftp(&target.host, &creds).await
}

async fn collect_remote_robot(host: &str, remote_dir: &str) -> Result<Vec<IncomingFile>> {
    let (_handle, sftp) = connect_robot(host).await?;
    let mut out = Vec::new();
    list_remote_robot(&sftp, remote_dir, remote_dir, &mut out).await?;
    println!("found {} robot Log Files on {host}", out.len());
    Ok(out)
}

fn is_deploy_yaml(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".yaml") || lower.ends_with(".yml")
}

async fn sync_robot_deploy_remote(
    host: &str,
    custom_dir: Option<&str>,
    cache_dir: &Path,
) -> Result<usize> {
    let (_handle, sftp) = connect_robot(host).await?;
    let candidates: Vec<&str> = match custom_dir {
        Some(d) => vec![d],
        None => ROBOT_DEPLOY_DIRS.to_vec(),
    };
    let mut found_dir: Option<&str> = None;
    let mut entries = Vec::new();
    for dir in candidates {
        if let Ok(list) = sftp.read_dir(dir).await {
            found_dir = Some(dir);
            entries = list.collect();
            break;
        }
    }
    let Some(remote_dir) = found_dir else {
        return Err("no /home/systemcore/deploy or /home/lvuser/deploy on robot".into());
    };

    let mut remote_files: Vec<(String, String, u64, i64)> = Vec::new();
    for entry in entries {
        if entry.file_type().is_dir() {
            continue;
        }
        let name = entry.file_name();
        if !is_deploy_yaml(&name) {
            continue;
        }
        let attrs = entry.metadata();
        let size = attrs.size.unwrap_or(0);
        if size == 0 {
            continue;
        }
        let mtime = attrs
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let remote_path = if remote_dir.ends_with('/') {
            format!("{remote_dir}{name}")
        } else {
            format!("{remote_dir}/{name}")
        };
        remote_files.push((name, remote_path, size, mtime));
    }
    if remote_files.is_empty() {
        return Ok(0);
    }

    fs::create_dir_all(cache_dir)?;
    let mut updated = 0usize;
    let mut seen_names = std::collections::HashSet::new();
    for (name, remote_path, size, mtime) in remote_files {
        seen_names.insert(name.clone());
        let dest = cache_dir.join(&name);
        if deploy_file_unchanged(&dest, size, mtime) {
            continue;
        }
        download_file(&sftp, &remote_path, &dest, mtime).await?;
        updated += 1;
    }
    prune_stale_deploy_yamls(cache_dir, &seen_names);
    Ok(updated)
}

fn sync_robot_deploy_local(src_deploy: &Path, cache_dir: &Path) -> Result<usize> {
    let entries = fs::read_dir(src_deploy)?;
    let mut local_files = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !is_deploy_yaml(name) {
            continue;
        }
        let Ok(meta) = path.metadata() else {
            continue;
        };
        let size = meta.len();
        if size == 0 {
            continue;
        }
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        local_files.push((name.to_string(), path, size, mtime));
    }
    if local_files.is_empty() {
        return Ok(0);
    }
    fs::create_dir_all(cache_dir)?;
    let mut updated = 0usize;
    let mut seen_names = std::collections::HashSet::new();
    for (name, src, size, mtime) in local_files {
        seen_names.insert(name.clone());
        let dest = cache_dir.join(&name);
        if deploy_file_unchanged(&dest, size, mtime) {
            continue;
        }
        let tmp = dest.with_extension("part");
        fs::copy(&src, &tmp)?;
        if dest.exists() {
            let _ = fs::remove_file(&dest);
        }
        fs::rename(&tmp, &dest)?;
        set_mtime(&dest, mtime);
        updated += 1;
    }
    prune_stale_deploy_yamls(cache_dir, &seen_names);
    Ok(updated)
}

fn deploy_file_unchanged(dest: &Path, size: u64, mtime: i64) -> bool {
    let Ok(meta) = dest.metadata() else {
        return false;
    };
    if meta.len() != size {
        return false;
    }
    if mtime <= 0 {
        return true;
    }
    let cur = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    cur == mtime
}

fn prune_stale_deploy_yamls(cache_dir: &Path, keep: &std::collections::HashSet<String>) {
    let Ok(entries) = fs::read_dir(cache_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if is_deploy_yaml(name) && !keep.contains(name) {
            let _ = fs::remove_file(path);
        }
    }
}

async fn collect_remote_photon(
    target: &PhotonTarget,
    target_idx: usize,
    multi: bool,
) -> Result<Vec<IncomingFile>> {
    let (_handle, sftp) = connect_photon(target).await?;
    let mut out = Vec::new();
    let label = target.label.as_deref().or(Some(target.host.as_str()));
    list_remote_photon(
        &sftp,
        &target.logs,
        &target.logs,
        target_idx,
        label,
        multi,
        &mut out,
    )
    .await?;
    println!(
        "found {} PhotonVision Log File(s) on {}",
        out.len(),
        target.host
    );
    Ok(out)
}

async fn list_remote_robot(
    sftp: &SftpSession,
    root: &str,
    dir: &str,
    out: &mut Vec<IncomingFile>,
) -> Result<()> {
    let entries = sftp
        .read_dir(dir)
        .await
        .map_err(|e| format!("listing {dir}: {e}"))?;
    for entry in entries {
        let name = entry.file_name();
        if name == "." || name == ".." {
            continue;
        }
        let path = if dir.ends_with('/') {
            format!("{dir}{name}")
        } else {
            format!("{dir}/{name}")
        };
        if entry.file_type().is_dir() {
            Box::pin(list_remote_robot(sftp, root, &path, out)).await?;
            continue;
        }
        let Some(kind) = classify_name(&name, false) else {
            continue;
        };
        let attrs = entry.metadata();
        let size = attrs.size.unwrap_or(0);
        if size == 0 {
            continue;
        }
        let mtime = attrs.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let (start, stamped) = start_from_remote(&path, root, &name, mtime);
        out.push(IncomingFile {
            name,
            kind,
            start,
            stamped,
            size,
            source: FileSource::RobotRemote(path),
        });
    }
    Ok(())
}

async fn list_remote_photon(
    sftp: &SftpSession,
    root: &str,
    dir: &str,
    target_idx: usize,
    host_label: Option<&str>,
    multi: bool,
    out: &mut Vec<IncomingFile>,
) -> Result<()> {
    let entries = sftp
        .read_dir(dir)
        .await
        .map_err(|e| format!("listing {dir}: {e}"))?;
    for entry in entries {
        let raw_name = entry.file_name();
        if raw_name == "." || raw_name == ".." {
            continue;
        }
        let path = if dir.ends_with('/') {
            format!("{dir}{raw_name}")
        } else {
            format!("{dir}/{raw_name}")
        };
        if entry.file_type().is_dir() {
            Box::pin(list_remote_photon(
                sftp, root, &path, target_idx, host_label, multi, out,
            ))
            .await?;
            continue;
        }
        if !is_photon_log_file(&raw_name) {
            continue;
        }
        let attrs = entry.metadata();
        let size = attrs.size.unwrap_or(0);
        if size == 0 {
            continue;
        }
        let mtime = attrs.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let (start, stamped) = start_from_remote(&path, root, &raw_name, mtime);
        let dest_name = photon_dest_name(host_label, &raw_name, multi);
        out.push(IncomingFile {
            name: dest_name,
            kind: FileKind::Photon,
            start,
            stamped,
            size,
            source: FileSource::PhotonRemote { target_idx, path },
        });
    }
    Ok(())
}

fn start_from_remote(path: &str, root: &str, name: &str, mtime: SystemTime) -> (i64, bool) {
    if let Some(stamp) = crate::timeline::parse_stamp(name) {
        return (stamp, true);
    }
    let rel = path.strip_prefix(root).unwrap_or(path);
    for part in rel.split('/') {
        if let Some(stamp) = crate::timeline::parse_stamp(part) {
            return (stamp, true);
        }
    }
    let start = mtime
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    (start, false)
}

async fn pull_robot_remote_files(host: &str, out: &Path, days: &[DayPlan]) -> Result<usize> {
    let needed: Vec<(String, PathBuf, u64, i64)> = days
        .iter()
        .flat_map(|d| {
            d.files.iter().filter_map(|f| match &f.source {
                FileSource::RobotRemote(remote) => needs_copy(&out.join(&d.day), &f.name, f.size)
                    .map(|dest| (remote.clone(), dest, f.size, f.start)),
                _ => None,
            })
        })
        .collect();
    if needed.is_empty() {
        return Ok(0);
    }
    println!("downloading {} file(s) from {host} …", needed.len());
    let (_handle, sftp) = connect_robot(host).await?;
    pull_needed(&sftp, needed).await
}

async fn pull_photon_remote_files(
    target: &PhotonTarget,
    target_idx: usize,
    out: &Path,
    days: &[DayPlan],
) -> Result<usize> {
    let needed: Vec<(String, PathBuf, u64, i64)> = days
        .iter()
        .flat_map(|d| {
            d.files.iter().filter_map(|f| match &f.source {
                FileSource::PhotonRemote {
                    target_idx: idx,
                    path: remote,
                } if *idx == target_idx => needs_copy(&out.join(&d.day), &f.name, f.size)
                    .map(|dest| (remote.clone(), dest, f.size, f.start)),
                _ => None,
            })
        })
        .collect();
    if needed.is_empty() {
        return Ok(0);
    }
    println!(
        "downloading {} PhotonVision file(s) from {} …",
        needed.len(),
        target.host
    );
    let (_handle, sftp) = connect_photon(target).await?;
    pull_needed(&sftp, needed).await
}

async fn pull_needed(
    sftp: &SftpSession,
    needed: Vec<(String, PathBuf, u64, i64)>,
) -> Result<usize> {
    let mut copied = 0usize;
    for (remote, dest, _size, start) in needed {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        if dest.exists() {
            println!(
                "    replace {} ← {remote}",
                dest.file_name().unwrap().to_string_lossy()
            );
        } else {
            println!(
                "    {} ← {remote}",
                dest.file_name().unwrap().to_string_lossy()
            );
        }
        download_file(sftp, &remote, &dest, start).await?;
        copied += 1;
    }
    Ok(copied)
}

async fn download_file(sftp: &SftpSession, remote: &str, dest: &Path, mtime: i64) -> Result<()> {
    let mut src = sftp
        .open(remote)
        .await
        .map_err(|e| format!("opening {remote}: {e}"))?;
    let tmp = dest.with_extension("part");
    let mut file = tokio::fs::File::create(&tmp)
        .await
        .map_err(|e| format!("creating {}: {e}", tmp.display()))?;
    tokio::io::copy(&mut src, &mut file)
        .await
        .map_err(|e| format!("downloading {remote}: {e}"))?;
    file.flush().await?;
    drop(file);
    if dest.exists() {
        fs::remove_file(dest).map_err(|e| format!("replacing {}: {e}", dest.display()))?;
    }
    fs::rename(&tmp, dest).map_err(|e| format!("renaming {}: {e}", tmp.display()))?;
    set_mtime(dest, mtime);
    Ok(())
}

fn set_mtime(path: &Path, unix: i64) {
    if unix <= 0 {
        return;
    }
    let time = UNIX_EPOCH + Duration::from_secs(unix as u64);
    let _ = fs::OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|f| f.set_modified(time));
}

fn apply_mtimes(out: &Path, files: &[IncomingFile]) -> Result<usize> {
    if !out.is_dir() {
        return Ok(0);
    }
    let mut by_name = HashMap::new();
    for file in files {
        by_name.insert(file.name.clone(), file.start);
    }
    Ok(apply_mtimes_walk(out, &by_name))
}

fn apply_mtimes_walk(dir: &Path, by_name: &HashMap<String, i64>) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut n = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            n += apply_mtimes_walk(&path, by_name);
            continue;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let Some(&unix) = by_name.get(name) else {
            continue;
        };
        let current = path
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64);
        if current != Some(unix) {
            set_mtime(&path, unix);
            n += 1;
        }
    }
    n
}

#[cfg(test)]
mod tests {

    #[test]
    fn parses_gnu_and_busybox_date_output() {
        assert_eq!(
            parse_date_output(
                "1796510686.250000000
"
            ),
            Some(1796510686.25)
        );
        assert_eq!(parse_date_output("1796510686.%N"), Some(1796510686.5));
        assert_eq!(parse_date_output("garbage"), None);
    }

    #[test]
    fn describe_offset_reads_like_a_person_would_say_it() {
        assert_eq!(describe_offset(-3.4), "3 s behind");
        assert_eq!(
            describe_offset(-((773 * 86_400 + 5 * 3600) as f64)),
            "773 days 5 h behind"
        );
        assert_eq!(describe_offset(7200.0 + 120.0), "2 h 2 min ahead");
    }
    use super::*;

    fn file(name: &str, kind: FileKind, start: i64) -> IncomingFile {
        IncomingFile {
            name: name.into(),
            kind,
            start,
            stamped: true,
            size: 1,
            source: FileSource::Local(PathBuf::from(name)),
        }
    }

    #[test]
    fn same_pacific_day_keeps_all_files() {
        let t = crate::timeline::ymd_hms_to_unix(2026, 11, 5, 15, 23, 1, false).unwrap();
        let files = vec![
            file("akit_2026-11-05_15-23-01.wpilog", FileKind::RobotWpilog, t),
            file("rio.hoot", FileKind::Hoot, t + 10),
            file("canivore.hoot", FileKind::Hoot, t + 12),
            file("FIRST_DS.wpilog", FileKind::DriverStation, t + 20 * 60),
        ];
        let days = group_days(&files);
        assert_eq!(days.len(), 1);
        assert_eq!(days[0].day, "2026-11-05");
        assert_eq!(days[0].files.len(), 4);
    }

    #[test]
    fn later_day_is_its_own_folder() {
        let a = crate::timeline::ymd_hms_to_unix(2026, 11, 5, 15, 23, 1, false).unwrap();
        let b = crate::timeline::ymd_hms_to_unix(2026, 11, 6, 9, 0, 0, false).unwrap();
        let files = vec![
            file("akit_a.wpilog", FileKind::RobotWpilog, a),
            file("akit_b.wpilog", FileKind::RobotWpilog, b),
        ];
        let days = group_days(&files);
        assert_eq!(days.len(), 2);
        assert_eq!(days[0].day, "2026-11-05");
        assert_eq!(days[1].day, "2026-11-06");
    }

    #[test]
    fn rehome_flattens_session_subfolders() {
        let root = std::env::temp_dir().join("pq-rehome-days");
        let _ = fs::remove_dir_all(&root);
        let nested = root.join("2026-11-05").join("16-08-09");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("akit.wpilog"), b"robot").unwrap();
        fs::write(nested.join("FIRST_DS_20261106_000809.wpilog"), b"ds").unwrap();
        fs::write(nested.join("postmatch.json"), b"{}").unwrap();
        assert!(rehome_store(&root).unwrap() >= 2);
        let day = root.join("2026-11-05");
        assert!(day.join("akit.wpilog").is_file());
        assert!(day.join("FIRST_DS_20261106_000809.wpilog").is_file());
        assert!(!nested.exists() || fs::read_dir(&nested).map(|i| i.count()).unwrap_or(0) == 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn dest_for_replaces_when_size_changes() {
        let dir = std::env::temp_dir().join("pq-dest-for");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("log.wpilog");
        fs::write(&path, b"abc").unwrap();
        let dest = dest_for(&dir, "log.wpilog", 10).unwrap();
        assert_eq!(dest, path);
        assert!(dest_for(&dir, "log.wpilog", 3).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mirror_store_copies_missing_and_replaces_grown() {
        let root = std::env::temp_dir().join("pq-mirror");
        let from = root.join("from");
        let to = root.join("to");
        let _ = fs::remove_dir_all(&root);
        let session = from.join("2026-11-05").join("16-08-09");
        fs::create_dir_all(&session).unwrap();
        fs::write(session.join("akit.wpilog"), b"abc").unwrap();
        fs::write(session.join("notes.txt"), b"skip").unwrap();
        assert_eq!(mirror_store(&from, &to, false).unwrap(), 1);
        let dest = to.join("2026-11-05").join("16-08-09").join("akit.wpilog");
        assert_eq!(fs::read(&dest).unwrap(), b"abc");
        assert!(!to
            .join("2026-11-05")
            .join("16-08-09")
            .join("notes.txt")
            .exists());
        assert_eq!(mirror_store(&from, &to, false).unwrap(), 0);
        fs::write(session.join("akit.wpilog"), b"abcdef").unwrap();
        assert_eq!(mirror_store(&from, &to, false).unwrap(), 1);
        assert_eq!(fs::read(&dest).unwrap(), b"abcdef");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn mirror_backlog_counts_what_drive_lacks_per_day() {
        let root = std::env::temp_dir().join("pq-backlog");
        let from = root.join("from");
        let to = root.join("to");
        let _ = fs::remove_dir_all(&root);
        let a = from.join("2026-11-05").join("16-08-09");
        let b = from.join("2026-11-06").join("09-00-00");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        fs::write(a.join("akit.wpilog"), b"abc").unwrap();
        fs::write(b.join("akit.wpilog"), b"abc").unwrap();
        fs::write(b.join("notes.txt"), b"skip").unwrap();
        mirror_store(&from, &to, false).unwrap();
        fs::write(b.join("akit2.wpilog"), b"new").unwrap();
        let days = mirror_backlog(&from, &to);
        assert_eq!(
            days,
            vec![
                CloudDay {
                    day: "2026-11-06".into(),
                    files: 2,
                    waiting: 1
                },
                CloudDay {
                    day: "2026-11-05".into(),
                    files: 1,
                    waiting: 0
                },
            ]
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn classify_first_ds() {
        assert_eq!(
            classify_name("FIRST_DS_20261105_152301.wpilog", false),
            Some(FileKind::DriverStation)
        );
        assert_eq!(
            classify_name("akit_2026-11-05_15-23-01.wpilog", false),
            Some(FileKind::RobotWpilog)
        );
        assert_eq!(classify_name("canivore.hoot", false), Some(FileKind::Hoot));
    }

    #[test]
    fn classify_and_disambiguate_photon_logs() {
        assert_eq!(
            classify_name("photonvision-2026-11-05_15-23-01.log", false),
            Some(FileKind::Photon)
        );
        assert_eq!(
            classify_name("photon_2026-11-05_15-23-01.wpilog", false),
            Some(FileKind::Photon)
        );
        assert_eq!(
            photon_dest_name(
                Some("photonvision.local"),
                "photonvision-2026-11-05_15-23-01.log",
                false
            ),
            "photonvision-2026-11-05_15-23-01.log"
        );
        let multi_name = photon_dest_name(
            Some("10.62.38.11"),
            "photonvision-2026-11-05_15-23-01.log",
            true,
        );
        assert_eq!(
            multi_name,
            "photon-10-62-38-11_photonvision-2026-11-05_15-23-01.log"
        );
        assert_eq!(crate::timeline::log_kind(&multi_name), Some("photon"));
        assert!(crate::timeline::parse_stamp(&multi_name).is_some());
    }

    #[test]
    fn resolves_multiple_photon_hosts_from_deploy_rules() {
        let root = std::env::temp_dir().join("pq-sync-deploy-photon");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("rules.yaml"),
            r#"
name: 6238
photon:
  - photon-front.local
  - host: 10.62.38.12
    name: back
    user: pi
    password: raspberry
rules:
  - id: reboot
    title: Reboot
    check: reboot
"#,
        )
        .unwrap();

        let targets = resolve_photon_targets(false, &[], Some(&root), PHOTON_LOGS);
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].host, "photon-front.local");
        assert_eq!(targets[1].host, "10.62.38.12");
        assert_eq!(targets[1].label.as_deref(), Some("back"));
        assert_eq!(targets[1].user.as_deref(), Some("pi"));
        assert_eq!(targets[1].password.as_deref(), Some("raspberry"));

        // CLI overrides deploy
        let cli = resolve_photon_targets(false, &["10.62.38.99".into()], Some(&root), PHOTON_LOGS);
        assert_eq!(cli.len(), 1);
        assert_eq!(cli[0].host, "10.62.38.99");

        // --no-photon disables
        assert!(resolve_photon_targets(true, &[], Some(&root), PHOTON_LOGS).is_empty());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sync_once_places_rio_ds_and_photon_on_same_day_timeline() {
        let root = std::env::temp_dir().join("pq-sync-three-sources");
        let _ = fs::remove_dir_all(&root);
        let rio = root.join("rio");
        let ds = root.join("ds");
        let photon = root.join("photon");
        let out = root.join("library");
        fs::create_dir_all(&rio).unwrap();
        fs::create_dir_all(&ds).unwrap();
        fs::create_dir_all(&photon).unwrap();

        fs::write(rio.join("akit_2026-11-05_16-08-09.wpilog"), b"robotdata").unwrap();
        fs::write(ds.join("FIRST_DS_20261106_000809.wpilog"), b"dsdata").unwrap();
        fs::write(
            photon.join("photonvision-2026-11-05_16-08-09.log"),
            "[2026-11-05 16:08:09] [General] [INFO] boot\n\
             [2026-11-05 16:10:09] [General] [INFO] end\n",
        )
        .unwrap();

        let cfg = SyncConfig {
            robot: "robot.local".into(),
            robot_logs: ROBOT_LOGS.into(),
            robot_deploy: None,
            from: Some(rio),
            cli_from: true,
            photons: vec![],
            photon_logs: PHOTON_LOGS.into(),
            photon_from: Some(photon),
            cli_photon_from: true,
            no_photon: false,
            cli_photons: vec![],
            ds,
            out: out.clone(),
            cloud: None,
            deploy: None,
            cli_deploy: None,
            cli_robot: true,
            cli_ds: true,
            cli_out: true,
            cli_cloud: true,
            dry_run: false,
            once: true,
            help: false,
        };

        let rt = tokio::runtime::Runtime::new().unwrap();
        let copied = rt.block_on(sync_once(&cfg, None)).unwrap();
        assert_eq!(copied, 3);

        let day = out.join("2026-11-05");
        let tl = crate::timeline::Timeline::load(&day).expect("timeline.json written");
        let kinds: Vec<&str> = tl.files.iter().map(|f| f.kind.as_str()).collect();
        assert!(kinds.contains(&"akit"), "kinds={kinds:?}");
        assert!(kinds.contains(&"ds"), "kinds={kinds:?}");
        assert!(kinds.contains(&"photon"), "kinds={kinds:?}");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn caches_robot_deploy_yamls_and_prunes_removed() {
        let root = std::env::temp_dir().join("pq-deploy-cache-test");
        let _ = fs::remove_dir_all(&root);
        let src = root.join("robot_deploy");
        let cache = root.join("cache");
        fs::create_dir_all(&src).unwrap();

        fs::write(src.join("rules.yaml"), "name: v1\nrules: []\n").unwrap();
        fs::write(src.join("names.yaml"), "devices: []\n").unwrap();
        fs::write(src.join("checklist.yaml"), "items: []\n").unwrap();
        fs::write(src.join("big_asset.json"), "{}").unwrap();

        // First sync caches only YAML files.
        assert_eq!(sync_robot_deploy_local(&src, &cache).unwrap(), 3);
        assert!(cache.join("rules.yaml").is_file());
        assert!(cache.join("names.yaml").is_file());
        assert!(cache.join("checklist.yaml").is_file());
        assert!(!cache.join("big_asset.json").exists());

        // Second sync with unchanged files copies 0.
        assert_eq!(sync_robot_deploy_local(&src, &cache).unwrap(), 0);

        // Removing a YAML on robot prunes it from cache; updating rules.yaml recaches it.
        fs::remove_file(src.join("checklist.yaml")).unwrap();
        fs::write(src.join("rules.yaml"), "name: v2-updated\nrules: []\n").unwrap();
        assert_eq!(sync_robot_deploy_local(&src, &cache).unwrap(), 1);
        assert!(!cache.join("checklist.yaml").exists());
        assert!(fs::read_to_string(cache.join("rules.yaml"))
            .unwrap()
            .contains("v2-updated"));

        let _ = fs::remove_dir_all(&root);
    }
}
