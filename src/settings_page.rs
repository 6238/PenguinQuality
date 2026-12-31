//! Settings: where things are saved, the Drive backup and what has reached it, and where Sync
//! looks for the robot. Saved to `settings.json`; Sync reads them again on its next pass.
//! Environment variables (the Match Simulator sandbox uses them) still win, and say so.

use super::{ago, card, secondary, App, AMBER, CARD, DIM, GREEN, ICE, LINE, MUTED, RED, TEXT};
use crate::settings;
use crate::sync::{self, CloudState, CloudStatus};
use crate::update;
use eframe::egui::{self, Align, Color32, Layout, RichText, Ui};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

/// How many Days the backup list shows before "Show all".
const DAYS_SHOWN: usize = 10;

pub(super) fn settings_view(ui: &mut Ui, app: &mut App) {
    let cloud = app.live().cloud;
    cloud_card(ui, app, &cloud);
    ui.add_space(18.0);
    locations_card(ui, app);
    ui.add_space(18.0);
    robot_card(ui, app);
    ui.add_space(18.0);
    updates_card(ui, app);
    ui.add_space(18.0);
    diagnostics_card(ui, app);
    ui.add_space(12.0);
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(format!("Saved in {}", settings::settings_path().display()))
                .color(DIM)
                .size(12.5),
        );
        if ui
            .link(RichText::new("Open").color(MUTED).size(12.5))
            .clicked()
        {
            open_folder(&settings::app_data_dir());
        }
        ui.add_space(12.0);
        ui.label(RichText::new("·").color(DIM).size(12.5));
        ui.add_space(12.0);
        if ui
            .link(RichText::new("Run setup again").color(MUTED).size(12.5))
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .clicked()
        {
            app.setup = Some(super::setup_wizard::SetupWizard::replay_all());
        }
    });
}

/// The short header text and its color for the backup state.
pub(super) fn cloud_summary(c: &CloudStatus) -> (String, Color32) {
    if c.open() > 0 && matches!(c.state, CloudState::UpToDate | CloudState::Offline) {
        let network = if c.state == CloudState::Offline {
            "Offline - "
        } else {
            ""
        };
        return (format!("{network}{} open Log File(s)", c.open()), DIM);
    }
    let waiting = c.waiting();
    let files = |n: usize| {
        if n == 1 {
            "1 file".to_string()
        } else {
            format!("{n} files")
        }
    };
    let via_api = c.google_account.is_some();
    match c.state {
        CloudState::Checking => ("Backup: checking".into(), DIM),
        CloudState::Off => ("Backup off".into(), DIM),
        CloudState::BackingUp => (format!("Backing up {}", files(waiting)), ICE),
        CloudState::UpToDate => {
            let verb = if via_api {
                "Backed up to Google Drive"
            } else {
                "Copied to Drive folder"
            };
            match c.last_ok {
                Some(t) => (format!("{verb} · {}", ago(unix(t))), GREEN),
                None => (verb.into(), GREEN),
            }
        }
        CloudState::Offline if waiting > 0 => {
            (format!("Offline · {} waiting", files(waiting)), AMBER)
        }
        CloudState::Offline => (
            if via_api {
                "Offline · Drive up to date".into()
            } else {
                "Offline · Drive handles uploads".into()
            },
            DIM,
        ),
        CloudState::DriveMissing => ("Not configured".into(), DIM),
        CloudState::Failed => ("Backup failed".into(), RED),
    }
}

fn unix(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn title(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).color(TEXT).size(19.0).strong());
    ui.add_space(10.0);
}

fn label_w(ui: &mut Ui, text: &str) {
    ui.allocate_ui_with_layout(
        egui::Vec2::new(190.0, 22.0),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.set_min_width(190.0);
            ui.label(RichText::new(text).color(MUTED).size(14.0));
        },
    );
}

fn path_text(ui: &mut Ui, path: &Path, is_default: bool) {
    let mut text = RichText::new(path.display().to_string())
        .color(TEXT)
        .size(14.0);
    if is_default {
        text = RichText::new(format!("{}  (default)", path.display()))
            .color(MUTED)
            .size(14.0);
    }
    ui.add(egui::Label::new(text).truncate())
        .on_hover_text(path.display().to_string());
}

