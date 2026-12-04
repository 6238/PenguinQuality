//! Pit-crew UI. Full-window scroll, Postmatch (<15 min auto-load) + Prematch (Utility Mode & Checklist),
//! automatic NT4 Verdict publishing, zero manual LED buttons.

use crate::checklist::{self, ChecklistConfig, MatchChecklist};
use crate::nt;
use crate::report::{self, SavedReport, SessionEntry};
use crate::settings::{self, DeploySource, Settings};
use crate::silence::{self, Silence};
use crate::sync::{self, LiveStatus};
use crate::timeline;
use crate::wiring::Diagnosis;
use crate::wiring_view::{self, WiringTab};
use eframe::egui::{
    self, Color32, FontFamily, FontId, Frame, Margin, RichText, Stroke, TextStyle, Ui, Vec2,
};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub(crate) const BG: Color32 = Color32::from_rgb(10, 14, 20);
pub(crate) const PANEL: Color32 = Color32::from_rgb(16, 21, 29);
pub(crate) const CARD: Color32 = Color32::from_rgb(24, 31, 42);
pub(crate) const LINE: Color32 = Color32::from_rgb(42, 52, 66);
pub(crate) const TEXT: Color32 = Color32::from_rgb(230, 236, 242);
pub(crate) const MUTED: Color32 = Color32::from_rgb(132, 146, 160);
pub(crate) const ICE: Color32 = Color32::from_rgb(120, 188, 224);
pub(crate) const RED: Color32 = Color32::from_rgb(224, 62, 74);
pub(crate) const GREEN: Color32 = Color32::from_rgb(46, 186, 118);
pub(crate) const AMBER: Color32 = Color32::from_rgb(214, 164, 72);

/// Direct3D 12 / Vulkan through wgpu, not OpenGL. On a laptop whose screens hang off two GPUs
/// (AMD iGPU + NVIDIA), an OpenGL window stays bound to the GPU it opened on, and dragging it to
/// the other GPU's monitor makes every frame a slow cross-adapter copy.
pub(crate) const RENDERER: eframe::Renderer = eframe::Renderer::Wgpu;

/// Auto-load a Match on Postmatch only if it ended less than 15 minutes ago.
const RECENT_MATCH_WINDOW_SECS: i64 = 15 * 60;
/// Auto-show a Prematch Report from the last 60 minutes.
const RECENT_PREMATCH_WINDOW_SECS: i64 = 60 * 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum View {
    Postmatch,
    Prematch,
    Wiring,
}

pub fn run() -> eframe::Result {
    hide_own_console();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1100.0, 760.0])
            .with_min_inner_size([800.0, 560.0])
            .with_title(if settings::is_sandboxed() {
                "Penguin Quality — Match Simulator sandbox"
            } else {
                "Penguin Quality"
            })
            .with_icon(std::sync::Arc::new(crate::icon::egui_icon(crate::icon::Variant::App))),
        renderer: crate::ui::RENDERER,
        ..Default::default()
    };
    eframe::run_native(
        "Penguin Quality",
        options,
        Box::new(|cc| Ok(Box::new(App::new(cc)))),
    )
}

struct App {
    settings: Settings,
    library: PathBuf,
    view: View,
    postmatch_session: Option<SessionEntry>,
    prematch_session: Option<SessionEntry>,
    checklist_cfg: Option<ChecklistConfig>,
    checklist_match_input: String,
    checklist_state: Option<(PathBuf, MatchChecklist)>,
    live: Arc<Mutex<LiveStatus>>,
    last_seen_utility: Option<String>,
    /// The last Report Sync handed over, so a new Postmatch switches to the Postmatch tab once.
    last_live_report_key: Option<String>,
    last_published_key: Option<String>,
    last_scan: Instant,
    error_banner: Option<String>,
    sync_started: bool,
    themed: bool,
    wiring: WiringTab,
    silences: Vec<Silence>,
    recent: RecentScan,
}

/// Finding the recent Match / Prematch reads every Day in the Library (tens of ms). That runs
/// on a background thread so the window never stalls (it made dragging between screens hitch).
struct RecentScan {
    busy: Arc<std::sync::atomic::AtomicBool>,
    /// (recent Postmatch, recent Prematch)
    result: Arc<Mutex<(Option<SessionEntry>, Option<SessionEntry>)>>,
    started: Instant,
}

impl RecentScan {
    fn new() -> Self {
        Self {
            busy: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            result: Arc::new(Mutex::new((None, None))),
            started: Instant::now() - Duration::from_secs(60),
        }
    }

