//! Pit-crew UI. Postmatch (auto-loads a Match that just ended), Prematch (Utility Mode and the
//! Match Checklist) and the Wiring Map. Verdicts publish to the robot LEDs on their own.
//!
//! Every screen says what is happening now: while a Match runs or its logs load, Postmatch shows
//! that instead of the previous Match, and Prematch takes over when a Utility Mode starts.

use crate::advantagescope::{self, OpenError};
use crate::baseline::{self, BaselineStore};
use crate::checklist::{self, ChecklistConfig, MatchChecklist};
use crate::nt;
use crate::report::{self, MatchClock, SavedFailure, SavedMeasurement, SavedReport, SessionEntry};
use crate::settings::{self, DeploySource, Settings};
use crate::silence::{self, Silence};
use crate::sync::{self, LiveStatus};
use crate::timeline;
use crate::update;
use crate::wiring::Diagnosis;
use crate::wiring_view::{self, WiringTab};
use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, FontFamily, FontId, Frame, Layout, Margin, Pos2,
    Rect, Response, RichText, Sense, Stroke, StrokeKind, TextStyle, Ui, Vec2,
};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[path = "deploy_view.rs"]
mod deploy_view;
#[path = "settings_page.rs"]
mod settings_page;
#[path = "setup_wizard.rs"]
mod setup_wizard;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub(crate) const BG: Color32 = Color32::from_rgb(11, 13, 16);
pub(crate) const PANEL: Color32 = Color32::from_rgb(16, 19, 23);
pub(crate) const CARD: Color32 = Color32::from_rgb(20, 23, 28);
pub(crate) const LINE: Color32 = Color32::from_rgb(37, 42, 50);
pub(crate) const TEXT: Color32 = Color32::from_rgb(236, 238, 241);
pub(crate) const MUTED: Color32 = Color32::from_rgb(163, 170, 181);
pub(crate) const DIM: Color32 = Color32::from_rgb(126, 134, 146);
/// The accent: team 6238 yellow. Primary buttons, the active tab, spinners.
pub(crate) const ICE: Color32 = Color32::from_rgb(255, 239, 0);
pub(crate) const RED: Color32 = Color32::from_rgb(255, 90, 95);
pub(crate) const GREEN: Color32 = Color32::from_rgb(61, 214, 140);
/// Warnings and "can't reach" states. Orange, so it never reads as the yellow accent.
pub(crate) const AMBER: Color32 = Color32::from_rgb(255, 159, 67);

const EDGE: Color32 = Color32::from_rgb(46, 52, 62);
const WELL: Color32 = Color32::from_rgb(15, 18, 22);
const RED_BG: Color32 = Color32::from_rgb(34, 15, 17);
const RED_EDGE: Color32 = Color32::from_rgb(92, 34, 38);
const GREEN_BG: Color32 = Color32::from_rgb(14, 30, 22);
const GREEN_EDGE: Color32 = Color32::from_rgb(31, 77, 53);
const YELLOW_EDGE: Color32 = Color32::from_rgb(74, 68, 21);
const ORANGE_BG: Color32 = Color32::from_rgb(30, 21, 11);
const ORANGE_EDGE: Color32 = Color32::from_rgb(92, 63, 23);

/// Direct3D 12 / Vulkan through wgpu, not OpenGL. On a laptop whose screens hang off two GPUs
/// (AMD iGPU + NVIDIA), an OpenGL window stays bound to the GPU it opened on, and dragging it to
/// the other GPU's monitor makes every frame a slow cross-adapter copy.
pub(crate) const RENDERER: eframe::Renderer = eframe::Renderer::Wgpu;

/// Render on the power-saving adapter through Direct3D 12. wgpu's default is
/// the high-performance GPU, but on the pit laptop every screen, the external one included, is
/// driven by the AMD iGPU, so drawing on the NVIDIA GPU copied each frame across adapters and
/// made dragging the window between monitors stutter. Power-saving also means no discrete GPU
/// is needed: Direct3D 12 runs on an iGPU or Windows' software renderer (WARP).
/// `WGPU_POWER_PREF` / `WGPU_BACKEND` still win.
pub(crate) fn wgpu_options() -> eframe::egui_wgpu::WgpuConfiguration {
    use eframe::egui_wgpu::{WgpuConfiguration, WgpuSetup, WgpuSetupCreateNew};
    use eframe::wgpu;
    let mut create = WgpuSetupCreateNew::default();
    create.power_preference =
        wgpu::PowerPreference::from_env().unwrap_or(wgpu::PowerPreference::LowPower);
    if wgpu::Backends::from_env().is_none() {
        #[cfg(windows)]
        {
            create.instance_descriptor.backends = wgpu::Backends::DX12;
        }
        #[cfg(target_os = "macos")]
        {
            create.instance_descriptor.backends = wgpu::Backends::METAL;
        }
    }
    WgpuConfiguration {
        wgpu_setup: WgpuSetup::CreateNew(create),
        ..Default::default()
    }
}

/// Auto-load a Match on Robot only if it ended less than 15 minutes ago.
const RECENT_MATCH_WINDOW_SECS: i64 = 15 * 60;
/// Auto-show a Prematch Report from the last 60 minutes.
const RECENT_PREMATCH_WINDOW_SECS: i64 = 60 * 60;
/// How many Matches / Prematch runs History loads from the Library.
const HISTORY_LIST_LEN: usize = 40;
/// How many recent Matches to preview on the idle Robot screen.
const RECENT_PREVIEW_LEN: usize = 5;
/// Width of the left column (verdict, lists).
const SIDE_W: f32 = 340.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum View {
    Robot,
    Prematch,
    History,
    Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RobotSubView {
    Overview,
    LiveWatch,
    Wiring,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HistorySubView {
    Matches,
    Prematch,
}

pub fn run() -> eframe::Result {
    hide_own_console();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1180.0, 800.0])
            .with_min_inner_size([800.0, 560.0])
            // Custom header bar on Windows; keep native macOS traffic-light title bar on macOS.
            .with_decorations(cfg!(target_os = "macos"))
            .with_title(if settings::is_sandboxed() {
                "Penguin Quality — Match Simulator sandbox"
            } else {
                "Penguin Quality"
            })
            .with_icon(std::sync::Arc::new(crate::icon::egui_icon(
                crate::icon::Variant::App,
            ))),
        renderer: crate::ui::RENDERER,
        wgpu_options: crate::ui::wgpu_options(),
        ..Default::default()
    };
    run_native_any("Penguin Quality", options, |cc| App::new(cc))
}

/// `eframe::run_native` with wgpu, falling back to OpenGL if wgpu can't start on this machine.
pub(crate) fn run_native_any<A: eframe::App + 'static>(
    name: &str,
    options: eframe::NativeOptions,
    make: fn(&eframe::CreationContext<'_>) -> A,
) -> eframe::Result {
    let fallback = eframe::NativeOptions {
        viewport: options.viewport.clone(),
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };
    let first = Box::new(move |cc: &eframe::CreationContext<'_>| {
        crate::dpi_drag::install(cc);
        if let Some(rs) = &cc.wgpu_render_state {
            let info = rs.adapter.get_info();
            eprintln!(
                "drawing on {} ({:?}, {:?})",
                info.name, info.backend, info.device_type
            );
        }
        Ok(Box::new(make(cc)) as Box<dyn eframe::App>)
    });
    match eframe::run_native(name, options, first) {
        Err(eframe::Error::Wgpu(e)) => {
            eprintln!("wgpu couldn't start ({e}); falling back to OpenGL");
            eframe::run_native(
                name,
                fallback,
                Box::new(move |cc| {
                    crate::dpi_drag::install(cc);
                    Ok(Box::new(make(cc)))
                }),
            )
        }
        other => other,
    }
}

struct PendingPrematch {
    mode: String,
    ended_at: Instant,
    baseline_report_seq: u64,
    baseline_sig: Option<String>,
}

struct PendingPracticeMatch {
    mode: String,
    ended_at: Instant,
    baseline_report_seq: u64,
}

struct RulesetHints {
    deploy: Option<PathBuf>,
    rules_mtime: Option<SystemTime>,
    checked_at: Instant,
    practice_modes: Vec<String>,
    uses_default_utility_field: bool,
}

impl Default for RulesetHints {
    fn default() -> Self {
        Self {
            deploy: None,
            rules_mtime: None,
            checked_at: Instant::now() - Duration::from_secs(60),
            practice_modes: vec![report::DEFAULT_PRACTICE_MATCH_MODE.to_string()],
            uses_default_utility_field: true,
        }
    }
}

impl RulesetHints {
    fn refresh(&mut self, deploy: Option<&Path>) {
        let same_dir = self.deploy.as_deref() == deploy;
        if same_dir && self.checked_at.elapsed() < Duration::from_secs(2) {
            return;
        }
        self.checked_at = Instant::now();
        let rules_path = deploy.and_then(report::rules_path_in_deploy);
        let mtime = rules_path
            .as_deref()
            .and_then(|p| std::fs::metadata(p).ok()?.modified().ok());
        if same_dir && mtime == self.rules_mtime {
            return;
        }
        self.deploy = deploy.map(Path::to_path_buf);
        self.rules_mtime = mtime;
        if let Some(rs) = rules_path.as_deref().and_then(|p| report::load_ruleset(p).ok()) {
            self.practice_modes = rs.practice_match_modes();
            self.uses_default_utility_field =
                report::ruleset_utility_mode_field(&rs) == report::UTILITY_MODE_FIELD;
        } else {
            self.practice_modes = vec![report::DEFAULT_PRACTICE_MATCH_MODE.to_string()];
            self.uses_default_utility_field = true;
        }
    }

    fn is_practice_match_mode(&self, raw: &str) -> bool {
        let t = raw.trim();
        !t.is_empty()
            && self
                .practice_modes
                .iter()
                .any(|m| m.eq_ignore_ascii_case(t))
    }
}

#[derive(Default)]
pub(super) struct GdriveAuthUi {
    pub in_progress: bool,
    pub cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    pub error: Option<String>,
}

pub(super) struct DiagUi {
    pub include_latest_day: bool,
    pub busy: bool,
    pub message: Option<(bool, String)>,
    pub last_exported: Option<PathBuf>,
}

impl Default for DiagUi {
    fn default() -> Self {
        Self {
            include_latest_day: true,
            busy: false,
            message: None,
            last_exported: None,
        }
    }
}

#[derive(Clone)]
enum AscopeFeedback {
    Info(String),
    NotInstalled { message: String, log_path: PathBuf },
    Error(String),
}

#[derive(Default)]
struct AscopeUi {
    launching: bool,
    feedback: Option<(Instant, AscopeFeedback)>,
}

struct App {
    watch: WatchPanel,
    settings: Settings,
    library: PathBuf,
    view: View,
    robot_sub: RobotSubView,
    pub(super) history_sub: HistorySubView,
    status_popover_open: bool,
    postmatch_session: Option<SessionEntry>,
    prematch_session: Option<SessionEntry>,
    recent_list: Vec<SessionEntry>,
    recent_prematch_list: Vec<SessionEntry>,
    /// Matches in the opened Day folder, oldest first; used in History while a Day is open.
    day_list: Vec<SessionEntry>,
    /// Prematch runs in the opened Day folder, oldest first; used in History while a Day is open.
    day_prematch_list: Vec<SessionEntry>,
    /// Selected Match in History -> Matches.
    pub(super) history_match_selected: Option<SessionEntry>,
    /// Selected Prematch run in History -> Prematch.
    pub(super) history_prematch_selected: Option<SessionEntry>,
    /// Archived deploy snapshots across the Library (for inline diff lookup).
    archived_deploys: Vec<crate::deploy::ArchivedDeploy>,
    /// Archived deploy snapshots inside the opened Day folder.
    day_archived_deploys: Vec<crate::deploy::ArchivedDeploy>,
    /// When true, History -> Matches filters to sessions since the latest deploy.
    postmatch_since_deploy: bool,
    /// State for inline deploy diff previews on verdict cards.
    inline_diff: deploy_view::InlineDiffState,
    /// The Day folder `day_list` was read from.
    day_loaded: Option<PathBuf>,
    /// Last title sent to the window (taskbar / Alt+Tab).
    window_title: String,
    checklist_cfg: Option<ChecklistConfig>,
    checklist_match_input: String,
    checklist_state: Option<(PathBuf, MatchChecklist)>,
    live: Arc<Mutex<LiveStatus>>,
    sandbox_wake: Arc<tokio::sync::Notify>,
    last_seen_utility: Option<String>,
    /// When the running Prematch Utility Mode was first seen, for its timer.
    utility_started: Option<Instant>,
    /// Prematch Utility Mode just finished on live NT4; show "Checking…" until the new Prematch Report lands.
    pending_prematch: Option<PendingPrematch>,
    /// Running Practice Match Utility Mode last seen on live NT4 / Sync.
    last_seen_practice: Option<String>,
    /// When the running Practice Match Utility Mode was first seen, for its timer.
    practice_started: Option<Instant>,
    /// Practice Match Utility Mode just finished; hold Postmatch on "Loading…" until the Postmatch Report lands.
    pending_practice_match: Option<PendingPracticeMatch>,
    ruleset_hints: RulesetHints,
    /// When the newest Prematch Report arrived in this window, for the "Updated just now" badge.
    prematch_updated_at: Option<Instant>,
    last_prematch_sig: Option<String>,
    last_watch_utility: (Option<String>, Option<String>, Option<String>),
    /// "Game Piece loaded" was sent for the prompt now showing; cleared when the prompt goes.
    game_piece_sent: bool,
    /// The last Report Sync handed over, so a new Postmatch switches to the Postmatch tab once.
    last_live_report_key: Option<String>,
    last_published_key: Option<String>,
    last_match_pending: bool,
    last_scan: Instant,
    error_banner: Option<String>,
    sync_started: bool,
    wiring: WiringTab,
    silences: Vec<Silence>,
    baselines: BaselineStore,
    baseline_note_input: String,
    baseline_feedback: Option<(Instant, String)>,
    recent: RecentScan,
    /// The live status `refresh` built the sessions from. Screens draw from this, never from a
    /// fresher read, so "done loading" and the new result always appear in the same frame.
    shown: LiveStatus,
    logo: egui::TextureHandle,
    /// Settings text boxes, saved when they lose focus.
    robot_input: String,
    photon_input: String,
    gdrive_path_input: String,
    settings_show_all_days: bool,
    /// Auto-update checker (ADR 0007).
    update: update::Shared,
    gdrive_auth: Arc<Mutex<GdriveAuthUi>>,
    diag_ui: Arc<Mutex<DiagUi>>,
    ascope: Arc<Mutex<AscopeUi>>,
    setup: Option<setup_wizard::SetupWizard>,
    /// Last mouse or keyboard input; an update waits until the app has been idle a while.
    last_input: Instant,
    opened_at: Instant,
    staged_at_launch: bool,
}

/// Finding recent Matches reads every Day in the Library (tens of ms). That runs on a
/// background thread so the window never stalls (it made dragging between screens hitch).
struct RecentScan {
    busy: Arc<std::sync::atomic::AtomicBool>,
    result: Arc<Mutex<Recent>>,
    started: Instant,
}

#[derive(Clone, Default)]
struct Recent {
    /// A Match that ended in the last 15 minutes.
    postmatch: Option<SessionEntry>,
    /// A Prematch from the last hour.
    prematch: Option<SessionEntry>,
    /// The newest Matches, newest first.
    matches: Vec<SessionEntry>,
    /// The newest Prematch runs, newest first.
    prematches: Vec<SessionEntry>,
    /// Archived deploy snapshots across the Library.
    archived_deploys: Vec<crate::deploy::ArchivedDeploy>,
}

impl RecentScan {
    fn new() -> Self {
        Self {
            busy: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            result: Arc::new(Mutex::new(Recent::default())),
            started: Instant::now() - Duration::from_secs(60),
        }
    }

    /// Start a scan at most every 2 s; return the latest finished result.
    fn poll(&mut self, library: &Path) -> Recent {
        use std::sync::atomic::Ordering;
        if self.started.elapsed() >= Duration::from_secs(2)
            && !self.busy.swap(true, Ordering::SeqCst)
        {
            self.started = Instant::now();
            let (busy, result, library) = (
                Arc::clone(&self.busy),
                Arc::clone(&self.result),
                library.to_path_buf(),
            );
            std::thread::spawn(move || {
                let all = report::scan_library(&library);
                let archived_deploys = crate::deploy::scan_library_deploys(&library);
                let now = now_unix();
                let within =
                    |s: &SessionEntry, secs: i64| s.ended_unix.is_some_and(|t| t >= now - secs);
                let found = Recent {
                    postmatch: all
                        .iter()
                        .find(|s| s.postmatch.is_some() && within(s, RECENT_MATCH_WINDOW_SECS))
                        .cloned(),
                    prematch: all
                        .iter()
                        .find(|s| s.prematch.is_some() && within(s, RECENT_PREMATCH_WINDOW_SECS))
                        .cloned(),
                    matches: all
                        .iter()
                        .filter(|s| s.postmatch.is_some())
                        .take(HISTORY_LIST_LEN)
                        .cloned()
                        .collect(),
                    prematches: all
                        .iter()
                        .filter(|s| s.prematch.is_some())
                        .take(HISTORY_LIST_LEN)
                        .cloned()
                        .collect(),
                    archived_deploys,
                };
                if let Ok(mut r) = result.lock() {
                    *r = found;
                }
                busy.store(false, Ordering::SeqCst);
            });
        }
        self.result.lock().map(|r| r.clone()).unwrap_or_default()
    }
}

/// Target for an AdvantageScope open or clipboard-copy action.
struct AscopeRequest {
    session: SessionEntry,
    report: Option<SavedReport>,
    failure: Option<SavedFailure>,
}

/// What the pit crew asked for this frame.
#[derive(Default)]
struct BodyAction {
    wiring: Option<(String, Diagnosis)>,
    /// (rule id, title, Matches)
    silence: Option<(String, String, u32)>,
    unsilence: Option<String>,
    open: Option<SessionEntry>,
    /// A Match picked from the opened Day's list; keeps the Day open.
    open_in_day: Option<SessionEntry>,
    pick_folder: bool,
    close_folder: bool,
    /// The crew pressed "Game Piece loaded".
    game_piece_loaded: bool,
    open_advantagescope: Option<AscopeRequest>,
    copy_advantagescope: Option<AscopeRequest>,
    /// Accept all baseline-eligible Rules from this Prematch Report with an optional hardware note.
    accept_baseline_all: Option<(SavedReport, String)>,
    /// Accept/replace one Rule's baseline from this Prematch Report with an optional hardware note.
    accept_baseline_rule: Option<(SavedReport, String, String)>,
    /// Clear the active baseline for this Rule.
    clear_baseline_rule: Option<String>,
    /// Toggle inline deploy diff preview on a verdict card.
    toggle_deploy_diff: Option<String>,
    /// Toggle "Since last deploy" filtering in History -> Matches.
    toggle_since_deploy: Option<bool>,
}