fn env_note(ui: &mut Ui, var: &str) {
    ui.label(
        RichText::new(format!(
            "Set by {var}, so changes here wait until it's unset."
        ))
        .color(AMBER)
        .size(12.5),
    );
}

fn env_set(var: &str) -> bool {
    std::env::var_os(var).is_some_and(|v| !v.is_empty())
}

pub(super) fn pick(title: &str, start: Option<&Path>) -> Option<PathBuf> {
    let mut d = rfd::FileDialog::new().set_title(title);
    if let Some(s) = start.filter(|s| s.is_dir()) {
        d = d.set_directory(s);
    }
    d.pick_folder()
}

pub(super) fn open_folder(path: &Path) {
    let cmd = if cfg!(windows) {
        "explorer"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let _ = Command::new(cmd).arg(path).spawn();
}

fn cloud_card(ui: &mut Ui, app: &mut App, c: &CloudStatus) {
    card(CARD, LINE).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label(RichText::new("Cloud backup").color(TEXT).size(19.0).strong());
            ui.add_space(10.0);
            let (text, color) = cloud_summary(c);
            ui.label(RichText::new(text).color(color).size(14.0));
            if c.state == CloudState::BackingUp {
                ui.add(egui::Spinner::new().size(14.0).color(ICE));
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let can = (c.folder.is_some() || crate::gdrive::is_signed_in())
                    && c.state != CloudState::BackingUp;
                let resp = ui.add_enabled(can, egui::Button::new(
                    RichText::new("Back up now").color(TEXT).size(14.0),
                ).min_size(egui::Vec2::new(0.0, 32.0)));
                if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                    if let Ok(mut st) = app.live.lock() {
                        if settings::is_sandboxed() { st.backup_now = true; } else { crate::background::request_backup_now(); }
                        st.cloud.state = CloudState::Checking;
                    }
                }
            });
        });
        ui.add_space(10.0);

        let env_locked = sync::cloud_env().is_some();
        ui.horizontal(|ui| {
            label_w(ui, "Back up to Google Drive");
            let mut on = !app.settings.cloud_off;
            let resp = ui.add_enabled(!env_locked, egui::Checkbox::without_text(&mut on));
            if resp.changed() {
                app.settings.cloud_off = !on;
                save_and_nudge(app);
            }
        });

        let signed_in_email = crate::gdrive::signed_in_email();
        let (auth_busy, auth_error) = app
            .gdrive_auth
            .lock()
            .map(|a| (a.in_progress, a.error.clone()))
            .unwrap_or((false, None));
        ui.horizontal(|ui| {
            label_w(ui, "Google account");
            if let Some(email) = &signed_in_email {
                ui.label(RichText::new(email).color(GREEN).size(14.0).strong());
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if !env_locked && secondary(ui, "Sign out").clicked() {
                        crate::gdrive::sign_out();
                        if let Ok(mut a) = app.gdrive_auth.lock() {
                            a.error = None;
                        }
                        save_and_nudge(app);
                    }
                });
            } else if auth_busy {
                ui.add(egui::Spinner::new().size(14.0).color(ICE));
                ui.label(
                    RichText::new("Finish signing in in your browser…")
                        .color(MUTED)
                        .size(14.0),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if secondary(ui, "Cancel").clicked() {
                        if let Ok(a) = app.gdrive_auth.lock() {
                            if let Some(flag) = &a.cancel {
                                flag.store(true, std::sync::atomic::Ordering::Relaxed);
                            }
                        }
                    }
                });
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(200));
            } else {
                let configured = crate::gdrive::is_configured();
                let resp = ui
                    .add_enabled(
                        !env_locked && configured,
                        egui::Button::new(
                            RichText::new("Sign in with Google")
                                .color(if configured {
                                    Color32::from_rgb(16, 19, 23)
                                } else {
                                    MUTED
                                })
                                .size(14.0)
                                .strong(),
                        )
                        .fill(if configured { ICE } else { LINE })
                        .min_size(egui::Vec2::new(0.0, 30.0)),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                if resp.clicked() {
                    start_google_sign_in(app, ui.ctx().clone());
                }
                if !configured {
                    ui.label(
                        RichText::new("Needs OAuth client (google-oauth.json or release build)")
                            .color(DIM)
                            .size(12.5),
                    );
                }
            }
        });
        if let Some(err) = &auth_error {
            ui.label(RichText::new(err).color(RED).size(13.0));
        }

        if signed_in_email.is_some() {
            ui.horizontal(|ui| {
                label_w(ui, "Shared Drive folder");
                let resp = ui.add_enabled(
                    !env_locked,
                    egui::TextEdit::singleline(&mut app.gdrive_path_input)
                        .hint_text(crate::gdrive::DEFAULT_DRIVE_PATH)
                        .desired_width(ui.available_width().max(240.0)),
                );
                let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if resp.lost_focus() || enter {
                    let trimmed = app.gdrive_path_input.trim().to_string();
                    let next = (!trimmed.is_empty()).then_some(trimmed);
                    if next != app.settings.google_drive_path {
                        app.settings.google_drive_path = next;
                        save_and_nudge(app);
                    }
                }
            });
        } else {
            ui.horizontal(|ui| {
                label_w(ui, "Mounted cloud folder");
                let shown = sync::default_cloud_dir();
                let is_default = !env_locked && app.settings.cloud_directory.is_none();
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if !env_locked {
                        if app.settings.cloud_directory.is_some()
                            && ui.link(RichText::new("Use team folder").color(MUTED).size(13.0)).clicked()
                        {
                            app.settings.cloud_directory = None;
                            save_and_nudge(app);
                        }
                        if secondary(ui, "Choose…").clicked() {
                            if let Some(p) = pick("Back up the Library to this Drive folder", Some(&shown)) {
                                app.settings.cloud_directory = Some(p);
                                save_and_nudge(app);
                            }
                        }
                    }
                    if shown.is_dir() && secondary(ui, "Open").clicked() {
                        open_folder(&shown);
                    }
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        path_text(ui, &shown, is_default);
                    });
                });
            });
        }
        if env_locked {
            env_note(ui, "PENGUIN_QUALITY_CLOUD");
        }
        if let Some(err) = &c.error {
            ui.add_space(6.0);
            ui.label(RichText::new(err).color(RED).size(13.0));
        }
        if c.state == CloudState::DriveMissing {
            ui.add_space(6.0);
            ui.label(
                RichText::new("Optional. Sign in with Google above, or choose any synced cloud folder (Google Drive, OneDrive, Dropbox, etc.).")
                    .color(MUTED)
                    .size(13.0),
            );
        }
        if let Some((n, t)) = c.last_copied {
            ui.add_space(6.0);
            ui.label(
                RichText::new(format!(
                    "Last copied {} file{} · {}",
                    n,
                    if n == 1 { "" } else { "s" },
                    ago(unix(t))
                ))
                .color(DIM)
                .size(13.0),
            );
        }

        if !c.days.is_empty() {
            ui.add_space(14.0);
            ui.separator();
            ui.add_space(6.0);
            let show_all = app.settings_show_all_days;
            let n = if show_all { c.days.len() } else { c.days.len().min(DAYS_SHOWN) };
            egui::Grid::new("cloud-days")
                .num_columns(3)
                .spacing([28.0, 6.0])
                .show(ui, |ui| {
                    for h in ["Day", "Files", "In Drive"] {
                        ui.label(RichText::new(h).color(DIM).size(12.5));
                    }
                    ui.end_row();
                    for d in &c.days[..n] {
                        ui.label(RichText::new(&d.day).color(TEXT).size(14.0));
                        ui.label(RichText::new(d.files.to_string()).color(MUTED).size(14.0));
                        let (t, col) = if d.open > 0 {
                            (format!("{} open, {} waiting", d.open, d.waiting), DIM)
                        } else if d.waiting == 0 {
                            ("In Drive folder".to_string(), GREEN)
                        } else if d.waiting == d.files {
                            ("Not yet".to_string(), AMBER)
                        } else {
                            (format!("{} waiting", d.waiting), AMBER)
                        };
                        ui.label(RichText::new(t).color(col).size(14.0));
                        ui.end_row();
                    }
                });
            if c.days.len() > DAYS_SHOWN {
                let t = if show_all {
                    "Show fewer".to_string()
                } else {
                    format!("Show all {} Days", c.days.len())
                };
                if ui.link(RichText::new(t).color(MUTED).size(13.0)).clicked() {
                    app.settings_show_all_days = !show_all;
                }
            }
        }
    });
}

