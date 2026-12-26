//! First-run and post-update guided setup screen.
//!
//! Each setup question has a stable string ID in [`STEPS`]. Completed/skipped step IDs are saved
//! in `settings.json` (`completed_setup_steps`). When a future update adds a new step ID to
//! [`STEPS`], existing users are automatically shown only the new step(s) on their next launch.

use super::{
    badge, card, secondary, settings_page, window_buttons, App, AMBER, BG, CARD, DIM, GREEN,
    GREEN_BG, GREEN_EDGE, ICE, LINE, MUTED, PANEL, RED, TEXT, WELL,
};
use crate::settings::{self, Settings};
use crate::sync;
use crate::update;
use eframe::egui::{
    self, Align, Color32, CornerRadius, Frame, Layout, Margin, RichText, Sense, Stroke, Ui, Vec2,
};

/// One step in the guided setup flow.
///
/// To prompt existing users for a new question in a future release, append a new entry with a
/// unique `id` to [`STEPS`] and handle that `id` in [`render_step`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct SetupStep {
    pub id: &'static str,
    pub short_label: &'static str,
    pub title: &'static str,
    pub subtitle: &'static str,
}

pub(super) const STEP_CLOUD_SYNC: &str = "cloud_sync";
pub(super) const STEP_ROBOT_CONNECTION: &str = "robot_connection";
pub(super) const STEP_PIT_READY: &str = "pit_ready";

/// Ordered catalog of all setup steps. Keep existing IDs stable across releases.
pub(super) const STEPS: &[SetupStep] = &[
    SetupStep {
        id: STEP_CLOUD_SYNC,
        short_label: "Cloud Sync",
        title: "Sign in to back up robot logs",
        subtitle: "Sign in with your Popcorn Penguins Google account so Match logs, Prematch reports, and bug reports automatically sync to the team Shared Drive.",
    },
    SetupStep {
        id: STEP_ROBOT_CONNECTION,
        short_label: "Robot",
        title: "Robot & network",
        subtitle: "Penguin Quality connects automatically when you're on the robot radio or Ethernet. Most laptops can leave these on team defaults.",
    },
    SetupStep {
        id: STEP_PIT_READY,
        short_label: "Background Sync",
        title: "Final pit laptop preferences",
        subtitle: "Keep log syncing running in the background and choose how you want updates and pit alerts handled.",
    },
];

/// Steps from `catalog` that are not yet recorded in `settings.completed_setup_steps`.
pub(super) fn pending_steps_for<'a>(
    settings: &Settings,
    catalog: &'a [SetupStep],
) -> Vec<&'a SetupStep> {
    catalog
        .iter()
        .filter(|step| !settings.completed_setup_steps.iter().any(|done| done == step.id))
        .collect()
}

/// Record `step_id` as completed/skipped in `settings` (idempotent).
pub(super) fn mark_step_completed(settings: &mut Settings, step_id: &str) {
    if !settings
        .completed_setup_steps
        .iter()
        .any(|done| done == step_id)
    {
        settings.completed_setup_steps.push(step_id.to_string());
    }
}

/// Active state for the guided setup overlay.
pub(super) struct SetupWizard {
    /// Step IDs to walk through in this session.
    queue: Vec<&'static str>,
    /// Current position in `queue`.
    index: usize,
    /// True when the user previously finished an older setup and is only seeing new step(s)
    /// added by an update.
    is_update_prompt: bool,
    /// True when reopened manually from Settings ("Run setup again").
    is_replay: bool,
    /// Toggle for registering background Sync at login on the final step.
    enable_login_sync: bool,
    /// Optional status/error note from registering login sync.
    login_sync_note: Option<(bool, String)>,
}

impl SetupWizard {
    /// Create a wizard for startup if any steps are pending. Never auto-shows in the Match
    /// Simulator sandbox so simulated tests go straight to the pit screens.
    pub(super) fn for_startup(settings: &Settings) -> Option<Self> {
        if settings::is_sandboxed() {
            return None;
        }
        let pending = pending_steps_for(settings, STEPS);
        if pending.is_empty() {
            return None;
        }
        let is_update_prompt = !settings.completed_setup_steps.is_empty();
        Some(Self {
            queue: pending.into_iter().map(|s| s.id).collect(),
            index: 0,
            is_update_prompt,
            is_replay: false,
            enable_login_sync: true,
            login_sync_note: None,
        })
    }

