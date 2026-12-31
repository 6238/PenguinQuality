//! Compact deploy metadata strip and inline git-diff viewer attached to Match and Prematch reports.
//!
//! Verdicts remain strictly PASS or FAIL only; deploy metadata and diffs are informational context.

use super::{
    ago, badge, secondary, AMBER, DIM, EDGE, GREEN, GREEN_BG, ICE, LINE, MUTED, ORANGE_BG, TEXT,
    WELL,
};
use crate::deploy::{self, DeployInfo};
use chrono::TimeZone;
use chrono_tz::America::Los_Angeles;
use eframe::egui::{
    self, Color32, FontFamily, Frame, Margin, Response, RichText, Stroke, Ui, Vec2,
};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct InlineDiffState {
    /// Deploy key currently expanded inline (e.g. from clicking "View diff" on a verdict card).
    pub expanded_key: Option<String>,
    /// Cached patch preview `(patch_path, text, truncated)`.
    cached_patch: Option<(PathBuf, String, bool)>,
    /// Timestamp of last "Copy diff" click, for transient confirmation.
    copied_at: Option<Instant>,
}

impl InlineDiffState {
    pub fn toggle(&mut self, deploy_key: String) {
        if self.expanded_key.as_deref() == Some(deploy_key.as_str()) {
            self.expanded_key = None;
        } else {
            self.expanded_key = Some(deploy_key);
        }
    }

    pub fn is_open(&self, deploy_key: &str) -> bool {
        self.expanded_key.as_deref() == Some(deploy_key)
    }

    fn patch_preview(&mut self, patch_path: &Path) -> Option<(String, bool)> {
        if let Some((cached_path, text, truncated)) = &self.cached_patch {
            if cached_path == patch_path {
                return Some((text.clone(), *truncated));
            }
        }
        let (text, truncated) = deploy::read_patch_preview(patch_path)?;
        self.cached_patch = Some((patch_path.to_path_buf(), text.clone(), truncated));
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

/// Cross-platform opener for a `.patch` file.
fn open_text_file(path: &Path) {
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
/// Returns `true` if the user clicked "View diff" / "Hide diff".
pub(super) fn verdict_deploy_strip(
    ui: &mut Ui,
    info: &DeployInfo,
    has_patch: bool,
    diff_open: bool,
    sub_color: Color32,
) -> bool {
    let mut toggle_diff = false;
    ui.add_space(6.0);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        if let Some(sha) = info.short_sha() {
            let full = info.git_sha.as_deref().unwrap_or(sha);
            let resp = ui
                .label(
                    RichText::new(sha)
                        .family(FontFamily::Monospace)
                        .color(TEXT)
                        .size(12.5)
                        .strong(),
                )
                .on_hover_text(format!("Commit {full} (click to copy)"))
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            if resp.clicked() {
                ui.ctx().copy_text(full.to_string());
            }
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
        if has_patch {
            let label = if diff_open { "Hide diff" } else { "View diff" };
            if ui
                .link(RichText::new(label).color(ICE).size(12.5))
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                toggle_diff = true;
            }
        }
    });
    toggle_diff
}

/// Inline unified diff panel shown under a verdict card when the user clicks "View diff".
pub(super) fn inline_diff_panel(
    ui: &mut Ui,
    info: &DeployInfo,
    patch_path: &Path,
    state: &mut InlineDiffState,
) {
    ui.add_space(10.0);
    ui.horizontal_wrapped(|ui| {
        if let Some(subj) = &info.commit_subject {
            ui.label(RichText::new(subj).color(MUTED).size(13.0));
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if secondary(ui, "Open patch file").clicked() {
                open_text_file(patch_path);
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
        });
    });
    ui.add_space(8.0);
    if let Some((text, truncated)) = state.patch_preview(patch_path) {
        unified_diff_box(ui, &text, truncated || info.diff_truncated);
    }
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
                    RichText::new(
                        "Diff truncated for preview — use 'Open patch file' for the full diff.",
                    )
                    .color(AMBER)
                    .size(12.5),
                );
                ui.add_space(6.0);
            }
            egui::ScrollArea::both()
                .max_height(300.0)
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
