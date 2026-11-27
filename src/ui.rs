//! Small pit-crew window. eframe for now; a richer toolkit can wait for phase 2.

use crate::checklist::{self, ChecklistConfig, MatchChecklist};
use crate::nt;
use crate::report::{self, SavedReport, SessionEntry};
use crate::settings::{self, Settings};
use crate::sync;
use eframe::egui::{
    self, Color32, FontFamily, FontId, Frame, Margin, RichText, Stroke, TextStyle, Ui, Vec2,
};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const BG: Color32 = Color32::from_rgb(10, 14, 20);
const PANEL: Color32 = Color32::from_rgb(16, 21, 29);
const CARD: Color32 = Color32::from_rgb(24, 31, 42);
const LINE: Color32 = Color32::from_rgb(42, 52, 66);
const TEXT: Color32 = Color32::from_rgb(230, 236, 242);
const MUTED: Color32 = Color32::from_rgb(132, 146, 160);
const ICE: Color32 = Color32::from_rgb(120, 188, 224);
const RED: Color32 = Color32::from_rgb(224, 62, 74);
const GREEN: Color32 = Color32::from_rgb(46, 186, 118);
const AMBER: Color32 = Color32::from_rgb(214, 164, 72);

const CHEZY_Q67: &str =
    r"G:\Shared drives\Popcorn Penguins\RobotLogs\2026-Rebuilt\ChezyChamps\cc_Q67";

