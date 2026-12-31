//! Build-season "Since Last Deploy" view, inline unified diff viewer, and cross-deploy comparison.
//!
//! Verdicts remain strictly PASS or FAIL only; deploy identity and diffs are informational context.

use super::{
    ago, badge, card, heavy, match_name, secondary, settings_page, App, HistorySubView, View,
    AMBER, CARD, DIM, EDGE, GREEN, GREEN_BG, GREEN_EDGE, ICE, LINE, MUTED, ORANGE_BG, ORANGE_EDGE,
    RED, RED_BG, RED_EDGE, SIDE_W, TEXT, WELL,
};
use crate::deploy::{self, DeployGroup, DeployInfo};
use crate::report::SessionEntry;
use chrono::TimeZone;
use chrono_tz::America::Los_Angeles;
use eframe::egui::{
    self, Align, Align2, Color32, FontFamily, FontId, Frame, Layout, Margin, Rect, Response,
    RichText, Sense, Stroke, StrokeKind, Ui, Vec2,
};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum DeploySessionFilter {
    #[default]
    All,
    Postmatch,
    Prematch,
}

#[derive(Default)]
pub(super) struct DeployTabState {
    /// When true, stays pinned to the latest deploy ("Since last deploy").
    pub since_latest_only: bool,
    /// Selected deploy key when browsing all deploys.
    pub selected_key: Option<String>,
    /// Baseline deploy key for cross-deploy comparison (`None` = previous deploy).
    pub compare_key: Option<String>,
    /// Whether the inline unified diff viewer is expanded for the selected deploy.
    pub show_diff: bool,
    /// Session kind filter inside the selected deploy card.
    pub session_filter: DeploySessionFilter,
    /// Cached patch content for `(patch_path, text, truncated)`.
    cached_patch: Option<(std::path::PathBuf, String, bool)>,
    /// Timestamp of last "Copy diff" click, for transient confirmation.
    copied_at: Option<Instant>,
}

impl DeployTabState {
    pub fn new() -> Self {
        Self {
            since_latest_only: true,
            ..Default::default()
        }
    }

    /// Jump straight to a deploy (e.g., from a verdict card's "View diff" link).
    pub fn open_deploy_diff(&mut self, deploy_key: String) {
        self.since_latest_only = false;
        self.selected_key = Some(deploy_key);
        self.show_diff = true;
    }

    fn patch_text(&mut self, group: &DeployGroup) -> Option<(String, bool)> {
        let path = group.patch_path.as_ref()?;
        if let Some((cached_path, text, truncated)) = &self.cached_patch {
            if cached_path == path {
                return Some((text.clone(), *truncated));
            }
        }
        let (text, truncated) = group.read_patch_preview()?;
        self.cached_patch = Some((path.clone(), text.clone(), truncated));
        Some((text, truncated))
    }
}