/// Choices offered for "Silence for N Matches".
const SILENCE_CHOICES: [u32; 5] = [1, 2, 3, 5, 10];

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        apply_theme(&cc.egui_ctx);
        let logo = {
            let px = crate::icon::rgba(96, crate::icon::Variant::App);
            let img = egui::ColorImage::from_rgba_unmultiplied([96, 96], &px);
            cc.egui_ctx
                .load_texture("logo", img, egui::TextureOptions::LINEAR)
        };
        let settings = settings::load();
        let library = sync::library_dir();
        let robot_input = settings.robot_host.clone().unwrap_or_default();
        let photon_input = settings.photon_hosts.join(", ");
        let gdrive_path_input = settings.google_drive_path.clone().unwrap_or_default();
        let setup = setup_wizard::SetupWizard::for_startup(&settings);
        let mut app = Self {
            watch: WatchPanel::new(cc.egui_ctx.clone()),
            settings,
            library,
            view: View::Robot,
            robot_sub: RobotSubView::Overview,
            history_sub: HistorySubView::Matches,
            status_popover_open: false,
            postmatch_session: None,
            prematch_session: None,
            recent_list: Vec::new(),
            recent_prematch_list: Vec::new(),
            day_list: Vec::new(),
            day_prematch_list: Vec::new(),
            history_match_selected: None,
            history_prematch_selected: None,
            archived_deploys: Vec::new(),
            day_archived_deploys: Vec::new(),
            postmatch_since_deploy: false,
            inline_diff: deploy_view::InlineDiffState::default(),
            day_loaded: None,
            window_title: String::new(),
            checklist_cfg: None,
            checklist_match_input: String::new(),
            checklist_state: None,
            live: Arc::new(Mutex::new(LiveStatus::default())),
            sandbox_wake: Arc::new(tokio::sync::Notify::new()),
            last_seen_utility: None,
            utility_started: None,
            pending_prematch: None,
            last_seen_practice: None,
            practice_started: None,
            pending_practice_match: None,
            ruleset_hints: RulesetHints::default(),
            prematch_updated_at: None,
            last_prematch_sig: None,
            last_watch_utility: (None, None, None),
            game_piece_sent: false,
            last_live_report_key: None,
            last_published_key: None,
            last_match_pending: false,
            last_scan: Instant::now() - Duration::from_secs(10),
            error_banner: None,
            sync_started: false,
            wiring: WiringTab::new(),
            silences: Vec::new(),
            baselines: baseline::load(),
            baseline_note_input: String::new(),
            baseline_feedback: None,
            recent: RecentScan::new(),
            shown: LiveStatus::default(),
            logo,
            robot_input,
            photon_input,
            gdrive_path_input,
            settings_show_all_days: false,
            staged_at_launch: update::ready_at_launch().is_some(),
            update: update::start(),
            gdrive_auth: Arc::new(Mutex::new(GdriveAuthUi::default())),
            diag_ui: Arc::new(Mutex::new(DiagUi::default())),
            ascope: Arc::new(Mutex::new(AscopeUi::default())),
            setup,
            last_input: Instant::now(),
            opened_at: Instant::now(),
        };
        crate::diagnostics::record(
            "app_start",
            serde_json::json!({
                "sandboxed": settings::is_sandboxed(),
                "robot_host": sync::default_robot_host(),
            }),
        );
        app.refresh();
        app
    }

    fn live(&self) -> LiveStatus {
        self.live.lock().map(|st| st.clone()).unwrap_or_default()
    }

    fn effective_raw_utility_mode(&self, live: &LiveStatus) -> Option<String> {
        if self.watch.current.connected && self.ruleset_hints.uses_default_utility_field {
            self.watch.current.utility_mode.clone()
        } else {
            self.watch
                .current
                .utility_mode
                .clone()
                .or_else(|| live.active_utility_mode.clone())
        }
    }

    fn effective_practice_match_mode(&self, live: &LiveStatus) -> Option<String> {
        if let Some(mode) = self.effective_raw_utility_mode(live) {
            if self.ruleset_hints.is_practice_match_mode(&mode) {
                return Some(mode);
            }
        }
        if live.practice_match_active && !self.watch.current.connected {
            return live
                .active_utility_mode
                .clone()
                .or_else(|| Some(report::DEFAULT_PRACTICE_MATCH_MODE.to_string()));
        }
        None
    }

    fn effective_utility_mode(&self, live: &LiveStatus) -> Option<String> {
        self.effective_raw_utility_mode(live)
            .filter(|m| !self.ruleset_hints.is_practice_match_mode(m))
    }

    fn effective_game_piece_prompt(&self, live: &LiveStatus) -> Option<String> {
        if self.watch.current.connected {
            self.watch.current.game_piece_prompt.clone()
        } else {
            live.game_piece_prompt.clone()
        }
    }

    fn effective_analyzing_mode(&self, live: &LiveStatus) -> Option<String> {
        self.pending_prematch
            .as_ref()
            .map(|p| p.mode.clone())
            .or_else(|| {
                live.analyzing_utility_mode
                    .clone()
                    .filter(|m| !self.ruleset_hints.is_practice_match_mode(m))
            })
    }

    /// Did Sync or live NT4 move on since the last `refresh` (new Report, Match or Utility Mode state)?
    fn live_moved(&self) -> bool {
        if self.watch.current.utility_mode != self.last_watch_utility.0
            || self.watch.current.utility_step != self.last_watch_utility.1
            || self.watch.current.game_piece_prompt != self.last_watch_utility.2
        {
            return true;
        }
        let Ok(st) = self.live.lock() else {
            return false;
        };
        let a = &self.shown;
        st.report_seq != a.report_seq
            || st.match_pending != a.match_pending
            || st.practice_match_active != a.practice_match_active
            || st.active_utility_mode != a.active_utility_mode
            || st.analyzing_utility_mode != a.analyzing_utility_mode
            || st.game_piece_prompt != a.game_piece_prompt
            || st.phase != a.phase
            || st.prematch_note != a.prematch_note
            || st.postmatch_note != a.postmatch_note
    }

    fn start_sync(&mut self, ctx: egui::Context) {
        if self.sync_started {
            return;
        }
        self.sync_started = true;
        // The simulator owns its sandbox. Its Sync must end with the window.
        if !settings::is_sandboxed() {
            crate::background::attach_with_notify(Arc::clone(&self.live), move || {
                ctx.request_repaint();
            });
            return;
        }
        let live = Arc::clone(&self.live);
        let wake = Arc::clone(&self.sandbox_wake);
        let on_update: Arc<dyn Fn() + Send + Sync> = Arc::new(move || ctx.request_repaint());
        std::thread::spawn(move || {
            if let Err(err) = sync::run_sandbox_watch_with_wake(live, wake, on_update) {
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

    fn active_rules_info(&self) -> (Option<PathBuf>, report::RulesSource) {
        match self.active_deploy() {
            Some((p, DeploySource::Override)) => {
                if report::rules_path_in_deploy(&p).is_some() {
                    (Some(p), report::RulesSource::Override)
                } else {
                    (Some(p), report::RulesSource::BuiltinDefault)
                }
            }
            Some((p, DeploySource::RobotCache)) => (Some(p), report::RulesSource::RobotCache),
            None => (None, report::RulesSource::BuiltinDefault),
        }
    }

    fn deploy(&self) -> Option<PathBuf> {
        self.active_deploy().map(|(p, _)| p)
    }

    /// Read the opened Day's Matches (oldest first), writing missing Reports (falling back to
    /// built-in default Rules whenever no `rules.yaml` is present).
    /// A saved folder that is not a Day (an old Match folder) is closed instead.
    fn load_day(&mut self, day: &Path) {
        self.day_loaded = Some(day.to_path_buf());
        self.day_list.clear();
        self.day_prematch_list.clear();
        if !report::is_day_folder(day) {
            self.error_banner = Some(format!("{} is not a Day folder.", day.display()));
            self.settings.opened_folder = None;
            settings::save(&self.settings);
            return;
        }
        self.error_banner = None;
        let deploy = self.deploy().filter(|d| d.is_dir());
        if let Err(err) = report::maybe_write_day_reports_or_builtin(day, deploy.as_deref()) {
            self.error_banner = Some(format!("evaluate: {err}"));
        }
        let all_day = report::scan_day(day);
        self.day_archived_deploys = crate::deploy::scan_day_deploys(day);
        let mut matches: Vec<SessionEntry> = all_day
            .iter()
            .filter(|e| e.postmatch.is_some())
            .cloned()
            .collect();
        matches.reverse();
        self.day_list = matches;
        let mut prematches: Vec<SessionEntry> = all_day
            .into_iter()
            .filter(|e| e.prematch.is_some())
            .collect();
        prematches.reverse();
        self.day_prematch_list = prematches;
    }

    fn today_dir(&self) -> PathBuf {
        self.library.join(timeline::pacific_day(now_unix()))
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
        let deploy = self.deploy();
        self.ruleset_hints.refresh(deploy.as_deref());
        let live = self.live();
        self.shown = live.clone();
        self.last_watch_utility = (
            self.watch.current.utility_mode.clone(),
            self.watch.current.utility_step.clone(),
            self.watch.current.game_piece_prompt.clone(),
        );

        let active_practice = self.effective_practice_match_mode(&live);
        let active_utility = self.effective_utility_mode(&live);
        let active_prompt = self.effective_game_piece_prompt(&live);

        // A Practice Match Utility Mode started on the robot: Robot takes over immediately,
        // just like a real FMS Match, and holds auto-updates until its Postmatch Report lands.
        if active_practice.is_some() && active_practice != self.last_seen_practice {
            if let Some(mode) = &active_practice {
                crate::diagnostics::record(
                    "practice_match_start",
                    serde_json::json!({ "mode": mode }),
                );
            }
            self.view = View::Robot;
            self.robot_sub = RobotSubView::Overview;
            self.practice_started = Some(Instant::now());
            self.pending_practice_match = None;
        }
        if active_practice.is_none() {
            if let Some(prev) = self.last_seen_practice.clone() {
                let run_ms = self.practice_started.map(|t| t.elapsed().as_millis() as u64);
                crate::diagnostics::record(
                    "practice_match_end",
                    serde_json::json!({ "mode": prev, "run_ms": run_ms }),
                );
                self.pending_practice_match = Some(PendingPracticeMatch {
                    mode: prev.clone(),
                    ended_at: Instant::now(),
                    baseline_report_seq: live.report_seq,
                });
                self.view = View::Robot;
                self.robot_sub = RobotSubView::Overview;
                crate::background::request_sync_now(Some(&prev));
                self.sandbox_wake.notify_one();
            }
            self.practice_started = None;
        }
        self.last_seen_practice = active_practice;

        // A Prematch Utility Mode started on the robot: Prematch takes over immediately, and its timer starts.
        if active_utility.is_some() && active_utility != self.last_seen_utility {
            if let Some(mode) = &active_utility {
                crate::diagnostics::record("utility_start", serde_json::json!({ "mode": mode }));
            }
            self.view = View::Prematch;
            self.utility_started = Some(Instant::now());
            self.pending_prematch = None;
        }
        // A Prematch Utility Mode just ended: hold on "Checking…" and wake Sync immediately so the
        // screen never flashes back to the stale previous report.
        if active_utility.is_none() {
            if let Some(prev) = self.last_seen_utility.clone() {
                let run_ms = self.utility_started.map(|t| t.elapsed().as_millis() as u64);
                crate::diagnostics::record(
                    "utility_end",
                    serde_json::json!({ "mode": prev, "run_ms": run_ms }),
                );
                self.pending_prematch = Some(PendingPrematch {
                    mode: prev.clone(),
                    ended_at: Instant::now(),
                    baseline_report_seq: live.report_seq,
                    baseline_sig: prematch_sig(self.prematch_session.as_ref()),
                });
                crate::background::request_sync_now(Some(&prev));
                self.sandbox_wake.notify_one();
            }
            self.utility_started = None;
        }
        self.last_seen_utility = active_utility;
        if active_prompt.is_none() {
            self.game_piece_sent = false;
        }

        // A Match started: Robot shows it running, then loading, never the previous Match.
        if live.match_pending && !self.last_match_pending {
            self.view = View::Robot;
            self.robot_sub = RobotSubView::Overview;
        }
        self.last_match_pending = live.match_pending;

        // A brand-new Postmatch from Sync: show it on Robot, whatever tab the pit crew was on.
        let live_report = live.last_report.clone();
        let mut live_prematch_arrived = false;
        if let Some((dir, rep)) = &live_report {
            let key = format!("{}|{}|{}", live.report_seq, dir.display(), rep.kind);
            if self.last_live_report_key.as_deref() != Some(key.as_str()) {
                self.last_live_report_key = Some(key);
                if rep.kind == "postmatch" {
                    self.view = View::Robot;
                    self.robot_sub = RobotSubView::Overview;
                } else if rep.kind == "prematch" {
                    live_prematch_arrived = true;
                }
            }
        }

        let recent = self.recent.poll(&self.library);
        self.recent_list = recent.matches;
        self.recent_prematch_list = recent.prematches;
        self.archived_deploys = recent.archived_deploys;

        // Keep an opened Day folder loaded for History without blocking Robot's live view.
        if let Some(path) = self.settings.opened_folder.clone() {
            if self.day_loaded.as_ref() != Some(&path) {
                self.load_day(&path);
            }
        }
        // Robot's active Postmatch source: a Match that ended < 15 min ago (or live from Sync).
        self.postmatch_session = recent.postmatch;

        // Prematch source: newest Prematch Report from Sync or recent Library Prematch.
        if let Some((day_dir, rep)) = &live_report {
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
                    ended_unix: Some(now_unix()),
                    report_file: None,
                });
                self.auto_publish_if_new(day_dir, rep);
            } else {
                let label = match_name(rep);
                self.postmatch_session = Some(SessionEntry {
                    path: day_dir.clone(),
                    label,
                    kind: "Match".into(),
                    prematch: None,
                    postmatch: Some(rep.clone()),
                    ended_unix: Some(now_unix()),
                    report_file: None,
                });
                self.auto_publish_if_new(day_dir, rep);
            }
        } else {
            self.prematch_session = recent.prematch;
        }

        if let Some(pending) = &self.pending_practice_match {
            let sync_delivered = live.report_seq != pending.baseline_report_seq
                && live_report
                    .as_ref()
                    .is_some_and(|(_, r)| r.kind == "postmatch");
            let timed_out = pending.ended_at.elapsed() >= Duration::from_secs(30);
            let sync_gave_note = live.postmatch_note.is_some()
                && !live.match_pending
                && pending.ended_at.elapsed() >= Duration::from_secs(2);
            if sync_delivered {
                let latency_ms = pending.ended_at.elapsed().as_millis() as u64;
                let verdict = live_report.as_ref().map(|(_, r)| r.verdict.as_str());
                crate::diagnostics::record(
                    "practice_match_ready",
                    serde_json::json!({
                        "mode": pending.mode,
                        "latency_ms": latency_ms,
                        "verdict": verdict,
                    }),
                );
                self.pending_practice_match = None;
                self.view = View::Robot;
                self.robot_sub = RobotSubView::Overview;
            } else if timed_out || sync_gave_note {
                self.pending_practice_match = None;
            }
        }

        let current_sig = prematch_sig(self.prematch_session.as_ref());
        if let Some(pending) = &self.pending_prematch {
            let sync_delivered = live.report_seq != pending.baseline_report_seq
                && live_report
                    .as_ref()
                    .is_some_and(|(_, r)| r.kind == "prematch");
            let scan_delivered = current_sig.is_some() && current_sig != pending.baseline_sig;
            let timed_out = pending.ended_at.elapsed() >= Duration::from_secs(30);
            let sync_gave_note = live.prematch_note.is_some()
                && live.analyzing_utility_mode.is_none()
                && pending.ended_at.elapsed() >= Duration::from_secs(2);
            if sync_delivered || scan_delivered {
                let latency_ms = pending.ended_at.elapsed().as_millis() as u64;
                let verdict = self
                    .prematch_session
                    .as_ref()
                    .and_then(|s| s.prematch.as_ref())
                    .map(|r| r.verdict.as_str());
                crate::diagnostics::record(
                    "prematch_ready",
                    serde_json::json!({
                        "mode": pending.mode,
                        "latency_ms": latency_ms,
                        "verdict": verdict,
                    }),
                );
                self.pending_prematch = None;
                self.prematch_updated_at = Some(Instant::now());
                self.view = View::Prematch;
            } else if timed_out || sync_gave_note {
                self.pending_prematch = None;
            }
        } else if live_prematch_arrived
            || (self.last_prematch_sig.is_some()
                && current_sig.is_some()
                && current_sig != self.last_prematch_sig)
        {
            self.prematch_updated_at = Some(Instant::now());
        }
        self.last_prematch_sig = current_sig;

        // Suggest the next Match number for the Checklist once an FMS Match has run.
        if self.checklist_match_input.trim().is_empty() {
            if let Some(num) = self
                .postmatch_session
                .as_ref()
                .and_then(|s| s.postmatch.as_ref())
                .filter(|r| !r.is_practice_match())
                .and_then(|r| r.match_number.as_deref())
            {
                if let Some(next) = next_match_label(num) {
                    self.checklist_match_input = next;
                }
            }
        }

        self.reload_checklist();
        self.silences = silence::active();
        self.baselines = baseline::load();
        self.last_scan = Instant::now();
    }

    fn pick_deploy(&mut self) {
        if let Some(path) = rfd::FileDialog::new()
            .set_title("Use Rules from another Deploy Directory (e.g. a past ruleset)")
            .pick_folder()
        {
            self.settings.deploy_directory = Some(path);
            settings::save(&self.settings);
            self.postmatch_session = None;
            self.watch.last_rules_check = Instant::now() - Duration::from_secs(10);
            self.refresh();
        }
    }

    fn use_robot_deploy(&mut self) {
        self.settings.deploy_directory = None;
        settings::save(&self.settings);
        self.postmatch_session = None;
        self.watch.last_rules_check = Instant::now() - Duration::from_secs(10);
        self.refresh();
    }

    fn pick_day_folder(&mut self) {
        let mut dialog = rfd::FileDialog::new().set_title("Open a Day folder");
        // Start beside the open Day so its siblings are one click away.
        let start = self
            .settings
            .opened_folder
            .as_ref()
            .and_then(|d| d.parent().map(Path::to_path_buf))
            .or_else(|| self.settings.season_directory.clone())
            .filter(|d| d.is_dir());
        if let Some(dir) = start {
            dialog = dialog.set_directory(dir);
        }
        if let Some(path) = dialog.pick_folder() {
            if !report::is_day_folder(&path) {
                self.error_banner = Some(format!(
                    "{} is not a Day folder (pick a dated folder like 2026-04-10).",
                    path.display()
                ));
                return;
            }
            self.settings.opened_folder = Some(path);
            self.day_loaded = None;
            self.history_match_selected = None;
            self.history_prematch_selected = None;
            self.view = View::History;
            self.history_sub = HistorySubView::Matches;
            settings::save(&self.settings);
            self.refresh();
        }
    }

    fn build_ascope_context(&self, req: &AscopeRequest) -> advantagescope::LaunchContext {
        let label = req
            .report
            .as_ref()
            .map(match_name)
            .unwrap_or_else(|| req.session.label.clone());
        match (&req.report, &req.failure) {
            (Some(rep), Some(failure)) => advantagescope::resolve_failure_context(
                &req.session,
                rep,
                failure,
                label,
                self.deploy().as_deref(),
            ),
            _ => advantagescope::resolve_session_context(
                &req.session,
                req.report.as_ref(),
                label,
            ),
        }
    }

    fn handle(&mut self, ctx: &egui::Context, action: BodyAction) {
        if let Some(pinned) = action.wiring {
            self.wiring.pinned = Some(pinned);
            self.wiring.source = wiring_view::Source::Report;
            self.view = View::Robot;
            self.robot_sub = RobotSubView::Wiring;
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
        if let Some(entry) = action.open {
            if self.settings.opened_folder.is_some() {
                self.close_opened_folder();
            }
            self.history_match_selected = Some(entry);
            self.view = View::History;
            self.history_sub = HistorySubView::Matches;
        }
        if let Some(entry) = action.open_in_day {
            self.history_match_selected = Some(entry);
            self.view = View::History;
            self.history_sub = HistorySubView::Matches;
        }
        if action.pick_folder {
            self.pick_day_folder();
        }
        if action.close_folder {
            self.close_opened_folder();
        }
        if action.game_piece_loaded {
            self.game_piece_sent = true;
            let host = sync::default_robot_host();
            let live = Arc::clone(&self.live);
            std::thread::spawn(move || {
                if let Err(err) = nt::publish_game_piece_loaded_blocking(&host) {
                    eprintln!("game piece: {err}");
                    if let Ok(mut st) = live.lock() {
                        st.phase = format!("Couldn't tell the robot: {err}");
                    }
                }
            });
        }
        if let Some(req) = action.copy_advantagescope {
            let launch_ctx = self.build_ascope_context(&req);
            ctx.copy_text(advantagescope::format_clipboard_summary(&launch_ctx));
            let note = advantagescope::short_clipboard_note(&launch_ctx);
            if let Ok(mut st) = self.ascope.lock() {
                st.feedback = Some((Instant::now(), AscopeFeedback::Info(format!("Copied — {note}"))));
            }
        }
        if let Some(req) = action.open_advantagescope {
            let launch_ctx = self.build_ascope_context(&req);
            let clip_note = if req.failure.is_some() {
                ctx.copy_text(advantagescope::format_clipboard_summary(&launch_ctx));
                Some(advantagescope::short_clipboard_note(&launch_ctx))
            } else {
                None
            };
            let Some(log_path) = launch_ctx.log_path else {
                let mut msg = "No log file found in this Day folder for that Report.".to_string();
                if let Some(note) = clip_note {
                    msg.push_str(&format!(" ({note}.)"));
                }
                if let Ok(mut st) = self.ascope.lock() {
                    st.feedback = Some((Instant::now(), AscopeFeedback::Error(msg)));
                }
                return;
            };
            if let Ok(mut st) = self.ascope.lock() {
                st.launching = true;
                st.feedback = None;
            }
            let ascope = Arc::clone(&self.ascope);
            let repaint_ctx = ctx.clone();
            std::thread::spawn(move || {
                let feedback = match advantagescope::open_log(&log_path) {
                    Ok(outcome) => {
                        let name = outcome
                            .opened_path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| outcome.opened_path.display().to_string());
                        let mut msg = if outcome.converted_from_hoot {
                            format!("Opened {name} (converted from .hoot) in AdvantageScope")
                        } else {
                            format!("Opened {name} in AdvantageScope")
                        };
                        if let Some(note) = clip_note {
                            msg.push_str(&format!(" · {note}"));
                        }
                        AscopeFeedback::Info(msg)
                    }
                    Err(OpenError::NotInstalled {
                        log_path, message, ..
                    }) => AscopeFeedback::NotInstalled { message, log_path },
                    Err(err) => AscopeFeedback::Error(err.to_string()),
                };
                if let Ok(mut st) = ascope.lock() {
                    st.launching = false;
                    st.feedback = Some((Instant::now(), feedback));
                }
                repaint_ctx.request_repaint();
            });
        }
        if let Some((rep, note)) = action.accept_baseline_all {
            match baseline::accept_from_report(&rep, None, Some(&note)) {
                Ok(n) if n > 0 => {
                    self.baselines = baseline::load();
                    let label = if n == 1 {
                        "Accepted baseline for 1 check.".to_string()
                    } else {
                        format!("Accepted baselines for {n} checks.")
                    };
                    self.baseline_feedback = Some((Instant::now(), label));
                    self.baseline_note_input.clear();
                    crate::diagnostics::record(
                        "baseline_accepted",
                        serde_json::json!({
                            "scope": "all",
                            "count": n,
                            "utility_mode": rep.utility_mode,
                        }),
                    );
                }
                Ok(_) => {}
                Err(err) => self.error_banner = Some(format!("baseline: {err}")),
            }
        }
        if let Some((rep, rule_id, note)) = action.accept_baseline_rule {
            match baseline::accept_from_report(&rep, Some(&rule_id), Some(&note)) {
                Ok(n) if n > 0 => {
                    self.baselines = baseline::load();
                    self.baseline_feedback = Some((Instant::now(), "Baseline updated.".into()));
                    self.baseline_note_input.clear();
                    crate::diagnostics::record(
                        "baseline_accepted",
                        serde_json::json!({
                            "scope": "rule",
                            "rule_id": rule_id,
                            "utility_mode": rep.utility_mode,
                        }),
                    );
                }
                Ok(_) => {}
                Err(err) => self.error_banner = Some(format!("baseline: {err}")),
            }
        }
        if let Some(rule_id) = action.clear_baseline_rule {
            match baseline::remove_rule(&rule_id) {
                Ok(true) => {
                    self.baselines = baseline::load();
                    self.baseline_feedback = Some((Instant::now(), "Baseline cleared.".into()));
                    crate::diagnostics::record(
                        "baseline_cleared",
                        serde_json::json!({ "rule_id": rule_id }),
                    );
                }
                Ok(false) => {}
                Err(err) => self.error_banner = Some(format!("baseline: {err}")),
            }
        }
        if let Some(key) = action.toggle_deploy_diff {
            self.inline_diff.toggle(key);
        }
        if let Some(flag) = action.toggle_since_deploy {
            self.postmatch_since_deploy = flag;
        }
    }

    /// Name the shown Match in the taskbar / Alt+Tab title.
    fn sync_window_title(&mut self, ctx: &egui::Context) {
        let base = if settings::is_sandboxed() {
            "Penguin Quality — Match Simulator sandbox"
        } else {
            "Penguin Quality"
        };
        let shown = match self.view {
            View::Robot if self.robot_sub == RobotSubView::Overview => self
                .postmatch_session
                .as_ref()
                .and_then(|s| s.postmatch.as_ref()),
            View::History if self.history_sub == HistorySubView::Matches => self
                .history_match_selected
                .as_ref()
                .and_then(|s| s.postmatch.as_ref()),
            _ => None,
        };
        let title = match shown {
            Some(r) => format!("{} — {base}", match_name(r)),
            None => base.to_string(),
        };
        if title != self.window_title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.window_title = title;
        }
    }

    /// Why a ready update can't apply now. `asked`: the crew pressed "Restart to update", so
    /// recent input doesn't count.
    fn update_hold(&self, asked: bool) -> Option<update::Hold> {
        let live = &self.shown;
        let practice_busy = self.effective_practice_match_mode(live).is_some()
            || self.pending_practice_match.is_some();
        update::hold_reason(&update::Moment {
            fms_attached: live.fms_attached,
            match_pending: live.match_pending || practice_busy,
            utility_mode: self.effective_utility_mode(live).is_some()
                || self.effective_analyzing_mode(live).is_some(),
            syncing: live.phase.starts_with("Syncing")
                || live.phase.starts_with("Analyzing")
                || live.cloud.state == sync::CloudState::BackingUp,
            event_day: update::is_event_day(),
            idle: if asked {
                Duration::MAX
            } else {
                self.last_input.elapsed()
            },
            at_launch: self.staged_at_launch,
        })
    }

    /// A verified update is waiting and nothing holds it: swap it in and close, so `main`
    /// starts the new build.
    fn maybe_apply_update(&mut self, ctx: &egui::Context, asked: bool) {
        let Ok(mut st) = self.update.lock() else {
            return;
        };
        if st.restarting {
            return;
        }
        let request = st.ready.is_some() && !st.checking && self.update_hold(asked).is_none();
        {
            let Ok(mut live) = self.live.lock() else {
                return;
            };
            live.update_requested = request;
            if !request || !live.update_paused {
                return;
            }
        }
        match update::swap_in() {
            Ok(swap) => {
                update::request_restart(swap);
                st.restarting = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            Err(e) => {
                if let Ok(mut live) = self.live.lock() {
                    live.update_requested = false;
                }
                st.ready = None;
                st.last_error = Some(format!("Couldn't install the update: {e}"));
            }
        }
    }

    fn close_opened_folder(&mut self) {
        self.settings.opened_folder = None;
        self.day_loaded = None;
        self.day_list.clear();
        self.day_prematch_list.clear();
        self.day_archived_deploys.clear();
        self.history_match_selected = None;
        self.history_prematch_selected = None;
        settings::save(&self.settings);
        self.refresh();
    }
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn same_entry(a: &SessionEntry, b: &SessionEntry) -> bool {
    a.path == b.path && a.label == b.label && a.kind == b.kind
}

fn prematch_sig(session: Option<&SessionEntry>) -> Option<String> {
    let s = session?;
    let r = s.prematch.as_ref().or_else(|| s.latest_report())?;
    let first_failure = r.failures.first().map(|f| f.detail.as_str()).unwrap_or("");
    Some(format!(
        "{}|{:?}|{}|{:?}|{}|{}|{}",
        s.path.display(),
        r.utility_mode,
        r.verdict,
        s.ended_unix,
        r.failures.len(),
        r.measurements.len(),
        first_failure
    ))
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

struct WatchPanel {
    _alive: Arc<()>,
    clear_handle: crate::live_watch::ClearHandle,
    cleared_gen: u64,
    updates: std::sync::mpsc::Receiver<(u64, crate::live_watch::Snapshot)>,
    current: crate::live_watch::Snapshot,
    toast: Option<(Instant, String)>,
    rules_sig: String,
    last_rules_check: Instant,
}

fn live_rules_signature(deploy: Option<&Path>, diag: bool) -> String {
    let rules_meta = deploy
        .and_then(report::rules_path_in_deploy)
        .or_else(|| report::rules_path_in_deploy(&settings::robot_deploy_cache_dir()))
        .map(|p| {
            let mtime = std::fs::metadata(&p)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let len = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
            format!("{}|{mtime}|{len}", p.display())
        })
        .unwrap_or_else(|| "builtin".into());
    let deploy_s = deploy
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    format!("{rules_meta}|{deploy_s}|{diag}")
}

fn unsilenced_live_failures<'a>(
    snap: &'a crate::live_watch::Snapshot,
    silences: &[Silence],
) -> Vec<&'a crate::live_watch::LiveFailure> {
    snap.failure_items
        .iter()
        .filter(|f| !silences.iter().any(|s| s.rule_id == f.rule_id))
        .collect()
}

