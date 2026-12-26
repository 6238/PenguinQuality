//! Wiring Map drawing and the Wiring tab.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontId, Frame, Margin, Pos2, Rect, RichText, Sense, Shape,
    Stroke, StrokeKind, Ui, Vec2,
};

use crate::nt::{self, LiveEvent};
use crate::report::{self, SavedReport};
use crate::ui::{AMBER, BG, CARD, DIM, GREEN, ICE, LINE, MUTED, PANEL, RED, TEXT};
use crate::wiring::{
    self, BusKind, BusView, DeviceState, DeviceView, Diagnosis, Layout, LiveWiring, LIVE_PREFIX,
};

const PURPLE: Color32 = Color32::from_rgb(180, 140, 255);
const GREY: Color32 = Color32::from_rgb(78, 88, 102);

const NODE_W: f32 = 112.0;
const NODE_H: f32 = 58.0;
const GAP_X: f32 = 28.0;
const ROW_H: f32 = 94.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Report,
    Live,
}

struct LiveState {
    status: String,
    connected: bool,
    wiring: LiveWiring,
    started: Instant,
}

/// State of the Wiring tab.
pub struct WiringTab {
    pub source: Source,
    /// A Report's map the user opened from a Failure card, with its label.
    pub pinned: Option<(String, Diagnosis)>,
    address: String,
    live: Arc<Mutex<LiveState>>,
    stop: Option<Arc<AtomicBool>>,
    expanded: HashSet<String>,
    /// The Deploy Directory, its newest file time when read, and the map drawn from it.
    layout: Option<(PathBuf, Option<SystemTime>, Result<Option<Layout>, String>)>,
    /// When the Deploy Directory was last checked for a newer Names File.
    layout_checked: Option<Instant>,
}

/// Newest modified time of the files directly in `dir` (the Names File and Rules File live there).
fn newest_file_time(dir: &Path) -> Option<SystemTime> {
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok()?.metadata().ok()?.modified().ok())
        .max()
}

impl WiringTab {
    pub fn new() -> Self {
        Self {
            source: Source::Report,
            pinned: None,
            address: crate::sync::default_robot_host(),
            live: Arc::new(Mutex::new(LiveState {
                status: "Not connected".into(),
                connected: false,
                wiring: LiveWiring::default(),
                started: Instant::now(),
            })),
            stop: None,
            expanded: HashSet::new(),
            layout: None,
            layout_checked: None,
        }
    }

    pub fn is_live(&self) -> bool {
        self.stop.is_some()
    }

    fn layout(&mut self, deploy: Option<PathBuf>) -> Result<Option<Layout>, String> {
        let Some(deploy) = deploy else {
            return Err("No Deploy Directory yet, so no Names File to draw.".into());
        };
        // Sync refreshes the Deploy Directory when the robot is deployed: pick up a new Names
        // File without a restart. Checked at most every 2 s, not every frame.
        let due = self
            .layout_checked
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(2));
        let stale = match &self.layout {
            Some((p, _, _)) if p != &deploy => true,
            Some((_, seen, _)) if due => {
                self.layout_checked = Some(Instant::now());
                newest_file_time(&deploy) != *seen
            }
            Some(_) => false,
            None => true,
        };
        if stale {
            let seen = newest_file_time(&deploy);
            let loaded = report::load_deploy(&deploy)
                .map(|(_, names)| names.wiring)
                .map_err(|e| e.to_string());
            self.layout = Some((deploy, seen, loaded));
            self.layout_checked = Some(Instant::now());
        }
        self.layout.as_ref().unwrap().2.clone()
    }

    fn connect(&mut self) {
        self.disconnect();
        let stop = Arc::new(AtomicBool::new(false));
        self.stop = Some(Arc::clone(&stop));
        if let Ok(mut st) = self.live.lock() {
            st.wiring = LiveWiring::default();
            st.started = Instant::now();
            st.connected = false;
        }
        let live = Arc::clone(&self.live);
        let address = self.address.trim().to_string();
        std::thread::spawn(move || {
            nt::watch_prefix_blocking(
                &address,
                LIVE_PREFIX,
                |event| {
                    let Ok(mut st) = live.lock() else {
                        return false;
                    };
                    let now = st.started.elapsed().as_millis() as i64;
                    match event {
                        LiveEvent::Connecting(a) => {
                            if !st.connected {
                                st.status = format!("Connecting to {a}…");
                            }
                        }
                        LiveEvent::Connected(a) => {
                            st.connected = true;
                            st.status = format!("Connected to {a}");
                        }
                        LiveEvent::Disconnected(why) => {
                            st.connected = false;
                            st.status = format!("Retrying: {why}");
                        }
                        LiveEvent::Bool(topic, v) => st.wiring.set_bool(&topic, v, now),
                        LiveEvent::Number(topic, v) => st.wiring.set_number(&topic, v, now),
                        LiveEvent::Idle => st.wiring.tick(now),
                    }
                    true
                },
                || !stop.load(Ordering::Relaxed),
            );
        });
    }

    fn disconnect(&mut self) {
        if let Some(stop) = self.stop.take() {
            stop.store(true, Ordering::Relaxed);
        }
        if let Ok(mut st) = self.live.lock() {
            st.connected = false;
            st.status = "Not connected".into();
        }
    }
}