    /// Start a scan at most every 2 s; return the latest finished result.
    fn poll(&mut self, library: &Path) -> (Option<SessionEntry>, Option<SessionEntry>) {
        use std::sync::atomic::Ordering;
        if self.started.elapsed() >= Duration::from_secs(2)
            && !self.busy.swap(true, Ordering::SeqCst)
        {
            self.started = Instant::now();
            let (busy, result, library) =
                (Arc::clone(&self.busy), Arc::clone(&self.result), library.to_path_buf());
            std::thread::spawn(move || {
                let found = (
                    report::recent_match(&library, RECENT_MATCH_WINDOW_SECS),
                    report::recent_prematch(&library, RECENT_PREMATCH_WINDOW_SECS),
                );
                if let Ok(mut r) = result.lock() {
                    *r = found;
                }
                busy.store(false, Ordering::SeqCst);
            });
        }
        self.result.lock().map(|r| r.clone()).unwrap_or((None, None))
    }
}

/// What the pit crew asked for from a Report body.
#[derive(Default)]
struct BodyAction {
    wiring: Option<(String, Diagnosis)>,
    /// (rule id, title, Matches)
    silence: Option<(String, String, u32)>,
    unsilence: Option<String>,
}

/// Choices offered for "Silence for N Matches".
const SILENCE_CHOICES: [u32; 5] = [1, 2, 3, 5, 10];

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        apply_theme(&cc.egui_ctx);
        let settings = settings::load();
        let library = sync::library_dir();
        let mut app = Self {
            settings,
            library,
            view: View::Postmatch,
            postmatch_session: None,
            prematch_session: None,
            checklist_cfg: None,
            checklist_match_input: String::new(),
            checklist_state: None,
            live: Arc::new(Mutex::new(LiveStatus::default())),
            last_seen_utility: None,
            last_live_report_key: None,
            last_published_key: None,
            last_scan: Instant::now() - Duration::from_secs(10),
            error_banner: None,
            sync_started: false,
            themed: true,
            wiring: WiringTab::new(),
            silences: Vec::new(),
            recent: RecentScan::new(),
        };
        app.refresh();
        app
    }

    fn start_sync(&mut self) {
        if self.sync_started {
            return;
        }
        self.sync_started = true;
        let live = Arc::clone(&self.live);
        std::thread::spawn(move || {
            if let Err(err) = sync::run_watch_with_status(live) {
                eprintln!("sync: {err}");
            }
        });
    }

    fn active_deploy(&self) -> Option<(PathBuf, DeploySource)> {
        if let Some(p) = &self.settings.deploy_directory {
            return Some((p.clone(), DeploySource::Override));
        }
        settings::resolve_deploy_with_source(None)
    }

    fn deploy(&self) -> Option<PathBuf> {
        self.active_deploy().map(|(p, _)| p)
    }

    fn load_folder(&mut self, path: &Path) -> Option<SessionEntry> {
        let deploy = self.deploy();
        match report::session_with_reports(path, deploy.as_deref()) {
            Ok(entry) => {
                self.error_banner = None;
                Some(entry)
            }
            Err(err) => {
                self.error_banner = Some(format!("evaluate: {err}"));
                Some(SessionEntry::from_dir(path))
            }
        }
    }

    fn today_dir(&self) -> PathBuf {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        self.library.join(timeline::pacific_day(now))
    }

    fn reload_checklist(&mut self) {
        self.checklist_cfg = self.deploy().as_deref().and_then(checklist::load_items);
        let trimmed = self.checklist_match_input.trim().to_string();
        if trimmed.is_empty() {
            self.checklist_state = None;
            return;
        }
        let event = self
            .postmatch_session
            .as_ref()
            .and_then(|s| s.postmatch.as_ref())
            .and_then(|r| r.event.as_deref());
        let folder = self.today_dir();
        let same = self.checklist_state.as_ref().is_some_and(|(dir, st)| {
            dir == &folder
                && st.event.as_deref() == event
                && st.match_number.eq_ignore_ascii_case(&trimmed)
        });
        if !same {
            let loaded = checklist::load_match_state(&folder, event, &trimmed);
            self.checklist_state = Some((folder, loaded));
        }
    }

    fn auto_publish_if_new(&mut self, path: &Path, rep: &SavedReport) {
        let key = format!(
            "{}|{}|{}|{:?}|{:?}|{:?}",
            path.display(),
            rep.kind,
            rep.verdict,
            rep.event,
            rep.match_number,
            rep.utility_mode
        );
        if self.last_published_key.as_deref() == Some(key.as_str()) {
            return;
        }
        self.last_published_key = Some(key);
        let host = sync::default_robot_host();
        let rep = rep.clone();
        let live = Arc::clone(&self.live);
        std::thread::spawn(move || {
            let word = match nt::publish_saved_blocking(&host, &rep) {
                Ok(()) => rep.verdict.to_ascii_uppercase(),
                Err(_) => "offline".into(),
            };
            if let Ok(mut st) = live.lock() {
                st.last_led = Some(word);
            }
        });
    }

    fn refresh(&mut self) {
        // React immediately if Sync saw a Utility Mode start or just wrote a brand-new Report.
        let (live_utility, live_report) = self
            .live
            .lock()
            .map(|st| (st.active_utility_mode.clone(), st.last_report.clone()))
            .unwrap_or((None, None));

        if live_utility.is_some() && live_utility != self.last_seen_utility {
            // Auto-switch to Prematch when Utility Mode starts running on the robot!
            self.view = View::Prematch;
        }
        self.last_seen_utility = live_utility;

        // A brand-new Postmatch from Sync: show it, whatever tab the pit crew was on.
        if let Some((dir, rep)) = &live_report {
            let key = format!("{}|{}|{:?}|{:?}", dir.display(), rep.kind, rep.event, rep.match_number);
            if self.last_live_report_key.as_deref() != Some(key.as_str()) {
                self.last_live_report_key = Some(key);
                if rep.kind == "postmatch" && self.settings.opened_folder.is_none() {
                    self.view = View::Postmatch;
                }
            }
        }

        let (recent_match, recent_prematch) = self.recent.poll(&self.library);

        // Postmatch source: explicitly opened folder, OR a Match that ended < 15 min ago.
        if let Some(path) = self.settings.opened_folder.clone() {
            let already_loaded = self
                .postmatch_session
                .as_ref()
                .is_some_and(|s| s.path == path && s.latest_report().is_some());
            if !already_loaded {
                self.postmatch_session = self.load_folder(&path);
            }
        } else {
            self.postmatch_session = recent_match;
        }

        // Prematch source: newest Prematch Report from Sync or recent Library Prematch.
        if let Some((day_dir, rep)) = live_report {
            if rep.kind == "prematch" {
                let label = rep
                    .utility_mode
                    .clone()
                    .unwrap_or_else(|| "Prematch".into());
                self.prematch_session = Some(SessionEntry {
                    path: day_dir.clone(),
                    label,
                    kind: "Prematch".into(),
                    prematch: Some(rep.clone()),
                    postmatch: None,
                    ended_unix: None,
                });
                self.auto_publish_if_new(&day_dir, &rep);
            } else if self.settings.opened_folder.is_none() {
                let label = match (&rep.event, &rep.match_number) {
                    (Some(e), Some(n)) => format!("{e} {n}"),
                    (None, Some(n)) => n.clone(),
                    _ => "Match".into(),
                };
                self.postmatch_session = Some(SessionEntry {
                    path: day_dir.clone(),
                    label,
                    kind: "Match".into(),
                    prematch: None,
                    postmatch: Some(rep.clone()),
                    ended_unix: None,
                });
                self.auto_publish_if_new(&day_dir, &rep);
            }
        } else {
            self.prematch_session = recent_prematch;
        }

        // Auto-suggest next Match number for Prematch Checklist if a recent Match just ran.
        if self.checklist_match_input.trim().is_empty() {
            if let Some(num) = self
                .postmatch_session
                .as_ref()
                .and_then(|s| s.postmatch.as_ref())
                .and_then(|r| r.match_number.as_deref())
            {
                if let Some(next) = next_match_label(num) {
                    self.checklist_match_input = next;
                }
            }
        }

        self.reload_checklist();
        self.silences = silence::active();
        self.last_scan = Instant::now();
    }

    fn pick_deploy(&mut self) {
        if let Some(path) = rfd::FileDialog::new()
            .set_title("Override Deploy Directory (e.g. past ruleset)")
            .pick_folder()
        {
            self.settings.deploy_directory = Some(path);
            settings::save(&self.settings);
            self.postmatch_session = None;
            self.refresh();
        }
    }

    fn use_robot_deploy(&mut self) {
        self.settings.deploy_directory = None;
        settings::save(&self.settings);
        self.postmatch_session = None;
        self.refresh();
    }

    fn pick_match_folder(&mut self) {
        let mut dialog = rfd::FileDialog::new().set_title("Open match or Day folder");
        if let Some(open) = &self.settings.opened_folder {
            dialog = dialog.set_directory(open);
        } else if let Some(season) = &self.settings.season_directory {
            if season.is_dir() {
                dialog = dialog.set_directory(season);
            }
        }
        if let Some(path) = dialog.pick_folder() {
            self.settings.opened_folder = Some(path);
            self.view = View::Postmatch;
            self.postmatch_session = None;
            settings::save(&self.settings);
            self.refresh();
        }
    }

    fn handle(&mut self, action: BodyAction) {
        if let Some(pinned) = action.wiring {
            self.wiring.pinned = Some(pinned);
            self.wiring.source = wiring_view::Source::Report;
            self.view = View::Wiring;
        }
        if let Some((rule_id, title, n)) = action.silence {
            if let Err(err) = silence::add(&rule_id, &title, n) {
                self.error_banner = Some(format!("silence: {err}"));
            }
            self.silences = silence::active();
        }
        if let Some(rule_id) = action.unsilence {
            if let Err(err) = silence::remove(&rule_id) {
                self.error_banner = Some(format!("silence: {err}"));
            }
            self.silences = silence::active();
        }
    }

    fn close_opened_folder(&mut self) {
        self.settings.opened_folder = None;
        self.postmatch_session = None;
        settings::save(&self.settings);
        self.refresh();
    }
}