fn locations_card(ui: &mut Ui, app: &mut App) {
    card(CARD, LINE).show(ui, |ui| {
        ui.set_width(ui.available_width());
        title(ui, "Save locations");

        ui.horizontal(|ui| {
            label_w(ui, "Library");
            let shown = app.library.clone();
            let is_default = app.settings.library_directory.is_none();
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if !is_default
                    && ui.link(RichText::new("Use default").color(MUTED).size(13.0)).clicked()
                {
                    app.settings.library_directory = None;
                    library_changed(app);
                }
                if secondary(ui, "Choose…").clicked() {
                    if let Some(p) = pick("Keep synced Days in this folder", Some(&shown)) {
                        app.settings.library_directory = Some(p);
                        library_changed(app);
                    }
                }
                if secondary(ui, "Open").clicked() {
                    let _ = std::fs::create_dir_all(&shown);
                    open_folder(&shown);
                }
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    path_text(ui, &shown, is_default);
                });
            });
        });
        ui.horizontal(|ui| {
            label_w(ui, "");
            ui.label(
                RichText::new("Days already synced stay where they are. Move them yourself if you change this.")
                    .color(DIM)
                    .size(12.5),
            );
        });
        ui.add_space(8.0);

        ui.horizontal(|ui| {
            label_w(ui, "Season folder");
            let season = app.settings.season_directory.clone();
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if season.is_some()
                    && ui.link(RichText::new("Clear").color(MUTED).size(13.0)).clicked()
                {
                    app.settings.season_directory = None;
                    settings::save(&app.settings);
                }
                if secondary(ui, "Choose…").clicked() {
                    if let Some(p) = pick("Season folder (where Open… starts)", season.as_deref()) {
                        app.settings.season_directory = Some(p);
                        settings::save(&app.settings);
                    }
                }
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| match &season {
                    Some(p) => path_text(ui, p, false),
                    None => {
                        ui.label(RichText::new("Not set").color(DIM).size(14.0));
                    }
                });
            });
        });
    });
}