impl Drop for WiringTab {
    fn drop(&mut self) {
        self.disconnect();
    }
}

/// The Wiring tab. `reports` are the loaded Reports, newest first.
pub fn tab(
    ui: &mut Ui,
    tab: &mut WiringTab,
    deploy: Option<PathBuf>,
    reports: &[(String, &SavedReport)],
) {
    ui.horizontal(|ui| {
        ui.label(RichText::new("Wiring").color(ICE).size(22.0).strong());
        ui.add_space(12.0);
        for (source, label) in [(Source::Report, "From Report"), (Source::Live, "Live")] {
            let active = tab.source == source;
            let (fill, fg) = if active { (ICE, BG) } else { (CARD, TEXT) };
            if ui
                .add(egui::Button::new(RichText::new(label).color(fg).strong()).fill(fill))
                .clicked()
            {
                tab.source = source;
            }
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .add(egui::Button::new(RichText::new("Reload Names File").color(TEXT)).fill(CARD))
                .clicked()
            {
                tab.layout = None;
            }
        });
    });
    ui.add_space(8.0);

    let layout = match tab.layout(deploy) {
        Ok(Some(layout)) => layout,
        Ok(None) => {
            note(
                ui,
                "No Wiring Map yet. No device in the Names File in the Deploy Directory has both can: and bus:. See docs/wiring.md.",
            );
            return;
        }
        Err(err) => {
            note(ui, &err);
            return;
        }
    };

    let (diagnosis, context) = match tab.source {
        Source::Live => {
            live_bar(ui, tab);
            let st = tab.live.lock();
            let diagnosis = match st {
                Ok(st) if !st.wiring.is_empty() => wiring::diagnose(&layout, &st.wiring),
                Ok(st) => {
                    let msg = if st.connected {
                        format!("Connected, but nothing under {LIVE_PREFIX} yet. The robot needs the publisher in docs/wiring.md.")
                    } else {
                        "Connect to the robot to watch devices live.".to_string()
                    };
                    drop(st);
                    note(ui, &msg);
                    wiring::diagnose(&layout, &wiring::NoSource)
                }
                Err(_) => wiring::diagnose(&layout, &wiring::NoSource),
            };
            (diagnosis, "live")
        }
        Source::Report => {
            let picked = tab.pinned.clone().or_else(|| {
                reports
                    .iter()
                    .find_map(|(label, r)| r.wiring.clone().map(|d| (label.clone(), d)))
            });
            match picked {
                Some((label, diagnosis)) => {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("From {label}"))
                                .color(MUTED)
                                .size(13.0),
                        );
                        if tab.pinned.is_some()
                            && ui
                                .add(
                                    egui::Button::new(RichText::new("Show latest").color(TEXT))
                                        .fill(CARD),
                                )
                                .clicked()
                        {
                            tab.pinned = None;
                        }
                    });
                    (diagnosis, "report")
                }
                None => {
                    note(
                        ui,
                        "Layout from the Names File. Add a check: wiring Rule to map each Match.",
                    );
                    (wiring::diagnose(&layout, &wiring::NoSource), "layout")
                }
            }
        }
    };

    ui.add_space(6.0);
    // With nothing watched there's nothing to sum up ("0 of 0 connected" would read as good news).
    if diagnosis.monitored_devices() > 0 {
        summary_line(ui, &diagnosis);
    }
    legend(ui);
    ui.add_space(8.0);
    findings(ui, &diagnosis);
    ui.add_space(8.0);
    for bus in &diagnosis.buses {
        bus_section(ui, bus, context, true, &mut tab.expanded);
        ui.add_space(6.0);
    }
}

