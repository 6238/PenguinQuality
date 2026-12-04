//! Fake live CAN wiring for the Wiring tab's live view.
//!
//! Publishes `/PenguinQuality/Wiring/<bus>/<Type>-<id>/Connected` (and `Rebooted`, plus
//! `<bus>/Status/*` counters) for every device in the deploy's Names File, the same topics the
//! robot-side publisher sends. The pit crew can unplug a device, make it flicker like a loose
//! connector, cut the wire after a device (it and everything downstream drop), reboot one, or
//! add bus errors.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, CornerRadius, RichText, Sense, Stroke, StrokeKind, Ui, Vec2};

use super::nt_server::{NtServer, Val};
use crate::report;
use crate::ui::{AMBER, CARD, GREEN, ICE, LINE, MUTED, RED, TEXT};
use crate::wiring::{Layout, LIVE_PREFIX};

/// How often a flickering device changes state.
const FLICKER: Duration = Duration::from_millis(1400);

#[derive(Debug, Clone, Copy, PartialEq)]
enum Fault {
    Unplugged,
    Flicker,
}

pub struct WiringSim {
    layout: Option<Layout>,
    load_error: Option<String>,
    pub enabled: bool,
    /// `bus/Type-id` → fault.
    faults: HashMap<String, Fault>,
    /// Bus name → wire cut after this chain index (that device and everything after drop).
    cuts: HashMap<String, usize>,
    /// Devices whose `Rebooted` flag is latched on.
    rebooted: HashSet<String>,
    /// Buses throwing CAN errors.
    noisy: HashSet<String>,
    errors: HashMap<String, (f64, f64)>,
    started: Instant,
    last_noise: Instant,
}

impl WiringSim {
    pub fn new() -> Self {
        Self {
            layout: None,
            load_error: None,
            enabled: true,
            faults: HashMap::new(),
            cuts: HashMap::new(),
            rebooted: HashSet::new(),
            noisy: HashSet::new(),
            errors: HashMap::new(),
            started: Instant::now(),
            last_noise: Instant::now(),
        }
    }

    /// Read the Names File from the fake robot's deploy folder.
    pub fn load(&mut self, deploy: &Path) {
        match report::load_deploy(deploy) {
            Ok((_, names)) => {
                self.layout = names.wiring.filter(|l| !l.buses.is_empty());
                self.load_error = self
                    .layout
                    .is_none()
                    .then(|| "The Names File lists no CAN devices.".to_string());
            }
            Err(e) => {
                self.layout = None;
                self.load_error = Some(e.to_string());
            }
        }
    }

    pub fn device_count(&self) -> usize {
        self.layout
            .as_ref()
            .map_or(0, |l| l.buses.iter().map(|b| b.chain.len()).sum())
    }

    fn connected(&self, bus: &str, index: usize, key: &str) -> bool {
        if self.cuts.get(bus).is_some_and(|&cut| index >= cut) {
            return false;
        }
        match self.faults.get(key) {
            Some(Fault::Unplugged) => false,
            Some(Fault::Flicker) => {
                (self.started.elapsed().as_millis() / FLICKER.as_millis()) % 2 == 0
            }
            None => true,
        }
    }

    /// Push the current state to NT (only changed values go out).
    pub fn publish(&mut self, nt: &NtServer) {
        let Some(layout) = self.layout.clone() else {
            return;
        };
        if !self.enabled {
            return;
        }
        let noise_tick = self.last_noise.elapsed() >= Duration::from_secs(1);
        if noise_tick {
            self.last_noise = Instant::now();
        }
        let wobble = (self.started.elapsed().as_secs_f64() / 3.0).sin();
        for bus in &layout.buses {
            for (i, d) in bus.chain.iter().enumerate() {
                let key = format!("{}/{}", bus.name, d.key());
                let up = self.connected(&bus.name, i, &key);
                nt.set(&format!("{LIVE_PREFIX}{key}/Connected"), Val::Bool(up));
                nt.set(
                    &format!("{LIVE_PREFIX}{key}/Rebooted"),
                    Val::Bool(self.rebooted.contains(&key)),
                );
            }
            let status = |leaf: &str| format!("{LIVE_PREFIX}{}/Status/{leaf}", bus.name);
            let noisy = self.noisy.contains(&bus.name);
            let util = if noisy { 0.82 } else { 0.38 } + 0.04 * wobble;
            nt.set(&status("Utilization"), Val::Double(util));
            let e = self.errors.entry(bus.name.clone()).or_insert((0.0, 0.0));
            if noisy && noise_tick {
                e.0 += 7.0;
                e.1 += 3.0;
            }
            nt.set(&status("ReceiveErrorCount"), Val::Double(e.0));
            nt.set(&status("TransmitErrorCount"), Val::Double(e.1));
            nt.set(&status("OffCount"), Val::Double(0.0));
            nt.set(&status("TxFullCount"), Val::Double(0.0));
        }
    }