/// Format a unix timestamp in Pacific time (`2026-03-14 14:32`).
pub(super) fn format_pacific_short(unix: i64) -> String {
    Los_Angeles
        .timestamp_opt(unix, 0)
        .single()
        .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

/// Cross-platform opener for a `.patch` or `.json` file.
pub(super) fn open_text_file(path: &Path) {
    #[cfg(windows)]
    {
        let _ = Command::new("explorer").arg(path).spawn();
    }
    #[cfg(target_os = "macos")]
    {
        // `-t` opens in the default text editor even if `.patch` has no file association.
        let _ = Command::new("open").arg("-t").arg(path).spawn();
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        let _ = Command::new("xdg-open").arg(path).spawn();
    }
}

/// Compact deploy metadata strip rendered inside Postmatch / Prematch verdict cards.
/// Returns `true` if the user clicked "View diff".
pub(super) fn verdict_deploy_strip(
    ui: &mut Ui,
    info: &DeployInfo,
    has_patch: bool,
    sub_color: Color32,
) -> bool {
    let mut open_diff = false;
    ui.add_space(6.0);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        if let Some(sha) = info.short_sha() {
            ui.label(
                RichText::new(sha)
                    .family(FontFamily::Monospace)
                    .color(TEXT)
                    .size(12.5)
                    .strong(),
            );
        }
        if let Some(branch) = &info.git_branch {
            ui.label(RichText::new(branch).color(sub_color).size(12.5));
        }
        match info.git_dirty {
            Some(true) => badge(ui, "DIRTY", AMBER, ORANGE_BG),
            Some(false) => badge(ui, "clean", GREEN, GREEN_BG),
            None => {}
        }
        if let Some(t) = info.deployed_at_unix {
            ui.label(
                RichText::new(format!("deployed {}", ago(t)))
                    .color(DIM)
                    .size(12.0),
            )
            .on_hover_text(format_pacific_short(t));
        } else if let Some(bd) = &info.build_date {
            ui.label(RichText::new(bd).color(DIM).size(12.0));
        }
        if has_patch
            && ui
                .link(RichText::new("View diff →").color(ICE).size(12.5))
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
        {
            open_diff = true;
        }
    });
    open_diff
}

/// Main `Deploys` tab view.
pub(super) fn deploys_view(ui: &mut Ui, app: &mut App) {
    let day_open = app.settings.opened_folder.clone();
    let groups: Vec<DeployGroup> = if day_open.is_some() {
        app.day_deploy_groups.clone()
    } else {
        app.deploy_groups.clone()
    };

    if groups.is_empty() {
        empty_deploys_card(ui, app, day_open.as_deref());
        return;
    }

    let latest_idx = groups
        .iter()
        .position(|g| g.key != "unknown")
        .unwrap_or(0);

    let selected_idx = if app.deploy_tab.since_latest_only {
        latest_idx
    } else if let Some(ref key) = app.deploy_tab.selected_key {
        groups
            .iter()
            .position(|g| g.key == *key)
            .unwrap_or(latest_idx)
    } else {
        latest_idx
    };

    let selected = groups[selected_idx].clone();
    let is_latest = selected_idx == latest_idx && selected.key != "unknown";

    let mut open_session: Option<SessionEntry> = None;
    let mut pick_folder = false;
    let mut close_folder = false;

    super::two_columns(ui, SIDE_W, true, |ui, col| {
        if col == 0 {
            deploy_list_card(
                ui,
                &groups,
                latest_idx,
                selected_idx,
                day_open.as_deref(),
                &mut app.deploy_tab,
                &mut pick_folder,
                &mut close_folder,
            );
        } else {
            deploy_detail_card(ui, &selected, is_latest, &mut app.deploy_tab);
            ui.add_space(16.0);
            deploy_sessions_card(ui, &selected, &mut app.deploy_tab, &mut open_session);
            if groups.len() >= 2 {
                ui.add_space(16.0);
                deploy_compare_card(ui, &groups, selected_idx, &mut app.deploy_tab);
            }
        }
    });

    if pick_folder {
        app.pick_day_folder();
    }
    if close_folder {
        app.close_opened_folder();
    }
    if let Some(entry) = open_session {
        if entry.prematch.is_some() && entry.postmatch.is_none() {
            app.history_prematch_selected = Some(entry);
            app.view = View::History;
            app.history_sub = HistorySubView::Prematch;
        } else {
            app.history_match_selected = Some(entry);
            app.view = View::History;
            app.history_sub = HistorySubView::Matches;
        }
    }
}