fn live_bar(ui: &mut Ui, tab: &mut WiringTab) {
    let (status, connected) = tab
        .live
        .lock()
        .map(|st| (st.status.clone(), st.connected))
        .unwrap_or_default();
    ui.horizontal(|ui| {
        ui.label(RichText::new("Robot").color(MUTED).size(13.0));
        ui.add(
            egui::TextEdit::singleline(&mut tab.address)
                .hint_text("10.TE.AM.2 or localhost")
                .desired_width(180.0),
        );
        if tab.is_live() {
            if ui
                .add(egui::Button::new(RichText::new("Disconnect").color(TEXT)).fill(CARD))
                .clicked()
            {
                tab.disconnect();
            }
        } else if ui
            .add(egui::Button::new(RichText::new("Connect").color(BG).strong()).fill(ICE))
            .clicked()
        {
            tab.connect();
        }
        let color = if connected {
            GREEN
        } else if tab.is_live() {
            AMBER
        } else {
            MUTED
        };
        ui.label(RichText::new(status).color(color).size(13.0));
    });
    ui.add_space(4.0);
}

fn note(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).color(MUTED).size(14.0));
}

fn summary_line(ui: &mut Ui, d: &Diagnosis) {
    let color = if d.is_clean() { GREEN } else { RED };
    ui.label(RichText::new(d.summary()).color(color).size(15.0).strong());
}

/// What the logs show, worst first as the diagnosis ordered them. Facts only, no guessed cause.
pub fn findings(ui: &mut Ui, d: &Diagnosis) {
    if d.findings.is_empty() {
        return;
    }
    Frame::NONE
        .fill(Color32::from_rgb(34, 15, 17))
        .corner_radius(10)
        .inner_margin(Margin::symmetric(14, 10))
        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(92, 34, 38)))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            for f in &d.findings {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("•").color(RED).size(14.0));
                    ui.label(RichText::new(&f.text).color(TEXT).size(14.0));
                });
            }
        });
}

pub fn legend(ui: &mut Ui) {
    ui.horizontal_wrapped(|ui| {
        for (color, label) in [
            (GREEN, "Connected"),
            (RED, "Dropped"),
            (AMBER, "Flickering"),
            (PURPLE, "Rebooted"),
            (GREY, "Not watched"),
        ] {
            let (rect, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
            ui.painter().rect_filled(rect, 2.0, color);
            ui.label(RichText::new(label).color(MUTED).size(12.0));
            ui.add_space(6.0);
        }
    });
}

/// Every bus in a Report's Diagnosis, collapsed, for a Failure card.
pub fn report_maps(ui: &mut Ui, d: &Diagnosis, salt: &str) {
    let mut expanded = HashSet::new();
    for bus in &d.buses {
        bus_section(ui, bus, salt, false, &mut expanded);
    }
}

pub fn status_chips(ui: &mut Ui, bus: &BusView) {
    let chips = bus.status.chips();
    if chips.is_empty() {
        return;
    }
    ui.horizontal_wrapped(|ui| {
        for (key, value, bad) in chips {
            Frame::NONE
                .fill(PANEL)
                .corner_radius(6)
                .inner_margin(Margin::symmetric(8, 3))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(key).color(MUTED).size(11.0));
                        ui.label(
                            RichText::new(value)
                                .color(if bad { RED } else { TEXT })
                                .size(11.0)
                                .strong(),
                        );
                    });
                });
        }
    });
}

/// The device type, or plain "Device" when the Names File doesn't give one.
fn type_label(d: &DeviceView) -> &'static str {
    if d.typed {
        d.kind.key_name()
    } else {
        "Device"
    }
}