    /// Reopen the full setup flow from Settings.
    pub(super) fn replay_all() -> Self {
        Self {
            queue: STEPS.iter().map(|s| s.id).collect(),
            index: 0,
            is_update_prompt: false,
            is_replay: true,
            enable_login_sync: true,
            login_sync_note: None,
        }
    }

    fn current_step(&self) -> Option<&'static SetupStep> {
        let id = *self.queue.get(self.index)?;
        STEPS.iter().find(|s| s.id == id)
    }
}

/// Draw the full-window setup/load-in screen. Returns `true` when the wizard is finished and
/// should close into the main app.
pub(super) fn show(ctx: &egui::Context, app: &mut App) -> bool {
    let mut finished = false;
    let Some(wiz) = app.setup.as_ref() else {
        return true;
    };
    let Some(step) = wiz.current_step() else {
        return true;
    };
    let step_idx = wiz.index;
    let total_steps = wiz.queue.len();
    let is_last = step_idx + 1 >= total_steps;
    let is_update_prompt = wiz.is_update_prompt;
    let is_replay = wiz.is_replay;
    let queue_snapshot: Vec<&'static str> = wiz.queue.clone();

    // Clean draggable title bar (no tabs yet, keeps window controls on Windows).
    egui::TopBottomPanel::top("setup-top")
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
            let width = ui.available_width();
            ui.allocate_ui_with_layout(
                Vec2::new(width, 54.0),
                Layout::left_to_right(Align::Center),
                |ui| {
                    ui.set_min_height(54.0);
                    let row = ui.max_rect();
                    let bar = ui.interact(row, ui.id().with("setup-title-bar"), Sense::click_and_drag());
                    if bar.double_clicked() {
                        let max = ui.ctx().input(|i| i.viewport().maximized.unwrap_or(false));
                        ui.ctx()
                            .send_viewport_cmd(egui::ViewportCommand::Maximized(!max));
                    } else if bar.drag_started_by(egui::PointerButton::Primary) {
                        ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
                    }
                    ui.add(egui::Image::from_texture(egui::load::SizedTexture::new(
                        app.logo.id(),
                        Vec2::splat(26.0),
                    )));
                    ui.label(
                        RichText::new("Penguin Quality")
                            .color(TEXT)
                            .size(16.0)
                            .strong(),
                    );
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(format!("v{}", update::VERSION))
                            .color(DIM)
                            .size(13.0),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if !cfg!(target_os = "macos") {
                            ui.scope(window_buttons);
                            ui.add_space(16.0);
                        } else {
                            ui.add_space(20.0);
                        }
                        if is_replay && secondary(ui, "Close setup").clicked() {
                            finished = true;
                        }
                    });
                },
            );
        });

    egui::CentralPanel::default()
        .frame(Frame::NONE.fill(BG).inner_margin(Margin::same(28)))
        .show(ctx, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let card_w = ui.available_width().min(680.0);
                    let side_pad = ((ui.available_width() - card_w) * 0.5).max(0.0);
                    let top_pad = ((ui.available_height() - 560.0) * 0.28).clamp(8.0, 56.0);
                    ui.add_space(top_pad);

                    ui.horizontal(|ui| {
                        ui.add_space(side_pad);
                        ui.vertical(|ui| {
                            ui.set_width(card_w);

                            // Top hero header
                            ui.horizontal(|ui| {
                                ui.add(egui::Image::from_texture(egui::load::SizedTexture::new(
                                    app.logo.id(),
                                    Vec2::splat(44.0),
                                )));
                                ui.add_space(12.0);
                                ui.vertical(|ui| {
                                    let heading = if is_update_prompt {
                                        format!("Quick update setup · v{}", update::VERSION)
                                    } else {
                                        "Welcome to Penguin Quality".to_string()
                                    };
                                    ui.label(RichText::new(heading).color(TEXT).size(24.0).strong());
                                    let sub = if is_update_prompt {
                                        if total_steps == 1 {
                                            "This update added 1 quick setting to confirm before you jump in."
                                        } else {
                                            "This update added a few new settings to confirm before you jump in."
                                        }
                                    } else {
                                        "Let's get your laptop connected to Team 6238 Drive backup and ready for the pits."
                                    };
                                    ui.label(RichText::new(sub).color(MUTED).size(14.0));
                                });
                            });

                            ui.add_space(18.0);

                            // Step progress bar
                            if total_steps > 1 {
                                ui.horizontal_wrapped(|ui| {
                                    for (i, id) in queue_snapshot.iter().enumerate() {
                                        let Some(s) = STEPS.iter().find(|st| st.id == *id) else {
                                            continue;
                                        };
                                        let is_done = i < step_idx;
                                        let is_now = i == step_idx;
                                        let (bg, fg, border) = if is_now {
                                            (Color32::from_rgb(42, 39, 10), ICE, ICE)
                                        } else if is_done {
                                            (GREEN_BG, GREEN, GREEN_EDGE)
                                        } else {
                                            (WELL, DIM, LINE)
                                        };
                                        Frame::NONE
                                            .fill(bg)
                                            .corner_radius(CornerRadius::same(99))
                                            .stroke(Stroke::new(1.0_f32, border))
                                            .inner_margin(Margin::symmetric(12, 5))
                                            .show(ui, |ui| {
                                                let prefix = if is_done { "✓ " } else { "" };
                                                ui.label(
                                                    RichText::new(format!(
                                                        "{prefix}{}. {}",
                                                        i + 1,
                                                        s.short_label
                                                    ))
                                                    .color(fg)
                                                    .size(13.0)
                                                    .strong(),
                                                );
                                            });
                                        if i + 1 < total_steps {
                                            ui.label(RichText::new("→").color(DIM).size(13.0));
                                        }
                                    }
                                });
                                ui.add_space(14.0);
                            }

                            // Main step card
                            card(CARD, LINE).show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(
                                    RichText::new(step.title).color(TEXT).size(20.0).strong(),
                                );
                                ui.add_space(4.0);
                                ui.label(
                                    RichText::new(step.subtitle).color(MUTED).size(14.0),
                                );
                                ui.add_space(16.0);

                                render_step(ui, app, step.id);
                            });

                            ui.add_space(16.0);

                            // Bottom navigation row
                            let mut go_back = false;
                            let mut advance = false;
                            let mut skip_step = false;
                            ui.horizontal(|ui| {
                                if step_idx > 0 && secondary(ui, "← Back").clicked() {
                                    go_back = true;
                                }
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    let primary_label = if is_last {
                                        "Finish setup"
                                    } else {
                                        "Continue →"
                                    };
                                    let primary = ui
                                        .add(
                                            egui::Button::new(
                                                RichText::new(primary_label)
                                                    .color(Color32::from_rgb(16, 19, 23))
                                                    .size(15.0)
                                                    .strong(),
                                            )
                                            .fill(ICE)
                                            .corner_radius(8)
                                            .min_size(Vec2::new(136.0, 40.0)),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand);
                                    if primary.clicked() {
                                        advance = true;
                                    }
                                    ui.add_space(12.0);
                                    let skip_label = if is_last {
                                        "Skip for now"
                                    } else {
                                        "Skip this step"
                                    };
                                    if ui
                                        .link(RichText::new(skip_label).color(MUTED).size(13.5))
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .clicked()
                                    {
                                        skip_step = true;
                                    }
                                });
                            });

                            if go_back {
                                if let Some(w) = app.setup.as_mut() {
                                    w.index = w.index.saturating_sub(1);
                                }
                            } else if advance || skip_step {
                                if advance {
                                    commit_step(app, step.id);
                                }
                                mark_step_completed(&mut app.settings, step.id);
                                settings_page::save_and_nudge(app);
                                crate::diagnostics::record(
                                    "setup_step",
                                    serde_json::json!({
                                        "step": step.id,
                                        "skipped": skip_step,
                                    }),
                                );
                                if let Some(w) = app.setup.as_mut() {
                                    if w.index + 1 >= w.queue.len() {
                                        finished = true;
                                    } else {
                                        w.index += 1;
                                    }
                                }
                            }
                        });
                    });
                });
        });

    finished
}