fn robot_card(ui: &mut Ui, app: &mut App) {
    card(CARD, LINE).show(ui, |ui| {
        ui.set_width(ui.available_width());
        title(ui, "Robot and sources");

        ui.horizontal(|ui| {
            label_w(ui, "Robot address");
            if env_set("PENGUIN_QUALITY_ROBOT") {
                ui.label(
                    RichText::new(sync::default_robot_host())
                        .color(TEXT)
                        .size(14.0),
                );
                return;
            }
            let resp = ui.add(
                egui::TextEdit::singleline(&mut app.robot_input)
                    .hint_text(RichText::new("robot.local").color(DIM))
                    .desired_width(260.0),
            );
            if resp.lost_focus() {
                let v = app.robot_input.trim().to_string();
                let new = (!v.is_empty()).then_some(v);
                if new != app.settings.robot_host {
                    app.settings.robot_host = new;
                    settings::save(&app.settings);
                    app.watch = super::WatchPanel::new(ui.ctx().clone());
                }
            }
        });
        if env_set("PENGUIN_QUALITY_ROBOT") {
            env_note(ui, "PENGUIN_QUALITY_ROBOT");
        }
        if ui
            .checkbox(
                &mut app.settings.live_watch_led,
                "Live Watch · turn robot LEDs red on failure in the pit",
            )
            .changed()
        {
            settings::save(&app.settings);
        }
        ui.add_space(4.0);

        ui.horizontal(|ui| {
            label_w(ui, "PhotonVision hosts");
            let resp = ui.add(
                egui::TextEdit::singleline(&mut app.photon_input)
                    .hint_text(RichText::new("photonvision.local").color(DIM))
                    .desired_width(260.0),
            );
            if resp.lost_focus() {
                let hosts: Vec<String> = app
                    .photon_input
                    .split(',')
                    .map(|h| h.trim().to_string())
                    .filter(|h| !h.is_empty())
                    .collect();
                if hosts != app.settings.photon_hosts {
                    app.settings.photon_hosts = hosts;
                    settings::save(&app.settings);
                }
            }
            ui.label(
                RichText::new("Comma-separated. photon: in rules.yaml wins.")
                    .color(DIM)
                    .size(12.5),
            );
        });
        ui.add_space(4.0);

        ui.horizontal(|ui| {
            label_w(ui, "Driver Station logs");
            let shown = sync::default_ds_dir();
            let locked = env_set("PENGUIN_QUALITY_DS");
            let is_default = !locked && app.settings.ds_directory.is_none();
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if !locked {
                    if app.settings.ds_directory.is_some()
                        && ui
                            .link(RichText::new("Use default").color(MUTED).size(13.0))
                            .clicked()
                    {
                        app.settings.ds_directory = None;
                        settings::save(&app.settings);
                    }
                    if secondary(ui, "Choose…").clicked() {
                        if let Some(p) = pick("Driver Station log folder", Some(&shown)) {
                            app.settings.ds_directory = Some(p);
                            settings::save(&app.settings);
                        }
                    }
                }
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    path_text(ui, &shown, is_default);
                });
            });
        });
        if env_set("PENGUIN_QUALITY_DS") {
            env_note(ui, "PENGUIN_QUALITY_DS");
        }
        ui.add_space(4.0);

        ui.horizontal(|ui| {
            label_w(ui, "Rules (Deploy Directory)");
            let (path, source) = app.active_rules_info();
            let is_override = app.settings.deploy_directory.is_some();
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if is_override
                    && ui
                        .link(RichText::new("Use the robot's").color(MUTED).size(13.0))
                        .clicked()
                {
                    app.use_robot_deploy();
                }
                if secondary(ui, "Choose…").clicked() {
                    app.pick_deploy();
                }
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| match source {
                    crate::report::RulesSource::RobotCache => {
                        let resp = ui.label(
                            RichText::new("From the robot's Deploy Directory")
                                .color(TEXT)
                                .size(14.0),
                        );
                        if let Some(p) = &path {
                            resp.on_hover_text(p.display().to_string());
                        }
                    }
                    crate::report::RulesSource::Override => {
                        if let Some(p) = &path {
                            path_text(ui, p, false);
                        }
                    }
                    crate::report::RulesSource::BuiltinDefault => {
                        ui.label(
                            RichText::new("Built-in defaults (no rules.yaml)")
                                .color(ICE)
                                .size(14.0),
                        )
                        .on_hover_text(
                            "Add src/main/deploy/rules.yaml to your robot project's Deploy Directory to customize rules.",
                        );
                    }
                });
            });
        });
    });
}