fn unsilenced_failure_lines(snap: &crate::live_watch::Snapshot, silences: &[Silence]) -> Vec<String> {
    if !snap.failure_items.is_empty() {
        unsilenced_live_failures(snap, silences)
            .into_iter()
            .map(|f| f.display_line())
            .collect()
    } else {
        snap.failures.clone()
    }
}

impl WatchPanel {
    fn new(ctx: egui::Context) -> Self {
        let deploy = settings::resolve_deploy_dir(None);
        Self::with_deploy(ctx, deploy.as_deref())
    }

    fn with_deploy(ctx: egui::Context, deploy: Option<&Path>) -> Self {
        let (tx, updates) = std::sync::mpsc::channel();
        let alive = Arc::new(());
        let owner = Arc::downgrade(&alive);
        let clear_handle = crate::live_watch::ClearHandle::default();
        let worker_clear = clear_handle.clone();
        let host = sync::default_robot_host();
        let diag_enabled = settings::load().live_watch_diag || settings::is_sandboxed();
        let diag_port = if diag_enabled {
            crate::phoenix::DIAG_PORT
        } else {
            0
        };
        let rules_cfg = report::load_deploy_or_builtin(deploy)
            .map(|(rs, _, _)| crate::live_watch::LiveRulesConfig::from_ruleset(&rs))
            .unwrap_or_else(|_| crate::live_watch::LiveRulesConfig::builtin());
        let initial_snap = crate::live_watch::Snapshot {
            using_builtin_rules: rules_cfg.using_builtin_rules,
            checks: rules_cfg
                .rules
                .iter()
                .map(|r| crate::live_watch::LiveCheck {
                    rule_id: r.id.clone(),
                    title: r.title.clone(),
                    note: r.note.clone(),
                    observed: false,
                    failures: Vec::new(),
                })
                .collect(),
            ..Default::default()
        };
        let rules_sig = live_rules_signature(deploy, diag_enabled);
        std::thread::spawn(move || {
            let mut last = crate::live_watch::Snapshot::default();
            let mut last_gen = 0u64;
            let mut led: Option<tokio::task::JoinHandle<()>> = None;
            crate::live_watch::watch_with_rules(
                &host,
                diag_port,
                rules_cfg,
                worker_clear,
                |gen, state| {
                    if owner.upgrade().is_none() {
                        return false;
                    }
                    if gen != last_gen || *state != last {
                        let active_silences = silence::active();
                        let active_lines = unsilenced_failure_lines(state, &active_silences);
                        let prev_lines = unsilenced_failure_lines(&last, &active_silences);
                        if !state.connected || state.fms != Some(false) || active_lines.is_empty() {
                            if let Some(task) = led.take() {
                                task.abort();
                            }
                        }
                        if state.connected
                            && state.fms == Some(false)
                            && active_lines.len() > prev_lines.len()
                            && settings::load().live_watch_led
                        {
                            let payload = nt::VerdictPayload {
                                verdict: "red".into(),
                                kind: "live".into(),
                                label: "Live Watch".into(),
                                failure_count: active_lines.len() as i64,
                                failure_summary: active_lines.join("; "),
                            };
                            let address = host.clone();
                            let active = owner.clone();
                            if let Some(task) = led.take() {
                                task.abort();
                            }
                            led = Some(tokio::spawn(async move {
                                if nt::read_robot_state(&address, crate::report::UTILITY_MODE_FIELD)
                                    .await
                                    .fms
                                    == nt::FmsState::Clear
                                    && active.upgrade().is_some()
                                {
                                    let _ = nt::publish_verdict(&address, &payload).await;
                                }
                            }));
                        }
                        last_gen = gen;
                        last = state.clone();
                        if tx.send((gen, last.clone())).is_err() {
                            return false;
                        }
                        ctx.request_repaint();
                    }
                    true
                },
            );
        });
        Self {
            _alive: alive,
            clear_handle,
            cleared_gen: 0,
            updates,
            current: initial_snap,
            toast: None,
            rules_sig,
            last_rules_check: Instant::now(),
        }
    }

    fn maybe_reload(&mut self, ctx: &egui::Context, deploy: Option<&Path>, diag_enabled: bool) {
        if self.last_rules_check.elapsed() < Duration::from_secs(2) {
            return;
        }
        self.last_rules_check = Instant::now();
        let next_sig = live_rules_signature(deploy, diag_enabled);
        if next_sig != self.rules_sig {
            *self = Self::with_deploy(ctx.clone(), deploy);
        }
    }

    fn clear(&mut self) {
        self.cleared_gen = self.clear_handle.request();
        self.current.failures.clear();
        self.current.failure_items.clear();
        for c in &mut self.current.checks {
            c.failures.clear();
        }
        self.toast = None;
    }

    fn poll(&mut self, silences: &[Silence]) {
        while let Ok((gen, next)) = self.updates.try_recv() {
            if gen < self.cleared_gen {
                continue;
            }
            let prev_active = unsilenced_failure_lines(&self.current, silences);
            let next_active = unsilenced_failure_lines(&next, silences);
            if next.fms != self.current.fms || next_active.is_empty() {
                self.toast = None;
            }
            let count = prev_active.len();
            if next_active.len() > count {
                let new_text = next_active[count..].join("\n");
                crate::diagnostics::record(
                    "live_watch_fail",
                    serde_json::json!({ "fms": next.fms, "failures": &next_active[count..] }),
                );
                self.toast = Some((Instant::now(), new_text));
                #[cfg(windows)]
                {
                    #[link(name = "user32")]
                    extern "system" {
                        fn MessageBeep(kind: u32) -> i32;
                    }
                    // MB_ICONHAND uses the user's configured critical-stop sound.
                    unsafe {
                        MessageBeep(0x10);
                    }
                }
            }
            self.current = next;
        }
    }

    /// Floating failure toast in the corner, shown on any tab. Returns true if clicked.
    fn show_toast(&mut self, ctx: &egui::Context) -> bool {
        let mut clicked = false;
        let expired = self
            .toast
            .as_ref()
            .is_some_and(|(when, _)| when.elapsed() >= Duration::from_secs(8));
        if expired {
            self.toast = None;
        }
        if let Some((_, text)) = &self.toast {
            let resp = egui::Area::new("watch-toast".into())
                .order(egui::Order::Foreground)
                .anchor(egui::Align2::RIGHT_BOTTOM, [-20., -42.])
                .show(ctx, |ui| {
                    let frame = Frame::NONE
                        .fill(RED_BG)
                        .corner_radius(12)
                        .stroke(Stroke::new(1.0_f32, RED))
                        .inner_margin(Margin::symmetric(16, 12))
                        .show(ui, |ui| {
                            ui.set_max_width(400.);
                            ui.label(
                                RichText::new("Live Watch · FAIL")
                                    .color(RED)
                                    .size(14.0)
                                    .strong(),
                            );
                            ui.add_space(4.0);
                            ui.label(RichText::new(text).color(TEXT).size(14.0));
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new("Click to open Live Watch")
                                    .color(MUTED)
                                    .size(12.0),
                            );
                        });
                    ui.interact(
                        frame.response.rect,
                        ui.id().with("watch-toast-click"),
                        Sense::click(),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                });
            if resp.inner.clicked() {
                clicked = true;
                self.toast = None;
            }
        }
        clicked
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if !self.sync_started {
            self.start_sync(ctx.clone());
        }
        if ctx.input(|i| !i.events.is_empty() || i.pointer.is_moving()) {
            self.staged_at_launch = false;
            self.last_input = Instant::now();
        }
        self.watch.poll(&self.silences);
        let deploy_now = self.deploy();
        let diag_now = self.settings.live_watch_diag || settings::is_sandboxed();
        self.watch
            .maybe_reload(ctx, deploy_now.as_deref(), diag_now);
        if self.last_scan.elapsed() > Duration::from_millis(600) || self.live_moved() {
            self.refresh();
            self.maybe_apply_update(ctx, false);
        }
        update::mark_started(self.opened_at.elapsed());
        ctx.request_repaint_after(Duration::from_millis(300));
        resize_edges(ctx);
        self.sync_window_title(ctx);

        if self.setup.is_some() {
            if setup_wizard::show(ctx, self) {
                self.setup = None;
            }
            return;
        }

        let mut status_pill_rect = None;
        egui::TopBottomPanel::top("top")
            .frame(
                Frame::NONE
                    .fill(PANEL)
                    .inner_margin(Margin {
                        left: 24,
                        right: 0,
                        top: 0,
                        bottom: 0,
                    })
                    .stroke(Stroke::new(1.0_f32, LINE)),
            )
            .show(ctx, |ui| {
                status_pill_rect = header(ui, self);
            });

        egui::TopBottomPanel::bottom("bottom")
            .frame(
                Frame::NONE
                    .fill(PANEL)
                    .inner_margin(Margin::symmetric(24, 6))
                    .stroke(Stroke::new(1.0_f32, LINE)),
            )
            .show(ctx, |ui| footer(ui, self));

        egui::CentralPanel::default()
            .frame(Frame::NONE.fill(BG).inner_margin(Margin::same(24)))
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| match self.view {
                        View::Robot => robot_view(ui, self),
                        View::Prematch => prematch_view(ui, self),
                        View::History => history_view(ui, self),
                        View::Settings => settings_page::settings_view(ui, self),
                    });
            });

        if self.status_popover_open {
            if let Some(pill_rect) = status_pill_rect {
                show_status_popover(ctx, self, pill_rect);
            }
        }

        if self.watch.show_toast(ctx) {
            self.view = View::Robot;
            self.robot_sub = RobotSubView::LiveWatch;
        }
    }
}

// --- header and footer ------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct PrimaryStatus {
    kind: StatusKind,
    label: String,
    text_color: Color32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StatusKind {
    Dot(Color32),
    Pulse(Color32),
    Spin,
}

#[allow(clippy::too_many_arguments)]
fn primary_status(
    live: &LiveStatus,
    robot_up: bool,
    active_practice: Option<&str>,
    practice_loading: bool,
    active_utility: Option<&str>,
    analyzing_utility: Option<&str>,
    watch_fail_count: usize,
) -> PrimaryStatus {
    if live.phase == "In Match (FMS)" {
        return PrimaryStatus {
            kind: StatusKind::Pulse(ICE),
            label: "In Match (FMS)".into(),
            text_color: Color32::from_rgb(255, 246, 184),
        };
    }
    if active_practice.is_some() {
        return PrimaryStatus {
            kind: StatusKind::Pulse(ICE),
            label: "In Practice Match".into(),
            text_color: Color32::from_rgb(255, 246, 184),
        };
    }
    if let Some(mode) = active_utility {
        return PrimaryStatus {
            kind: StatusKind::Pulse(ICE),
            label: format!("Running {mode}"),
            text_color: Color32::from_rgb(255, 246, 184),
        };
    }
    if let Some(mode) = analyzing_utility {
        return PrimaryStatus {
            kind: StatusKind::Spin,
            label: format!("Checking {mode}"),
            text_color: TEXT,
        };
    }
    if practice_loading {
        return PrimaryStatus {
            kind: StatusKind::Spin,
            label: "Checking Practice Match".into(),
            text_color: TEXT,
        };
    }
    if live.phase.starts_with("Syncing") || live.phase.starts_with("Analyzing") {
        return PrimaryStatus {
            kind: StatusKind::Spin,
            label: "Syncing logs".into(),
            text_color: TEXT,
        };
    }
    // Only surface backup errors when an enabled backup actually failed.
    // Unconfigured cloud backup (DriveMissing / Off) stays calm and neutral.
    if live.cloud.state == sync::CloudState::Failed {
        return PrimaryStatus {
            kind: StatusKind::Dot(RED),
            label: "Backup failed".into(),
            text_color: Color32::from_rgb(255, 180, 182),
        };
    }
    if robot_up && watch_fail_count > 0 {
        return PrimaryStatus {
            kind: StatusKind::Dot(RED),
            label: if watch_fail_count == 1 {
                "Live Watch · 1 problem".into()
            } else {
                format!("Live Watch · {watch_fail_count} problems")
            },
            text_color: Color32::from_rgb(255, 180, 182),
        };
    }
    if robot_up {
        return PrimaryStatus {
            kind: StatusKind::Dot(GREEN),
            label: "Robot connected".into(),
            text_color: TEXT,
        };
    }
    PrimaryStatus {
        kind: StatusKind::Dot(DIM),
        label: "Robot offline".into(),
        text_color: MUTED,
    }
}

fn header(ui: &mut Ui, app: &mut App) -> Option<Rect> {
    let live = app.shown.clone();
    let wiring_bad = app
        .postmatch_session
        .as_ref()
        .and_then(|s| s.latest_report())
        .and_then(|r| r.wiring.as_ref())
        .is_some_and(|d| !d.is_clean());
    let mut pill_rect = None;

    let width = ui.available_width();
    ui.allocate_ui_with_layout(
        Vec2::new(width, 60.0),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.set_min_height(60.0);
            let row = ui.max_rect();
            // Empty header space moves the window; double-click maximizes. Registered first so
            // the tabs and buttons drawn on top of it still get their clicks.
            let bar = ui.interact(row, ui.id().with("title-bar"), Sense::click_and_drag());
            if bar.double_clicked() {
                let max = ui.ctx().input(|i| i.viewport().maximized.unwrap_or(false));
                ui.ctx()
                    .send_viewport_cmd(egui::ViewportCommand::Maximized(!max));
            } else if bar.drag_started_by(egui::PointerButton::Primary) {
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
            }
            ui.add(egui::Image::from_texture(egui::load::SizedTexture::new(
                app.logo.id(),
                Vec2::splat(28.0),
            )));
            ui.label(
                RichText::new("Penguin Quality")
                    .color(TEXT)
                    .size(17.0)
                    .strong(),
            );
            if settings::is_sandboxed() {
                badge(ui, "Simulator sandbox", ICE, Color32::from_rgb(42, 35, 0));
            }
            ui.add_space(20.0);

            let watch_fails = unsilenced_failure_lines(&app.watch.current, &app.silences);
            let watch_bad = !watch_fails.is_empty();
            let active_practice = app.effective_practice_match_mode(&live);
            let practice_loading = app.pending_practice_match.is_some()
                || (live.match_pending && live.phase == "Syncing Practice Match…");
            let postmatch_busy = live.match_pending
                || active_practice.is_some()
                || app.pending_practice_match.is_some();
            let active_utility = app.effective_utility_mode(&live);
            let analyzing_utility = app.effective_analyzing_mode(&live);
            let prematch_busy = active_utility.is_some() || analyzing_utility.is_some();

            for (v, label) in [
                (View::Robot, "Robot"),
                (View::Prematch, "Prematch"),
                (View::History, "History"),
            ] {
                let active = app.view == v;
                let resp = ui
                    .add(
                        egui::Button::new(
                            RichText::new(label)
                                .size(15.0)
                                .color(if active { TEXT } else { MUTED })
                                .strong(),
                        )
                        .frame(false)
                        .min_size(Vec2::new(0.0, 40.0)),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                let tab_dot = match v {
                    View::Robot if postmatch_busy => Some(ICE),
                    View::Robot if watch_bad || wiring_bad => Some(RED),
                    View::Prematch if prematch_busy => Some(ICE),
                    _ => None,
                };
                if let Some(dot_color) = tab_dot {
                    ui.painter().circle_filled(
                        resp.rect.right_center() + Vec2::new(6.0, 0.0),
                        4.0,
                        dot_color,
                    );
                    ui.add_space(8.0);
                }
                if active {
                    let bar = Rect::from_min_max(
                        Pos2::new(resp.rect.left() - 6.0, row.bottom() - 3.0),
                        Pos2::new(resp.rect.right() + 6.0, row.bottom()),
                    );
                    ui.painter().rect_filled(bar, 0.0, ICE);
                }
                if resp.clicked() {
                    if app.view == v && v == View::Robot {
                        app.robot_sub = RobotSubView::Overview;
                    } else if app.view != v {
                        app.view = v;
                        if v == View::Robot {
                            app.robot_sub = RobotSubView::Overview;
                        }
                        crate::diagnostics::record("tab_view", serde_json::json!({ "tab": label }));
                    }
                }
                ui.add_space(12.0);
            }

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if !cfg!(target_os = "macos") {
                    ui.scope(window_buttons);
                    ui.add_space(10.0);
                } else {
                    ui.add_space(16.0);
                }

                // Settings gear icon button.
                let settings_active = app.view == View::Settings;
                let update_ready = app.update.lock().ok().and_then(|st| st.ready.clone());
                let (gear_rect, gear_resp) =
                    ui.allocate_exact_size(Vec2::new(36.0, 36.0), Sense::click());
                if settings_active {
                    ui.painter()
                        .rect_filled(gear_rect, 8.0, Color32::from_rgb(35, 40, 49));
                    let bar = Rect::from_min_max(
                        Pos2::new(gear_rect.left() + 4.0, row.bottom() - 3.0),
                        Pos2::new(gear_rect.right() - 4.0, row.bottom()),
                    );
                    ui.painter().rect_filled(bar, 0.0, ICE);
                } else if gear_resp.hovered() {
                    ui.painter()
                        .rect_filled(gear_rect, 8.0, Color32::from_rgb(28, 32, 40));
                }
                paint_gear_icon(
                    ui.painter(),
                    gear_rect.center(),
                    7.5,
                    if settings_active || gear_resp.hovered() {
                        TEXT
                    } else {
                        MUTED
                    },
                );
                if update_ready.is_some() {
                    ui.painter().circle_filled(
                        Pos2::new(gear_rect.right() - 7.0, gear_rect.top() + 8.0),
                        3.5,
                        ICE,
                    );
                }
                let gear_tip = match &update_ready {
                    Some(v) => format!("Settings · Update {v} ready"),
                    None => "Settings".to_string(),
                };
                let gear_resp = gear_resp
                    .on_hover_text(gear_tip)
                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                if gear_resp.clicked() {
                    app.status_popover_open = false;
                    if app.view != View::Settings {
                        app.view = View::Settings;
                        crate::diagnostics::record(
                            "tab_view",
                            serde_json::json!({ "tab": "Settings" }),
                        );
                    }
                }

                ui.add_space(10.0);

                // Calmer unified status pill (click to open details popover).
                let robot_up = live.phase != "Waiting for robot" || app.watch.current.connected;
                let mut live_with_cloud = live.clone();
                live_with_cloud.cloud = app.live().cloud;
                let summary = primary_status(
                    &live_with_cloud,
                    robot_up,
                    active_practice.as_deref(),
                    practice_loading,
                    active_utility.as_deref(),
                    analyzing_utility.as_deref(),
                    watch_fails.len(),
                );
                let resp = status_pill_button(ui, &summary, app.status_popover_open);
                pill_rect = Some(resp.rect);
                if resp.clicked() {
                    app.status_popover_open = !app.status_popover_open;
                }
            });
        },
    );
    pill_rect
}