    pub fn clear_faults(&mut self) {
        self.faults.clear();
        self.cuts.clear();
        self.rebooted.clear();
        self.noisy.clear();
        self.errors.clear();
    }

    fn fault_count(&self) -> usize {
        self.faults.len() + self.cuts.len() + self.rebooted.len() + self.noisy.len()
    }

    pub fn ui(&mut self, ui: &mut Ui) {
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Wiring").color(ICE).size(16.0).strong());
            ui.add_space(8.0);
            ui.checkbox(&mut self.enabled, "Publish live CAN status")
                .on_hover_text(
                "Off: the robot publishes nothing, like robot code without the wiring publisher.",
            );
            if ui
                .add_enabled(self.fault_count() > 0, egui::Button::new("All connected"))
                .clicked()
            {
                self.clear_faults();
            }
        });
        ui.label(
            RichText::new("In Penguin Quality open the Wiring tab, pick Live, and click Connect. Click a device to unplug it. Right-click for a loose connector (flicker), a cut wire, or a reboot.")
                .color(MUTED)
                .size(12.0),
        );
        ui.add_space(6.0);
        let Some(layout) = self.layout.clone() else {
            let why = self
                .load_error
                .clone()
                .unwrap_or_else(|| "No Deploy Directory yet.".into());
            ui.label(RichText::new(why).color(AMBER).size(13.0));
            return;
        };
        for bus in &layout.buses {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(format!("{} · {}", bus.name, bus.kind.label()))
                        .color(TEXT)
                        .size(13.0)
                        .strong(),
                );
                let mut noisy = self.noisy.contains(&bus.name);
                if ui
                    .checkbox(
                        &mut noisy,
                        RichText::new("bus errors").color(MUTED).size(12.0),
                    )
                    .changed()
                {
                    if noisy {
                        self.noisy.insert(bus.name.clone());
                    } else {
                        self.noisy.remove(&bus.name);
                    }
                }
                if let Some(cut) = self.cuts.get(&bus.name).copied() {
                    let after = bus.chain.get(cut).map_or("?", |d| d.name.as_str());
                    if ui
                        .small_button(format!("Splice wire before {after}"))
                        .clicked()
                    {
                        self.cuts.remove(&bus.name);
                    }
                }
            });
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                for (i, d) in bus.chain.iter().enumerate() {
                    let key = format!("{}/{}", bus.name, d.key());
                    let up = self.connected(&bus.name, i, &key);
                    let fault = self.faults.get(&key).copied();
                    let cut = self.cuts.get(&bus.name).is_some_and(|&c| i >= c);
                    let resp = device_chip(
                        ui,
                        &d.name,
                        &d.key(),
                        up,
                        fault,
                        cut,
                        self.rebooted.contains(&key),
                    );
                    if resp.clicked() {
                        match fault {
                            Some(_) => self.faults.remove(&key),
                            None => self.faults.insert(key.clone(), Fault::Unplugged),
                        };
                    }
                    resp.context_menu(|ui| {
                        if ui.button("Unplug").clicked() {
                            self.faults.insert(key.clone(), Fault::Unplugged);
                            ui.close_menu();
                        }
                        if ui.button("Loose connector (flicker)").clicked() {
                            self.faults.insert(key.clone(), Fault::Flicker);
                            ui.close_menu();
                        }
                        if ui.button("Cut the wire before this device").clicked() {
                            self.cuts.insert(bus.name.clone(), i);
                            ui.close_menu();
                        }
                        let rebooted = self.rebooted.contains(&key);
                        if ui
                            .button(if rebooted { "Clear reboot" } else { "Reboot" })
                            .clicked()
                        {
                            if rebooted {
                                self.rebooted.remove(&key);
                            } else {
                                self.rebooted.insert(key.clone());
                            }
                            ui.close_menu();
                        }
                        if fault.is_some() && ui.button("Plug back in").clicked() {
                            self.faults.remove(&key);
                            ui.close_menu();
                        }
                    });
                }
            });
            ui.add_space(6.0);
        }
    }
}