fn render_step(ui: &mut Ui, app: &mut App, step_id: &str) {
    match step_id {
        STEP_CLOUD_SYNC => render_cloud_sync_step(ui, app),
        STEP_ROBOT_CONNECTION => render_robot_step(ui, app),
        STEP_PIT_READY => render_pit_ready_step(ui, app),
        _ => {}
    }
}

fn render_cloud_sync_step(ui: &mut Ui, app: &mut App) {
    let signed_in_email = crate::gdrive::signed_in_email();
    let mounted_folder = sync::resolve_cloud().filter(|p| p.is_dir());
    let (auth_busy, auth_error) = app
        .gdrive_auth
        .lock()
        .map(|a| (a.in_progress, a.error.clone()))
        .unwrap_or((false, None));

    // Highlighted Google Sign-In box
    let (box_fill, box_stroke) = if signed_in_email.is_some() {
        (GREEN_BG, GREEN_EDGE)
    } else {
        (Color32::from_rgb(28, 27, 16), Color32::from_rgb(92, 84, 24))
    };
    Frame::NONE
        .fill(box_fill)
        .corner_radius(CornerRadius::same(12))
        .stroke(Stroke::new(1.0_f32, box_stroke))
        .inner_margin(Margin::same(16))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            if let Some(email) = &signed_in_email {
                ui.horizontal(|ui| {
                    badge(ui, "Signed in", GREEN, Color32::from_rgb(16, 46, 30));
                    ui.add_space(6.0);
                    ui.label(RichText::new(email).color(TEXT).size(15.0).strong());
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if secondary(ui, "Sign out").clicked() {
                            crate::gdrive::sign_out();
                            if let Ok(mut a) = app.gdrive_auth.lock() {
                                a.error = None;
                            }
                            settings_page::save_and_nudge(app);
                        }
                    });
                });
                ui.add_space(8.0);
                ui.label(
                    RichText::new("You're connected! Logs and reports will upload automatically whenever you're online.")
                        .color(MUTED)
                        .size(13.5),
                );
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Shared Drive folder:").color(MUTED).size(13.5));
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut app.gdrive_path_input)
                            .hint_text(crate::gdrive::DEFAULT_DRIVE_PATH)
                            .desired_width(ui.available_width().max(220.0)),
                    );
                    if resp.lost_focus() {
                        save_gdrive_path(app);
                    }
                });
            } else if auth_busy {
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new().size(18.0).color(ICE));
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new("Finish signing in with your Popcorn Penguins Google account in your browser…")
                            .color(TEXT)
                            .size(14.5)
                            .strong(),
                    );
                });
                ui.add_space(8.0);
                if secondary(ui, "Cancel sign-in").clicked() {
                    if let Ok(a) = app.gdrive_auth.lock() {
                        if let Some(flag) = &a.cancel {
                            flag.store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                }
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(200));
            } else {
                ui.horizontal(|ui| {
                    badge(ui, "Recommended", ICE, Color32::from_rgb(48, 44, 12));
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new("Sign in with your Popcorn Penguins Google account")
                            .color(TEXT)
                            .size(15.5)
                            .strong(),
                    );
                });
                ui.add_space(6.0);
                ui.label(
                    RichText::new("No extra apps required — uses your @popcornpenguins Workspace account to back up robot logs directly to the team Shared Drive.")
                        .color(MUTED)
                        .size(13.5),
                );
                ui.add_space(12.0);
                let configured = crate::gdrive::is_configured();
                ui.horizontal(|ui| {
                    let btn = ui
                        .add_enabled(
                            configured,
                            egui::Button::new(
                                RichText::new("Sign in with Google")
                                    .color(if configured {
                                        Color32::from_rgb(16, 19, 23)
                                    } else {
                                        MUTED
                                    })
                                    .size(15.0)
                                    .strong(),
                            )
                            .fill(if configured { ICE } else { LINE })
                            .corner_radius(8)
                            .min_size(Vec2::new(190.0, 38.0)),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand);
                    if btn.clicked() {
                        app.settings.cloud_off = false;
                        settings_page::start_google_sign_in(app, ui.ctx().clone());
                    }
                    if !configured {
                        ui.label(
                            RichText::new("Dev build without google-oauth.json")
                                .color(AMBER)
                                .size(12.5),
                        );
                    }
                });
            }
            if let Some(err) = &auth_error {
                ui.add_space(8.0);
                ui.label(RichText::new(err).color(RED).size(13.0));
            }
        });

    // Alternative: mounted Google Drive for Desktop / local cloud folder
    ui.add_space(14.0);
    Frame::NONE
        .fill(WELL)
        .corner_radius(CornerRadius::same(10))
        .stroke(Stroke::new(1.0_f32, LINE))
        .inner_margin(Margin::same(12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Or use a mounted cloud folder (Google Drive for Desktop / OneDrive)")
                        .color(MUTED)
                        .size(13.0)
                        .strong(),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if secondary(ui, "Choose folder…").clicked() {
                        let start = sync::default_cloud_dir();
                        if let Some(p) = settings_page::pick(
                            "Back up the Library to this Drive folder",
                            Some(&start),
                        ) {
                            app.settings.cloud_directory = Some(p);
                            app.settings.cloud_off = false;
                            settings_page::save_and_nudge(app);
                        }
                    }
                });
            });
            ui.add_space(4.0);
            if let Some(folder) = &mounted_folder {
                ui.label(
                    RichText::new(format!("Detected folder: {}", folder.display()))
                        .color(GREEN)
                        .size(12.5),
                );
            } else {
                ui.label(
                    RichText::new("No mounted Team Drive folder detected — signing in with Google above is the easiest way.")
                        .color(DIM)
                        .size(12.5),
                );
            }
        });
}