fn status_pill_button(ui: &mut Ui, st: &PrimaryStatus, open: bool) -> Response {
    let galley = ui
        .painter()
        .layout_no_wrap(st.label.clone(), FontId::proportional(13.5), st.text_color);
    let size = Vec2::new(galley.size().x + 48.0, 32.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let p = ui.painter();
    let bg = if open {
        Color32::from_rgb(33, 38, 46)
    } else if resp.hovered() {
        Color32::from_rgb(27, 31, 38)
    } else {
        WELL
    };
    let edge = if open { EDGE } else { LINE };
    p.rect(
        rect,
        16.0,
        bg,
        Stroke::new(1.0_f32, edge),
        StrokeKind::Inside,
    );
    let dot_center = Pos2::new(rect.left() + 14.0, rect.center().y);
    match st.kind {
        StatusKind::Dot(c) => {
            p.circle_filled(dot_center, 4.0, c);
        }
        StatusKind::Pulse(c) => {
            let t = ui.input(|i| i.time);
            ui.ctx().request_repaint_after(Duration::from_millis(50));
            let a = 0.45 + 0.55 * (0.5 + 0.5 * (t * 4.0).sin());
            p.circle_filled(dot_center, 4.5, c.gamma_multiply(a as f32));
        }
        StatusKind::Spin => {
            let t = ui.input(|i| i.time) as f32;
            ui.ctx().request_repaint_after(Duration::from_millis(40));
            let r = 5.0;
            let start = t * 5.0;
            let segs = 10;
            let pts: Vec<Pos2> = (0..=segs)
                .map(|k| {
                    let a = start + (k as f32 / segs as f32) * std::f32::consts::PI * 1.4;
                    dot_center + Vec2::new(a.cos() * r, a.sin() * r)
                })
                .collect();
            p.add(egui::Shape::line(pts, Stroke::new(1.8_f32, ICE)));
        }
    }
    p.galley(
        Pos2::new(rect.left() + 26.0, rect.center().y - galley.size().y / 2.0),
        galley,
        st.text_color,
    );
    // Small caret indicating expandable popover.
    let cx = rect.right() - 12.0;
    let cy = rect.center().y + 1.0;
    let caret = vec![
        Pos2::new(cx - 3.5, cy - 2.0),
        Pos2::new(cx + 3.5, cy - 2.0),
        Pos2::new(cx, cy + 2.5),
    ];
    p.add(egui::Shape::convex_polygon(caret, DIM, Stroke::NONE));
    resp.on_hover_text("Robot, logs, backup, and LED status")
        .on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn show_status_popover(ctx: &egui::Context, app: &mut App, pill_rect: Rect) {
    if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
        app.status_popover_open = false;
        return;
    }
    let live = app.shown.clone();
    let cloud = app.live().cloud;
    let (cloud_text, cloud_color) = settings_page::cloud_summary(&cloud);
    let robot_up = live.phase != "Waiting for robot" || app.watch.current.connected;
    let active_practice = app.effective_practice_match_mode(&live);
    let active_utility = app.effective_utility_mode(&live);
    let analyzing_utility = app.effective_analyzing_mode(&live);
    let practice_loading = app.pending_practice_match.is_some()
        || (live.match_pending && live.phase == "Syncing Practice Match…");
    let update_ready = app.update.lock().ok().and_then(|st| st.ready.clone());

    let pop_w = 320.0;
    let screen = ctx.screen_rect();
    let x = (pill_rect.right() - pop_w)
        .min(screen.right() - pop_w - 12.0)
        .max(12.0);
    let y = pill_rect.bottom() + 8.0;

    let mut open_settings = false;
    let mut open_live = false;
    let area_resp = egui::Area::new("status-popover".into())
        .order(egui::Order::Foreground)
        .fixed_pos(Pos2::new(x, y))
        .show(ctx, |ui| {
            Frame::NONE
                .fill(CARD)
                .corner_radius(12)
                .stroke(Stroke::new(1.0_f32, EDGE))
                .inner_margin(Margin::symmetric(16, 14))
                .show(ui, |ui| {
                    ui.set_width(pop_w - 32.0);
                    ui.spacing_mut().item_spacing.y = 10.0;

                    // 1. Robot
                    let (r_status, r_text) = if live.phase == "In Match (FMS)" {
                        (Status::Pulse(ICE), "In Match (FMS)".to_string())
                    } else if active_practice.is_some() {
                        (Status::Pulse(ICE), "In Practice Match".to_string())
                    } else if robot_up {
                        (
                            Status::Dot(GREEN),
                            format!("Connected ({})", sync::default_robot_host()),
                        )
                    } else {
                        (
                            Status::Dot(DIM),
                            format!("Offline ({})", sync::default_robot_host()),
                        )
                    };
                    popover_status_row(ui, "Robot", r_status, &r_text, None);

                    // 2. Logs / Sync
                    let (l_status, l_text) = if let Some(mode) = &active_utility {
                        (Status::Pulse(ICE), format!("Running {mode}"))
                    } else if let Some(mode) = &analyzing_utility {
                        (Status::Spin, format!("Checking {mode}"))
                    } else if practice_loading {
                        (Status::Spin, "Checking Practice Match".to_string())
                    } else if live.phase.starts_with("Syncing")
                        || live.phase.starts_with("Analyzing")
                    {
                        (Status::Spin, "Syncing logs…".to_string())
                    } else if robot_up {
                        (Status::Dot(GREEN), "Up to date".to_string())
                    } else {
                        (Status::Dot(DIM), "Waiting for robot".to_string())
                    };
                    popover_status_row(ui, "Logs", l_status, &l_text, None);

                    // 3. Cloud backup (neutral when not configured; red only on real failure)
                    let c_status = if cloud.state == sync::CloudState::BackingUp {
                        Status::Spin
                    } else {
                        Status::Dot(cloud_color)
                    };
                    let c_link = matches!(
                        cloud.state,
                        sync::CloudState::DriveMissing | sync::CloudState::Failed
                    )
                    .then_some(if cloud.state == sync::CloudState::Failed {
                        "Fix"
                    } else {
                        "Set up"
                    });
                    if popover_status_row(ui, "Cloud backup", c_status, &cloud_text, c_link) {
                        open_settings = true;
                    }

                    // 4. Robot LEDs
                    let (led_text, led_color) = match live.last_led.as_deref() {
                        Some("GREEN") => ("PASS".to_string(), GREEN),
                        Some("RED") => ("FAIL".to_string(), RED),
                        Some("offline") => ("Couldn't send".to_string(), AMBER),
                        Some(other) => (other.to_string(), MUTED),
                        None => ("Waiting".to_string(), DIM),
                    };
                    popover_status_row(ui, "Robot LEDs", Status::Square(led_color), &led_text, None);

                    // Live Watch summary row if failing
                    let watch_fails = unsilenced_failure_lines(&app.watch.current, &app.silences);
                    if !watch_fails.is_empty() {
                        ui.separator();
                        let label = if watch_fails.len() == 1 {
                            "1 live problem".to_string()
                        } else {
                            format!("{} live problems", watch_fails.len())
                        };
                        if popover_status_row(
                            ui,
                            "Live Watch",
                            Status::Dot(RED),
                            &label,
                            Some("Open"),
                        ) {
                            open_live = true;
                        }
                    }

                    // Update row only when staged
                    if let Some(version) = &update_ready {
                        ui.separator();
                        let hold = app
                            .update_hold(false)
                            .map(|h| h.text())
                            .unwrap_or("Installing now");
                        if popover_status_row(
                            ui,
                            "Update",
                            Status::Dot(ICE),
                            &format!("{version} · {hold}"),
                            Some("Settings"),
                        ) {
                            open_settings = true;
                        }
                    }
                });
        });

    if open_settings {
        app.view = View::Settings;
        app.status_popover_open = false;
    } else if open_live {
        app.view = View::Robot;
        app.robot_sub = RobotSubView::LiveWatch;
        app.status_popover_open = false;
    } else if ctx.input(|i| i.pointer.any_pressed()) {
        if let Some(pos) = ctx.input(|i| i.pointer.interact_pos()) {
            if !area_resp.response.rect.contains(pos) && !pill_rect.contains(pos) {
                app.status_popover_open = false;
            }
        }
    }
}

fn popover_status_row(
    ui: &mut Ui,
    label: &str,
    status: Status,
    value: &str,
    link_label: Option<&str>,
) -> bool {
    let mut clicked = false;
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(
            Vec2::new(88.0, 18.0),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.set_min_width(88.0);
                ui.label(RichText::new(label).color(DIM).size(13.0));
            },
        );
        match status {
            Status::Spin => {
                ui.add(egui::Spinner::new().size(12.0).color(ICE));
            }
            Status::Dot(c) => {
                dot(ui, c, 4.0, false);
            }
            Status::Pulse(c) => {
                dot(ui, c, 4.5, true);
            }
            Status::Square(c) => {
                let (r, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
                ui.painter().rect_filled(r, 2.5, c);
            }
        }
        let val_color = match status {
            Status::Dot(c) | Status::Square(c) if c == RED => Color32::from_rgb(255, 180, 182),
            Status::Dot(c) | Status::Square(c) if c == AMBER => AMBER,
            _ => TEXT,
        };
        ui.label(RichText::new(value).color(val_color).size(13.0));
        if let Some(link) = link_label {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .link(RichText::new(link).color(ICE).size(12.5))
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
                {
                    clicked = true;
                }
            });
        }
    });
    clicked
}

/// Crisp vector gear icon (never depends on OS emoji fonts).
fn paint_gear_icon(p: &egui::Painter, c: Pos2, r: f32, color: Color32) {
    let teeth = 8;
    for k in 0..teeth {
        let a = (k as f32 / teeth as f32) * std::f32::consts::TAU;
        let dir = Vec2::new(a.cos(), a.sin());
        p.line_segment(
            [c + dir * (r * 0.72), c + dir * (r * 1.18)],
            Stroke::new(2.2_f32, color),
        );
    }
    p.circle_stroke(c, r * 0.72, Stroke::new(2.0_f32, color));
    p.circle_stroke(c, r * 0.28, Stroke::new(1.5_f32, color));
}

fn sub_nav_pill(ui: &mut Ui, label: &str, active: bool, dot_color: Option<Color32>) -> Response {
    let fg = if active { TEXT } else { MUTED };
    let bg = if active {
        Color32::from_rgb(35, 40, 49)
    } else {
        Color32::TRANSPARENT
    };
    let edge = if active { EDGE } else { LINE };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), FontId::proportional(13.5), fg);
    let extra_w = if dot_color.is_some() { 14.0 } else { 0.0 };
    let size = Vec2::new(galley.size().x + 24.0 + extra_w, 30.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let p = ui.painter();
    let fill = if active {
        bg
    } else if resp.hovered() {
        Color32::from_rgb(24, 28, 34)
    } else {
        bg
    };
    p.rect(
        rect,
        8.0,
        fill,
        Stroke::new(1.0_f32, if active || resp.hovered() { edge } else { Color32::TRANSPARENT }),
        StrokeKind::Inside,
    );
    let text_x = rect.left() + 12.0;
    p.galley(
        Pos2::new(text_x, rect.center().y - galley.size().y / 2.0),
        galley.clone(),
        fg,
    );
    if let Some(c) = dot_color {
        p.circle_filled(
            Pos2::new(text_x + galley.size().x + 8.0, rect.center().y),
            3.5,
            c,
        );
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Minimize, maximize/restore and close, drawn like the Windows ones, right to left.
fn window_buttons(ui: &mut Ui) {
    ui.spacing_mut().item_spacing.x = 0.0;
    let maximized = ui.ctx().input(|i| i.viewport().maximized.unwrap_or(false));
    for which in 0..3 {
        // 0 close, 1 maximize/restore, 2 minimize (right to left).
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(48.0, 60.0), Sense::click());
        let p = ui.painter();
        let hot = resp.hovered();
        if hot {
            p.rect_filled(
                rect,
                0.0,
                if which == 0 {
                    Color32::from_rgb(196, 43, 28)
                } else {
                    Color32::from_rgb(36, 41, 50)
                },
            );
        }
        let c = rect.center();
        let s = Stroke::new(1.2_f32, if hot { Color32::WHITE } else { MUTED });
        match which {
            0 => {
                p.line_segment([c + Vec2::new(-5.5, -5.5), c + Vec2::new(5.5, 5.5)], s);
                p.line_segment([c + Vec2::new(-5.5, 5.5), c + Vec2::new(5.5, -5.5)], s);
            }
            1 if maximized => {
                let back = Rect::from_center_size(c + Vec2::new(2.0, -2.0), Vec2::splat(8.5));
                let front = Rect::from_center_size(c + Vec2::new(-1.5, 1.5), Vec2::splat(8.5));
                p.rect_stroke(back, 1.0, s, StrokeKind::Inside);
                p.rect_filled(
                    front,
                    1.0,
                    if hot {
                        Color32::from_rgb(36, 41, 50)
                    } else {
                        PANEL
                    },
                );
                p.rect_stroke(front, 1.0, s, StrokeKind::Inside);
            }
            1 => {
                p.rect_stroke(
                    Rect::from_center_size(c, Vec2::splat(10.0)),
                    1.0,
                    s,
                    StrokeKind::Inside,
                );
            }
            _ => {
                p.line_segment([c + Vec2::new(-5.5, 0.0), c + Vec2::new(5.5, 0.0)], s);
            }
        }
        let resp = resp
            .on_hover_text(match which {
                0 => "Close",
                1 if maximized => "Restore",
                1 => "Maximize",
                _ => "Minimize",
            })
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        if resp.clicked() {
            let cmd = match which {
                0 => egui::ViewportCommand::Close,
                1 => egui::ViewportCommand::Maximized(!maximized),
                _ => egui::ViewportCommand::Minimized(true),
            };
            ui.ctx().send_viewport_cmd(cmd);
        }
    }
}

/// Without the Windows frame, resizing needs its own grab strip along each edge.
fn resize_edges(ctx: &egui::Context) {
    use egui::ResizeDirection as D;
    if ctx.input(|i| i.viewport().maximized.unwrap_or(false)) {
        return;
    }
    let Some(pos) = ctx.input(|i| i.pointer.hover_pos()) else {
        return;
    };
    let r = ctx.screen_rect();
    let m = 6.0;
    let (l, rt, t, b) = (
        pos.x < r.left() + m,
        pos.x > r.right() - m,
        pos.y < r.top() + m,
        pos.y > r.bottom() - m,
    );
    let dir = match (l, rt, t, b) {
        (true, _, true, _) => D::NorthWest,
        (_, true, true, _) => D::NorthEast,
        (true, _, _, true) => D::SouthWest,
        (_, true, _, true) => D::SouthEast,
        (true, ..) => D::West,
        (_, true, ..) => D::East,
        (_, _, true, _) => D::North,
        (_, _, _, true) => D::South,
        _ => return,
    };
    ctx.set_cursor_icon(match dir {
        D::North | D::South => egui::CursorIcon::ResizeVertical,
        D::East | D::West => egui::CursorIcon::ResizeHorizontal,
        D::NorthWest | D::SouthEast => egui::CursorIcon::ResizeNwSe,
        D::NorthEast | D::SouthWest => egui::CursorIcon::ResizeNeSw,
    });
    if ctx.input(|i| i.pointer.primary_pressed()) {
        ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(dir));
    }
}

enum Status {
    Dot(Color32),
    Square(Color32),
    Pulse(Color32),
    Spin,
}

fn dot(ui: &mut Ui, color: Color32, radius: f32, pulse: bool) -> Rect {
    let (r, _) = ui.allocate_exact_size(Vec2::splat(radius * 2.0 + 2.0), Sense::hover());
    let color = if pulse {
        let t = ui.input(|i| i.time);
        ui.ctx().request_repaint_after(Duration::from_millis(50));
        let a = 0.45 + 0.55 * (0.5 + 0.5 * (t * 4.0).sin());
        color.gamma_multiply(a as f32)
    } else {
        color
    };
    ui.painter().circle_filled(r.center(), radius, color);
    r
}

/// A small pill sized to its text. Painted, not a Frame, so the 60 pt header row can't stretch it.
fn badge(ui: &mut Ui, text: &str, fg: Color32, bg: Color32) {
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_string(), FontId::proportional(12.0), fg);
    let size = galley.size() + Vec2::new(18.0, 8.0);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    ui.painter().rect_filled(rect, size.y / 2.0, bg);
    ui.painter()
        .galley(rect.center() - galley.size() / 2.0, galley, fg);
}

fn footer(ui: &mut Ui, app: &mut App) {
    let (path, source) = app.active_rules_info();
    let is_override = app.settings.deploy_directory.is_some();
    ui.horizontal(|ui| {
        let (text, color, hover) = match source {
            report::RulesSource::Override => (
                "Rules: from a Deploy Directory you picked",
                AMBER,
                path.as_ref().map(|p| p.display().to_string()),
            ),
            report::RulesSource::RobotCache => (
                "Rules: from the robot's Deploy Directory",
                DIM,
                path.as_ref().map(|p| p.display().to_string()),
            ),
            report::RulesSource::BuiltinDefault => (
                "Rules: built-in defaults (no rules.yaml in Deploy Directory)",
                ICE,
                Some(
                    "Using Penguin Quality's built-in rules. Add src/main/deploy/rules.yaml \
                     to your robot project's Deploy Directory to customize."
                        .to_string(),
                ),
            ),
        };
        let resp = ui.label(RichText::new(text).color(color).size(13.0));
        if let Some(tip) = hover {
            resp.on_hover_text(tip);
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui
                .link(RichText::new("Change…").color(MUTED).size(13.0))
                .clicked()
            {
                app.pick_deploy();
            }
            if is_override
                && ui
                    .link(RichText::new("Use the robot's").color(MUTED).size(13.0))
                    .clicked()
            {
                app.use_robot_deploy();
            }
        });
    });
}

// --- shared pieces --------------------------------------------------------------------------

fn card(fill: Color32, edge: Color32) -> Frame {
    Frame::NONE
        .fill(fill)
        .corner_radius(16)
        .inner_margin(Margin::symmetric(22, 18))
        .stroke(Stroke::new(1.0_f32, edge))
}

fn secondary(ui: &mut Ui, text: &str) -> Response {
    ui.add(
        egui::Button::new(RichText::new(text).color(TEXT).size(14.0))
            .fill(Color32::TRANSPARENT)
            .stroke(Stroke::new(1.0_f32, EDGE))
            .corner_radius(8)
            .min_size(Vec2::new(0.0, 36.0)),
    )
}

/// One column on narrow windows; a fixed side column and a wide main column otherwise.
/// `f(ui, 0)` draws the side column, `f(ui, 1)` the main one.
fn two_columns(ui: &mut Ui, side_w: f32, side_first: bool, mut f: impl FnMut(&mut Ui, usize)) {
    let w = ui.available_width();
    if w < 860.0 {
        f(ui, if side_first { 0 } else { 1 });
        ui.add_space(18.0);
        f(ui, if side_first { 1 } else { 0 });
        return;
    }
    ui.horizontal_top(|ui| {
        let (first, first_w) = if side_first {
            (0, side_w)
        } else {
            (1, w - side_w - 24.0)
        };
        ui.allocate_ui_with_layout(
            Vec2::new(first_w, 0.0),
            Layout::top_down(Align::Min),
            |ui| {
                ui.set_width(first_w);
                f(ui, first);
            },
        );
        ui.add_space(24.0);
        let rest = ui.available_width();
        ui.allocate_ui_with_layout(Vec2::new(rest, 0.0), Layout::top_down(Align::Min), |ui| {
            ui.set_width(rest);
            f(ui, 1 - first);
        });
    });
}

fn mmss(s: f64) -> String {
    let s = s.max(0.0).round() as i64;
    format!("{}:{:02}", s / 60, s % 60)
}

fn ago(unix: i64) -> String {
    let d = (now_unix() - unix).max(0);
    match d {
        0..=59 => "just now".into(),
        60..=3599 => format!("{} min ago", d / 60),
        3600..=86_399 => format!("{} h ago", d / 3600),
        86_400..=172_799 => "yesterday".into(),
        _ => format!("{} days ago", d / 86_400),
    }
}

/// "CANCMP · Q17", "Q17", "Practice Match #1 · 14:32", or the Utility Mode for a Prematch.
fn match_name(r: &SavedReport) -> String {
    if r.kind == "prematch" {
        if let Some(mode) = r
            .utility_mode
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return mode.to_string();
        }
    }
    let event = r.event.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let number = r
        .match_number
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "0")
        .map(|n| {
            if n.chars().all(|c| c.is_ascii_digit()) {
                format!("Q{n}")
            } else {
                n.to_string()
            }
        });
    match (event, number) {
        (Some(e), Some(n)) => format!("{n} · {e}"),
        (None, Some(n)) => n,
        (Some(e), None) => e.to_string(),
        (None, None) => {
            if r.kind == "postmatch" {
                if r.is_practice_match() {
                    "Practice Match".into()
                } else {
                    "Postmatch".into()
                }
            } else {
                r.utility_mode.clone().unwrap_or_else(|| "Prematch".into())
            }
        }
    }
}

fn report_title(report: &SavedReport) -> String {
    let kind = if report.kind == "prematch" {
        "Prematch"
    } else {
        "Postmatch"
    };
    format!("{kind} · {}", match_name(report))
}

fn problems_text(n: usize) -> String {
    match n {
        0 => "No problems".into(),
        1 => "1 problem found".into(),
        n => format!("{n} problems found"),
    }
}

/// A Rule's detail without the formula in parentheses.
fn plain_detail(detail: &str) -> String {
    let mut out = String::new();
    for line in detail.lines() {
        let mut l = line.to_string();
        for marker in [" (expr: ", " (need "] {
            while let Some(i) = l.find(marker) {
                let rest = &l[i..];
                let end = rest.find(')').map(|j| i + j + 1).unwrap_or(l.len());
                l.replace_range(i..end, "");
            }
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(l.trim());
    }
    out
}

// --- Live Watch -----------------------------------------------------------------------------

fn live_status_chip(ui: &mut Ui, word: &str, bg: Color32, fg: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(76.0, 24.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, 6.0, bg);
    p.text(
        rect.center(),
        Align2::CENTER_CENTER,
        word,
        FontId::new(11.5, heavy()),
        fg,
    );
}

fn live_watch_view(ui: &mut Ui, app: &mut App) {
    let s = app.watch.current.clone();
    let silences = app.silences.clone();
    let mut action = BodyAction::default();
    let active_items: Vec<&crate::live_watch::LiveFailure> =
        unsilenced_live_failures(&s, &silences);
    let total = s.checks.len();
    let active_count = s.checks.iter().filter(|c| c.observed).count();
    let no_data_count = total.saturating_sub(active_count);
    let mode_label = match (s.connected, s.fms) {
        (false, _) => "Live Watch · Disconnected",
        (_, Some(true)) => "Live Watch · Match (FMS)",
        (_, Some(false)) => "Live Watch · Pit",
        _ => "Live Watch · Connected",
    };

    two_columns(ui, SIDE_W, true, |ui, col| {
        if col == 0 {
            let (fill, edge, color, word, sub_color) = if !active_items.is_empty() {
                (
                    RED_BG,
                    RED_EDGE,
                    RED,
                    "FAIL",
                    Color32::from_rgb(233, 164, 167),
                )
            } else if !s.connected {
                (CARD, LINE, MUTED, "OFFLINE", DIM)
            } else if active_count > 0 {
                (
                    GREEN_BG,
                    GREEN_EDGE,
                    GREEN,
                    "PASS",
                    Color32::from_rgb(143, 211, 174),
                )
            } else {
                (
                    CARD,
                    YELLOW_EDGE,
                    ICE,
                    "WAITING",
                    Color32::from_rgb(207, 198, 128),
                )
            };

            card(fill, edge).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(mode_label)
                            .color(sub_color)
                            .size(14.0)
                            .strong(),
                    );
                    if s.using_builtin_rules {
                        badge(ui, "Built-in defaults", ICE, Color32::from_rgb(42, 35, 0));
                    } else {
                        badge(ui, "rules.yaml", MUTED, WELL);
                    }
                });
                ui.add_space(4.0);
                let size = if word.len() > 5 { 44.0 } else { 88.0 };
                ui.label(
                    RichText::new(word)
                        .color(color)
                        .family(heavy())
                        .size(size)
                        .extra_letter_spacing(-size * 0.01),
                );
                let headline = if !active_items.is_empty() {
                    problems_text(active_items.len())
                } else if !s.connected {
                    "Not connected to robot".to_string()
                } else if active_count > 0 {
                    problems_text(0)
                } else {
                    "Waiting for robot telemetry".to_string()
                };
                ui.label(RichText::new(headline).color(TEXT).size(19.0).strong());
                let detail = if !s.connected {
                    format!("Watching {}", sync::default_robot_host())
                } else {
                    format!("{active_count} of {total} rules active")
                };
                ui.label(RichText::new(detail).color(sub_color).size(14.0));
            });

            ui.add_space(16.0);

            card(CARD, LINE).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new("Watch status").color(TEXT).size(15.0).strong());
                ui.add_space(8.0);
                let mode_note = match (s.connected, s.fms) {
                    (false, _) => {
                        "Connect to the robot radio or tether to start watching automatically."
                    }
                    (_, Some(true)) => {
                        "Match mode (FMS attached): listening on read-only NT4 only, with no diagnostic scans."
                    }
                    (_, Some(false)) => {
                        if app.settings.live_watch_diag || settings::is_sandboxed() {
                            "Pit mode: watching NT4, robot console, and Phoenix diagnostics."
                        } else {
                            "Pit mode: watching NT4 and robot console (Phoenix :1250 polling off)."
                        }
                    }
                    _ => "Connected to robot NT4, waiting for FMS status.",
                };
                ui.label(RichText::new(mode_note).color(MUTED).size(13.5));
                ui.add_space(12.0);
                ui.separator();
                ui.add_space(10.0);
                if ui
                    .checkbox(
                        &mut app.settings.live_watch_led,
                        RichText::new("Turn robot LEDs red on failure (pit only)")
                            .color(TEXT)
                            .size(13.5),
                    )
                    .changed()
                {
                    settings::save(&app.settings);
                }
                ui.add_space(6.0);
                if ui
                    .checkbox(
                        &mut app.settings.live_watch_diag,
                        RichText::new("Poll Phoenix diagnostics (:1250) in the pit")
                            .color(TEXT)
                            .size(13.5),
                    )
                    .changed()
                {
                    settings::save(&app.settings);
                    let deploy = app.deploy();
                    app.watch = WatchPanel::with_deploy(ui.ctx().clone(), deploy.as_deref());
                }
                ui.label(
                    RichText::new(
                        "Off by default: Phoenix 26.70 alpha can crash SystemCore on port 1250.",
                    )
                    .color(DIM)
                    .size(12.0),
                );
                ui.add_space(12.0);
                ui.separator();
                ui.add_space(10.0);
                let wiring_btn = if app.wiring.is_live() {
                    "Wiring Map · live"
                } else {
                    "Wiring Map"
                };
                if secondary(ui, wiring_btn).clicked() {
                    app.robot_sub = RobotSubView::Wiring;
                }
            });
        } else {
            if !active_items.is_empty() {
                card(RED_BG, RED_EDGE).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Active failures")
                                .color(RED)
                                .size(19.0)
                                .strong(),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if secondary(ui, "Clear").clicked() {
                                app.watch.clear();
                            }
                        });
                    });
                    ui.add_space(10.0);
                    for (i, item) in active_items.iter().enumerate() {
                        if i > 0 {
                            ui.add_space(10.0);
                            ui.separator();
                            ui.add_space(8.0);
                        }
                        ui.horizontal(|ui| {
                            live_status_chip(
                                ui,
                                "FAIL",
                                Color32::from_rgb(58, 21, 23),
                                Color32::from_rgb(255, 138, 141),
                            );
                            ui.add_space(8.0);
                            ui.vertical(|ui| {
                                ui.label(
                                    RichText::new(item.display_line())
                                        .color(TEXT)
                                        .size(15.0)
                                        .strong(),
                                );
                                ui.add_space(4.0);
                                silence_row(ui, &item.rule_id, &item.title, &silences, &mut action);
                            });
                        });
                    }
                });
                ui.add_space(18.0);
            }

            card(CARD, LINE).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Live rules").color(TEXT).size(19.0).strong());
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!(
                                "{active_count} active · {no_data_count} no data"
                            ))
                            .color(DIM)
                            .size(13.0),
                        );
                    });
                });
                ui.add_space(12.0);

                for (i, check) in s.checks.iter().enumerate() {
                    if i > 0 {
                        ui.add_space(6.0);
                        ui.separator();
                        ui.add_space(6.0);
                    }
                    let is_silenced = silences.iter().any(|si| si.rule_id == check.rule_id);
                    let failed = !check.failures.is_empty() && !is_silenced;
                    let passed = check.failures.is_empty() && check.observed;

                    ui.horizontal(|ui| {
                        if failed {
                            live_status_chip(
                                ui,
                                "FAIL",
                                Color32::from_rgb(58, 21, 23),
                                Color32::from_rgb(255, 138, 141),
                            );
                        } else if is_silenced && !check.failures.is_empty() {
                            live_status_chip(ui, "MUTED", WELL, MUTED);
                        } else if passed {
                            live_status_chip(
                                ui,
                                "PASS",
                                Color32::from_rgb(16, 41, 29),
                                Color32::from_rgb(91, 227, 160),
                            );
                        } else {
                            live_status_chip(ui, "NO DATA", WELL, DIM);
                        }
                        ui.add_space(10.0);
                        ui.vertical(|ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(&check.title)
                                        .color(if failed || passed { TEXT } else { MUTED })
                                        .size(15.0)
                                        .strong(),
                                );
                                ui.label(
                                    RichText::new(&check.rule_id)
                                        .color(DIM)
                                        .size(12.0),
                                );
                            });
                            if failed || (is_silenced && !check.failures.is_empty()) {
                                let subjects: Vec<&str> = check
                                    .failures
                                    .iter()
                                    .map(String::as_str)
                                    .filter(|f| !f.is_empty())
                                    .collect();
                                let detail = if subjects.is_empty() {
                                    check.note.clone()
                                } else {
                                    subjects.join(" · ")
                                };
                                ui.label(
                                    RichText::new(detail)
                                        .color(if failed {
                                            Color32::from_rgb(255, 168, 170)
                                        } else {
                                            MUTED
                                        })
                                        .size(13.0),
                                );
                            } else {
                                ui.label(
                                    RichText::new(&check.note).color(DIM).size(13.0),
                                );
                            }
                        });
                    });
                }
            });

            if !silences.is_empty() {
                ui.add_space(18.0);
                let live_silenced: Vec<report::SilencedFailure> = s
                    .checks
                    .iter()
                    .filter_map(|c| {
                        let si = silences.iter().find(|si| si.rule_id == c.rule_id)?;
                        Some(report::SilencedFailure {
                            rule_id: c.rule_id.clone(),
                            title: c.title.clone(),
                            detail: c.failures.join("; "),
                            matches_left: si.remaining(),
                            failed: !c.failures.is_empty(),
                        })
                    })
                    .collect();
                silences_card(ui, &silences, &live_silenced, &mut action);
            }
        }
    });
    app.handle(ui.ctx(), action);
}