pub fn run() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1100.0, 760.0])
            .with_min_inner_size([800.0, 560.0])
            .with_title("Penguin Quality"),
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
    photon_input: String,
    library: PathBuf,
    session: Option<SessionEntry>,
    checklist_cfg: Option<ChecklistConfig>,
    checklist_state: Option<(PathBuf, MatchChecklist)>,
    last_published_key: Option<String>,
    publish_status: Arc<Mutex<String>>,
    last_scan: Instant,
    status: String,
    sync_started: bool,
    themed: bool,
    following_latest: bool,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        apply_theme(&cc.egui_ctx);
        let settings = settings::load();
        let photon_input = settings.photon_hosts.join(", ");
        let library = sync::library_dir();
        let mut app = Self {
            settings,
            photon_input,
            library,
            session: None,
            checklist_cfg: None,
            checklist_state: None,
            last_published_key: None,
            publish_status: Arc::new(Mutex::new("idle".into())),
            last_scan: Instant::now() - Duration::from_secs(10),
            status: "starting".into(),
            sync_started: false,
            themed: true,
            following_latest: true,
        };
        if app.settings.opened_folder.is_none()
            && report::latest_match(&app.library).is_none()
            && Path::new(CHEZY_Q67).is_dir()
        {
            app.settings.opened_folder = Some(PathBuf::from(CHEZY_Q67));
            app.following_latest = false;
            settings::save(&app.settings);
        }
        if app.settings.opened_folder.is_some() {
            app.following_latest = false;
        }
        app.refresh();
        app
    }

    fn reload_checklist(&mut self) {
        self.checklist_cfg = self.deploy().and_then(checklist::load_items);
        let Some(session) = &self.session else {
            self.checklist_state = None;
            return;
        };
        // Shop days (Work Sessions with no competition Match) have no Checklist.
        let Some(match_num) = session
            .postmatch
            .as_ref()
            .and_then(|r| r.match_number.as_deref())
            .filter(|m| !m.trim().is_empty())
        else {
            self.checklist_state = None;
            return;
        };
        let event = session
            .postmatch
            .as_ref()
            .and_then(|r| r.event.as_deref());
        let same = self.checklist_state.as_ref().is_some_and(|(dir, st)| {
            dir == &session.path
                && st.event.as_deref() == event
                && st.match_number == match_num
        });
        if !same {
            let loaded = checklist::load_match_state(&session.path, event, match_num);
            self.checklist_state = Some((session.path.clone(), loaded));
        }
    }

    fn maybe_publish_verdict(&mut self, force: bool) {
        let Some(session) = &self.session else {
            return;
        };
        let Some(rep) = session.latest_report().cloned() else {
            return;
        };
        let key = format!(
            "{}|{}|{}|{:?}|{:?}|{:?}",
            session.path.display(),
            rep.kind,
            rep.verdict,
            rep.event,
            rep.match_number,
            rep.utility_mode
        );
        if !force && self.last_published_key.as_deref() == Some(key.as_str()) {
            return;
        }
        self.last_published_key = Some(key);
        let host = sync::default_robot_host();
        let status = Arc::clone(&self.publish_status);
        if let Ok(mut s) = status.lock() {
            *s = "publishing…".into();
        }
        std::thread::spawn(move || {
            let text = match nt::publish_saved_blocking(&host, &rep) {
                Ok(()) => format!("{}", rep.verdict.to_ascii_uppercase()),
                Err(_) => "robot offline".into(),
            };
            if let Ok(mut s) = status.lock() {
                *s = text;
            }
        });
    }

    fn start_sync(&mut self) {
        if self.sync_started {
            return;
        }
        self.sync_started = true;
        std::thread::spawn(|| {
            if let Err(err) = sync::run(&[]) {
                eprintln!("sync: {err}");
            }
        });
        self.status = "Sync watching".into();
    }

    fn deploy(&self) -> Option<&Path> {
        self.settings.deploy_directory.as_deref()
    }

    fn load_folder(&mut self, path: &Path) -> Option<SessionEntry> {
        match report::session_with_reports(path, self.deploy()) {
            Ok(entry) => Some(entry),
            Err(err) => {
                self.status = format!("evaluate: {err}");
                Some(SessionEntry::from_dir(path))
            }
        }
    }

    fn refresh(&mut self) {
        if let Some(existing) = &self.session {
            if existing.latest_report().is_some()
                && self.settings.opened_folder.as_ref() == Some(&existing.path)
            {
                self.last_scan = Instant::now();
                return;
            }
        }
        if let Some(path) = self.settings.opened_folder.clone() {
            self.session = self.load_folder(&path);
            self.following_latest = false;
        } else if let Some(latest) = report::latest_match(&self.library) {
            self.session = self.load_folder(&latest.path);
            self.following_latest = true;
        } else {
            if let Some(deploy) = self.deploy().map(Path::to_path_buf) {
                if deploy.is_dir() {
                    for session in report::scan_library(&self.library).into_iter().take(12) {
                        let _ = report::session_with_reports(&session.path, Some(&deploy));
                    }
                }
            }
            self.session = report::latest_match(&self.library)
                .and_then(|s| self.load_folder(&s.path));
            self.following_latest = true;
        }
        self.reload_checklist();
        self.maybe_publish_verdict(false);
        self.last_scan = Instant::now();
    }

    fn pick_deploy(&mut self) {
        if let Some(path) = rfd::FileDialog::new()
            .set_title("Deploy Directory")
            .pick_folder()
        {
            self.settings.deploy_directory = Some(path);
            settings::save(&self.settings);
            self.refresh();
        }
    }

    fn save_photon_hosts(&mut self) {
        self.settings.photon_hosts = self
            .photon_input
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        settings::save(&self.settings);
    }

    fn pick_match_folder(&mut self) {
        let mut dialog = rfd::FileDialog::new().set_title("Match folder");
        if let Some(open) = &self.settings.opened_folder {
            dialog = dialog.set_directory(open);
        } else if Path::new(CHEZY_Q67).is_dir() {
            dialog = dialog.set_directory(Path::new(CHEZY_Q67).parent().unwrap_or(Path::new(CHEZY_Q67)));
        }
        if let Some(path) = dialog.pick_folder() {
            self.settings.opened_folder = Some(path);
            self.following_latest = false;
            settings::save(&self.settings);
            self.refresh();
        }
    }

    fn follow_latest(&mut self) {
        self.settings.opened_folder = None;
        self.following_latest = true;
        settings::save(&self.settings);
        self.refresh();
    }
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
        if self.last_scan.elapsed() > Duration::from_millis(800) {
            self.refresh();
        }
        ctx.request_repaint_after(Duration::from_millis(400));

        egui::TopBottomPanel::top("top")
            .frame(Frame::NONE.fill(PANEL).inner_margin(Margin::symmetric(20, 14)))
            .show(ctx, |ui| header(ui, self));

        egui::TopBottomPanel::bottom("bottom")
            .frame(Frame::NONE.fill(PANEL).inner_margin(Margin::symmetric(20, 12)))
            .show(ctx, |ui| footer(ui, self));

        egui::CentralPanel::default()
            .frame(Frame::NONE.fill(BG).inner_margin(Margin::same(28)))
            .show(ctx, |ui| detail(ui, self));
    }
}

fn header(ui: &mut Ui, app: &mut App) {
    ui.horizontal(|ui| {
        ui.label(RichText::new("Penguin Quality").color(ICE).size(22.0).strong());
        ui.add_space(12.0);
        chip(ui, "Sync", &app.status, ICE);
        let pub_text = app
            .publish_status
            .lock()
            .map(|s| s.clone())
            .unwrap_or_else(|_| "idle".into());
        let pub_color = match pub_text.as_str() {
            "GREEN" => GREEN,
            "RED" => RED,
            _ => MUTED,
        };
        chip(ui, "Robot LED", &pub_text, pub_color);
        let source = if app.following_latest {
            "latest Match"
        } else {
            "opened folder"
        };
        chip(ui, "Showing", source, MUTED);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .add(egui::Button::new(RichText::new("Open match folder").color(BG).strong()).fill(ICE))
                .clicked()
            {
                app.pick_match_folder();
            }
            if app.session.as_ref().and_then(|s| s.latest_report()).is_some()
                && ui
                    .add(egui::Button::new(RichText::new("Publish LED").color(TEXT)).fill(CARD))
                    .clicked()
            {
                app.maybe_publish_verdict(true);
            }
            if !app.following_latest
                && ui
                    .add(egui::Button::new(RichText::new("Latest match").color(TEXT)).fill(CARD))
                    .clicked()
            {
                app.follow_latest();
            }
        });
    });
}