fn render_robot_step(ui: &mut Ui, app: &mut App) {
    let robot_up = app.shown.phase != "Waiting for robot" || app.watch.current.connected;
    let host_now = sync::default_robot_host();

    Frame::NONE
        .fill(if robot_up { GREEN_BG } else { WELL })
        .corner_radius(CornerRadius::same(10))
        .stroke(Stroke::new(1.0_f32, if robot_up { GREEN_EDGE } else { LINE }))
        .inner_margin(Margin::same(12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                if robot_up {
                    badge(ui, "Connected", GREEN, Color32::from_rgb(16, 46, 30));
                    ui.label(
                        RichText::new(format!("Talking to robot at {host_now}"))
                            .color(TEXT)
                            .size(13.5),
                    );
                } else {
                    badge(ui, "Waiting", DIM, LINE);
                    ui.label(
                        RichText::new(format!(
                            "Not on the robot network right now (will connect automatically to {host_now})"
                        ))
                        .color(MUTED)
                        .size(13.5),
                    );
                }
            });
        });

    ui.add_space(14.0);
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(
            Vec2::new(160.0, 24.0),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.set_min_width(160.0);
                ui.label(RichText::new("Robot address").color(MUTED).size(14.0));
            },
        );
        ui.add(
            egui::TextEdit::singleline(&mut app.robot_input)
                .hint_text("10.62.38.2  (Team 6238 default)")
                .desired_width(280.0),
        );
    });
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(
            Vec2::new(160.0, 24.0),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.set_min_width(160.0);
                ui.label(RichText::new("PhotonVision hosts").color(MUTED).size(14.0));
            },
        );
        ui.add(
            egui::TextEdit::singleline(&mut app.photon_input)
                .hint_text("Auto from robot rules.yaml (optional)")
                .desired_width(280.0),
        );
    });
    ui.add_space(8.0);
    ui.label(
        RichText::new("Tip: Leave both blank for normal Team 6238 competition & practice use.")
            .color(DIM)
            .size(12.5),
    );
}