fn next_match_label(current: &str) -> Option<String> {
    let trimmed = current.trim();
    if let Ok(n) = trimmed.parse::<u32>() {
        return Some(format!("Q{}", n + 1));
    }
    let idx = trimmed.find(|c: char| c.is_ascii_digit())?;
    let (prefix, digits) = trimmed.split_at(idx);
    let n: u32 = digits.parse().ok()?;
    Some(format!("{prefix}{}", n + 1))
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if !self.themed {
            apply_theme(ctx);
            self.themed = true;
        }
        if !self.sync_started {
            self.start_sync();
        }
        if self.last_scan.elapsed() > Duration::from_millis(600) {
            self.refresh();
        }
        ctx.request_repaint_after(Duration::from_millis(300));

        egui::TopBottomPanel::top("top")
            .frame(Frame::NONE.fill(PANEL).inner_margin(Margin::symmetric(20, 12)))
            .show(ctx, |ui| header(ui, self));

        egui::TopBottomPanel::bottom("bottom")
            .frame(Frame::NONE.fill(PANEL).inner_margin(Margin::symmetric(20, 10)))
            .show(ctx, |ui| footer(ui, self));

        egui::CentralPanel::default()
            .frame(Frame::NONE.fill(BG).inner_margin(Margin::same(24)))
            .show(ctx, |ui| {
                // Full-window vertical scroll bar (not trapped inside a small failures box).
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        match self.view {
                            View::Postmatch => postmatch_view(ui, self),
                            View::Prematch => prematch_view(ui, self),
                            View::Wiring => wiring_view(ui, self),
                        }
                    });
            });
    }
}