fn controller_label(kind: BusKind) -> &'static str {
    kind.label()
}

fn bus_section(
    ui: &mut Ui,
    bus: &BusView,
    context: &str,
    default_open: bool,
    expanded: &mut HashSet<String>,
) {
    let monitored = bus.monitored();
    let (color, state) = if !bus.has_data {
        (AMBER, "no data".to_string())
    } else if bus.hub_down {
        (RED, "whole bus down".to_string())
    } else if bus.bad() > 0 {
        (RED, format!("{} of {monitored} with problems", bus.bad()))
    } else if monitored == 0 {
        (MUTED, format!("{} devices", bus.devices.len()))
    } else {
        (GREEN, format!("{}/{monitored} connected", bus.connected()))
    };
    let title = RichText::new(format!(
        "{} · {} · {state}",
        bus.name,
        controller_label(bus.kind)
    ))
    .color(color)
    .size(15.0)
    .strong();
    egui::CollapsingHeader::new(title)
        .id_salt(("wiring-bus", context, &bus.name))
        .default_open(default_open)
        .show(ui, |ui| {
            status_chips(ui, bus);
            if !bus.ordered {
                ui.label(
                    RichText::new(
                        "Order is the devices: list in the Names File, not a checked wire order.",
                    )
                    .color(DIM)
                    .size(12.0),
                );
            }
            let key = format!("{context}/{}", bus.name);
            if bus.hub_down && !expanded.contains(&key) {
                compact_bus(ui, bus, &key, expanded);
            } else {
                bus_map(ui, bus, context);
                if bus.hub_down
                    && ui
                        .add(egui::Button::new(RichText::new("Collapse").color(TEXT)).fill(CARD))
                        .clicked()
                {
                    expanded.remove(&key);
                }
            }
        });
}

/// One line for a bus where everything dropped: there's nothing to locate per device.
fn compact_bus(ui: &mut Ui, bus: &BusView, key: &str, expanded: &mut HashSet<String>) {
    Frame::NONE
        .fill(CARD)
        .corner_radius(10)
        .inner_margin(Margin::symmetric(14, 10))
        .stroke(Stroke::new(1.0_f32, RED))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(controller_label(bus.kind))
                        .color(RED)
                        .size(14.0)
                        .strong(),
                );
                ui.label(RichText::new("✕ ── ✕ ── ✕").color(RED).size(14.0));
                ui.label(
                    RichText::new(format!("all {} devices down together", bus.monitored()))
                        .color(TEXT)
                        .size(14.0),
                );
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new(format!("Show all {}", bus.devices.len())).color(TEXT),
                        )
                        .fill(PANEL),
                    )
                    .clicked()
                {
                    expanded.insert(key.to_string());
                }
            });
        });
}

fn state_colors(state: DeviceState) -> (Color32, Color32) {
    // (fill, stroke)
    match state {
        DeviceState::Connected => (Color32::from_rgb(22, 58, 44), GREEN),
        DeviceState::Dropped => (Color32::from_rgb(70, 24, 30), RED),
        DeviceState::Flaky => (Color32::from_rgb(66, 50, 22), AMBER),
        DeviceState::Rebooted => (Color32::from_rgb(48, 32, 72), PURPLE),
        DeviceState::Missing => (Color32::from_rgb(34, 22, 26), RED),
        DeviceState::NotMonitored => (CARD, GREY),
    }
}

/// Snake layout: rows run left to right, then right to left, so every wire is short.
fn slot(index: usize, per_row: usize, origin: Pos2) -> Rect {
    let row = index / per_row;
    let mut col = index % per_row;
    if row % 2 == 1 {
        col = per_row - 1 - col;
    }
    let min = origin + Vec2::new(col as f32 * (NODE_W + GAP_X), row as f32 * ROW_H);
    Rect::from_min_size(min, Vec2::new(NODE_W, NODE_H))
}