fn empty_deploys_card(ui: &mut Ui, app: &mut App, day_open: Option<&Path>) {
    card(CARD, LINE).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(
            RichText::new("No deploys or sessions yet")
                .color(TEXT)
                .size(22.0)
                .strong(),
        );
        ui.add_space(6.0);
        ui.label(
            RichText::new(
                "Sync pulls git metadata from AdvantageKit logs and optional deploy diffs \
                 (pq-git-meta.json + pq-git-diff.patch) from the robot's deploy folder.",
            )
            .color(MUTED)
            .size(14.5),
        );
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            let open_label = if day_open.is_some() {
                "Open another Day…"
            } else {
                "Open Day folder…"
            };
            if secondary(ui, open_label).clicked() {
                app.pick_day_folder();
            }
            if day_open.is_some() && secondary(ui, "Back to Library").clicked() {
                app.close_opened_folder();
            }
        });
    });
}

#[allow(clippy::too_many_arguments)]
fn deploy_list_card(
    ui: &mut Ui,
    groups: &[DeployGroup],
    latest_idx: usize,
    selected_idx: usize,
    day_open: Option<&Path>,
    state: &mut DeployTabState,
    pick_folder: &mut bool,
    close_folder: &mut bool,
) {
    let title = match day_open {
        Some(d) => format!(
            "Deploys · {}",
            d.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "Day".into())
        ),
        None => "Deploy History".to_string(),
    };
    card(CARD, LINE)
        .inner_margin(Margin::symmetric(10, 14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.add_space(8.0);
                ui.label(RichText::new(title).color(TEXT).size(15.0).strong());
            });
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.add_space(8.0);
                if filter_pill(ui, "Since last deploy", state.since_latest_only).clicked() {
                    state.since_latest_only = true;
                    state.selected_key = Some(groups[latest_idx].key.clone());
                }
                if filter_pill(
                    ui,
                    &format!("All deploys ({})", groups.len()),
                    !state.since_latest_only,
                )
                .clicked()
                {
                    state.since_latest_only = false;
                }
            });
            ui.add_space(8.0);

            for (idx, group) in groups.iter().enumerate() {
                if state.since_latest_only && idx != latest_idx {
                    continue;
                }
                let is_selected = idx == selected_idx;
                let is_latest = idx == latest_idx && group.key != "unknown";
                if deploy_row(ui, group, is_selected, is_latest).clicked() {
                    state.since_latest_only = false;
                    state.selected_key = Some(group.key.clone());
                }
                ui.add_space(2.0);
            }

            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.add_space(4.0);
                let open = if day_open.is_some() {
                    "Open another Day…"
                } else {
                    "Open Day folder…"
                };
                if secondary(ui, open).clicked() {
                    *pick_folder = true;
                }
                if day_open.is_some() && secondary(ui, "Back to Library").clicked() {
                    *close_folder = true;
                }
            });
        });
}