// --- Postmatch ------------------------------------------------------------------------------

fn wiring_view(ui: &mut Ui, app: &mut App) {
    let deploy = app.deploy();
    let mut reports: Vec<(String, &SavedReport)> = Vec::new();
    for session in [&app.postmatch_session, &app.prematch_session]
        .into_iter()
        .flatten()
    {
        for r in [session.postmatch.as_ref(), session.prematch.as_ref()]
            .into_iter()
            .flatten()
        {
            reports.push((report_title(r), r));
        }
    }
    wiring_view::tab(ui, &mut app.wiring, deploy, &reports);
}

fn ascope_banner(ui: &mut Ui, app: &App) {
    let (launching, feedback) = {
        let Ok(mut st) = app.ascope.lock() else {
            return;
        };
        if let Some((when, AscopeFeedback::Info(_))) = &st.feedback {
            if when.elapsed() >= Duration::from_secs(7) {
                st.feedback = None;
            }
        }
        (st.launching, st.feedback.clone())
    };
    if launching {
        ui.horizontal(|ui| {
            ui.add(egui::Spinner::new().size(15.0).color(ICE));
            ui.label(
                RichText::new("Opening in AdvantageScope…")
                    .color(MUTED)
                    .size(13.5),
            );
        });
        ui.add_space(10.0);
        ui.ctx().request_repaint_after(Duration::from_millis(120));
        return;
    }
    let Some((_, fb)) = feedback else {
        return;
    };
    let mut dismiss = false;
    match fb {
        AscopeFeedback::Info(msg) => {
            ui.ctx().request_repaint_after(Duration::from_millis(500));
            card(CARD, LINE)
                .inner_margin(Margin::symmetric(14, 10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        dot(ui, GREEN, 4.5, false);
                        ui.label(RichText::new(msg).color(TEXT).size(13.5));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .link(RichText::new("Dismiss").color(DIM).size(12.5))
                                .clicked()
                            {
                                dismiss = true;
                            }
                        });
                    });
                });
            ui.add_space(12.0);
        }
        AscopeFeedback::NotInstalled { message, log_path } => {
            card(ORANGE_BG, ORANGE_EDGE)
                .inner_margin(Margin::symmetric(16, 12))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        RichText::new("AdvantageScope isn't installed")
                            .color(AMBER)
                            .size(14.0)
                            .strong(),
                    );
                    ui.add_space(4.0);
                    ui.label(RichText::new(message).color(TEXT).size(13.5));
                    ui.add_space(8.0);
                    ui.horizontal_wrapped(|ui| {
                        if secondary(ui, "Download AdvantageScope ↗").clicked() {
                            advantagescope::open_download_page();
                        }
                        if let Some(dir) = log_path.parent() {
                            if secondary(ui, "Show log folder").clicked() {
                                settings_page::open_folder(dir);
                            }
                        }
                        if ui
                            .link(RichText::new("Dismiss").color(MUTED).size(13.0))
                            .clicked()
                        {
                            dismiss = true;
                        }
                    });
                });
            ui.add_space(12.0);
        }
        AscopeFeedback::Error(msg) => {
            card(ORANGE_BG, ORANGE_EDGE)
                .inner_margin(Margin::symmetric(14, 10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(msg).color(AMBER).size(13.5));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .link(RichText::new("Dismiss").color(MUTED).size(12.5))
                                .clicked()
                            {
                                dismiss = true;
                            }
                        });
                    });
                });
            ui.add_space(12.0);
        }
    }
    if dismiss {
        if let Ok(mut st) = app.ascope.lock() {
            st.feedback = None;
        }
    }
}

fn robot_view(ui: &mut Ui, app: &mut App) {
    if let Some(err) = &app.error_banner {
        ui.label(RichText::new(err).color(AMBER).size(13.0));
        ui.add_space(8.0);
    }

    match app.robot_sub {
        RobotSubView::LiveWatch => {
            if secondary(ui, "← Back to Robot").clicked() {
                app.robot_sub = RobotSubView::Overview;
            }
            ui.add_space(14.0);
            live_watch_view(ui, app);
            return;
        }
        RobotSubView::Wiring => {
            if secondary(ui, "← Back to Robot").clicked() {
                app.robot_sub = RobotSubView::Overview;
            }
            ui.add_space(14.0);
            wiring_view(ui, app);
            return;
        }
        RobotSubView::Overview => {}
    }

    ascope_banner(ui, app);
    let live = app.shown.clone();
    let watch_fails = unsilenced_failure_lines(&app.watch.current, &app.silences);
    let watch_bad = !watch_fails.is_empty();
    let wiring_bad = app
        .postmatch_session
        .as_ref()
        .and_then(|s| s.latest_report())
        .and_then(|r| r.wiring.as_ref())
        .is_some_and(|d| !d.is_clean());
    let active_practice = app.effective_practice_match_mode(&live);
    let practice_elapsed = app.practice_started.map(|t| t.elapsed());
    let practice_step = app.watch.current.utility_step.clone();
    let pending_practice = app.pending_practice_match.as_ref().map(|p| p.mode.clone());
    let pending =
        live.match_pending || active_practice.is_some() || pending_practice.is_some();

    // Active Match / Practice Match running or loading
    if pending {
        let mut action = BodyAction::default();
        match_pending_card(
            ui,
            &live,
            active_practice.as_deref(),
            practice_elapsed,
            practice_step.as_deref(),
            pending_practice.as_deref(),
        );
        if watch_bad {
            ui.add_space(14.0);
            live_alert_strip(ui, &watch_fails, app);
        }
        ui.add_space(18.0);
        silences_card(ui, &app.silences, &[], &mut action);
        app.handle(ui.ctx(), action);
        return;
    }

    // Recent Match (< 15 min) or live Postmatch just finished
    if let Some(session) = app.postmatch_session.clone() {
        let has_deploy = app.deploy().is_some();
        let archived = app.archived_deploys.clone();
        let silences = app.silences.clone();
        let watch_connected = app.watch.current.connected;
        let wiring_live = app.wiring.is_live();
        let mut action = BodyAction::default();
        let mut jump_live = false;
        let mut jump_wiring = false;
        let mut jump_history = false;
        two_columns(ui, SIDE_W, true, |ui, col| {
            if col == 0 {
                verdict_card(
                    ui,
                    &session,
                    session.latest_report(),
                    has_deploy,
                    false,
                    &archived,
                    &mut app.inline_diff,
                    &mut action,
                );
                ui.add_space(14.0);
                card(CARD, if watch_bad || wiring_bad { RED_EDGE } else { LINE })
                    .inner_margin(Margin::symmetric(16, 12))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            let (c, txt) = if watch_bad {
                                (
                                    RED,
                                    format!("Live Watch · {}", problems_text(watch_fails.len())),
                                )
                            } else if watch_connected {
                                (GREEN, "Live Watch · Connected".to_string())
                            } else {
                                (DIM, "Live Watch · Offline".to_string())
                            };
                            dot(ui, c, 4.0, false);
                            ui.label(RichText::new(txt).color(TEXT).size(13.5));
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui
                                    .link(RichText::new("Open →").color(ICE).size(13.0))
                                    .clicked()
                                {
                                    jump_live = true;
                                }
                            });
                        });
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            let (wc, wtxt) = if wiring_bad {
                                (RED, "Wiring issue detected")
                            } else if wiring_live {
                                (GREEN, "Wiring Map · live")
                            } else {
                                (DIM, "Wiring Map")
                            };
                            dot(ui, wc, 4.0, false);
                            ui.label(
                                RichText::new(wtxt)
                                    .color(if wiring_bad {
                                        Color32::from_rgb(255, 180, 182)
                                    } else {
                                        TEXT
                                    })
                                    .size(13.5),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui
                                    .link(RichText::new("Open →").color(ICE).size(13.0))
                                    .clicked()
                                {
                                    jump_wiring = true;
                                }
                            });
                        });
                    });
                ui.add_space(12.0);
                if ui
                    .link(
                        RichText::new("Browse past Matches in History →")
                            .color(MUTED)
                            .size(13.5),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
                {
                    jump_history = true;
                }
            } else if let Some(r) = session.latest_report() {
                report_body(ui, &session, r, &silences, "post", &mut action);
            }
        });
        if jump_live {
            app.robot_sub = RobotSubView::LiveWatch;
        } else if jump_wiring {
            app.robot_sub = RobotSubView::Wiring;
        } else if jump_history {
            app.view = View::History;
            app.history_sub = HistorySubView::Matches;
        }
        app.handle(ui.ctx(), action);
        return;
    }

    // No recent Match, and robot is connected in the pit: show live robot checks directly.
    if app.watch.current.connected {
        if let Some(note) = &live.postmatch_note {
            card(ORANGE_BG, ORANGE_EDGE).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new("No Postmatch for the last Match")
                        .color(AMBER)
                        .size(14.0)
                        .strong(),
                );
                ui.add_space(4.0);
                ui.label(RichText::new(note).color(TEXT).size(15.0));
            });
            ui.add_space(14.0);
        }
        live_watch_view(ui, app);
        return;
    }

    // Idle & offline: calm summary + quick recent Matches preview linking into History.
    let mut action = BodyAction::default();
    let mut open_history = false;
    let mut open_wiring = false;
    two_columns(ui, SIDE_W, true, |ui, col| {
        if col == 0 {
            recent_preview_card(ui, app, &mut action, &mut open_history);
        } else {
            nothing_loaded(ui, &live, app.wiring.is_live(), &mut open_wiring);
            ui.add_space(18.0);
            silences_card(ui, &app.silences, &[], &mut action);
        }
    });
    if open_history {
        app.view = View::History;
        app.history_sub = HistorySubView::Matches;
    } else if open_wiring {
        app.robot_sub = RobotSubView::Wiring;
    }
    app.handle(ui.ctx(), action);
}

fn live_alert_strip(ui: &mut Ui, fails: &[String], app: &mut App) {
    card(RED_BG, RED_EDGE)
        .inner_margin(Margin::symmetric(16, 12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                dot(ui, RED, 4.5, false);
                ui.label(
                    RichText::new(format!("Live Watch · {}", problems_text(fails.len())))
                        .color(RED)
                        .size(14.5)
                        .strong(),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if secondary(ui, "Open Live Watch").clicked() {
                        app.robot_sub = RobotSubView::LiveWatch;
                    }
                });
            });
            if let Some(first) = fails.first() {
                ui.add_space(4.0);
                ui.label(RichText::new(first).color(TEXT).size(13.5));
            }
        });
}

fn recent_preview_card(
    ui: &mut Ui,
    app: &App,
    action: &mut BodyAction,
    open_history: &mut bool,
) {
    card(CARD, LINE)
        .inner_margin(Margin::symmetric(10, 14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.add_space(8.0);
                ui.label(RichText::new("Recent Matches").color(TEXT).size(15.0).strong());
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.add_space(6.0);
                    if ui
                        .link(RichText::new("All History →").color(ICE).size(13.0))
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        *open_history = true;
                    }
                });
            });
            ui.add_space(6.0);
            if app.recent_list.is_empty() {
                ui.horizontal(|ui| {
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new("No Matches in the Library yet.")
                            .color(DIM)
                            .size(14.0),
                    );
                });
            } else {
                for entry in app.recent_list.iter().take(RECENT_PREVIEW_LEN) {
                    if recent_row(ui, entry, false).clicked() {
                        action.open = Some(entry.clone());
                    }
                }
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.add_space(4.0);
                if secondary(ui, "Open Day folder…").clicked() {
                    action.pick_folder = true;
                }
            });
        });
}

fn history_view(ui: &mut Ui, app: &mut App) {
    if let Some(err) = &app.error_banner {
        ui.label(RichText::new(err).color(AMBER).size(13.0));
        ui.add_space(8.0);
    }
    ascope_banner(ui, app);

    let day_open = app.settings.opened_folder.clone();
    let mut pick_folder = false;
    let mut close_folder = false;

    ui.horizontal(|ui| {
        if sub_nav_pill(
            ui,
            "Matches",
            app.history_sub == HistorySubView::Matches,
            None,
        )
        .clicked()
        {
            app.history_sub = HistorySubView::Matches;
        }
        if sub_nav_pill(
            ui,
            "Prematch",
            app.history_sub == HistorySubView::Prematch,
            None,
        )
        .clicked()
        {
            app.history_sub = HistorySubView::Prematch;
        }

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if day_open.is_some() && secondary(ui, "Back to Library").clicked() {
                close_folder = true;
            }
            let open_label = if day_open.is_some() {
                "Open another Day…"
            } else {
                "Open Day folder…"
            };
            if secondary(ui, open_label).clicked() {
                pick_folder = true;
            }
            if let Some(day) = &day_open {
                let name = day
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "Day".into());
                badge(ui, &format!("Day: {name}"), ICE, Color32::from_rgb(42, 35, 0));
            }
        });
    });
    ui.add_space(16.0);

    if pick_folder {
        app.pick_day_folder();
    }
    if close_folder {
        app.close_opened_folder();
    }

    match app.history_sub {
        HistorySubView::Matches => history_matches_view(ui, app),
        HistorySubView::Prematch => history_prematch_view(ui, app),
    }
}

fn history_matches_view(ui: &mut Ui, app: &mut App) {
    let day_open = app.settings.opened_folder.is_some();
    let list = if day_open {
        app.day_list.clone()
    } else {
        app.recent_list.clone()
    };
    let archived = if day_open {
        app.day_archived_deploys.clone()
    } else {
        app.archived_deploys.clone()
    };
    let has_deploy = app.deploy().is_some();
    let silences = app.silences.clone();
    let selected = app
        .history_match_selected
        .clone()
        .filter(|sel| list.iter().any(|e| same_entry(e, sel)))
        .or_else(|| {
            if day_open {
                list.last().cloned()
            } else {
                list.first().cloned()
            }
        });
    let mut action = BodyAction::default();
    two_columns(ui, SIDE_W, true, |ui, col| {
        if col == 0 {
            recent_matches(ui, app, selected.as_ref(), &mut action);
        } else if let Some(session) = &selected {
            verdict_card(
                ui,
                session,
                session.latest_report(),
                has_deploy,
                false,
                &archived,
                &mut app.inline_diff,
                &mut action,
            );
            ui.add_space(18.0);
            if let Some(r) = session.latest_report() {
                report_body(ui, session, r, &silences, "hist-post", &mut action);
            }
        } else {
            card(CARD, LINE).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new("No Matches recorded yet")
                        .color(TEXT)
                        .size(22.0)
                        .strong(),
                );
            });
        }
    });
    app.handle(ui.ctx(), action);
}

fn history_prematch_view(ui: &mut Ui, app: &mut App) {
    let day_open = app.settings.opened_folder.clone();
    let list = if day_open.is_some() {
        app.day_prematch_list.clone()
    } else {
        app.recent_prematch_list.clone()
    };
    let archived = if day_open.is_some() {
        app.day_archived_deploys.clone()
    } else {
        app.archived_deploys.clone()
    };
    let has_deploy = app.deploy().is_some();
    let selected = app
        .history_prematch_selected
        .clone()
        .filter(|sel| list.iter().any(|e| same_entry(e, sel)))
        .or_else(|| {
            if day_open.is_some() {
                list.last().cloned()
            } else {
                list.first().cloned()
            }
        });
    let mut picked_prematch: Option<SessionEntry> = None;
    let mut action = BodyAction::default();
    two_columns(ui, SIDE_W, true, |ui, col| {
        if col == 0 {
            let title = match &day_open {
                Some(d) => d
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "Day".into()),
                None => "Recent Prematch".to_string(),
            };
            card(CARD, LINE)
                .inner_margin(Margin::symmetric(10, 14))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.add_space(8.0);
                        ui.label(RichText::new(title).color(TEXT).size(15.0).strong());
                    });
                    ui.add_space(6.0);
                    if list.is_empty() {
                        ui.horizontal(|ui| {
                            ui.add_space(8.0);
                            let empty = if day_open.is_some() {
                                "No Prematch runs in this Day."
                            } else {
                                "No Prematch runs in the Library yet."
                            };
                            ui.label(RichText::new(empty).color(DIM).size(14.0));
                        });
                    } else {
                        for entry in &list {
                            let is_sel = selected.as_ref().is_some_and(|s| same_entry(s, entry));
                            if recent_row(ui, entry, is_sel).clicked() {
                                picked_prematch = Some(entry.clone());
                            }
                        }
                    }
                });
        } else if let Some(session) = &selected {
            let report = session
                .prematch
                .as_ref()
                .or_else(|| session.latest_report());
            verdict_card(
                ui,
                session,
                report,
                has_deploy,
                false,
                &archived,
                &mut app.inline_diff,
                &mut action,
            );
            ui.add_space(18.0);
            if let Some(r) = report {
                report_body(ui, session, r, &app.silences, "hist-pre", &mut action);
                prematch_baselines_card(
                    ui,
                    r,
                    &app.baselines,
                    &mut app.baseline_note_input,
                    app.baseline_feedback.as_ref(),
                    &mut action,
                );
            }
        } else {
            card(CARD, LINE).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new("No Prematch runs recorded yet")
                        .color(TEXT)
                        .size(22.0)
                        .strong(),
                );
            });
        }
    });
    if let Some(entry) = picked_prematch {
        app.history_prematch_selected = Some(entry);
    }
    app.handle(ui.ctx(), action);
}

fn match_pending_card(
    ui: &mut Ui,
    live: &LiveStatus,
    active_practice: Option<&str>,
    practice_elapsed: Option<Duration>,
    practice_step: Option<&str>,
    pending_practice: Option<&str>,
) {
    if live.phase == "In Match (FMS)" {
        card(CARD, YELLOW_EDGE).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                dot(ui, ICE, 6.0, true);
                ui.label(
                    RichText::new("Match in progress")
                        .color(Color32::from_rgb(255, 246, 184))
                        .size(14.0)
                        .strong(),
                );
            });
            ui.add_space(6.0);
            ui.label(RichText::new("In a Match").color(TEXT).size(36.0).strong());
        });
    } else if let Some(mode) = active_practice {
        card(CARD, YELLOW_EDGE).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                dot(ui, ICE, 6.0, true);
                ui.label(
                    RichText::new("Practice Match in progress")
                        .color(Color32::from_rgb(255, 246, 184))
                        .size(14.0)
                        .strong(),
                );
            });
            ui.add_space(6.0);
            ui.label(
                RichText::new("In a Practice Match")
                    .color(TEXT)
                    .size(36.0)
                    .strong(),
            );
            if let Some(elapsed) = practice_elapsed {
                ui.add_space(4.0);
                ui.label(
                    RichText::new(mmss(elapsed.as_secs_f64()))
                        .color(TEXT)
                        .size(48.0)
                        .strong(),
                );
            }
            if let Some(step) = practice_step {
                ui.label(
                    RichText::new(format!("Step: {step}"))
                        .color(ICE)
                        .size(16.0)
                        .strong(),
                );
            }
            ui.label(
                RichText::new(format!("Utility Mode: {mode} · Postmatch runs when it ends"))
                    .color(MUTED)
                    .size(14.0),
            );
        });
        ui.ctx().request_repaint_after(Duration::from_millis(150));
    } else if live.phase == "Waiting for robot" {
        card(ORANGE_BG, ORANGE_EDGE).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new("Can't reach the robot")
                    .color(AMBER)
                    .size(14.0)
                    .strong(),
            );
            ui.add_space(6.0);
            ui.label(
                RichText::new("No logs from that Match yet")
                    .color(TEXT)
                    .size(32.0)
                    .strong(),
            );
            ui.label(
                RichText::new("Plug in the tether or turn on the radio.")
                    .color(Color32::from_rgb(232, 211, 184))
                    .size(15.0),
            );
        });
    } else if pending_practice.is_some() || live.phase == "Syncing Practice Match…" {
        card(CARD, YELLOW_EDGE).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new().size(40.0).color(ICE));
                ui.add_space(8.0);
                ui.vertical(|ui| {
                    ui.label(
                        RichText::new("The Practice Match ended")
                            .color(Color32::from_rgb(207, 198, 128))
                            .size(14.0)
                            .strong(),
                    );
                    ui.label(
                        RichText::new("Loading the Practice Match…")
                            .color(TEXT)
                            .size(32.0)
                            .strong(),
                    );
                });
            });
        });
        ui.ctx().request_repaint_after(Duration::from_millis(150));
    } else {
        card(CARD, YELLOW_EDGE).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new().size(40.0).color(ICE));
                ui.add_space(8.0);
                ui.vertical(|ui| {
                    ui.label(
                        RichText::new("The Match ended")
                            .color(Color32::from_rgb(207, 198, 128))
                            .size(14.0)
                            .strong(),
                    );
                    ui.label(
                        RichText::new("Loading the Match…")
                            .color(TEXT)
                            .size(32.0)
                            .strong(),
                    );
                });
            });
        });
    }
}