fn footer(ui: &mut Ui, app: &mut App) {
    ui.vertical(|ui| {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Deploy Directory").color(MUTED).size(13.0));
            let path = app
                .settings
                .deploy_directory
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "not set — pick the robot deploy folder".into());
            ui.label(RichText::new(path).color(TEXT).size(13.0));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add(egui::Button::new(RichText::new("Browse").color(BG).strong()).fill(ICE))
                    .clicked()
                {
                    app.pick_deploy();
                }
            });
        });
        ui.horizontal(|ui| {
            ui.label(RichText::new("PhotonVision hosts").color(MUTED).size(13.0));
            let edit = ui.add(
                egui::TextEdit::singleline(&mut app.photon_input)
                    .hint_text("photonvision.local (comma-separated, or set photon: in deploy rules.yaml)")
                    .desired_width(420.0),
            );
            if edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                app.save_photon_hosts();
            }
            if ui
                .add(egui::Button::new(RichText::new("Save").color(TEXT)).fill(CARD))
                .clicked()
            {
                app.save_photon_hosts();
            }
        });
    });
}

fn detail(ui: &mut Ui, app: &mut App) {
    let Some(session) = app.session.clone() else {
        empty_state(
            ui,
            "No Match yet",
            "Sync a Match from the robot, or open a match folder (Chezy Champs cc_Q67, etc.).",
        );
        return;
    };
    let report = session.latest_report();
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
                if app.settings.deploy_directory.is_none() {
                    ui.label(
                        RichText::new("Set the Deploy Directory to write the first Report.")
                            .color(AMBER),
                    );
                } else {
                    ui.label(
                        RichText::new(
                            "No Prematch Utility Mode and no FMS Match in this folder.",
                        )
                        .color(MUTED),
                    );
                }
            }
        });

    if let (Some(cfg), Some((folder, state))) = (&app.checklist_cfg, &mut app.checklist_state) {
        ui.add_space(16.0);
        let done = state.checked_count(&cfg.items);
        let total = cfg.items.len();
        Frame::NONE
            .fill(CARD)
            .corner_radius(12)
            .inner_margin(Margin::symmetric(18, 14))
            .stroke(Stroke::new(1.0_f32, LINE))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("Match Checklist ({done}/{total})"))
                            .color(ICE)
                            .size(15.0)
                            .strong(),
                    );
                    ui.label(
                        RichText::new("· human checkoffs, does not affect Verdict")
                            .color(MUTED)
                            .size(12.0),
                    );
                });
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
                    if let Err(err) = checklist::save_match_state(folder, state) {
                        app.status = format!("checklist: {err}");
                    }
                }
            });
    }

    ui.add_space(16.0);
    match report {
        Some(r) if r.is_red() => failures(ui, r),
        Some(_) => {
            ui.label(
                RichText::new("No Failures. Pit does not need to act.")
                    .color(GREEN)
                    .size(16.0),
            );
        }
        None => {}
    }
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

fn failures(ui: &mut Ui, report: &SavedReport) {
    ui.label(RichText::new("Failures").color(MUTED).size(13.0));
    ui.add_space(8.0);
    egui::ScrollArea::vertical().show(ui, |ui| {
        for fail in &report.failures {
            Frame::NONE
                .fill(CARD)
                .corner_radius(12)
                .inner_margin(Margin::symmetric(16, 14))
                .stroke(Stroke::new(1.0_f32, Color32::from_rgb(80, 28, 34)))
                .show(ui, |ui| {
                    ui.label(RichText::new(&fail.title).color(RED).size(18.0).strong());
                    ui.label(RichText::new(&fail.detail).color(TEXT).size(14.0));
                    if let Some(note) = &fail.note {
                        ui.label(RichText::new(note).color(MUTED).size(13.0));
                    }
                });
            ui.add_space(8.0);
        }
    });
}

fn empty_state(ui: &mut Ui, title: &str, body: &str) {
    ui.centered_and_justified(|ui| {
        ui.vertical_centered(|ui| {
            ui.label(RichText::new(title).color(TEXT).size(24.0).strong());
            ui.add_space(8.0);
            ui.label(RichText::new(body).color(MUTED).size(15.0));
        });
    });
}

fn chip(ui: &mut Ui, key: &str, value: &str, color: Color32) {
    Frame::NONE
        .fill(CARD)
        .corner_radius(8)
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(key).color(MUTED).size(12.0));
                ui.label(RichText::new(value).color(color).size(12.0).strong());
            });
        });
}

fn apply_theme(ctx: &egui::Context) {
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