/// The version, the update state, "Check now", and the beta channel. Quiet on purpose: a failed
/// check is one grey line here and nowhere else.
fn updates_card(ui: &mut Ui, app: &mut App) {
    let st = app.update.lock().map(|s| s.clone()).unwrap_or_default();
    card(CARD, LINE).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label(RichText::new("Updates").color(TEXT).size(19.0).strong());
            ui.add_space(10.0);
            let (text, color) = if st.restarting {
                ("Restarting…".to_string(), ICE)
            } else if let Some(v) = &st.downloading {
                (format!("Downloading {v}"), ICE)
            } else if st.checking {
                ("Checking…".to_string(), DIM)
            } else if let Some(v) = &st.ready {
                (format!("{v} ready"), ICE)
            } else if let Some(v) = &st.available {
                (format!("{v} available"), MUTED)
            } else if st.last_error.is_some() {
                ("Couldn't check".to_string(), DIM)
            } else if st.last_check.is_some() {
                ("Up to date".to_string(), GREEN)
            } else {
                (String::new(), DIM)
            };
            ui.label(RichText::new(text).color(color).size(14.0));
        });
        ui.add_space(10.0);

        ui.horizontal(|ui| {
            label_w(ui, "Version");
            ui.label(
                RichText::new(format!("Penguin Quality {}", update::VERSION))
                    .color(TEXT)
                    .size(14.0),
            );
        });
        if let Some(v) = &st.ready {
            let hold = app.update_hold(true);
            ui.horizontal(|ui| {
                label_w(ui, "");
                let why = app
                    .update_hold(false)
                    .map(|h| h.text())
                    .unwrap_or("Installing now");
                ui.label(
                    RichText::new(format!("{v} is downloaded. {why}."))
                        .color(MUTED)
                        .size(13.0),
                );
            });
            if hold.is_none() {
                ui.horizontal(|ui| {
                    label_w(ui, "");
                    if secondary(ui, "Restart to update").clicked() {
                        app.last_input = std::time::Instant::now() - update::IDLE_BEFORE_APPLY;
                        let ctx = ui.ctx().clone();
                        app.maybe_apply_update(&ctx, true);
                    }
                });
            }
        }
        ui.add_space(4.0);

        ui.horizontal(|ui| {
            label_w(ui, "");
            let busy =
                update::disabled() || st.checking || st.downloading.is_some() || st.restarting;
            if ui
                .add_enabled(
                    !busy,
                    egui::Button::new(RichText::new("Check now").color(TEXT).size(14.0))
                        .fill(Color32::TRANSPARENT)
                        .corner_radius(8)
                        .min_size(egui::Vec2::new(0.0, 36.0)),
                )
                .clicked()
            {
                if let Ok(mut s) = app.update.lock() {
                    s.check_now = true;
                    s.checking = true;
                }
            }
            ui.add_space(12.0);
            let mut beta = app.settings.update_beta;
            if ui
                .checkbox(
                    &mut beta,
                    RichText::new("Beta channel (pre-releases)")
                        .color(MUTED)
                        .size(14.0),
                )
                .changed()
            {
                app.settings.update_beta = beta;
                settings::save(&app.settings);
                if let Ok(mut s) = app.update.lock() {
                    s.check_now = true;
                }
            }
        });

        let mut quiet = Vec::new();
        if let Some(t) = st.last_check {
            quiet.push(format!("Last checked {}", ago(unix(t))));
        }
        if let Some(e) = &st.last_error {
            quiet.push(e.clone());
        }
        if !quiet.is_empty() {
            ui.horizontal(|ui| {
                label_w(ui, "");
                ui.label(RichText::new(quiet.join(" · ")).color(DIM).size(12.5));
            });
        }
        if let Some(why) = &st.blocked {
            ui.horizontal(|ui| {
                label_w(ui, "");
                ui.label(RichText::new(why).color(DIM).size(12.5));
            });
        }
        if let Some(note) = &st.note {
            ui.horizontal(|ui| {
                label_w(ui, "");
                ui.label(RichText::new(note).color(AMBER).size(12.5));
            });
        }
        if std::env::var_os(update::URL_ENV).is_some() {
            ui.horizontal(|ui| {
                label_w(ui, "");
                ui.label(
                    RichText::new(format!("Checking {}", update::releases_url()))
                        .color(AMBER)
                        .size(12.5),
                );
            });
        }
    });
}