fn nothing_loaded(ui: &mut Ui, live: &LiveStatus, wiring_live: bool, open_wiring: &mut bool) {
    if let Some(note) = &live.postmatch_note {
        card(ORANGE_BG, ORANGE_EDGE).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new("No Postmatch for the last Match")
                    .color(AMBER)
                    .size(14.0)
                    .strong(),
            );
            ui.add_space(4.0);
            ui.label(RichText::new(note).color(TEXT).size(15.0));
        });
        ui.add_space(14.0);
    }
    card(CARD, LINE).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(
            RichText::new("No recent Match")
                .color(TEXT)
                .size(24.0)
                .strong(),
        );
        ui.add_space(4.0);
        ui.label(
            RichText::new(format!("Waiting for {}", sync::default_robot_host()))
                .color(MUTED)
                .size(14.5),
        );
        ui.add_space(12.0);
        let wiring_btn = if wiring_live {
            "Wiring Map · live"
        } else {
            "Wiring Map"
        };
        if secondary(ui, wiring_btn).clicked() {
            *open_wiring = true;
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn verdict_card(
    ui: &mut Ui,
    session: &SessionEntry,
    report: Option<&SavedReport>,
    has_deploy: bool,
    just_updated: bool,
    archived_deploys: &[crate::deploy::ArchivedDeploy],
    inline_diff: &mut deploy_view::InlineDiffState,
    action: &mut BodyAction,
) {
    let (fill, edge, color, word, sub_color) = match report {
        Some(r) if r.is_red() => (
            RED_BG,
            RED_EDGE,
            RED,
            "FAIL",
            Color32::from_rgb(233, 164, 167),
        ),
        Some(_) => (
            GREEN_BG,
            GREEN_EDGE,
            GREEN,
            "PASS",
            Color32::from_rgb(143, 211, 174),
        ),
        None => (
            ORANGE_BG,
            ORANGE_EDGE,
            AMBER,
            "NO REPORT",
            Color32::from_rgb(232, 211, 184),
        ),
    };
    let title = report
        .map(match_name)
        .unwrap_or_else(|| session.label.clone());
    card(fill, edge).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(title).color(sub_color).size(14.0).strong());
            if just_updated {
                ui.add_space(6.0);
                badge(ui, "Updated just now", ICE, Color32::from_rgb(42, 35, 0));
            }
            if report.is_some_and(|r| r.using_builtin_rules) {
                ui.add_space(6.0);
                badge(ui, "Built-in defaults", ICE, Color32::from_rgb(42, 35, 0));
            }
        });
        ui.add_space(4.0);
        let size = if word.len() > 5 { 44.0 } else { 88.0 };
        ui.label(
            RichText::new(word)
                .color(color)
                .family(heavy())
                .size(size)
                .extra_letter_spacing(-size * 0.01),
        );
        match report {
            Some(r) => {
                ui.label(
                    RichText::new(problems_text(r.failures.len()))
                        .color(TEXT)
                        .size(19.0)
                        .strong(),
                );
                if let Some(t) = session.ended_unix {
                    let what = if r.kind == "prematch" {
                        "Ran"
                    } else if r.is_practice_match() {
                        "Practice Match ended"
                    } else {
                        "Match ended"
                    };
                    ui.label(
                        RichText::new(format!("{what} {}", ago(t)))
                            .color(sub_color)
                            .size(14.0),
                    );
                }
                if let Some(info) = r.deploy.as_ref().filter(|d| !d.is_empty()) {
                    let patch_path = crate::deploy::resolve_patch_for_report(
                        &session.path,
                        r,
                        archived_deploys,
                    );
                    let key = info.group_key();
                    let diff_open = patch_path.is_some() && inline_diff.is_open(&key);
                    if deploy_view::verdict_deploy_strip(
                        ui,
                        info,
                        patch_path.is_some(),
                        diff_open,
                        sub_color,
                    ) {
                        action.toggle_deploy_diff = Some(key);
                    }
                    if diff_open {
                        if let Some(patch) = &patch_path {
                            deploy_view::inline_diff_panel(ui, info, patch, inline_diff);
                        }
                    }
                }
            }
            None => {
                let _ = has_deploy;
                let why = "No Prematch Utility Mode and no FMS Match in this folder.";
                ui.label(RichText::new(why).color(TEXT).size(14.0));
            }
        }
        ui.add_space(10.0);
        if secondary(ui, "Open in AdvantageScope")
            .on_hover_text("Open this session's log file in AdvantageScope")
            .clicked()
        {
            action.open_advantagescope = Some(AscopeRequest {
                session: session.clone(),
                report: report.cloned(),
                failure: None,
            });
        }
    });
}

/// Recent Matches, or the opened Day's Matches (oldest first) while a Day folder is open.
fn recent_matches(
    ui: &mut Ui,
    app: &App,
    current: Option<&SessionEntry>,
    action: &mut BodyAction,
) {
    let day = app.settings.opened_folder.as_ref();
    let (title, raw_list, empty) = match day {
        Some(d) => (
            d.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "Day".into()),
            &app.day_list,
            "No Matches in this Day.",
        ),
        None => (
            "Matches".to_string(),
            &app.recent_list,
            "No Matches in the Library yet.",
        ),
    };
    let latest_deploy = raw_list
        .iter()
        .filter_map(crate::deploy::session_deploy_info)
        .filter(|d| !d.is_empty())
        .max_by_key(|d| d.deployed_at_unix.unwrap_or(0))
        .cloned();
    let latest_key = latest_deploy.as_ref().map(|d| d.group_key());
    let has_deploy_meta = latest_key.is_some();
    let filter_latest = app.postmatch_since_deploy && has_deploy_meta;
    let shown: Vec<&SessionEntry> = if filter_latest {
        raw_list
            .iter()
            .filter(|e| {
                crate::deploy::session_deploy_info(e)
                    .map(|d| d.group_key())
                    .as_deref()
                    == latest_key.as_deref()
            })
            .collect()
    } else {
        raw_list.iter().collect()
    };

    card(CARD, LINE)
        .inner_margin(Margin::symmetric(10, 14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.add_space(8.0);
                ui.label(RichText::new(title).color(TEXT).size(15.0).strong());
            });
            if has_deploy_meta {
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.add_space(8.0);
                    if deploy_view::filter_pill(ui, "Since last deploy", filter_latest).clicked() {
                        action.toggle_since_deploy = Some(true);
                    }
                    if deploy_view::filter_pill(ui, "All", !filter_latest).clicked() {
                        action.toggle_since_deploy = Some(false);
                    }
                });
                if filter_latest {
                    if let Some(info) = &latest_deploy {
                        ui.add_space(4.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.add_space(8.0);
                            ui.label(
                                RichText::new(info.display_label())
                                    .family(FontFamily::Monospace)
                                    .color(MUTED)
                                    .size(12.0),
                            );
                            if info.git_dirty == Some(true) {
                                badge(ui, "DIRTY", AMBER, ORANGE_BG);
                            }
                        });
                    }
                }
            }
            ui.add_space(6.0);
            if shown.is_empty() {
                ui.horizontal(|ui| {
                    ui.add_space(8.0);
                    let msg = if filter_latest {
                        "No Matches since the latest deploy."
                    } else {
                        empty
                    };
                    ui.label(RichText::new(msg).color(DIM).size(14.0));
                });
            }
            let mut last_group: Option<String> = None;
            let distinct_deploys: std::collections::HashSet<String> = shown
                .iter()
                .filter_map(|e| crate::deploy::session_deploy_info(e).map(|d| d.group_key()))
                .collect();
            let show_group_headers = !filter_latest && distinct_deploys.len() > 1;

            for entry in shown {
                if show_group_headers {
                    let gkey = crate::deploy::session_deploy_info(entry)
                        .map(|d| d.group_key())
                        .unwrap_or_else(|| "unknown".into());
                    if last_group.as_deref() != Some(gkey.as_str()) {
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.add_space(10.0);
                            if let Some(d) = crate::deploy::session_deploy_info(entry) {
                                ui.label(
                                    RichText::new(d.display_label())
                                        .family(FontFamily::Monospace)
                                        .color(DIM)
                                        .size(11.5),
                                );
                                if d.git_dirty == Some(true) {
                                    ui.label(RichText::new("dirty").color(AMBER).size(11.5));
                                }
                            } else {
                                ui.label(RichText::new("Unknown deploy").color(DIM).size(11.5));
                            }
                        });
                        last_group = Some(gkey);
                    }
                }
                let selected = current.is_some_and(|c| same_entry(c, entry));
                if recent_row(ui, entry, selected).clicked() {
                    if day.is_some() {
                        action.open_in_day = Some(entry.clone());
                    } else {
                        action.open = Some(entry.clone());
                    }
                }
            }
        });
}

fn recent_row(ui: &mut Ui, entry: &SessionEntry, selected: bool) -> Response {
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 44.0), Sense::click());
    let p = ui.painter();
    if selected {
        p.rect_filled(rect, 9.0, Color32::from_rgb(35, 40, 49));
    } else if resp.hovered() {
        p.rect_filled(rect, 9.0, Color32::from_rgb(27, 31, 38));
    }
    let report = entry.latest_report();
    let red = report.is_some_and(|r| r.is_red());
    let (chip_bg, chip_fg, word) = if red {
        (
            Color32::from_rgb(58, 21, 23),
            Color32::from_rgb(255, 138, 141),
            "FAIL",
        )
    } else {
        (
            Color32::from_rgb(16, 41, 29),
            Color32::from_rgb(91, 227, 160),
            "PASS",
        )
    };
    let chip = Rect::from_min_size(
        rect.left_center() + Vec2::new(10.0, -12.0),
        Vec2::new(58.0, 24.0),
    );
    p.rect_filled(chip, 6.0, chip_bg);
    p.text(
        chip.center(),
        Align2::CENTER_CENTER,
        word,
        FontId::new(12.5, heavy()),
        chip_fg,
    );
    let name = report
        .map(match_name)
        .unwrap_or_else(|| entry.label.clone());
    p.text(
        chip.right_center() + Vec2::new(12.0, 0.0),
        Align2::LEFT_CENTER,
        name,
        FontId::proportional(15.0),
        if selected { Color32::WHITE } else { TEXT },
    );
    let meta = match report {
        Some(r) if r.is_red() => {
            let n = r.failures.len();
            if n == 1 {
                "1 problem".to_string()
            } else {
                format!("{n} problems")
            }
        }
        _ => entry.ended_unix.map(ago).unwrap_or_default(),
    };
    p.text(
        rect.right_center() - Vec2::new(12.0, 0.0),
        Align2::RIGHT_CENTER,
        meta,
        FontId::proportional(13.0),
        DIM,
    );
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Problems (or the all-clear) and the Silenced list for one Report.
fn report_body(
    ui: &mut Ui,
    session: &SessionEntry,
    r: &SavedReport,
    silences: &[Silence],
    salt: &str,
    action: &mut BodyAction,
) {
    if r.is_red() {
        problems_table(ui, session, r, silences, salt, action);
    } else {
        card(GREEN_BG, GREEN_EDGE).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new("No problems.")
                    .color(GREEN)
                    .size(17.0)
                    .strong(),
            );
            if let Some(d) = &r.wiring {
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!("Wiring: {}", d.summary()))
                            .color(MUTED)
                            .size(14.0),
                    );
                    if ui
                        .link(RichText::new("Open wiring map →").color(ICE))
                        .clicked()
                    {
                        action.wiring = Some((report_title(r), d.clone()));
                    }
                });
            }
        });
    }
    ui.add_space(18.0);
    silences_card(ui, silences, &r.silenced, action);
}

const NAME_W: f32 = 220.0;
const COUNT_W: f32 = 44.0;

fn strip_rect(row: Rect) -> Rect {
    Rect::from_min_max(
        Pos2::new(row.left() + 20.0 + NAME_W + 16.0, row.top()),
        Pos2::new(row.right() - 20.0 - COUNT_W - 16.0, row.bottom()),
    )
}

fn x_at(strip: Rect, clock: &MatchClock, t: f64) -> f32 {
    strip.left() + strip.width() * (t / clock.length_s).clamp(0.0, 1.0) as f32
}

fn overlaps(a: &[[f64; 2]], b: &[[f64; 2]]) -> bool {
    a.iter()
        .any(|x| b.iter().any(|y| x[0] <= y[1] + 0.5 && y[0] <= x[1] + 0.5))
}

fn phase(clock: &MatchClock, t: f64) -> &'static str {
    match clock.auto_s {
        Some(a) if t < a => "Auto",
        Some(_) => "Teleop",
        None => "",
    }
}

/// "Teleop 0:45, 1:10" or "Auto 0:04, Teleop 1:52".
fn when_text(clock: &MatchClock, spans: &[[f64; 2]]) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut last_phase = "";
    let shown: Vec<&[f64; 2]> = if spans.len() > 6 {
        vec![&spans[0], &spans[spans.len() - 1]]
    } else {
        spans.iter().collect()
    };
    for s in &shown {
        let ph = phase(clock, s[0]);
        let mut t = mmss(s[0]);
        if s[1] - s[0] >= 1.5 {
            t.push_str(&format!(" for {:.0} s", s[1] - s[0]));
        }
        if ph != last_phase && !ph.is_empty() {
            parts.push(format!("{ph} {t}"));
        } else {
            parts.push(t);
        }
        last_phase = ph;
    }
    let mut out = parts.join(", ");
    if spans.len() > 6 {
        out = format!(
            "{} times, first {} and last {}",
            spans.len(),
            parts[0],
            parts[1]
        );
    }
    out
}

fn problems_table(
    ui: &mut Ui,
    session: &SessionEntry,
    r: &SavedReport,
    silences: &[Silence],
    salt: &str,
    action: &mut BodyAction,
) {
    // Older Reports stored overlapping stretches separately; merge so each event draws once.
    let failures: Vec<SavedFailure> = r
        .failures
        .iter()
        .cloned()
        .map(|mut f| {
            f.when = merge_spans(&f.when);
            for l in &mut f.lanes {
                l.when = merge_spans(&l.when);
            }
            f
        })
        .collect();
    let clock = r.clock;
    let timed = clock.is_some() && failures.iter().any(|f| !f.when.is_empty());
    ui.horizontal(|ui| {
        ui.label(RichText::new("Problems").color(TEXT).size(20.0).strong());
        if timed {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(
                    RichText::new("Hover a row to see what else happened at the same time")
                        .color(DIM)
                        .size(13.0),
                );
            });
        }
    });
    ui.add_space(8.0);

    let hover_id = egui::Id::new(("problem-hover", salt));
    let hovered: Option<usize> = ui.data(|d| d.get_temp(hover_id)).flatten();
    let mut hovered_now: Option<usize> = None;
    // Hovering one part (a motor's lane) guides by that part's times, not the whole problem's.
    let lane_id = egui::Id::new(("problem-hover-lane", salt));
    let hovered_lane: Option<(String, Vec<[f64; 2]>)> = ui.data(|d| d.get_temp(lane_id)).flatten();
    let mut hovered_lane_now: Option<(String, Vec<[f64; 2]>)> = None;
    let guides: Vec<[f64; 2]> = hovered_lane
        .as_ref()
        .map(|l| l.1.clone())
        .unwrap_or_else(|| {
            hovered
                .and_then(|i| failures.get(i))
                .map(|f| f.when.clone())
                .unwrap_or_default()
        });

    card(CARD, LINE).inner_margin(Margin::ZERO).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = 0.0;
        // Column heads.
        let w = ui.available_width();
        let (head, _) = ui.allocate_exact_size(Vec2::new(w, 38.0), Sense::hover());
        let p = ui.painter();
        let font = FontId::proportional(12.0);
        p.text(
            head.left_center() + Vec2::new(20.0, 0.0),
            Align2::LEFT_CENTER,
            "PROBLEM",
            font.clone(),
            MUTED,
        );
        p.text(
            head.right_center() - Vec2::new(20.0, 0.0),
            Align2::RIGHT_CENTER,
            "TIMES",
            font.clone(),
            MUTED,
        );
        if let Some(c) = &clock {
            let s = strip_rect(head);
            match c.auto_s {
                Some(a) => {
                    let xa = x_at(s, c, a);
                    p.text(
                        Pos2::new((s.left() + xa) / 2.0, s.center().y),
                        Align2::CENTER_CENTER,
                        "AUTO",
                        font.clone(),
                        MUTED,
                    );
                    p.text(
                        Pos2::new((xa + s.right()) / 2.0, s.center().y),
                        Align2::CENTER_CENTER,
                        "TELEOP",
                        font.clone(),
                        MUTED,
                    );
                }
                None => {
                    p.text(
                        s.center(),
                        Align2::CENTER_CENTER,
                        "MATCH TIME",
                        font.clone(),
                        MUTED,
                    );
                }
            }
        }
        p.hline(head.x_range(), head.bottom(), Stroke::new(1.0_f32, LINE));

        for (i, f) in failures.iter().enumerate() {
            let open_id = egui::Id::new(("problem-open", salt, i));
            let open: bool = ui.data(|d| d.get_temp(open_id)).unwrap_or(i == 0);
            let dimmed = hovered.is_some_and(|h| h != i && !overlaps(&f.when, &guides));
            let row_resp = problem_row(
                ui,
                f,
                clock.as_ref(),
                open,
                hovered == Some(i),
                dimmed,
                &guides,
            );
            if row_resp.hovered() {
                hovered_now = Some(i);
            }
            if row_resp.clicked() {
                ui.data_mut(|d| d.insert_temp(open_id, !open));
            }
            if open {
                if let Some(c) = clock.as_ref().filter(|_| f.lanes.len() > 1) {
                    for lane in &f.lanes {
                        if lane_row(ui, lane, c).hovered() {
                            hovered_now = Some(i);
                            hovered_lane_now = Some((lane.name.clone(), lane.when.clone()));
                        }
                    }
                }
                let inner = Frame::NONE
                    .inner_margin(Margin {
                        left: 46,
                        right: 20,
                        top: 2,
                        bottom: 16,
                    })
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().item_spacing.y = 6.0;
                        problem_details(
                            ui,
                            session,
                            r,
                            f,
                            clock.as_ref(),
                            silences,
                            salt,
                            i,
                            action,
                        );
                    });
                if inner.response.hovered() {
                    hovered_now = Some(i);
                }
            }
            let y = ui.cursor().top();
            ui.painter().hline(
                ui.max_rect().x_range(),
                y,
                Stroke::new(1.0_f32, Color32::from_rgb(29, 33, 40)),
            );
        }

        // Time axis.
        if let (Some(c), true) = (&clock, timed) {
            let (axis, _) = ui.allocate_exact_size(Vec2::new(w, 30.0), Sense::hover());
            let s = strip_rect(axis);
            let p = ui.painter();
            let mut ticks = vec![0.0];
            if let Some(a) = c.auto_s {
                ticks.push(a);
            }
            let mut t = 30.0;
            while t < c.length_s - 8.0 {
                if ticks.iter().all(|x| (x - t).abs() > 10.0) {
                    ticks.push(t);
                }
                t += 30.0;
            }
            ticks.push(c.length_s);
            ticks.sort_by(f64::total_cmp);
            let mut last_x = f32::NEG_INFINITY;
            for t in ticks {
                let x = x_at(s, c, t);
                // Keep labels apart; the Match end always shows, so drop the one before it.
                if x - last_x < 44.0 && t < c.length_s {
                    continue;
                }
                last_x = x;
                p.text(
                    Pos2::new(x_at(s, c, t), axis.center().y),
                    Align2::CENTER_CENTER,
                    mmss(t),
                    FontId::proportional(12.0),
                    DIM,
                );
            }
        }

        // What overlapped the hovered row, in words.
        if let Some(h) = hovered.filter(|_| timed) {
            if let Some(f) = failures.get(h) {
                let subject = match &hovered_lane {
                    Some((name, _)) => format!("{} ({name})", f.title),
                    None => f.title.clone(),
                };
                let others: Vec<&str> = failures
                    .iter()
                    .enumerate()
                    .filter(|(j, g)| *j != h && overlaps(&g.when, &guides))
                    .map(|(_, g)| g.title.as_str())
                    .collect();
                let text = if guides.is_empty() {
                    format!("{subject} has no time recorded.")
                } else if others.is_empty() {
                    format!("{subject} did not overlap any other problem.")
                } else {
                    format!("At the same time as {subject}: {}.", others.join(", "))
                };
                Frame::NONE
                    .inner_margin(Margin::symmetric(20, 12))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(text)
                                .color(Color32::from_rgb(255, 246, 184))
                                .size(14.0),
                        );
                    });
            }
        }
    });
    ui.data_mut(|d| {
        d.insert_temp(hover_id, hovered_now);
        d.insert_temp(lane_id, hovered_lane_now);
    });
}

/// Merge overlapping or touching `[start, end]` stretches.
fn merge_spans(spans: &[[f64; 2]]) -> Vec<[f64; 2]> {
    let mut v = spans.to_vec();
    v.sort_by(|a, b| a[0].total_cmp(&b[0]));
    let mut out: Vec<[f64; 2]> = Vec::with_capacity(v.len());
    for s in v {
        match out.last_mut() {
            Some(last) if s[0] <= last[1] + 0.1 => last[1] = last[1].max(s[1]),
            _ => out.push(s),
        }
    }
    out
}

/// A faint yellow wash behind the row's own marks wherever the hovered row was happening, so
/// the row's marks stay readable and short stretches don't sprout stray lines.
fn draw_guides(p: &egui::Painter, strip: Rect, c: &MatchClock, guides: &[[f64; 2]]) {
    let wash = Color32::from_rgba_unmultiplied(255, 239, 0, 34);
    for g in guides {
        let (a, b) = (x_at(strip, c, g[0]), x_at(strip, c, g[1]));
        let band = Rect::from_min_max(
            Pos2::new(a.max(strip.left()), strip.top()),
            Pos2::new(b.max(a + 2.0).min(strip.right()), strip.bottom()),
        );
        p.rect_filled(band, 3.0, wash);
    }
}

/// One part of an open problem (a motor, a camera) on the same Match time axis as the rows.
fn lane_row(ui: &mut Ui, lane: &report::Lane, c: &MatchClock) -> Response {
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 30.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, 0.0, Color32::from_rgb(23, 27, 33));
    if resp.hovered() {
        p.rect_filled(rect, 0.0, Color32::from_rgb(27, 32, 40));
    }
    p.text(
        rect.left_center() + Vec2::new(46.0, 0.0),
        Align2::LEFT_CENTER,
        ellipsize(&lane.name, 26),
        FontId::proportional(14.0),
        MUTED,
    );
    let strip = strip_rect(rect).shrink2(Vec2::new(0.0, 8.0));
    p.rect_filled(strip, 4.0, WELL);
    if let Some(a) = c.auto_s {
        p.vline(
            x_at(strip, c, a),
            strip.y_range(),
            Stroke::new(1.0_f32, Color32::from_rgb(42, 47, 55)),
        );
    }
    for s in &lane.when {
        let (a, b) = (x_at(strip, c, s[0]), x_at(strip, c, s[1]));
        let mark = Rect::from_min_max(
            Pos2::new(a, strip.top() + 3.0),
            Pos2::new(b.max(a + 3.0), strip.bottom() - 3.0),
        );
        p.rect_filled(mark, 2.0, Color32::from_rgb(230, 80, 85));
    }
    let total: f64 = lane.when.iter().map(|s| s[1] - s[0]).sum();
    p.text(
        rect.right_center() - Vec2::new(20.0, 0.0),
        Align2::RIGHT_CENTER,
        if total >= 1.0 {
            format!("{total:.0} s")
        } else {
            format!("{}×", lane.when.len())
        },
        FontId::proportional(13.0),
        DIM,
    );
    resp.on_hover_text(format!("{}: {}", lane.name, when_text(c, &lane.when)))
}