fn header(ui: &mut Ui, app: &mut App) {
    let live = app
        .live
        .lock()
        .map(|st| st.clone())
        .unwrap_or_default();

    ui.horizontal(|ui| {
        ui.label(RichText::new("Penguin Quality").color(ICE).size(20.0).strong());
        if settings::is_sandboxed() {
            chip(ui, "Mode", "SIMULATOR SANDBOX", AMBER);
        }
        ui.add_space(12.0);

        // Postmatch | Prematch tab switcher
        let wiring_bad = app
            .postmatch_session
            .as_ref()
            .and_then(|s| s.latest_report())
            .and_then(|r| r.wiring.as_ref())
            .is_some_and(|d| !d.is_clean());
        let wiring_label = if app.wiring.is_live() {
            "Wiring · live"
        } else if wiring_bad {
            "Wiring ●"
        } else {
            "Wiring"
        };
        for (v, label) in [
            (View::Postmatch, "Postmatch"),
            (View::Prematch, "Prematch"),
            (View::Wiring, wiring_label),
        ] {
            let active = app.view == v;
            let fill = if active { ICE } else { CARD };
            let fg = if active {
                BG
            } else if v == View::Wiring && wiring_bad {
                RED
            } else {
                TEXT
            };
            if ui
                .add(egui::Button::new(RichText::new(label).color(fg).strong()).fill(fill))
                .clicked()
            {
                app.view = v;
            }
        }

        ui.add_space(12.0);
        let sync_color = if live.active_utility_mode.is_some() || live.analyzing_utility_mode.is_some() {
            AMBER
        } else if live.phase == "Watching" || live.phase == "Connected" {
            GREEN
        } else {
            ICE
        };
        chip(ui, "Sync", &live.phase, sync_color);

        if let Some(led) = &live.last_led {
            let led_color = match led.as_str() {
                "GREEN" => GREEN,
                "RED" => RED,
                _ => MUTED,
            };
            chip(ui, "Robot LED", led, led_color);
        }

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .add(egui::Button::new(RichText::new("Open match folder").color(BG).strong()).fill(ICE))
                .clicked()
            {
                app.pick_match_folder();
            }
            if app.settings.opened_folder.is_some()
                && ui
                    .add(egui::Button::new(RichText::new("Close folder").color(TEXT)).fill(CARD))
                    .clicked()
            {
                app.close_opened_folder();
            }
        });
    });
}