pub(super) fn filter_pill(ui: &mut Ui, label: &str, active: bool) -> Response {
    let (bg, fg, edge) = if active {
        (Color32::from_rgb(48, 44, 12), ICE, Color32::from_rgb(110, 102, 24))
    } else {
        (Color32::TRANSPARENT, MUTED, EDGE)
    };
    ui.add(
        egui::Button::new(RichText::new(label).color(fg).size(12.5).strong())
            .fill(bg)
            .stroke(Stroke::new(1.0_f32, edge))
            .corner_radius(14)
            .min_size(Vec2::new(0.0, 26.0)),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn deploy_row(ui: &mut Ui, group: &DeployGroup, selected: bool, is_latest: bool) -> Response {
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 60.0), Sense::click());
    let p = ui.painter();
    if selected {
        p.rect_filled(rect, 9.0, Color32::from_rgb(35, 40, 49));
    } else if resp.hovered() {
        p.rect_filled(rect, 9.0, Color32::from_rgb(27, 31, 38));
    }

    let mut x = rect.left() + 12.0;
    let top_y = rect.top() + 18.0;

    if let Some(sha) = group.info.short_sha() {
        let g = p.layout_no_wrap(
            sha.to_string(),
            FontId::new(14.0, FontFamily::Monospace),
            if selected { Color32::WHITE } else { TEXT },
        );
        p.galley(egui::pos2(x, top_y - g.size().y / 2.0), g.clone(), TEXT);
        x += g.size().x + 8.0;
    }

    let branch_text = group
        .info
        .git_branch
        .as_deref()
        .unwrap_or_else(|| if group.key == "unknown" { "Unknown deploy" } else { "detached" });
    let max_branch_w = (rect.right() - x - 118.0).max(40.0);
    let branch_g = p.layout(
        branch_text.to_string(),
        FontId::proportional(13.5),
        MUTED,
        max_branch_w,
    );
    p.galley(
        egui::pos2(x, top_y - branch_g.size().y / 2.0),
        branch_g,
        MUTED,
    );

    // Right-side tags on top row: DIRTY / LATEST
    let mut rx = rect.right() - 10.0;
    if group.info.git_dirty == Some(true) {
        rx = paint_tag_right(p, rx, top_y, "DIRTY", AMBER, ORANGE_BG) - 6.0;
    }
    if is_latest {
        paint_tag_right(p, rx, top_y, "LATEST", ICE, Color32::from_rgb(42, 35, 0));
    }

    // Bottom row: PASS / FAIL tally + diff tag + deploy time
    let bot_y = rect.bottom() - 16.0;
    let pass = group.pass_count();
    let fail = group.fail_count();
    let mut bx = rect.left() + 12.0;
    if pass + fail == 0 {
        let g = p.layout_no_wrap("No runs yet".into(), FontId::proportional(12.5), DIM);
        p.galley(egui::pos2(bx, bot_y - g.size().y / 2.0), g, DIM);
    } else {
        if pass > 0 {
            let g = p.layout_no_wrap(
                format!("{pass} PASS"),
                FontId::new(12.0, heavy()),
                GREEN,
            );
            p.galley(egui::pos2(bx, bot_y - g.size().y / 2.0), g.clone(), GREEN);
            bx += g.size().x + 10.0;
        }
        if fail > 0 {
            let g = p.layout_no_wrap(format!("{fail} FAIL"), FontId::new(12.0, heavy()), RED);
            p.galley(egui::pos2(bx, bot_y - g.size().y / 2.0), g.clone(), RED);
            bx += g.size().x + 10.0;
        }
        if group.has_patch() {
            let g = p.layout_no_wrap("diff".into(), FontId::proportional(12.0), ICE);
            p.galley(egui::pos2(bx, bot_y - g.size().y / 2.0), g, ICE);
        }
    }

    let time_str = group
        .info
        .deployed_at_unix
        .or_else(|| (group.sort_unix > 0).then_some(group.sort_unix))
        .map(ago)
        .unwrap_or_default();
    if !time_str.is_empty() {
        p.text(
            egui::pos2(rect.right() - 10.0, bot_y),
            Align2::RIGHT_CENTER,
            time_str,
            FontId::proportional(12.0),
            DIM,
        );
    }

    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn paint_tag_right(
    p: &egui::Painter,
    right_x: f32,
    center_y: f32,
    text: &str,
    fg: Color32,
    bg: Color32,
) -> f32 {
    let g = p.layout_no_wrap(text.to_string(), FontId::proportional(11.0), fg);
    let w = g.size().x + 12.0;
    let h = 18.0;
    let rect = Rect::from_min_size(egui::pos2(right_x - w, center_y - h / 2.0), Vec2::new(w, h));
    p.rect_filled(rect, h / 2.0, bg);
    p.galley(rect.center() - g.size() / 2.0, g, fg);
    rect.left()
}

fn deploy_detail_card(
    ui: &mut Ui,
    group: &DeployGroup,
    is_latest: bool,
    state: &mut DeployTabState,
) {
    let edge = if is_latest {
        Color32::from_rgb(74, 68, 21)
    } else {
        LINE
    };
    card(CARD, edge).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal_wrapped(|ui| {
            let heading = if is_latest {
                "Since last deploy"
            } else if group.key == "unknown" {
                "Runs without deploy metadata"
            } else {
                "Deploy"
            };
            ui.label(RichText::new(heading).color(TEXT).size(20.0).strong());
            if is_latest {
                badge(ui, "LATEST", ICE, Color32::from_rgb(42, 35, 0));
            }
            match group.info.git_dirty {
                Some(true) => badge(ui, "DIRTY WORKING TREE", AMBER, ORANGE_BG),
                Some(false) => badge(ui, "Clean commit", GREEN, GREEN_BG),
                None => {}
            }
        });

        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            if let Some(sha) = group.info.short_sha() {
                let full = group.info.git_sha.as_deref().unwrap_or(sha);
                let resp = ui
                    .label(
                        RichText::new(sha)
                            .family(FontFamily::Monospace)
                            .color(ICE)
                            .size(15.0)
                            .strong(),
                    )
                    .on_hover_text(format!("Commit {full} (click to copy)"))
                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                if resp.clicked() {
                    ui.ctx().copy_text(full.to_string());
                }
            }
            if let Some(branch) = &group.info.git_branch {
                ui.label(RichText::new(format!("on {branch}")).color(TEXT).size(14.5));
            }
            if let Some(t) = group.info.deployed_at_unix {
                ui.label(
                    RichText::new(format!("· {} ({})", format_pacific_short(t), ago(t)))
                        .color(MUTED)
                        .size(13.5),
                );
            } else if let Some(bd) = &group.info.build_date {
                ui.label(RichText::new(format!("· {bd}")).color(MUTED).size(13.5));
            }
        });

        if let Some(subj) = &group.info.commit_subject {
            ui.add_space(4.0);
            ui.label(RichText::new(subj).color(MUTED).size(13.5));
        }

        let changed_n = group.info.changed_files.len();
        let untracked_n = group.info.untracked_files.len();
        if changed_n > 0 || untracked_n > 0 {
            ui.add_space(4.0);
            let mut summary = Vec::new();
            if changed_n > 0 {
                summary.push(format!("{changed_n} modified"));
            }
            if untracked_n > 0 {
                summary.push(format!("{untracked_n} untracked"));
            }
            let mut line = summary.join(", ");
            if let Some(bytes) = group.patch_bytes {
                line.push_str(&format!(" · {:.1} KiB patch", bytes as f64 / 1024.0));
            }
            ui.label(RichText::new(line).color(DIM).size(13.0));
        }

        ui.add_space(10.0);
        ui.horizontal_wrapped(|ui| {
            if let Some(patch_path) = &group.patch_path {
                let toggle_label = if state.show_diff {
                    "Hide diff"
                } else {
                    "View diff"
                };
                if secondary(ui, toggle_label).clicked() {
                    state.show_diff = !state.show_diff;
                }
                let copied_recently = state
                    .copied_at
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(2));
                let copy_label = if copied_recently {
                    "Copied!"
                } else {
                    "Copy diff"
                };
                if secondary(ui, copy_label).clicked() {
                    if let Ok(full_text) = std::fs::read_to_string(patch_path) {
                        ui.ctx().copy_text(full_text);
                        state.copied_at = Some(Instant::now());
                    }
                }
                if copied_recently {
                    ui.ctx().request_repaint_after(Duration::from_millis(250));
                }
                if secondary(ui, "Open patch file").clicked() {
                    open_text_file(patch_path);
                }
            }
            if let Some(meta_path) = &group.meta_path {
                if let Some(dir) = meta_path.parent() {
                    if secondary(ui, "Show in folder").clicked() {
                        settings_page::open_folder(dir);
                    }
                }
            }
        });

        if !group.has_patch() {
            ui.add_space(8.0);
            let note = if group.info.git_dirty == Some(false) {
                "Clean commit — no uncommitted diff patch needed."
            } else {
                "No diff patch archived for this deploy. See docs/deploy-diff.md to capture \
                 uncommitted diffs automatically at Gradle deploy time."
            };
            ui.label(RichText::new(note).color(DIM).size(12.5));
        } else if state.show_diff {
            ui.add_space(12.0);
            if let Some((text, truncated)) = state.patch_text(group) {
                unified_diff_box(ui, &text, truncated || group.info.diff_truncated);
            }
        }
    });
}