fn problem_row(
    ui: &mut Ui,
    f: &SavedFailure,
    clock: Option<&MatchClock>,
    open: bool,
    hovered: bool,
    dimmed: bool,
    guides: &[[f64; 2]],
) -> Response {
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 52.0), Sense::click());
    let p = ui.painter();
    if hovered {
        p.rect_filled(rect, 0.0, Color32::from_rgb(27, 32, 40));
    } else if open {
        p.rect_filled(rect, 0.0, Color32::from_rgb(23, 27, 33));
    }
    let fade = |c: Color32| if dimmed { c.gamma_multiply(0.35) } else { c };
    chevron(
        p,
        rect.left_center() + Vec2::new(25.0, 0.0),
        open,
        fade(MUTED),
    );
    let name = ellipsize(&f.title, 26);
    p.text(
        rect.left_center() + Vec2::new(38.0, 0.0),
        Align2::LEFT_CENTER,
        name,
        FontId::proportional(15.5),
        fade(TEXT),
    );

    let strip = strip_rect(rect).shrink2(Vec2::new(0.0, 12.0));
    match clock {
        Some(c) if !f.when.is_empty() => {
            p.rect_filled(strip, 6.0, WELL);
            if let Some(a) = c.auto_s {
                let x = x_at(strip, c, a);
                p.vline(
                    x,
                    strip.y_range(),
                    Stroke::new(1.0_f32, Color32::from_rgb(42, 47, 55)),
                );
            }
            // Guides mark the hovered row's times on the other rows; the hovered row is outlined.
            if !hovered {
                draw_guides(p, strip, c, guides);
            }
            for s in &f.when {
                let (a, b) = (x_at(strip, c, s[0]), x_at(strip, c, s[1]));
                let mark = Rect::from_min_max(
                    Pos2::new(a, strip.top() + 6.0),
                    Pos2::new(b.max(a + 4.0), strip.bottom() - 6.0),
                );
                p.rect_filled(mark, 3.0, fade(RED));
            }
            if hovered {
                p.rect_stroke(
                    strip.expand(3.0),
                    8.0,
                    Stroke::new(1.5_f32, ICE),
                    StrokeKind::Outside,
                );
            }
            p.text(
                rect.right_center() - Vec2::new(20.0, 0.0),
                Align2::RIGHT_CENTER,
                format!("{}×", f.when.len()),
                FontId::proportional(15.0),
                fade(TEXT),
            );
        }
        _ => {
            p.text(
                strip.left_center(),
                Align2::LEFT_CENTER,
                ellipsize(&plain_detail(f.detail.lines().next().unwrap_or("")), 70),
                FontId::proportional(13.0),
                fade(DIM),
            );
        }
    }
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    match clock {
        Some(c) if !f.when.is_empty() => resp.on_hover_text(when_text(c, &f.when)),
        _ => resp,
    }
}

#[allow(clippy::too_many_arguments)]
fn problem_details(
    ui: &mut Ui,
    session: &SessionEntry,
    r: &SavedReport,
    f: &SavedFailure,
    clock: Option<&MatchClock>,
    silences: &[Silence],
    salt: &str,
    i: usize,
    action: &mut BodyAction,
) {
    if let (Some(c), false) = (clock, f.when.is_empty()) {
        ui.label(RichText::new(when_text(c, &f.when)).color(MUTED).size(14.0));
    }
    match r.wiring.as_ref().filter(|_| f.wiring) {
        Some(d) => {
            ui.label(RichText::new(d.summary()).color(TEXT).size(16.0));
            wiring_view::findings(ui, d);
            for bus in &d.buses {
                if !bus.status.is_empty() {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(&bus.name).color(DIM).size(12.0));
                        wiring_view::status_chips(ui, bus);
                    });
                }
            }
            egui::CollapsingHeader::new(RichText::new("Wiring map").color(MUTED).size(14.0))
                .id_salt(("failure-wiring", salt, i))
                .default_open(false)
                .show(ui, |ui| {
                    wiring_view::report_maps(ui, d, &format!("{salt}-failure-{i}"))
                });
            if ui
                .link(
                    RichText::new("Open wiring map →")
                        .color(ICE)
                        .size(15.0)
                        .strong(),
                )
                .clicked()
            {
                action.wiring = Some((report_title(r), d.clone()));
            }
        }
        None => {
            if let Some(cause) = &f.cause {
                for line in cause.lines() {
                    ui.label(RichText::new(line).color(TEXT).size(16.0).strong());
                }
            }
            if let Some(note) = &f.note {
                ui.label(RichText::new(note).color(TEXT).size(16.0));
            }
            let mut detail = plain_detail(&f.detail);
            if f.lanes.len() > 1 && clock.is_some() {
                // The lanes above already show each part's times; keep only what they can't.
                detail = detail
                    .split(", ")
                    .filter(|part| part.ends_with(" missing") || part.ends_with(" no samples"))
                    .collect::<Vec<_>>()
                    .join(", ");
            }
            if !detail.is_empty() {
                ui.label(
                    RichText::new(detail)
                        .color(if f.note.is_some() { DIM } else { TEXT })
                        .size(14.0),
                );
            }
        }
    }
    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| {
        if secondary(ui, "Open in AdvantageScope")
            .on_hover_text(
                "Open this log in AdvantageScope and copy the failure's timestamp & signals",
            )
            .clicked()
        {
            action.open_advantagescope = Some(AscopeRequest {
                session: session.clone(),
                report: Some(r.clone()),
                failure: Some(f.clone()),
            });
        }
        if secondary(ui, "Copy timestamp & signals")
            .on_hover_text(
                "Copy the failure's timestamp and signal paths to paste into AdvantageScope",
            )
            .clicked()
        {
            action.copy_advantagescope = Some(AscopeRequest {
                session: session.clone(),
                report: Some(r.clone()),
                failure: Some(f.clone()),
            });
        }
    });
    let cleaned_detail = plain_detail(&f.detail);
    let raw_differs = !f.detail.trim().is_empty() && f.detail.trim() != cleaned_detail.trim();
    let already_muted = f
        .rule_id
        .as_deref()
        .is_some_and(|id| silences.iter().any(|s| s.rule_id == id));

    if let Some(rule_id) = &f.rule_id {
        if already_muted {
            ui.add_space(4.0);
            silence_row(ui, rule_id, &f.title, silences, action);
        }
    }
    if f.rule_id.is_some() || raw_differs {
        ui.add_space(2.0);
        let label = if f.rule_id.is_some() && !already_muted {
            "Details & mute"
        } else {
            "Rule details"
        };
        egui::CollapsingHeader::new(RichText::new(label).color(DIM).size(13.0))
            .id_salt(("problem-meta", salt, i))
            .default_open(false)
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                if let Some(rule_id) = &f.rule_id {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Rule ID:").color(DIM).size(12.5));
                        ui.label(
                            RichText::new(rule_id)
                                .family(FontFamily::Monospace)
                                .color(MUTED)
                                .size(12.5),
                        );
                    });
                }
                if raw_differs {
                    ui.label(
                        RichText::new(f.detail.trim())
                            .family(FontFamily::Monospace)
                            .color(DIM)
                            .size(12.0),
                    );
                }
                if let Some(rule_id) = &f.rule_id {
                    if !already_muted {
                        silence_row(ui, rule_id, &f.title, silences, action);
                    }
                }
            });
    }
}

/// "Mute for [N] Matches", or the active mute on that Rule.
fn silence_row(
    ui: &mut Ui,
    rule_id: &str,
    title: &str,
    silences: &[Silence],
    action: &mut BodyAction,
) {
    if let Some(s) = silences.iter().find(|s| s.rule_id == rule_id) {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!("Muted · {}", matches_left_text(s.remaining())))
                    .color(MUTED)
                    .size(13.0),
            );
            if ui.link("Unmute").clicked() {
                action.unsilence = Some(rule_id.to_string());
            }
        });
        return;
    }
    let id = egui::Id::new(("silence-n", rule_id));
    let mut n: u32 = ui.data(|d| d.get_temp(id)).unwrap_or(1);
    ui.horizontal(|ui| {
        if secondary(ui, "Mute")
            .on_hover_text("Ignore this check for the next N Matches.")
            .clicked()
        {
            action.silence = Some((rule_id.to_string(), title.to_string(), n));
        }
        ui.label(RichText::new("for").color(MUTED).size(14.0));
        egui::ComboBox::from_id_salt(("silence-combo", rule_id))
            .width(52.0)
            .selected_text(n.to_string())
            .show_ui(ui, |ui| {
                for choice in SILENCE_CHOICES {
                    ui.selectable_value(&mut n, choice, choice.to_string());
                }
            });
        ui.label(
            RichText::new(if n == 1 { "Match" } else { "Matches" })
                .color(MUTED)
                .size(14.0),
        );
    });
    ui.data_mut(|d| d.insert_temp(id, n));
}

fn matches_left_text(n: u32) -> String {
    match n {
        0 => "last Match".into(),
        1 => "1 Match left".into(),
        n => format!("{n} Matches left"),
    }
}

/// Muted Rules: what each would have done on this Report, plus mutes made since.
/// Expand a row to see the detail. Hidden when there are none.
fn silences_card(
    ui: &mut Ui,
    silences: &[Silence],
    on_report: &[report::SilencedFailure],
    action: &mut BodyAction,
) {
    let later: Vec<&Silence> = silences
        .iter()
        .filter(|s| !on_report.iter().any(|f| f.rule_id == s.rule_id))
        .collect();
    if on_report.is_empty() && later.is_empty() {
        return;
    }
    ui.label(
        RichText::new("Muted · not counted")
            .color(MUTED)
            .size(16.0)
            .strong(),
    );
    ui.add_space(6.0);
    card(BG, LINE).inner_margin(Margin::ZERO).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = 0.0;
        let mut rows: Vec<(String, String, Option<bool>, String, String)> = Vec::new();
        for f in on_report {
            let still = silences.iter().find(|s| s.rule_id == f.rule_id);
            let left = still.map(|s| s.remaining()).unwrap_or(f.matches_left);
            let detail = if f.failed {
                plain_detail(&f.detail)
            } else {
                "Passed this Match. Safe to unmute.".to_string()
            };
            rows.push((
                f.rule_id.clone(),
                f.title.clone(),
                Some(f.failed),
                matches_left_text(left),
                detail,
            ));
        }
        for s in later {
            rows.push((
                s.rule_id.clone(),
                s.title.clone(),
                None,
                matches_left_text(s.remaining()),
                "Starts counting next Match.".to_string(),
            ));
        }
        for (i, (rule_id, title, failed, left, detail)) in rows.iter().enumerate() {
            let open_id = egui::Id::new(("silenced-open", rule_id));
            let open: bool = ui.data(|d| d.get_temp(open_id)).unwrap_or(i == 0);
            let w = ui.available_width();
            let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 50.0), Sense::click());
            let p = ui.painter();
            if resp.hovered() {
                p.rect_filled(rect, 0.0, Color32::from_rgb(22, 26, 32));
            }
            chevron(p, rect.left_center() + Vec2::new(23.0, 0.0), open, MUTED);
            p.text(
                rect.left_center() + Vec2::new(38.0, 0.0),
                Align2::LEFT_CENTER,
                title,
                FontId::proportional(15.0),
                TEXT,
            );
            let right = p.text(
                rect.right_center() - Vec2::new(18.0, 0.0),
                Align2::RIGHT_CENTER,
                left,
                FontId::proportional(13.0),
                DIM,
            );
            let (text, fg, bg) = match failed {
                Some(true) => (
                    "Would have failed",
                    Color32::from_rgb(255, 180, 182),
                    Color32::from_rgb(42, 20, 22),
                ),
                Some(false) => (
                    "Would have passed",
                    Color32::from_rgb(159, 232, 196),
                    Color32::from_rgb(15, 34, 25),
                ),
                None => ("Not checked yet", MUTED, Color32::from_rgb(30, 34, 41)),
            };
            let galley = p.layout_no_wrap(text.to_string(), FontId::proportional(13.0), fg);
            let pill = Rect::from_min_size(
                Pos2::new(
                    right.left() - 14.0 - galley.size().x - 20.0,
                    rect.center().y - 12.0,
                ),
                Vec2::new(galley.size().x + 20.0, 24.0),
            );
            p.rect_filled(pill, 12.0, bg);
            p.galley(pill.center() - galley.size() / 2.0, galley, fg);
            if resp
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                ui.data_mut(|d| d.insert_temp(open_id, !open));
            }
            if open {
                Frame::NONE
                    .inner_margin(Margin {
                        left: 38,
                        right: 18,
                        top: 0,
                        bottom: 14,
                    })
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new(detail)
                                    .color(Color32::from_rgb(201, 206, 214))
                                    .size(14.0),
                            );
                        });
                        if silences.iter().any(|s| &s.rule_id == rule_id) {
                            ui.add_space(6.0);
                            if secondary(ui, "Unmute").clicked() {
                                action.unsilence = Some(rule_id.clone());
                            }
                        }
                    });
            }
            if i + 1 < rows.len() {
                let y = ui.cursor().top();
                ui.painter()
                    .hline(ui.max_rect().x_range(), y, Stroke::new(1.0_f32, LINE));
            }
        }
    });
}

// --- Prematch -------------------------------------------------------------------------------

fn prematch_view(ui: &mut Ui, app: &mut App) {
    ascope_banner(ui, app);
    let live = app.shown.clone();
    let active_utility = app.effective_utility_mode(&live);
    let active_prompt = app.effective_game_piece_prompt(&live);
    let active_step = app.watch.current.utility_step.clone();
    let analyzing_utility = app.effective_analyzing_mode(&live);
    let analyzing_elapsed = app.pending_prematch.as_ref().map(|p| p.ended_at.elapsed());
    let just_updated = app
        .prematch_updated_at
        .is_some_and(|t| t.elapsed() < Duration::from_secs(12));
    let mut action = BodyAction::default();
    let side_w = 420.0;
    let utility_elapsed = app.utility_started.map(|t| t.elapsed());
    two_columns(ui, side_w, false, |ui, col| {
        if col == 0 {
            checklist_card(ui, app);
            return;
        }
        if let (Some(mode), Some(prompt)) = (&active_utility, &active_prompt) {
            game_piece_card(ui, mode, prompt, app.game_piece_sent, &mut action);
            ui.ctx().request_repaint_after(Duration::from_millis(250));
        } else if let Some(mode) = &active_utility {
            card(CARD, YELLOW_EDGE).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    dot(ui, ICE, 6.0, true);
                    ui.label(
                        RichText::new(format!("Robot is running {mode}"))
                            .color(Color32::from_rgb(255, 246, 184))
                            .size(15.0)
                            .strong(),
                    );
                });
                ui.add_space(4.0);
                let secs = utility_elapsed.map(|d| d.as_secs_f64()).unwrap_or(0.0);
                ui.label(RichText::new(mmss(secs)).color(TEXT).size(64.0).strong());
                if let Some(step) = &active_step {
                    ui.label(
                        RichText::new(format!("Step: {step}"))
                            .color(ICE)
                            .size(16.0)
                            .strong(),
                    );
                    ui.add_space(2.0);
                }
                ui.label(RichText::new("Keep hands clear.").color(MUTED).size(15.0));
            });
            ui.ctx().request_repaint_after(Duration::from_millis(150));
        } else if let Some(mode) = &analyzing_utility {
            card(CARD, YELLOW_EDGE).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new().size(44.0).color(ICE));
                    ui.add_space(10.0);
                    ui.vertical(|ui| {
                        let sub = match analyzing_elapsed {
                            Some(d) => format!(
                                "{mode} finished · syncing & checking ({:.0}s)",
                                d.as_secs_f64()
                            ),
                            None => format!("{mode} finished · checking the robot"),
                        };
                        ui.label(
                            RichText::new(sub)
                                .color(Color32::from_rgb(207, 198, 128))
                                .size(14.0)
                                .strong(),
                        );
                        ui.label(RichText::new("Checking…").color(TEXT).size(36.0).strong());
                    });
                });
            });
            ui.ctx().request_repaint_after(Duration::from_millis(150));
        } else if let Some(note) = &live.prematch_note {
            card(ORANGE_BG, ORANGE_EDGE).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new("No result for that Utility Mode")
                        .color(AMBER)
                        .size(14.0)
                        .strong(),
                );
                ui.add_space(4.0);
                ui.label(RichText::new(note).color(TEXT).size(15.0));
            });
        } else if let Some(session) = app.prematch_session.clone() {
            let report = session
                .prematch
                .as_ref()
                .or_else(|| session.latest_report());
            let has_deploy = app.deploy().is_some();
            let archived = app.archived_deploys.clone();
            verdict_card(
                ui,
                &session,
                report,
                has_deploy,
                just_updated,
                &archived,
                &mut app.inline_diff,
                &mut action,
            );
            if just_updated {
                ui.ctx().request_repaint_after(Duration::from_secs(1));
            }
            ui.add_space(18.0);
            let mut shown_baseline_rules: Vec<String> = Vec::new();
            if let Some(r) = report {
                report_body(ui, &session, r, &app.silences, "pre", &mut action);
                shown_baseline_rules = prematch_baselines_card(
                    ui,
                    r,
                    &app.baselines,
                    &mut app.baseline_note_input,
                    app.baseline_feedback.as_ref(),
                    &mut action,
                );
            }
            saved_baselines_card(
                ui,
                &app.baselines,
                &shown_baseline_rules,
                shown_baseline_rules.is_empty(),
                &mut action,
            );
        } else {
            card(CARD, LINE).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new("Run a Utility Mode")
                        .color(TEXT)
                        .size(30.0)
                        .strong(),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new("Pick it in Utility Mode on the Driver Station and enable.")
                        .color(MUTED)
                        .size(15.0),
                );
            });
            ui.add_space(18.0);
            silences_card(ui, &app.silences, &[], &mut action);
            saved_baselines_card(ui, &app.baselines, &[], false, &mut action);
        }
    });
    app.handle(ui.ctx(), action);
}

/// Baseline measurements & "Accept as baseline" controls for Prematch Reports that contain
/// baseline-enabled Rules. Returns the `rule_id`s rendered (empty for feedforward or other
/// non-baseline tests, so those stay completely uncluttered).
fn prematch_baselines_card(
    ui: &mut Ui,
    r: &SavedReport,
    store: &BaselineStore,
    note_input: &mut String,
    feedback: Option<&(Instant, String)>,
    action: &mut BodyAction,
) -> Vec<String> {
    let mut groups: Vec<(String, String, Vec<&SavedMeasurement>)> = Vec::new();
    for m in r.measurements.iter().filter(|m| m.baseline_eligible) {
        if let Some((_, _, list)) = groups.iter_mut().find(|(id, _, _)| id == &m.rule_id) {
            list.push(m);
        } else {
            let title = m
                .rule_title
                .clone()
                .filter(|t| !t.trim().is_empty())
                .unwrap_or_else(|| m.rule_id.clone());
            groups.push((m.rule_id.clone(), title, vec![m]));
        }
    }
    if groups.is_empty() {
        return Vec::new();
    }

    let missing_any = groups.iter().any(|(id, _, _)| store.get(id).is_none());
    let edge = if missing_any { YELLOW_EDGE } else { LINE };

    ui.add_space(18.0);
    card(CARD, edge).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label(RichText::new("Baselines").color(TEXT).size(18.0).strong());
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if missing_any {
                    badge(
                        ui,
                        "Baseline needed",
                        ICE,
                        Color32::from_rgb(42, 35, 0),
                    );
                } else {
                    let count = groups.len();
                    let label = if count == 1 {
                        "1 active".to_string()
                    } else {
                        format!("{count} active")
                    };
                    badge(ui, &label, GREEN, GREEN_BG);
                }
            });
        });
        if missing_any {
            ui.add_space(4.0);
            ui.label(
                RichText::new(
                    "No baseline accepted yet for this self-test. Review the measurements below and accept a healthy run as your reference.",
                )
                .color(MUTED)
                .size(13.5),
            );
        }
        ui.add_space(10.0);

        for (idx, (rule_id, title, items)) in groups.iter().enumerate() {
            if idx > 0 {
                ui.add_space(8.0);
                ui.separator();
                ui.add_space(8.0);
            }
            let active = store.get(rule_id);
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(RichText::new(title).color(TEXT).size(15.0).strong());
                    match active {
                        Some(b) => {
                            let mut meta = format!(
                                "Active baseline · {} ({})",
                                baseline::short_date(b.accepted_unix),
                                ago(b.accepted_unix)
                            );
                            if let Some(n) = &b.note {
                                meta.push_str(&format!(" · {n}"));
                            }
                            ui.label(RichText::new(meta).color(MUTED).size(12.5));
                        }
                        None => {
                            ui.label(
                                RichText::new("No baseline accepted yet")
                                    .color(DIM)
                                    .size(12.5),
                            );
                        }
                    }
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if active.is_some()
                        && ui
                            .link(RichText::new("Clear").color(MUTED).size(13.0))
                            .on_hover_text("Remove the accepted baseline for this check.")
                            .clicked()
                    {
                        action.clear_baseline_rule = Some(rule_id.clone());
                    }
                    let btn_label = if active.is_some() {
                        "Replace"
                    } else {
                        "Accept"
                    };
                    if secondary(ui, btn_label)
                        .on_hover_text("Save this run's measurements as the baseline for this check.")
                        .clicked()
                    {
                        action.accept_baseline_rule =
                            Some((r.clone(), rule_id.clone(), note_input.clone()));
                    }
                });
            });
            ui.add_space(4.0);
            for m in items {
                ui.horizontal(|ui| {
                    ui.add_space(8.0);
                    ui.label(RichText::new(&m.name).color(MUTED).size(14.0));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let (text, color) = if let Some(cmp) = &m.baseline {
                            let c = if cmp.ok { GREEN } else { RED };
                            (
                                baseline::format_with_baseline(
                                    m.value,
                                    m.unit.as_deref(),
                                    cmp,
                                ),
                                c,
                            )
                        } else if let Some((bl_val, bl_entry)) = store.value(rule_id, &m.name) {
                            let cmp = baseline::BaselineComparison {
                                baseline_value: bl_val,
                                delta: m.value - bl_val,
                                pct_delta: baseline::compute_pct_delta(m.value, bl_val),
                                accepted_unix: bl_entry.accepted_unix,
                                note: bl_entry.note.clone(),
                                ok: true,
                            };
                            (
                                baseline::format_with_baseline(
                                    m.value,
                                    m.unit.as_deref(),
                                    &cmp,
                                ),
                                MUTED,
                            )
                        } else {
                            (
                                format!(
                                    "{} (no baseline yet)",
                                    baseline::format_value(m.value, m.unit.as_deref())
                                ),
                                TEXT,
                            )
                        };
                        ui.label(RichText::new(text).color(color).size(14.0).strong());
                    });
                });
            }
        }

        ui.add_space(12.0);
        ui.separator();
        ui.add_space(10.0);
        ui.horizontal_wrapped(|ui| {
            ui.add(
                egui::TextEdit::singleline(note_input)
                    .hint_text("Optional note (e.g. new elevator belts)")
                    .font(FontId::proportional(14.0))
                    .desired_width(260.0),
            );
            let btn_text = if missing_any {
                "Accept as baseline"
            } else {
                "Replace baseline"
            };
            let clicked = if missing_any && !r.is_red() {
                ui.add(
                    egui::Button::new(
                        RichText::new(btn_text)
                            .color(Color32::BLACK)
                            .size(14.0)
                            .strong(),
                    )
                    .fill(ICE)
                    .corner_radius(8)
                    .min_size(Vec2::new(0.0, 36.0)),
                )
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            } else {
                secondary(ui, btn_text)
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
            };
            if clicked {
                action.accept_baseline_all = Some((r.clone(), note_input.clone()));
            }
        });
        if let Some((when, msg)) = feedback.filter(|(t, _)| t.elapsed() < Duration::from_secs(6)) {
            let _ = when;
            ui.add_space(6.0);
            ui.label(RichText::new(msg).color(GREEN).size(13.0));
            ui.ctx().request_repaint_after(Duration::from_secs(1));
        }
    });

    groups.into_iter().map(|(id, _, _)| id).collect()
}