fn render_pit_ready_step(ui: &mut Ui, app: &mut App) {
    let mut enable_login = app.setup.as_ref().is_some_and(|w| w.enable_login_sync);
    let login_note = app.setup.as_ref().and_then(|w| w.login_sync_note.clone());

    ui.checkbox(
        &mut enable_login,
        RichText::new("Start background log Sync automatically when I log in (recommended)")
            .color(TEXT)
            .size(14.5),
    );
    ui.label(
        RichText::new("    Pulls robot logs and backs them up to Google Drive even when the Penguin Quality window is closed.")
            .color(MUTED)
            .size(12.5),
    );
    if let Some(w) = app.setup.as_mut() {
        w.enable_login_sync = enable_login;
    }

    ui.add_space(12.0);
    ui.checkbox(
        &mut app.settings.live_watch_led,
        RichText::new("Flash robot LEDs red if Live Watch spots a failure in the pit")
            .color(TEXT)
            .size(14.5),
    );
    ui.label(
        RichText::new("    Only outside FMS — never sends anything during a real Match.")
            .color(MUTED)
            .size(12.5),
    );

    ui.add_space(12.0);
    ui.checkbox(
        &mut app.settings.update_beta,
        RichText::new("Join the beta update channel (early pre-releases)")
            .color(TEXT)
            .size(14.5),
    );
    ui.label(
        RichText::new("    Leave unchecked for stable team releases. Auto-updates never interrupt Matches or event days.")
            .color(MUTED)
            .size(12.5),
    );

    if let Some((ok, msg)) = login_note {
        ui.add_space(10.0);
        ui.label(
            RichText::new(msg)
                .color(if ok { GREEN } else { AMBER })
                .size(13.0),
        );
    }
}