fn footer(ui: &mut Ui, app: &mut App) {
    let active = app.active_deploy();
    ui.horizontal(|ui| {
        let (label, label_color, path_text, is_override) = match active {
            Some((p, DeploySource::Override)) => (
                "Deploy Directory (override)",
                AMBER,
                p.display().to_string(),
                true,
            ),
            Some((p, DeploySource::RobotCache)) => (
                "Deploy Directory (robot cache)",
                GREEN,
                p.display().to_string(),
                false,
            ),
            None => (
                "Deploy Directory",
                MUTED,
                "waiting for robot deploy (or pick an override)".into(),
                false,
            ),
        };
        ui.label(RichText::new(label).color(label_color).size(12.0));
        ui.label(RichText::new(path_text).color(TEXT).size(12.0));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .add(egui::Button::new(RichText::new("Override…").color(BG).strong()).fill(ICE))
                .clicked()
            {
                app.pick_deploy();
            }
            if is_override
                && ui
                    .add(egui::Button::new(RichText::new("Use robot").color(TEXT)).fill(CARD))
                    .clicked()
            {
                app.use_robot_deploy();
            }
        });
    });
}

fn wiring_view(ui: &mut Ui, app: &mut App) {
    let deploy = app.deploy();
    let mut reports: Vec<(String, &SavedReport)> = Vec::new();
    for session in [&app.postmatch_session, &app.prematch_session].into_iter().flatten() {
        for r in [session.postmatch.as_ref(), session.prematch.as_ref()].into_iter().flatten() {
            reports.push((report_title(r), r));
        }
    }
    wiring_view::tab(ui, &mut app.wiring, deploy, &reports);
}

fn postmatch_view(ui: &mut Ui, app: &mut App) {
    let mut action = postmatch_body(ui, app);
    ui.add_space(18.0);
    silences_card(ui, &app.silences, &mut action);
    app.handle(action);
}

fn postmatch_body(ui: &mut Ui, app: &App) -> BodyAction {
    if let Some(err) = &app.error_banner {
        ui.label(RichText::new(err).color(AMBER).size(13.0));
        ui.add_space(8.0);
    }

    let Some(session) = &app.postmatch_session else {
        empty_state(
            ui,
            "Ready for Postmatch",
            "Nothing loaded. A Match auto-loads here when it ended less than 15 minutes ago — or click \"Open match folder\" to inspect an older Match, or switch to Prematch.",
        );
        return BodyAction::default();
    };

    let report = session.latest_report();
    verdict_card(ui, session, report, app.deploy().is_some());
    ui.add_space(16.0);
    verdict_body(ui, report, &app.silences)
}

fn prematch_view(ui: &mut Ui, app: &mut App) {
    let live = app
        .live
        .lock()
        .map(|st| st.clone())
        .unwrap_or_default();

    // 1. Live Utility Mode / Prematch Verdict card
    if let Some(mode) = &live.active_utility_mode {
        Frame::NONE
            .fill(CARD)
            .corner_radius(16)
            .inner_margin(Margin::same(24))
            .stroke(Stroke::new(1.5_f32, AMBER))
            .show(ui, |ui| {
                ui.label(RichText::new("Prematch · Utility Mode Running").color(AMBER).size(14.0).strong());
                ui.add_space(6.0);
                ui.label(RichText::new(mode).color(TEXT).size(42.0).strong());
                ui.add_space(4.0);
                ui.label(
                    RichText::new("Penguin Quality detected this Utility Mode over NetworkTables. When it finishes, Sync + analysis + LED Verdict publish run automatically.")
                        .color(MUTED)
                        .size(14.0),
                );
            });
    } else if let Some(mode) = &live.analyzing_utility_mode {
        Frame::NONE
            .fill(CARD)
            .corner_radius(16)
            .inner_margin(Margin::same(24))
            .stroke(Stroke::new(1.5_f32, ICE))
            .show(ui, |ui| {
                ui.label(RichText::new("Prematch · Analyzing").color(ICE).size(14.0).strong());
                ui.add_space(6.0);
                ui.label(RichText::new(format!("Syncing {mode}…")).color(TEXT).size(36.0).strong());
                ui.label(
                    RichText::new("Pulling Log Files, evaluating Rules, and publishing Verdict to robot LEDs.")
                        .color(MUTED)
                        .size(14.0),
                );
            });
    } else if let Some(session) = &app.prematch_session {
        let report = session.prematch.as_ref().or_else(|| session.latest_report());
        verdict_card(ui, session, report, app.deploy().is_some());
        ui.add_space(12.0);
        let action = verdict_body(ui, report, &app.silences);
        app.handle(action);
    } else {
        Frame::NONE
            .fill(CARD)
            .corner_radius(16)
            .inner_margin(Margin::same(24))
            .stroke(Stroke::new(1.0_f32, LINE))
            .show(ui, |ui| {
                ui.label(RichText::new("Prematch").color(MUTED).size(14.0));
                ui.add_space(6.0);
                if let Some(note) = &live.prematch_note {
                    ui.label(RichText::new("No Prematch Report").color(AMBER).size(15.0).strong());
                    ui.label(RichText::new(note).color(TEXT).size(14.0));
                    ui.add_space(10.0);
                }
                ui.label(RichText::new("WAITING FOR UTILITY MODE").color(ICE).size(32.0).strong());
                ui.add_space(4.0);
                ui.label(
                    RichText::new("Select and run a Utility Mode on the Driver Station. Penguin Quality automatically detects it, syncs when it ends, evaluates Rules, and publishes Green/Red back to the robot LEDs.")
                        .color(MUTED)
                        .size(14.0),
                );
            });
    }

    // 2. Pit-crew Match Checklist (per-item checkboxes, fresh per Match, none on shop days)
    ui.add_space(18.0);
    checklist_card(ui, app);

    // 3. Silenced Rules
    ui.add_space(18.0);
    let mut action = BodyAction::default();
    silences_card(ui, &app.silences, &mut action);
    app.handle(action);
}