/// View and clear saved baselines not already shown in the active Prematch Report's card.
/// Collapsed by default when viewing a non-baseline test (such as Feedforward) so it stays
/// completely out of the way.
fn saved_baselines_card(
    ui: &mut Ui,
    store: &BaselineStore,
    exclude_rule_ids: &[String],
    collapsed_default: bool,
    action: &mut BodyAction,
) {
    let entries: Vec<&baseline::RuleBaseline> = store
        .rules
        .values()
        .filter(|b| !exclude_rule_ids.iter().any(|id| id == &b.rule_id))
        .collect();
    if entries.is_empty() {
        return;
    }
    ui.add_space(18.0);
    let header_label = format!("Saved baselines ({})", entries.len());
    egui::CollapsingHeader::new(RichText::new(header_label).color(MUTED).size(15.0).strong())
        .id_salt("saved-baselines-panel")
        .default_open(!collapsed_default)
        .show(ui, |ui| {
            ui.add_space(6.0);
            card(BG, LINE).show(ui, |ui| {
                ui.set_width(ui.available_width());
                for (i, b) in entries.iter().enumerate() {
                    if i > 0 {
                        ui.add_space(8.0);
                        ui.separator();
                        ui.add_space(8.0);
                    }
                    let title = b.title.as_deref().unwrap_or(&b.rule_id);
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.label(RichText::new(title).color(TEXT).size(14.5).strong());
                            let mut meta = format!(
                                "Accepted {} ({})",
                                baseline::short_date(b.accepted_unix),
                                ago(b.accepted_unix)
                            );
                            if let Some(mode) = &b.utility_mode {
                                meta.push_str(&format!(" · {mode}"));
                            }
                            if let Some(note) = &b.note {
                                meta.push_str(&format!(" · {note}"));
                            }
                            ui.label(RichText::new(meta).color(MUTED).size(12.5));
                        });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if secondary(ui, "Clear").clicked() {
                                action.clear_baseline_rule = Some(b.rule_id.clone());
                            }
                        });
                    });
                    let summary = b
                        .values
                        .iter()
                        .map(|(k, v)| format!("{k}: {}", baseline::format_value(*v, None)))
                        .collect::<Vec<_>>()
                        .join(" · ");
                    if !summary.is_empty() {
                        ui.add_space(2.0);
                        ui.label(RichText::new(summary).color(DIM).size(12.5));
                    }
                }
            });
        });
}

/// A Game Piece Utility Mode is waiting: the crew loads what the robot asked for, then says so.
fn game_piece_card(ui: &mut Ui, mode: &str, prompt: &str, sent: bool, action: &mut BodyAction) {
    card(CARD, YELLOW_EDGE).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            dot(ui, AMBER, 6.0, true);
            ui.label(
                RichText::new(format!("{mode} is waiting for a Game Piece"))
                    .color(Color32::from_rgb(255, 246, 184))
                    .size(15.0)
                    .strong(),
            );
        });
        ui.add_space(6.0);
        ui.label(
            RichText::new("Game Piece loaded?")
                .color(TEXT)
                .size(36.0)
                .strong(),
        );
        ui.add_space(2.0);
        ui.label(RichText::new(prompt).color(MUTED).size(16.0));
        ui.add_space(14.0);
        if sent {
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new().size(18.0).color(ICE));
                ui.label(
                    RichText::new("Sent. Waiting for the robot to start…")
                        .color(MUTED)
                        .size(15.0),
                );
            });
        } else {
            let clicked = ui
                .add(
                    egui::Button::new(
                        RichText::new("Game Piece loaded")
                            .color(Color32::BLACK)
                            .size(18.0)
                            .strong(),
                    )
                    .fill(GREEN)
                    .corner_radius(10)
                    .min_size(Vec2::new(240.0, 48.0)),
                )
                .clicked();
            if clicked {
                action.game_piece_loaded = true;
            }
            ui.add_space(6.0);
            ui.label(
                RichText::new("Hands clear before you press it: the robot runs right away.")
                    .color(MUTED)
                    .size(13.0),
            );
        }
    });
}

fn checklist_card(ui: &mut Ui, app: &mut App) {
    card(CARD, LINE).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Match Checklist")
                    .color(TEXT)
                    .size(19.0)
                    .strong(),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut app.checklist_match_input)
                        .hint_text("Q12")
                        .font(FontId::proportional(16.0))
                        .desired_width(70.0),
                );
                if resp.changed() {
                    app.reload_checklist();
                }
                ui.label(RichText::new("Next Match").color(MUTED).size(14.0));
            });
        });
        ui.add_space(10.0);

        let Some(cfg) = &app.checklist_cfg else {
            ui.label(
                RichText::new("No checklist.yaml in the Deploy Directory.")
                    .color(DIM)
                    .size(14.0),
            );
            return;
        };
        let Some((folder, state)) = &mut app.checklist_state else {
            ui.label(
                RichText::new("Shop day. Type the next Match above to start its checklist.")
                    .color(MUTED)
                    .size(14.0),
            );
            return;
        };

        let done = state.checked_count(&cfg.items);
        let total = cfg.items.len().max(1);
        ui.horizontal(|ui| {
            let w = ui.available_width() - 60.0;
            let (bar, _) = ui.allocate_exact_size(Vec2::new(w, 8.0), Sense::hover());
            ui.painter().rect_filled(bar, 4.0, LINE);
            let fill = Rect::from_min_size(
                bar.min,
                Vec2::new(bar.width() * done as f32 / total as f32, 8.0),
            );
            ui.painter().rect_filled(fill, 4.0, GREEN);
            ui.label(
                RichText::new(format!("{done} of {}", cfg.items.len()))
                    .color(MUTED)
                    .size(14.0)
                    .strong(),
            );
        });
        ui.add_space(10.0);

        let mut changed = false;
        for item in &cfg.items {
            let checked = state.is_checked(&item.id);
            if checklist_row(ui, &item.label, checked).clicked() {
                state.set_checked(&item.id, !checked);
                changed = true;
            }
            ui.add_space(6.0);
        }
        if changed {
            let _ = std::fs::create_dir_all(folder.as_path());
            if let Err(err) = checklist::save_match_state(folder.as_path(), state) {
                app.error_banner = Some(format!("checklist: {err}"));
            }
        }
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .link(RichText::new("Shop day").color(MUTED).size(13.0))
                    .clicked()
                {
                    app.checklist_match_input.clear();
                    app.reload_checklist();
                }
            });
        });
    });
}

/// A tall, easy-to-hit checklist row.
fn checklist_row(ui: &mut Ui, label: &str, checked: bool) -> Response {
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 50.0), Sense::click());
    let p = ui.painter();
    let (bg, edge, fg) = if checked {
        (GREEN_BG, GREEN_EDGE, Color32::from_rgb(183, 235, 208))
    } else if resp.hovered() {
        (Color32::from_rgb(22, 26, 32), EDGE, TEXT)
    } else {
        (WELL, EDGE, TEXT)
    };
    p.rect(
        rect,
        10.0,
        bg,
        Stroke::new(1.0_f32, edge),
        StrokeKind::Inside,
    );
    let bx = Rect::from_center_size(rect.left_center() + Vec2::new(26.0, 0.0), Vec2::splat(22.0));
    if checked {
        p.rect_filled(bx, CornerRadius::same(5), GREEN);
        let s = Stroke::new(2.6_f32, BG);
        let c = bx.center();
        p.line_segment([c + Vec2::new(-5.5, 0.5), c + Vec2::new(-1.5, 4.5)], s);
        p.line_segment([c + Vec2::new(-1.5, 4.5), c + Vec2::new(6.0, -4.5)], s);
    } else {
        p.rect_stroke(
            bx,
            CornerRadius::same(5),
            Stroke::new(1.5_f32, MUTED),
            StrokeKind::Inside,
        );
    }
    p.text(
        rect.left_center() + Vec2::new(50.0, 0.0),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(16.0),
        fg,
    );
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// A small filled triangle: pointing right when closed, down when open.
fn chevron(p: &egui::Painter, c: Pos2, open: bool, color: Color32) {
    let pts = if open {
        vec![
            c + Vec2::new(-5.0, -3.0),
            c + Vec2::new(5.0, -3.0),
            c + Vec2::new(0.0, 3.5),
        ]
    } else {
        vec![
            c + Vec2::new(-3.0, -5.0),
            c + Vec2::new(3.5, 0.0),
            c + Vec2::new(-3.0, 5.0),
        ]
    };
    p.add(egui::Shape::convex_polygon(pts, color, Stroke::NONE));
}

fn ellipsize(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max - 1).collect();
        out.push('…');
        out
    }
}

/// Font family for the big PASS / FAIL words.
const HEAVY: &str = "heavy";

fn heavy() -> FontFamily {
    FontFamily::Name(HEAVY.into())
}

/// Inter Display Black (SIL Open Font License, `assets/fonts/Inter-LICENSE.txt`), the heavy
/// face the design uses for the big PASS / FAIL words.
const INTER_BLACK: &[u8] = include_bytes!("../assets/fonts/InterDisplay-Black.ttf");

fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        HEAVY.to_owned(),
        Arc::new(egui::FontData::from_static(INTER_BLACK)),
    );
    let mut family = vec![HEAVY.to_owned()];
    family.extend(
        fonts
            .families
            .get(&FontFamily::Proportional)
            .cloned()
            .unwrap_or_default(),
    );
    fonts.families.insert(heavy(), family);
    ctx.set_fonts(fonts);
}

pub(crate) fn apply_theme(ctx: &egui::Context) {
    install_fonts(ctx);
    let mut visuals = egui::Visuals::dark();
    visuals.dark_mode = true;
    visuals.panel_fill = PANEL;
    visuals.window_fill = CARD;
    visuals.faint_bg_color = CARD;
    visuals.extreme_bg_color = WELL;
    visuals.override_text_color = Some(TEXT);
    visuals.hyperlink_color = ICE;
    visuals.selection.bg_fill = Color32::from_rgb(70, 64, 10);
    visuals.selection.stroke = Stroke::new(1.0_f32, ICE);
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, LINE);
    visuals.widgets.inactive.bg_fill = CARD;
    visuals.widgets.inactive.weak_bg_fill = CARD;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, EDGE);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(36, 41, 50);
    visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(36, 41, 50);
    visuals.widgets.active.bg_fill = Color32::from_rgb(46, 52, 62);
    visuals.widgets.active.weak_bg_fill = Color32::from_rgb(46, 52, 62);
    visuals.window_corner_radius = 12.into();
    visuals.menu_corner_radius = 10.into();
    ctx.set_visuals(visuals);

    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = Vec2::new(10.0, 8.0);
    style.spacing.button_padding = Vec2::new(14.0, 8.0);
    style.spacing.interact_size.y = 32.0;
    style.text_styles.insert(
        TextStyle::Heading,
        FontId::new(22.0, FontFamily::Proportional),
    );
    style
        .text_styles
        .insert(TextStyle::Body, FontId::new(15.0, FontFamily::Proportional));
    style.text_styles.insert(
        TextStyle::Button,
        FontId::new(14.0, FontFamily::Proportional),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_watch_renders_a_failure_toast_and_clears_it_for_a_new_match() {
        let (tx, updates) = std::sync::mpsc::channel();
        let mut panel = WatchPanel {
            _alive: Arc::new(()),
            clear_handle: Default::default(),
            cleared_gen: 0,
            updates,
            current: Default::default(),
            toast: None,
            rules_sig: String::new(),
            last_rules_check: Instant::now(),
        };
        let ctx = egui::Context::default();
        tx.send((
            0,
            crate::live_watch::Snapshot {
                connected: true,
                fms: Some(false),
                failures: vec!["Brownout".into()],
                ..Default::default()
            },
        ))
        .unwrap();
        let rendered = ctx.run(Default::default(), |ctx| {
            panel.poll(&[]);
            let _ = panel.show_toast(ctx);
        });
        assert!(!rendered.shapes.is_empty());
        assert_eq!(
            panel.toast.as_ref().map(|(_, text)| text.as_str()),
            Some("Brownout")
        );
        panel.clear();
        assert!(panel.toast.is_none());
        assert!(panel.current.failures.is_empty());
        // Pre-clear snapshots still in the channel are ignored.
        tx.send((
            0,
            crate::live_watch::Snapshot {
                connected: true,
                fms: Some(false),
                failures: vec!["Brownout".into()],
                ..Default::default()
            },
        ))
        .unwrap();
        panel.poll(&[]);
        assert!(panel.current.failures.is_empty());
        tx.send((
            1,
            crate::live_watch::Snapshot {
                connected: true,
                fms: Some(false),
                failures: vec!["Brownout".into()],
                ..Default::default()
            },
        ))
        .unwrap();
        panel.poll(&[]);
        assert_eq!(panel.current.failures, vec!["Brownout"]);
        tx.send((
            1,
            crate::live_watch::Snapshot {
                connected: true,
                fms: Some(true),
                ..Default::default()
            },
        ))
        .unwrap();
        let _ = ctx.run(Default::default(), |ctx| {
            panel.poll(&[]);
            let _ = panel.show_toast(ctx);
        });
        assert!(panel.toast.is_none());
        assert!(panel.current.failures.is_empty());
    }

    #[test]
    fn plain_detail_drops_formulas() {
        assert_eq!(
            plain_detail("1 reboot(s) (2 sessions) (expr: reboots == 0 && max_gap_s <= 5.0)"),
            "1 reboot(s) (2 sessions)"
        );
        assert_eq!(
            plain_detail("Comms disables last=1 (need == 0)"),
            "Comms disables last=1"
        );
    }

    #[test]
    fn merge_spans_joins_overlaps() {
        assert_eq!(
            merge_spans(&[[5.0, 9.0], [0.0, 2.0], [1.0, 3.0], [9.05, 12.0]]),
            vec![[0.0, 3.0], [5.0, 12.0]]
        );
    }

    #[test]
    fn when_text_names_the_phase_once() {
        let clock = MatchClock {
            length_s: 160.0,
            auto_s: Some(20.0),
            start_log_s: None,
        };
        assert_eq!(
            when_text(&clock, &[[4.0, 4.5], [45.0, 46.0], [70.0, 71.0]]),
            "Auto 0:04, Teleop 0:45, 1:10"
        );
        assert_eq!(when_text(&clock, &[[133.5, 141.5]]), "Teleop 2:14 for 8 s");
    }

    #[test]
    fn match_name_uses_utility_mode_for_prematch_even_with_empty_event_and_zero_match() {
        let rep = SavedReport {
            kind: "prematch".into(),
            verdict: "green".into(),
            event: Some(String::new()),
            match_number: Some("0".into()),
            utility_mode: Some("SelfTestFriction".into()),
            failures: vec![],
            silenced: vec![],
            eval_ms: None,
            wiring: None,
            clock: None,
            measurements: vec![],
            using_builtin_rules: false,
            log_files: vec![],
            deploy: None,
        };
        assert_eq!(match_name(&rep), "SelfTestFriction");
    }

    #[test]
    fn live_watch_silenced_rule_suppresses_toast_and_active_failures() {
        let (tx, updates) = std::sync::mpsc::channel();
        let mut panel = WatchPanel {
            _alive: Arc::new(()),
            clear_handle: Default::default(),
            cleared_gen: 0,
            updates,
            current: Default::default(),
            toast: None,
            rules_sig: String::new(),
            last_rules_check: Instant::now(),
        };
        let silences = vec![Silence {
            rule_id: "phoenix_firmware".into(),
            title: "Phoenix device firmware".into(),
            matches: 3,
            created_unix: 0,
            used: Vec::new(),
        }];
        tx.send((
            0,
            crate::live_watch::Snapshot {
                connected: true,
                fms: Some(false),
                failures: vec!["Phoenix device firmware — TalonFX-54 on 26.1.1.1".into()],
                failure_items: vec![crate::live_watch::LiveFailure {
                    rule_id: "phoenix_firmware".into(),
                    title: "Phoenix device firmware".into(),
                    detail: "TalonFX-54 on 26.1.1.1".into(),
                }],
                ..Default::default()
            },
        ))
        .unwrap();
        panel.poll(&silences);
        assert!(panel.toast.is_none(), "silenced live rule must not fire toast");
        assert!(unsilenced_live_failures(&panel.current, &silences).is_empty());
        assert_eq!(unsilenced_live_failures(&panel.current, &[]).len(), 1);
    }

    #[test]
    fn prematch_baselines_card_hides_on_feedforward_and_renders_for_baseline_rules() {
        let ff_rep = SavedReport {
            kind: "prematch".into(),
            verdict: "green".into(),
            event: None,
            match_number: None,
            utility_mode: Some("SelfTestFeedforward".into()),
            failures: vec![],
            silenced: vec![],
            eval_ms: None,
            wiring: None,
            clock: None,
            measurements: vec![SavedMeasurement {
                rule_id: "ff_elevator_rms_v".into(),
                name: "RmsVoltageErrorV".into(),
                value: 0.24,
                unit: Some("V".into()),
                rule_title: Some("Elevator FF RMS".into()),
                baseline_eligible: false,
                baseline: None,
            }],
            using_builtin_rules: false,
            log_files: vec![],
            deploy: None,
        };
        let friction_rep = SavedReport {
            kind: "prematch".into(),
            verdict: "red".into(),
            event: None,
            match_number: None,
            utility_mode: Some("SelfTestFriction".into()),
            failures: vec![],
            silenced: vec![],
            eval_ms: None,
            wiring: None,
            clock: None,
            measurements: vec![SavedMeasurement {
                rule_id: "friction_elevator_ks".into(),
                name: "StaticVolts".into(),
                value: 0.42,
                unit: Some("V".into()),
                rule_title: Some("Elevator Static Voltage".into()),
                baseline_eligible: true,
                baseline: Some(baseline::BaselineComparison {
                    baseline_value: 0.304,
                    delta: 0.116,
                    pct_delta: Some(38.15),
                    accepted_unix: 1_768_752_000,
                    note: Some("new elevator belts".into()),
                    ok: false,
                }),
            }],
            using_builtin_rules: false,
            log_files: vec![],
            deploy: None,
        };

        let ctx = egui::Context::default();
        let store = BaselineStore::default();
        let mut note = String::new();
        let mut ff_shown = Vec::new();
        let mut fr_shown = Vec::new();
        let _ = ctx.run(Default::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let mut action = BodyAction::default();
                ff_shown =
                    prematch_baselines_card(ui, &ff_rep, &store, &mut note, None, &mut action);
                fr_shown = prematch_baselines_card(
                    ui,
                    &friction_rep,
                    &store,
                    &mut note,
                    None,
                    &mut action,
                );
            });
        });
        assert!(ff_shown.is_empty());
        assert_eq!(fr_shown, vec!["friction_elevator_ks".to_string()]);
    }

    #[test]
    fn match_name_labels_practice_match_without_q0_or_empty_name() {
        let labeled = SavedReport {
            kind: "postmatch".into(),
            verdict: "green".into(),
            event: None,
            match_number: Some("Practice Match #1 · 14:32".into()),
            utility_mode: Some("PracticeMatch".into()),
            failures: vec![],
            silenced: vec![],
            eval_ms: None,
            wiring: None,
            clock: None,
            measurements: vec![],
            using_builtin_rules: false,
            log_files: vec![],
            deploy: None,
        };
        assert_eq!(match_name(&labeled), "Practice Match #1 · 14:32");
        assert_eq!(
            report_title(&labeled),
            "Postmatch · Practice Match #1 · 14:32"
        );

        let fallback_zero = SavedReport {
            kind: "postmatch".into(),
            verdict: "red".into(),
            event: Some(String::new()),
            match_number: Some("0".into()),
            utility_mode: Some("PracticeMatch".into()),
            failures: vec![],
            silenced: vec![],
            eval_ms: None,
            wiring: None,
            clock: None,
            measurements: vec![],
            using_builtin_rules: false,
            log_files: vec![],
            deploy: None,
        };
        assert_eq!(match_name(&fallback_zero), "Practice Match");
    }

    #[test]
    fn ruleset_hints_and_update_hold_treat_practice_match_like_a_match() {
        let mut hints = RulesetHints::default();
        assert!(hints.is_practice_match_mode("PracticeMatch"));
        assert!(!hints.is_practice_match_mode("PitCheck"));

        let root = std::env::temp_dir().join(format!("pq-ui-hints-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("rules.yaml"),
            r#"
name: custom
header:
  practice_match_mode: ShopMatch
rules:
  - id: cam
    title: Cam
    field: /Cam/Connected
    check: always_true
"#,
        )
        .unwrap();
        hints.refresh(Some(&root));
        assert!(hints.is_practice_match_mode("ShopMatch"));
        assert!(!hints.is_practice_match_mode("PracticeMatch"));
        let _ = std::fs::remove_dir_all(&root);

        // Holding auto-updates during a shop Practice Match (no FMS, match_pending = true).
        let hold = update::hold_reason(&update::Moment {
            fms_attached: false,
            match_pending: true,
            utility_mode: false,
            syncing: false,
            event_day: false,
            idle: Duration::MAX,
            at_launch: true,
        });
        assert_eq!(hold, Some(update::Hold::Match));
    }

    #[test]
    fn unified_status_pill_is_calm_when_cloud_unconfigured_and_alerts_on_real_failure() {
        let mut live = LiveStatus::default();
        live.cloud.state = sync::CloudState::DriveMissing;

        // Robot offline + unconfigured Drive: calm "Robot offline" (DIM), never alarming!
        let st = primary_status(&live, false, None, false, None, None, 0);
        assert_eq!(st.label, "Robot offline");
        assert_eq!(st.kind, StatusKind::Dot(DIM));

        // Robot connected + unconfigured Drive: green "Robot connected" (never amber Drive nag).
        let st = primary_status(&live, true, None, false, None, None, 0);
        assert_eq!(st.label, "Robot connected");
        assert_eq!(st.kind, StatusKind::Dot(GREEN));

        // Cloud off also stays calm.
        live.cloud.state = sync::CloudState::Off;
        let st = primary_status(&live, true, None, false, None, None, 0);
        assert_eq!(st.label, "Robot connected");

        // Actual configured backup failure DOES surface clearly.
        live.cloud.state = sync::CloudState::Failed;
        let st = primary_status(&live, true, None, false, None, None, 0);
        assert_eq!(st.label, "Backup failed");
        assert_eq!(st.kind, StatusKind::Dot(RED));

        // Active Match / Utility Mode still wins priority over everything else.
        live.phase = "In Match (FMS)".into();
        let st = primary_status(&live, true, None, false, None, None, 2);
        assert_eq!(st.label, "In Match (FMS)");
        assert_eq!(st.kind, StatusKind::Pulse(ICE));

        live.phase = "Connected".into();
        live.cloud.state = sync::CloudState::UpToDate;
        let st = primary_status(&live, true, None, false, Some("SelfTest"), None, 0);
        assert_eq!(st.label, "Running SelfTest");
        assert_eq!(st.kind, StatusKind::Pulse(ICE));

        // Live Watch failure surfaces when robot is connected and not in a Match/Utility Mode.
        let st = primary_status(&live, true, None, false, None, None, 1);
        assert_eq!(st.label, "Live Watch · 1 problem");
        assert_eq!(st.kind, StatusKind::Dot(RED));
    }
}