fn unified_diff_box(ui: &mut Ui, patch: &str, truncated: bool) {
    Frame::NONE
        .fill(WELL)
        .corner_radius(10)
        .inner_margin(Margin::same(12))
        .stroke(Stroke::new(1.0_f32, LINE))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            if truncated {
                ui.label(
                    RichText::new("Diff truncated for preview — use 'Open patch file' for the full diff.")
                        .color(AMBER)
                        .size(12.5),
                );
                ui.add_space(6.0);
            }
            egui::ScrollArea::both()
                .max_height(340.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    for line in patch.lines() {
                        let (fg, bg) = diff_line_colors(line);
                        let mut text = RichText::new(line)
                            .family(FontFamily::Monospace)
                            .color(fg)
                            .size(12.5);
                        if let Some(bg) = bg {
                            text = text.background_color(bg);
                        }
                        ui.add(egui::Label::new(text).extend());
                    }
                });
        });
}

fn diff_line_colors(line: &str) -> (Color32, Option<Color32>) {
    if line.starts_with("diff --git") || line.starts_with("index ") {
        (TEXT, None)
    } else if line.starts_with("+++ ") || line.starts_with("--- ") {
        (Color32::from_rgb(205, 212, 224), None)
    } else if line.starts_with("@@") {
        (ICE, Some(Color32::from_rgb(36, 33, 14)))
    } else if line.starts_with('+') {
        (
            Color32::from_rgb(138, 232, 184),
            Some(Color32::from_rgb(15, 36, 25)),
        )
    } else if line.starts_with('-') {
        (
            Color32::from_rgb(255, 152, 155),
            Some(Color32::from_rgb(44, 18, 20)),
        )
    } else {
        (MUTED, None)
    }
}