/// Active Silences with a way to lift each one early. Hidden when there are none.
fn silences_card(ui: &mut Ui, silences: &[Silence], action: &mut BodyAction) {
    if silences.is_empty() {
        return;
    }
    Frame::NONE
        .fill(CARD)
        .corner_radius(14)
        .inner_margin(Margin::symmetric(20, 16))
        .stroke(Stroke::new(1.0_f32, AMBER))
        .show(ui, |ui| {
            ui.label(RichText::new("Silenced Rules").color(AMBER).size(16.0).strong());
            ui.label(
                RichText::new("These Rules can't turn a Verdict Red until their Matches run out. Each Postmatch uses one Match.")
                    .color(MUTED)
                    .size(12.0),
            );
            ui.add_space(8.0);
            for s in silences {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&s.title).color(TEXT).size(14.0).strong());
                    ui.label(RichText::new(&s.rule_id).color(MUTED).size(12.0));
                    ui.label(
                        RichText::new(matches_left_text(s.remaining()))
                            .color(AMBER)
                            .size(13.0),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add(egui::Button::new(RichText::new("Unsilence").color(TEXT)).fill(PANEL))
                            .clicked()
                        {
                            action.unsilence = Some(s.rule_id.clone());
                        }
                    });
                });
            }
        });
}

fn matches_left_text(n: u32) -> String {
    match n {
        0 => "last Match".into(),
        1 => "1 Match left".into(),
        n => format!("{n} Matches left"),
    }
}

/// Silenced Failures recorded on a Report (they did not count toward its Verdict).
fn silenced_on_report(ui: &mut Ui, report: &SavedReport) {
    if report.silenced.is_empty() {
        return;
    }
    ui.add_space(10.0);
    ui.label(RichText::new("Silenced on this Report (not counted)").color(MUTED).size(13.0));
    for f in &report.silenced {
        Frame::NONE
            .fill(CARD)
            .corner_radius(10)
            .inner_margin(Margin::symmetric(14, 10))
            .stroke(Stroke::new(1.0_f32, LINE))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&f.title).color(AMBER).size(14.0).strong());
                    ui.label(RichText::new(matches_left_text(f.matches_left)).color(MUTED).size(12.0));
                });
                ui.label(RichText::new(&f.detail).color(MUTED).size(13.0));
            });
        ui.add_space(4.0);
    }
}

fn checklist_card(ui: &mut Ui, app: &mut App) {
    Frame::NONE
        .fill(CARD)
        .corner_radius(14)
        .inner_margin(Margin::symmetric(20, 16))
        .stroke(Stroke::new(1.0_f32, LINE))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Match Checklist").color(ICE).size(16.0).strong());
                ui.add_space(8.0);
                ui.label(RichText::new("Upcoming Match:").color(MUTED).size(13.0));
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut app.checklist_match_input)
                        .hint_text("e.g. Q12 (blank = shop day)")
                        .desired_width(160.0),
                );
                if resp.changed() {
                    app.reload_checklist();
                }
                if !app.checklist_match_input.trim().is_empty()
                    && ui
                        .add(egui::Button::new(RichText::new("Shop day (clear)").color(TEXT)).fill(PANEL))
                        .clicked()
                {
                    app.checklist_match_input.clear();
                    app.reload_checklist();
                }
            });
            ui.label(
                RichText::new("Human checkoffs from deploy/checklist.yaml · fresh each Match · never makes Prematch Red")
                    .color(MUTED)
                    .size(12.0),
            );
            ui.add_space(10.0);

            let Some(cfg) = &app.checklist_cfg else {
                ui.label(
                    RichText::new("No checklist.yaml found in the Deploy Directory.")
                        .color(MUTED)
                        .size(13.0),
                );
                return;
            };

            let Some((folder, state)) = &mut app.checklist_state else {
                ui.label(
                    RichText::new("Shop day — enter an upcoming Match number above to start a fresh Match Checklist.")
                        .color(MUTED)
                        .size(14.0),
                );
                return;
            };

            let done = state.checked_count(&cfg.items);
            let total = cfg.items.len();
            let count_color = if done == total { GREEN } else { TEXT };
            ui.label(
                RichText::new(format!("{} — {done}/{total} checked", state.match_number))
                    .color(count_color)
                    .size(14.0)
                    .strong(),
            );
            ui.add_space(6.0);

            let mut changed = false;
            for item in &cfg.items {
                let mut checked = state.is_checked(&item.id);
                if ui.checkbox(&mut checked, &item.label).changed() {
                    state.set_checked(&item.id, checked);
                    changed = true;
                }
            }
            if changed {
                let _ = std::fs::create_dir_all(folder.as_path());
                if let Err(err) = checklist::save_match_state(folder.as_path(), state) {
                    app.error_banner = Some(format!("checklist: {err}"));
                }
            }
        });
}