fn device_chip(
    ui: &mut Ui,
    name: &str,
    key: &str,
    up: bool,
    fault: Option<Fault>,
    cut: bool,
    rebooted: bool,
) -> egui::Response {
    let galley =
        ui.painter()
            .layout_no_wrap(name.to_string(), egui::FontId::proportional(12.5), TEXT);
    let w = galley.size().x.max(60.0) + 22.0;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 40.0), Sense::click());
    let p = ui.painter();
    let (fill, edge) = match (up, fault, cut) {
        (_, Some(Fault::Flicker), _) => (Color32::from_rgb(52, 44, 16), AMBER),
        (false, _, _) => (Color32::from_rgb(60, 24, 28), RED),
        _ => (CARD, if resp.hovered() { ICE } else { LINE }),
    };
    p.rect_filled(rect, CornerRadius::same(8), fill);
    p.rect_stroke(
        rect,
        CornerRadius::same(8),
        Stroke::new(1.0_f32, edge),
        StrokeKind::Inside,
    );
    p.circle_filled(
        rect.left_top() + Vec2::new(10.0, 13.0),
        3.5,
        if up { GREEN } else { RED },
    );
    p.galley(rect.left_top() + Vec2::new(18.0, 5.0), galley, TEXT);
    let sub = if cut {
        "wire cut".to_string()
    } else if rebooted {
        format!("{key} · rebooted")
    } else {
        key.to_string()
    };
    p.text(
        rect.left_top() + Vec2::new(10.0, 24.0),
        egui::Align2::LEFT_TOP,
        sub,
        egui::FontId::proportional(10.5),
        MUTED,
    );
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nt::{self, LiveEvent};
    use crate::wiring::{self, DeviceState, LiveWiring};
    use std::sync::{Arc, Mutex};

    #[test]
    fn live_wiring_tab_sees_unplugged_and_cut_devices() {
        let deploy = Path::new(env!("CARGO_MANIFEST_DIR")).join("rules");
        let mut sim = WiringSim::new();
        sim.load(&deploy);
        let layout = sim.layout.clone().expect("template Names File has buses");
        let bus = &layout.buses[0];
        assert!(bus.chain.len() >= 3);
        let first = format!("{}/{}", bus.name, bus.chain[0].key());
        sim.faults.insert(first.clone(), Fault::Unplugged);
        let cut_at = bus.chain.len() - 1;
        sim.cuts.insert(bus.name.clone(), cut_at);

        let server = NtServer::start(5813);
        server.set_online(true);
        sim.publish(&server);

        let live = Arc::new(Mutex::new(LiveWiring::default()));
        let sink = Arc::clone(&live);
        let started = Instant::now();
        nt::watch_prefix_blocking(
            "127.0.0.1:5813",
            LIVE_PREFIX,
            move |ev| {
                let now = started.elapsed().as_millis() as i64;
                let mut w = sink.lock().unwrap();
                match ev {
                    LiveEvent::Bool(t, v) => w.set_bool(&t, v, now),
                    LiveEvent::Number(t, v) => w.set_number(&t, v, now),
                    _ => {}
                }
                true
            },
            || started.elapsed() < Duration::from_secs(3),
        );
        let w = live.lock().unwrap();
        let d = wiring::diagnose(&layout, &*w);
        let view = d.buses.iter().find(|b| b.name == bus.name).unwrap();
        let state = |name: &str| view.devices.iter().find(|x| x.name == name).unwrap().state;
        assert_ne!(state(&bus.chain[0].name), DeviceState::Connected);
        assert_eq!(state(&bus.chain[1].name), DeviceState::Connected);
        assert_ne!(state(&bus.chain[cut_at].name), DeviceState::Connected);
        assert!(!d.is_clean());
    }
}