fn deploy_sessions_card(
    ui: &mut Ui,
    group: &DeployGroup,
    state: &mut DeployTabState,
    open_session: &mut Option<SessionEntry>,
) {
    let pass = group.pass_count();
    let fail = group.fail_count();
    card(CARD, LINE).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new(format!("Sessions on this deploy ({})", group.sessions.len()))
                    .color(TEXT)
                    .size(17.0)
                    .strong(),
            );
            ui.add_space(8.0);
            if pass > 0 {
                badge(ui, &format!("{pass} PASS"), GREEN, GREEN_BG);
            }
            if fail > 0 {
                badge(ui, &format!("{fail} FAIL"), RED, RED_BG);
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if filter_pill(
                    ui,
                    &format!("Prematch ({})", group.prematch_count()),
                    state.session_filter == DeploySessionFilter::Prematch,
                )
                .clicked()
                {
                    state.session_filter = DeploySessionFilter::Prematch;
                }
                if filter_pill(
                    ui,
                    &format!("Match ({})", group.postmatch_count()),
                    state.session_filter == DeploySessionFilter::Postmatch,
                )
                .clicked()
                {
                    state.session_filter = DeploySessionFilter::Postmatch;
                }
                if filter_pill(
                    ui,
                    "All",
                    state.session_filter == DeploySessionFilter::All,
                )
                .clicked()
                {
                    state.session_filter = DeploySessionFilter::All;
                }
            });
        });
        ui.add_space(10.0);

        let filtered: Vec<&SessionEntry> = group
            .sessions
            .iter()
            .filter(|s| match state.session_filter {
                DeploySessionFilter::All => true,
                DeploySessionFilter::Postmatch => s.postmatch.is_some(),
                DeploySessionFilter::Prematch => s.prematch.is_some(),
            })
            .collect();

        if filtered.is_empty() {
            ui.label(
                RichText::new("No sessions recorded on this deploy yet.")
                    .color(DIM)
                    .size(14.0),
            );
            return;
        }

        for entry in filtered {
            if session_row(ui, entry).clicked() {
                *open_session = Some(entry.clone());
            }
            ui.add_space(4.0);
        }
    });
}