/// Draw one bus as a chain: controller, devices in wire order, terminator.
pub fn bus_map(ui: &mut Ui, bus: &BusView, context: &str) {
    let width = ui.available_width().max(NODE_W * 2.0 + GAP_X);
    let per_row = (((width + GAP_X) / (NODE_W + GAP_X)).floor() as usize).max(2);
    let nodes = bus.devices.len() + 1 + usize::from(bus.terminated);
    let rows = nodes.div_ceil(per_row);
    let height = rows as f32 * ROW_H - (ROW_H - NODE_H) + 22.0;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let painter = ui.painter_at(rect.expand(4.0));
    let origin = rect.min + Vec2::new(0.0, 18.0);
    let slots: Vec<Rect> = (0..nodes).map(|i| slot(i, per_row, origin)).collect();

    // Wires. Wire k joins node k and node k+1; node 0 is the controller,
    // so `marked_wire = Some(m)` (just before device m) is wire m.
    for k in 0..nodes.saturating_sub(1) {
        let (a, b) = (slots[k], slots[k + 1]);
        let (p, q) = if (a.center().y - b.center().y).abs() < 1.0 {
            if a.center().x < b.center().x {
                (a.right_center(), b.left_center())
            } else {
                (a.left_center(), b.right_center())
            }
        } else {
            (a.center_bottom(), b.center_top())
        };
        let to_device = bus.devices.get(k);
        // Without a checked wire order, "everything past here dropped" says nothing about this wire.
        let dead = bus.hub_down
            || bus.ordered
                && to_device.is_some_and(|d| d.state.is_bad())
                && bus.devices[k..]
                    .iter()
                    .all(|d| d.state.is_bad() || d.state == DeviceState::NotMonitored);
        if bus.marked_wire == Some(k) {
            let stroke = Stroke::new(4.0_f32, RED);
            painter.extend(Shape::dashed_line(&[p, q], stroke, 8.0, 5.0));
            let mid = p + (q - p) * 0.5;
            painter.text(
                mid + Vec2::new(0.0, -12.0),
                Align2::CENTER_BOTTOM,
                "dropped from here on",
                FontId::proportional(11.0),
                RED,
            );
        } else {
            let color = if dead {
                Color32::from_rgb(110, 40, 46)
            } else {
                Color32::from_rgb(196, 170, 60)
            };
            // CAN pair: yellow (high) and green (low), drawn as two thin lines.
            let n = (q - p).normalized();
            let off = Vec2::new(-n.y, n.x) * 1.6;
            painter.line_segment([p + off, q + off], Stroke::new(1.6_f32, color));
            let low = if dead {
                color
            } else {
                Color32::from_rgb(70, 160, 90)
            };
            painter.line_segment([p - off, q - off], Stroke::new(1.6_f32, low));
        }
    }

    // Controller.
    let hub = slots[0];
    let hub_stroke = if bus.hub_down { RED } else { ICE };
    painter.rect_filled(hub, CornerRadius::same(8), PANEL);
    painter.rect_stroke(
        hub,
        CornerRadius::same(8),
        Stroke::new(2.0_f32, hub_stroke),
        StrokeKind::Inside,
    );
    painter.text(
        hub.center() - Vec2::new(0.0, 8.0),
        Align2::CENTER_CENTER,
        controller_label(bus.kind),
        FontId::proportional(14.0),
        TEXT,
    );
    painter.text(
        hub.center() + Vec2::new(0.0, 12.0),
        Align2::CENTER_CENTER,
        &bus.name,
        FontId::proportional(11.0),
        MUTED,
    );
    ui.interact(
        hub,
        ui.id().with(("hub", context, &bus.name)),
        Sense::hover(),
    )
    .on_hover_text(if bus.hub_down {
        "Every device on this bus dropped at the same moment."
    } else {
        "Bus controller. The chain starts here."
    });

    // Devices.
    for (i, device) in bus.devices.iter().enumerate() {
        let r = slots[i + 1];
        draw_device(&painter, r, device);
        let mut hover = format!("{} · {} {}", device.name, type_label(device), device.id);
        if let Some(c) = device.pdh {
            hover.push_str(&format!(" · PDH ch {c}"));
        }
        if let Some(g) = &device.group {
            hover.push_str(&format!(" · group {g}"));
        }
        hover.push('\n');
        hover.push_str(&device.detail);
        ui.interact(
            r,
            ui.id().with(("dev", context, &bus.name, i)),
            Sense::hover(),
        )
        .on_hover_text(hover);
    }

    // Terminator.
    if bus.terminated {
        let r = slots[nodes - 1];
        let t = Rect::from_center_size(r.center(), Vec2::new(46.0, 26.0));
        painter.rect_filled(t, CornerRadius::same(4), PANEL);
        painter.rect_stroke(
            t,
            CornerRadius::same(4),
            Stroke::new(1.5_f32, LINE),
            StrokeKind::Inside,
        );
        painter.text(
            t.center(),
            Align2::CENTER_CENTER,
            "120 Ω",
            FontId::proportional(11.0),
            MUTED,
        );
        // Wires end at the slot edge; bridge to the small box.
        let (a, b) = if slots.len() >= 2 && slots[nodes - 2].center().x < r.center().x {
            (r.left_center(), t.left_center())
        } else if slots.len() >= 2 && (slots[nodes - 2].center().y - r.center().y).abs() > 1.0 {
            (r.center_top(), t.center_top())
        } else {
            (r.right_center(), t.right_center())
        };
        painter.line_segment(
            [a, b],
            Stroke::new(1.6_f32, Color32::from_rgb(196, 170, 60)),
        );
    }
}