fn diagnostics_card(ui: &mut Ui, app: &mut App) {
    let (mut include_day, busy, message, last_exported) = app
        .diag_ui
        .lock()
        .map(|d| {
            (
                d.include_latest_day,
                d.busy,
                d.message.clone(),
                d.last_exported.clone(),
            )
        })
        .unwrap_or((true, false, None, None));
    let crashes = crate::diagnostics::crash_count();

    card(CARD, LINE).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Diagnostics & bug reports")
                    .color(TEXT)
                    .size(19.0)
                    .strong(),
            );
            if crashes > 0 {
                ui.add_space(10.0);
                ui.label(
                    RichText::new(format!(
                        "{crashes} crash report{} recorded",
                        if crashes == 1 { "" } else { "s" }
                    ))
                    .color(RED)
                    .size(13.5)
                    .strong(),
                );
            }
        });
        ui.add_space(6.0);
        ui.label(
            RichText::new("Bundles local activity, Sync logs, crash reports, and cached Rules into one .zip (never includes Google sign-in tokens or raw .wpilog files).")
                .color(MUTED)
                .size(13.5),
        );
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            label_w(ui, "Latest Day summary");
            if ui
                .checkbox(&mut include_day, "Include latest Day's Timeline & Reports")
                .changed()
            {
                if let Ok(mut d) = app.diag_ui.lock() {
                    d.include_latest_day = include_day;
                }
            }
        });
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ui
                .add_enabled(
                    !busy,
                    egui::Button::new(RichText::new("Export diagnostics (.zip)").color(TEXT).size(14.0))
                        .min_size(egui::Vec2::new(0.0, 32.0)),
                )
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                let default_name = crate::diagnostics::default_bundle_filename();
                let mut dialog = rfd::FileDialog::new()
                    .set_title("Save Penguin Quality diagnostics bundle")
                    .set_file_name(&default_name)
                    .add_filter("ZIP archive", &["zip"]);
                if let Some(desktop) = std::env::var_os("USERPROFILE")
                    .map(|p| PathBuf::from(p).join("Desktop"))
                    .filter(|p| p.is_dir())
                {
                    dialog = dialog.set_directory(desktop);
                }
                if let Some(dest) = dialog.save_file() {
                    let res = crate::diagnostics::export_bundle(&dest, include_day);
                    if let Ok(mut d) = app.diag_ui.lock() {
                        match res {
                            Ok(bytes) => {
                                d.message = Some((
                                    true,
                                    format!(
                                        "Saved {} ({:.0} KB)",
                                        dest.display(),
                                        (bytes as f64 / 1024.0).max(1.0)
                                    ),
                                ));
                                d.last_exported = Some(dest);
                            }
                            Err(e) => {
                                d.message = Some((false, format!("Export failed: {e}")));
                            }
                        }
                    }
                }
            }

            let cloud_ready = !app.settings.cloud_off
                && (crate::gdrive::is_signed_in() || sync::resolve_cloud().is_some_and(|p| p.is_dir()));
            if ui
                .add_enabled(
                    !busy && cloud_ready,
                    egui::Button::new(RichText::new("Send to team Drive").color(TEXT).size(14.0))
                        .min_size(egui::Vec2::new(0.0, 32.0)),
                )
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text("Upload a diagnostics .zip to _diagnostics/ in your team Drive")
                .clicked()
            {
                let state = std::sync::Arc::clone(&app.diag_ui);
                let ctx = ui.ctx().clone();
                if let Ok(mut d) = state.lock() {
                    d.busy = true;
                    d.message = Some((true, "Sending diagnostics to team Drive…".into()));
                }
                std::thread::spawn(move || {
                    let res = crate::diagnostics::send_bundle_to_team_drive(include_day);
                    if let Ok(mut d) = state.lock() {
                        d.busy = false;
                        d.message = Some(match res {
                            Ok(msg) => (true, msg),
                            Err(e) => (false, format!("Couldn't send diagnostics: {e}")),
                        });
                    }
                    ctx.request_repaint();
                });
            }

            if secondary(ui, "Open GitHub Issue").clicked() {
                crate::diagnostics::open_github_issue();
            }

            if busy {
                ui.add(egui::Spinner::new().size(16.0).color(ICE));
            }
        });

        if let Some((ok, text)) = &message {
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(text)
                        .color(if *ok { GREEN } else { RED })
                        .size(13.0),
                );
                if let Some(p) = &last_exported {
                    if let Some(parent) = p.parent() {
                        if ui
                            .link(RichText::new("Open folder").color(MUTED).size(13.0))
                            .clicked()
                        {
                            open_folder(parent);
                        }
                    }
                }
            });
        }
    });
}