fn verdict_card(ui: &mut Ui, session: &SessionEntry, report: Option<&SavedReport>, has_deploy: bool) {
    let (color, word) = match report {
        Some(r) if r.is_red() => (RED, "RED"),
        Some(_) => (GREEN, "GREEN"),
        None => (AMBER, "NO REPORT"),
    };
    let title = report
        .map(report_title)
        .unwrap_or_else(|| session.kind.clone());

    Frame::NONE
        .fill(CARD)
        .corner_radius(16)
        .inner_margin(Margin::same(24))
        .stroke(Stroke::new(1.0_f32, LINE))
        .show(ui, |ui| {
            ui.label(RichText::new(title).color(MUTED).size(14.0));
            ui.add_space(6.0);
            ui.label(RichText::new(word).color(color).size(72.0).strong());
            ui.label(RichText::new(&session.label).color(TEXT).size(16.0));
            ui.label(RichText::new(session.path.display().to_string()).color(MUTED).size(13.0));
            if report.is_none() {
                ui.add_space(8.0);
                if !has_deploy {
                    ui.label(
                        RichText::new("Set the Deploy Directory to write the first Report.")
                            .color(AMBER),
                    );
                } else {
                    ui.label(
                        RichText::new("No Prematch Utility Mode and no FMS Match in this folder.")
                            .color(MUTED),
                    );
                }
            }
        });
}

/// What the pit crew clicked in the Report body (Wiring map, Silence).
fn verdict_body(ui: &mut Ui, report: Option<&SavedReport>, silences: &[Silence]) -> BodyAction {
    let mut action = BodyAction::default();
    match report {
        Some(r) if r.is_red() => {
            failures(ui, r, silences, &mut action);
            silenced_on_report(ui, r);
        }
        Some(r) => {
            ui.label(
                RichText::new("No Failures. Pit does not need to act.")
                    .color(GREEN)
                    .size(16.0),
            );
            if let Some(d) = &r.wiring {
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!("Wiring: {}", d.summary())).color(MUTED).size(13.0));
                    if ui.link("Open in Wiring tab →").clicked() {
                        action.wiring = Some((report_title(r), d.clone()));
                    }
                });
            }
            silenced_on_report(ui, r);
        }
        None => {}
    }
    action
}

/// "Silence for [N] Matches" on a Failure card, or the Silence already on that Rule.
fn silence_row(ui: &mut Ui, rule_id: &str, title: &str, silences: &[Silence], action: &mut BodyAction) {
    if let Some(s) = silences.iter().find(|s| s.rule_id == rule_id) {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!("Silenced · {}", matches_left_text(s.remaining())))
                    .color(AMBER)
                    .size(13.0),
            );
            if ui.link("Unsilence").clicked() {
                action.unsilence = Some(rule_id.to_string());
            }
        });
        return;
    }
    let id = egui::Id::new(("silence-n", rule_id));
    let mut n: u32 = ui.data(|d| d.get_temp(id)).unwrap_or(1);
    ui.horizontal(|ui| {
        if ui
            .add(egui::Button::new(RichText::new("Silence").color(TEXT)).fill(PANEL))
            .on_hover_text("This Rule won't turn the Verdict Red for the next N Matches. Use when the pit already knows and is choosing not to fix it yet.")
            .clicked()
        {
            action.silence = Some((rule_id.to_string(), title.to_string(), n));
        }
        ui.label(RichText::new("for").color(MUTED).size(13.0));
        egui::ComboBox::from_id_salt(("silence-combo", rule_id))
            .width(56.0)
            .selected_text(n.to_string())
            .show_ui(ui, |ui| {
                for choice in SILENCE_CHOICES {
                    ui.selectable_value(&mut n, choice, choice.to_string());
                }
            });
        ui.label(RichText::new(if n == 1 { "Match" } else { "Matches" }).color(MUTED).size(13.0));
    });
    ui.data_mut(|d| d.insert_temp(id, n));
}

fn report_title(report: &SavedReport) -> String {
    let kind = if report.kind == "prematch" {
        "Prematch"
    } else {
        "Postmatch"
    };
    match (&report.event, &report.match_number) {
        (Some(e), Some(n)) => format!("{kind} · {e} Q{n}"),
        (Some(e), None) => format!("{kind} · {e}"),
        (None, Some(n)) => format!("{kind} · match {n}"),
        (None, None) => match &report.utility_mode {
            Some(mode) => format!("{kind} · {mode}"),
            None => kind.into(),
        },
    }
}