fn draw_device(painter: &egui::Painter, r: Rect, d: &DeviceView) {
    let (fill, stroke) = state_colors(d.state);
    painter.rect_filled(r, CornerRadius::same(8), fill);
    if d.state == DeviceState::Missing {
        for (a, b) in [
            (r.left_top(), r.right_top()),
            (r.right_top(), r.right_bottom()),
            (r.right_bottom(), r.left_bottom()),
            (r.left_bottom(), r.left_top()),
        ] {
            painter.extend(Shape::dashed_line(
                &[a, b],
                Stroke::new(1.5_f32, stroke),
                5.0,
                4.0,
            ));
        }
    } else {
        painter.rect_stroke(
            r,
            CornerRadius::same(8),
            Stroke::new(1.5_f32, stroke),
            StrokeKind::Inside,
        );
    }
    let name = ellipsize(&d.name, 15);
    painter.text(
        r.center_top() + Vec2::new(0.0, 15.0),
        Align2::CENTER_CENTER,
        name,
        FontId::proportional(13.0),
        TEXT,
    );
    let mut sub = format!("{} {}", type_label(d), d.id);
    if let Some(c) = d.pdh {
        sub.push_str(&format!(" · ch{c}"));
    }
    painter.text(
        r.center_top() + Vec2::new(0.0, 34.0),
        Align2::CENTER_CENTER,
        sub,
        FontId::proportional(11.0),
        MUTED,
    );
    if let Some(g) = &d.group {
        painter.text(
            r.center_bottom() + Vec2::new(0.0, -8.0),
            Align2::CENTER_CENTER,
            ellipsize(g, 16),
            FontId::proportional(10.0),
            ICE,
        );
    }
    // Badge in the top-right corner.
    let c = r.right_top() + Vec2::new(-2.0, 2.0);
    match d.state {
        DeviceState::Dropped | DeviceState::Missing => {
            painter.circle_filled(c, 9.0, RED);
            let s = Stroke::new(2.0_f32, Color32::WHITE);
            painter.line_segment([c + Vec2::new(-4.0, -4.0), c + Vec2::new(4.0, 4.0)], s);
            painter.line_segment([c + Vec2::new(4.0, -4.0), c + Vec2::new(-4.0, 4.0)], s);
        }
        DeviceState::Flaky => {
            painter.circle_filled(c, 10.0, AMBER);
            painter.text(
                c,
                Align2::CENTER_CENTER,
                format!("{}×", d.dropouts),
                FontId::proportional(10.0),
                BG,
            );
        }
        DeviceState::Rebooted => {
            painter.circle_filled(c, 10.0, PURPLE);
            // Lightning bolt.
            let pts = [
                c + Vec2::new(2.0, -6.0),
                c + Vec2::new(-3.0, 1.0),
                c + Vec2::new(1.0, 1.0),
                c + Vec2::new(-2.0, 7.0),
            ];
            painter.add(Shape::line(
                pts.to_vec(),
                Stroke::new(2.0_f32, Color32::WHITE),
            ));
        }
        _ => {}
    }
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