fn save_gdrive_path(app: &mut App) {
    let trimmed = app.gdrive_path_input.trim().to_string();
    app.settings.google_drive_path = (!trimmed.is_empty()).then_some(trimmed);
}

fn commit_step(app: &mut App, step_id: &str) {
    match step_id {
        STEP_CLOUD_SYNC => {
            save_gdrive_path(app);
        }
        STEP_ROBOT_CONNECTION => {
            let trimmed = app.robot_input.trim().to_string();
            app.settings.robot_host = (!trimmed.is_empty()).then_some(trimmed);
            app.settings.photon_hosts = app
                .photon_input
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect();
        }
        STEP_PIT_READY => {
            let want_login = app.setup.as_ref().is_some_and(|w| w.enable_login_sync);
            if want_login {
                // Only register login autostart when running from an installed copy (not `cargo run`).
                if update::blocked_reason().is_none() {
                    if let Ok(exe) = std::env::current_exe() {
                        if let Err(err) = crate::background::install(&exe) {
                            if let Some(w) = app.setup.as_mut() {
                                w.login_sync_note = Some((
                                    false,
                                    format!("Couldn't register login Sync automatically ({err})"),
                                ));
                            }
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_settings_gets_every_step_in_order() {
        let s = Settings::default();
        let pending: Vec<&str> = pending_steps_for(&s, STEPS)
            .into_iter()
            .map(|st| st.id)
            .collect();
        assert_eq!(
            pending,
            vec![STEP_CLOUD_SYNC, STEP_ROBOT_CONNECTION, STEP_PIT_READY]
        );
    }

    #[test]
    fn completing_all_steps_leaves_nothing_pending() {
        let mut s = Settings::default();
        for step in STEPS {
            mark_step_completed(&mut s, step.id);
        }
        assert!(pending_steps_for(&s, STEPS).is_empty());
        // Idempotent — repeating doesn't duplicate entries.
        mark_step_completed(&mut s, STEP_CLOUD_SYNC);
        assert_eq!(s.completed_setup_steps.len(), STEPS.len());
    }

    #[test]
    fn future_update_with_new_step_prompts_only_for_new_question() {
        let mut s = Settings::default();
        for step in STEPS {
            mark_step_completed(&mut s, step.id);
        }
        let mut future_catalog = STEPS.to_vec();
        future_catalog.push(SetupStep {
            id: "telemetry_opt_in",
            short_label: "Diagnostics",
            title: "Share anonymous usage count?",
            subtitle: "Helps team leads know how many pit laptops are active.",
        });
        let pending: Vec<&str> = pending_steps_for(&s, &future_catalog)
            .into_iter()
            .map(|st| st.id)
            .collect();
        assert_eq!(pending, vec!["telemetry_opt_in"]);
    }
}