pub(super) fn start_google_sign_in(app: &mut App, ctx: egui::Context) {
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    if let Ok(mut a) = app.gdrive_auth.lock() {
        if a.in_progress {
            return;
        }
        a.in_progress = true;
        a.cancel = Some(std::sync::Arc::clone(&cancel));
        a.error = None;
    }
    let auth_ui = std::sync::Arc::clone(&app.gdrive_auth);
    let live = std::sync::Arc::clone(&app.live);
    std::thread::spawn(move || {
        let res = crate::gdrive::sign_in_interactive(cancel);
        if let Ok(mut a) = auth_ui.lock() {
            a.in_progress = false;
            a.cancel = None;
            a.error = match &res {
                Ok(_) => None,
                Err(e) => Some(e.to_string()),
            };
        }
        if res.is_ok() {
            if let Ok(mut st) = live.lock() {
                if settings::is_sandboxed() {
                    st.backup_now = true;
                } else {
                    crate::background::request_backup_now();
                }
                st.cloud.state = CloudState::Checking;
                st.cloud.days.clear();
            }
        }
        ctx.request_repaint();
    });
}

pub(super) fn save_and_nudge(app: &mut App) {
    settings::save(&app.settings);
    if let Ok(mut st) = app.live.lock() {
        if settings::is_sandboxed() {
            st.backup_now = true;
        } else {
            crate::background::request_backup_now();
        }
        st.cloud.state = CloudState::Checking;
        st.cloud.days.clear();
    }
}

fn library_changed(app: &mut App) {
    if let Some(p) = &app.settings.library_directory {
        let _ = std::fs::create_dir_all(p);
    }
    save_and_nudge(app);
    app.library = sync::library_dir();
    app.postmatch_session = None;
    app.prematch_session = None;
    app.history_match_selected = None;
    app.history_prematch_selected = None;
    app.refresh();
}