fn failures(ui: &mut Ui, report: &SavedReport, silences: &[Silence], action: &mut BodyAction) {
    ui.label(RichText::new("Failures").color(MUTED).size(13.0));
    ui.add_space(8.0);
    for (i, fail) in report.failures.iter().enumerate() {
        Frame::NONE
            .fill(CARD)
            .corner_radius(12)
            .inner_margin(Margin::symmetric(16, 14))
            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(80, 28, 34)))
            .show(ui, |ui| {
                ui.label(RichText::new(&fail.title).color(RED).size(18.0).strong());
                match report.wiring.as_ref().filter(|_| fail.wiring) {
                    Some(d) => {
                        ui.label(RichText::new(d.summary()).color(TEXT).size(14.0));
                        wiring_view::findings(ui, d);
                        for bus in &d.buses {
                            if !bus.status.is_empty() {
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new(&bus.name).color(MUTED).size(12.0));
                                    wiring_view::status_chips(ui, bus);
                                });
                            }
                        }
                        ui.add_space(4.0);
                        egui::CollapsingHeader::new(
                            RichText::new("Wiring map").color(ICE).size(14.0),
                        )
                        .id_salt(("failure-wiring", i))
                        .default_open(false)
                        .show(ui, |ui| wiring_view::report_maps(ui, d, &format!("failure-{i}")));
                        if ui
                            .add(
                                egui::Button::new(RichText::new("Open in Wiring tab →").color(BG).strong())
                                    .fill(ICE),
                            )
                            .clicked()
                        {
                            action.wiring = Some((report_title(report), d.clone()));
                        }
                    }
                    None => {
                        ui.label(RichText::new(&fail.detail).color(TEXT).size(14.0));
                    }
                }
                if let Some(note) = &fail.note {
                    ui.label(RichText::new(note).color(MUTED).size(13.0));
                }
                if let Some(rule_id) = &fail.rule_id {
                    ui.add_space(4.0);
                    silence_row(ui, rule_id, &fail.title, silences, action);
                }
            });
        ui.add_space(8.0);
    }
}

fn empty_state(ui: &mut Ui, title: &str, body: &str) {
    ui.add_space(48.0);
    ui.vertical_centered(|ui| {
        ui.label(RichText::new(title).color(TEXT).size(24.0).strong());
        ui.add_space(8.0);
        ui.label(RichText::new(body).color(MUTED).size(15.0));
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

pub(crate) fn apply_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.dark_mode = true;
    visuals.panel_fill = PANEL;
    visuals.window_fill = BG;
    visuals.faint_bg_color = CARD;
    visuals.extreme_bg_color = BG;
    visuals.override_text_color = Some(TEXT);
    visuals.selection.bg_fill = Color32::from_rgb(32, 64, 88);
    visuals.widgets.inactive.bg_fill = CARD;
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(36, 48, 64);
    visuals.widgets.active.bg_fill = ICE;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(0.0_f32, LINE);
    visuals.window_corner_radius = 12.into();
    visuals.menu_corner_radius = 10.into();
    ctx.set_visuals(visuals);

    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = Vec2::new(10.0, 8.0);
    style.spacing.button_padding = Vec2::new(14.0, 8.0);
    style.text_styles.insert(
        TextStyle::Heading,
        FontId::new(22.0, FontFamily::Proportional),
    );
    style.text_styles.insert(
        TextStyle::Body,
        FontId::new(15.0, FontFamily::Proportional),
    );
    ctx.set_style(style);
}

/// When the app was started by double-click (or the Desktop shortcut), Windows gives it a console
/// window of its own. Drop it. Leave a console shared with a shell alone so CLI output still works.
#[cfg(windows)]
pub fn hide_own_console() {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetConsoleProcessList(list: *mut u32, count: u32) -> u32;
        fn FreeConsole() -> i32;
        fn SetStdHandle(which: u32, handle: *mut core::ffi::c_void) -> i32;
    }
    const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
    const STD_ERROR_HANDLE: u32 = -12i32 as u32;
    let mut pids = [0u32; 4];
    // SAFETY: plain Win32 calls with a valid buffer and its length.
    unsafe {
        if GetConsoleProcessList(pids.as_mut_ptr(), pids.len() as u32) == 1 {
            FreeConsole();
            // No handle makes Rust's println! a quiet sink instead of writing to a dead console.
            SetStdHandle(STD_OUTPUT_HANDLE, core::ptr::null_mut());
            SetStdHandle(STD_ERROR_HANDLE, core::ptr::null_mut());
        }
    }
}

#[cfg(not(windows))]
pub fn hide_own_console() {}