fn session_row(ui: &mut Ui, entry: &SessionEntry) -> Response {
    let report = entry.latest_report();
    let red = report.is_some_and(|r| r.is_red());
    let failure_preview = report
        .filter(|r| !r.failures.is_empty())
        .map(|r| {
            r.failures
                .iter()
                .take(3)
                .map(|f| f.title.as_str())
                .collect::<Vec<_>>()
                .join(" · ")
        });
    let height = if failure_preview.is_some() { 54.0 } else { 42.0 };
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, height), Sense::click());
    let p = ui.painter();
    let bg = if resp.hovered() {
        Color32::from_rgb(28, 33, 41)
    } else {
        WELL
    };
    p.rect(
        rect,
        9.0,
        bg,
        Stroke::new(1.0_f32, if red { RED_EDGE } else { LINE }),
        StrokeKind::Inside,
    );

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
        egui::pos2(rect.left() + 10.0, rect.top() + 9.0),
        Vec2::new(56.0, 24.0),
    );
    p.rect_filled(chip, 6.0, chip_bg);
    p.text(
        chip.center(),
        Align2::CENTER_CENTER,
        word,
        FontId::new(12.0, heavy()),
        chip_fg,
    );

    let kind_label = if entry.prematch.is_some() && entry.postmatch.is_none() {
        "Prematch"
    } else {
        "Match"
    };
    let title = report
        .map(match_name)
        .unwrap_or_else(|| entry.label.clone());
    p.text(
        chip.right_center() + Vec2::new(10.0, 0.0),
        Align2::LEFT_CENTER,
        format!("{title}  ·  {kind_label}"),
        FontId::proportional(14.5),
        TEXT,
    );

    if let Some(preview) = failure_preview {
        p.text(
            egui::pos2(chip.right() + 10.0, rect.bottom() - 12.0),
            Align2::LEFT_CENTER,
            preview,
            FontId::proportional(12.0),
            Color32::from_rgb(255, 168, 170),
        );
    }

    let time_meta = entry.ended_unix.map(ago).unwrap_or_default();
    p.text(
        egui::pos2(rect.right() - 12.0, chip.center().y),
        Align2::RIGHT_CENTER,
        time_meta,
        FontId::proportional(12.5),
        DIM,
    );

    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn deploy_compare_card(
    ui: &mut Ui,
    groups: &[DeployGroup],
    selected_idx: usize,
    state: &mut DeployTabState,
) {
    let selected = &groups[selected_idx];
    let default_base_idx = if selected_idx + 1 < groups.len() {
        selected_idx + 1
    } else {
        0
    };
    let base_idx = state
        .compare_key
        .as_deref()
        .and_then(|k| groups.iter().position(|g| g.key == k && g.key != selected.key))
        .unwrap_or(default_base_idx);
    let baseline = &groups[base_idx];

    card(CARD, LINE).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new("Compare across deploys")
                    .color(TEXT)
                    .size(17.0)
                    .strong(),
            );
            ui.add_space(10.0);
            ui.label(RichText::new("against").color(MUTED).size(13.5));
            let base_label = deploy_combo_label(baseline);
            egui::ComboBox::from_id_salt("deploy-compare-select")
                .selected_text(base_label)
                .width(240.0)
                .show_ui(ui, |ui| {
                    for (idx, g) in groups.iter().enumerate() {
                        if idx == selected_idx {
                            continue;
                        }
                        let lbl = deploy_combo_label(g);
                        if ui.selectable_label(idx == base_idx, lbl).clicked() {
                            state.compare_key = Some(g.key.clone());
                        }
                    }
                });
        });

        ui.add_space(10.0);
        let cmp = deploy::compare_deploys(selected, baseline);

        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("This deploy:").color(MUTED).size(13.5));
            badge(ui, &format!("{} PASS", cmp.current_pass), GREEN, GREEN_BG);
            badge(ui, &format!("{} FAIL", cmp.current_fail), RED, RED_BG);
            ui.add_space(12.0);
            ui.label(RichText::new("Baseline:").color(MUTED).size(13.5));
            badge(ui, &format!("{} PASS", cmp.baseline_pass), GREEN, GREEN_BG);
            badge(ui, &format!("{} FAIL", cmp.baseline_fail), RED, RED_BG);
        });

        if !cmp.new_failures.is_empty() {
            ui.add_space(10.0);
            ui.label(
                RichText::new("New failures since baseline")
                    .color(RED)
                    .size(13.5)
                    .strong(),
            );
            for item in &cmp.new_failures {
                ui.label(
                    RichText::new(format!(
                        "• {} ({} run(s) failed)",
                        item.title, item.current_fails
                    ))
                    .color(Color32::from_rgb(255, 178, 180))
                    .size(13.0),
                );
            }
        }
        if !cmp.resolved_failures.is_empty() {
            ui.add_space(8.0);
            ui.label(
                RichText::new("Not seen on this deploy (failed on baseline)")
                    .color(GREEN)
                    .size(13.5)
                    .strong(),
            );
            for item in &cmp.resolved_failures {
                ui.label(
                    RichText::new(format!(
                        "• {} (failed {} time(s) on baseline)",
                        item.title, item.baseline_fails
                    ))
                    .color(Color32::from_rgb(148, 224, 184))
                    .size(13.0),
                );
            }
        }
        if !cmp.persistent_failures.is_empty() {
            ui.add_space(8.0);
            ui.label(
                RichText::new("Present on both deploys")
                    .color(MUTED)
                    .size(13.5)
                    .strong(),
            );
            for item in &cmp.persistent_failures {
                ui.label(
                    RichText::new(format!(
                        "• {} ({} on this deploy vs {} on baseline)",
                        item.title, item.current_fails, item.baseline_fails
                    ))
                    .color(DIM)
                    .size(13.0),
                );
            }
        }
        if cmp.new_failures.is_empty()
            && cmp.resolved_failures.is_empty()
            && cmp.persistent_failures.is_empty()
        {
            ui.add_space(8.0);
            ui.label(
                RichText::new("No rule failures on either deploy.")
                    .color(GREEN)
                    .size(13.5),
            );
        }

        if !cmp.measurement_deltas.is_empty() {
            ui.add_space(12.0);
            ui.label(
                RichText::new("Measurement shifts (average per deploy)")
                    .color(TEXT)
                    .size(13.5)
                    .strong(),
            );
            ui.add_space(4.0);
            for m in cmp.measurement_deltas.iter().take(8) {
                let sign = if m.delta >= 0.0 { "+" } else { "" };
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("{} · {}", m.rule_id, m.name))
                            .color(MUTED)
                            .size(13.0),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!(
                                "{:.2} → {:.2} ({sign}{:.2})",
                                m.baseline_avg, m.current_avg, m.delta
                            ))
                            .family(FontFamily::Monospace)
                            .color(TEXT)
                            .size(12.5),
                        );
                    });
                });
            }
        }

        // Keep unused color constants warning-free if themes evolve.
        let _ = (GREEN_EDGE, ORANGE_EDGE);
    });
}

fn deploy_combo_label(g: &DeployGroup) -> String {
    let mut s = g.info.display_label();
    if g.info.git_dirty == Some(true) {
        s.push_str(" (dirty)");
    }
    if let Some(t) = g.info.deployed_at_unix {
        s.push_str(&format!(" · {}", ago(t)));
    }
    s
}
