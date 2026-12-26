//! Read-only live checks. No dependency on Sync, the UI, a registry or a Names File.
mod sources;
pub use sources::{watch, watch_with_clear, ClearHandle};

use crate::{
    can_presence::{self, DeviceRef, Problem},
    phoenix::PhoenixDevice,
    wiring::DeviceType,
};
use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

#[derive(Clone, Default, Debug, PartialEq)]
pub struct Snapshot {
    pub connected: bool,
    pub fms: Option<bool>,
    pub failures: Vec<String>,
    pub observed: HashSet<&'static str>,
    pub utility_mode: Option<String>,
    pub utility_step: Option<String>,
    pub game_piece_prompt: Option<String>,
}

#[derive(Default)]
struct Detector {
    state: Snapshot,
    last_fms: Option<bool>,
    enabled: bool,
    last_enabled_at: Option<Instant>,
    ds_attached: Option<bool>,
    reported: HashSet<(&'static str, String)>,
    counters: HashMap<String, f64>,
    links: HashMap<String, Link>,
    last_time: Option<f64>,
    last_build: Option<String>,
    last_crash_at: Option<Instant>,
    started: [bool; 3],
    console_tail: [String; 3],
    devices: HashMap<DeviceRef, u8>,
    utility_modes: HashMap<String, Option<String>>,
    utility_steps: HashMap<String, Option<String>>,
}
struct Link {
    answered: bool,
    down: Option<Instant>,
}

const NEVER: &str = "Never answered";
const DROP: &str = "Device dropout";
const BROWN: &str = "Brownout";
const CAN: &str = "CAN bus off";
const COMMS: &str = "Comms disable";
const CRASH: &str = "Code crash";
const REBOOT: &str = "Robot program restarted";
const MIXED: &str = "Mixed firmware";
pub const CHECKS: [&str; 8] = [NEVER, DROP, BROWN, CAN, COMMS, CRASH, REBOOT, MIXED];

impl Detector {
    fn fail(&mut self, check: &'static str, subject: &str) {
        self.state.observed.insert(check);
        if self.reported.insert((check, subject.to_owned())) {
            self.state.failures.push(if subject.is_empty() {
                check.to_owned()
            } else {
                format!("{check} — {subject}")
            });
        }
    }
    fn disconnect(&mut self) {
        self.state.connected = false;
        self.state.fms = None;
        self.state.observed.clear();
        self.state.utility_mode = None;
        self.state.utility_step = None;
        self.state.game_piece_prompt = None;
        self.last_enabled_at = None;
        self.ds_attached = None;
        self.links.clear();
        self.devices.clear();
        self.counters.clear();
        self.utility_modes.clear();
        self.utility_steps.clear();
        self.started = [false; 3];
        self.console_tail = Default::default();
    }
    fn set_utility_mode(&mut self, topic: &str, raw: &str) -> bool {
        let trimmed = raw.trim();
        let cleaned = if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("none")
            || trimmed.eq_ignore_ascii_case("false")
        {
            None
        } else {
            Some(trimmed.to_owned())
        };
        self.utility_modes.insert(topic.to_owned(), cleaned);
        self.recompute_utility_mode()
    }
    fn set_utility_step(&mut self, topic: &str, raw: &str) -> bool {
        let trimmed = raw.trim();
        let cleaned = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        self.utility_steps.insert(topic.to_owned(), cleaned);
        self.recompute_utility_step()
    }
    fn set_game_piece_prompt(&mut self, raw: &str) -> bool {
        let trimmed = raw.trim();
        let next = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        if self.state.game_piece_prompt != next {
            self.state.game_piece_prompt = next;
            true
        } else {
            false
        }
    }
    fn unannounce_utility_topic(&mut self, topic: &str) -> bool {
        let mut changed = false;
        if self.utility_modes.remove(topic).is_some() {
            changed |= self.recompute_utility_mode();
        }
        if self.utility_steps.remove(topic).is_some() {
            changed |= self.recompute_utility_step();
        }
        if topic == crate::nt::GAME_PIECE_PROMPT_FIELD && self.state.game_piece_prompt.is_some() {
            self.state.game_piece_prompt = None;
            changed = true;
        }
        changed
    }
    fn recompute_utility_mode(&mut self) -> bool {
        // Prefer direct NT4 `/PenguinQuality/UtilityMode` over AdvantageKit's mirrored copy
        // so clearing to `""` takes effect immediately without waiting one AKit loop.
        let next = self
            .utility_modes
            .get(crate::report::UTILITY_MODE_FIELD)
            .cloned()
            .unwrap_or_else(|| self.utility_modes.values().flatten().next().cloned());
        if self.state.utility_mode != next {
            self.state.utility_mode = next;
            true
        } else {
            false
        }
    }
    fn recompute_utility_step(&mut self) -> bool {
        let next = self
            .utility_steps
            .get("/PenguinQuality/Step")
            .cloned()
            .unwrap_or_else(|| self.utility_steps.values().flatten().next().cloned());
        if self.state.utility_step != next {
            self.state.utility_step = next;
            true
        } else {
            false
        }
    }
    fn clear(&mut self, now: Instant) {
        self.reported.clear();
        self.state.failures.clear();
        self.last_time = None;
        self.last_enabled_at = None;
        self.counters.clear();
        self.devices.clear();
        self.last_crash_at = None;
        self.state.observed.remove(MIXED);
        for link in self.links.values_mut() {
            if link.down.is_some() {
                link.down = Some(now);
            }
        }
    }
    fn enabled(&mut self, enabled: bool, now: Instant) {
        if enabled || self.enabled {
            self.last_enabled_at = Some(now);
        }
        self.enabled = enabled;
    }
    fn ds_attached(&mut self, attached: bool, now: Instant) {
        self.state.observed.insert(COMMS);
        let was_attached = self.ds_attached.replace(attached);
        if was_attached == Some(true) && !attached {
            let enabled_recently = self.enabled
                || self
                    .last_enabled_at
                    .is_some_and(|t| now.duration_since(t) <= Duration::from_millis(500));
            if enabled_recently {
                self.fail(COMMS, "");
            }
        }
    }
    fn build_date(&mut self, build: &str, now: Instant) {
        if build.is_empty() {
            return;
        }
        let changed = self
            .last_build
            .replace(build.to_owned())
            .is_some_and(|old| old != build);
        if changed && self.last_fms == Some(false) {
            self.clear(now);
        }
    }
    fn handle_restart(&mut self, now: Instant) {
        let pit_disabled = self.last_fms == Some(false) && !self.enabled;
        let recent_crash = self
            .last_crash_at
            .is_some_and(|t| now.duration_since(t) < Duration::from_secs(5));
        if pit_disabled && !recent_crash {
            self.clear(now);
        } else {
            self.fail(REBOOT, "");
            self.links.clear();
            self.counters.clear();
            self.devices.clear();
        }
    }
    fn fms(&mut self, attached: bool) {
        let previous = self.last_fms.replace(attached);
        if previous.is_some_and(|old| old != attached) || (previous.is_none() && attached) {
            self.reported.clear();
            self.state.failures.clear();
            self.devices.clear();
            self.last_crash_at = None;
            self.last_enabled_at = None;
            self.state.observed.remove(MIXED);
        }
        self.state.fms = Some(attached);
    }
    fn number(&mut self, name: &str, n: f64, now: Instant) {
        if name == "/AdvantageKit/Timestamp" {
            self.state.observed.insert(REBOOT);
            if self.last_time.replace(n).is_some_and(|old| n < old) {
                self.handle_restart(now);
                self.last_time = Some(n);
            }
            return;
        }
        let Some((_, field)) = name.rsplit_once("/SystemStats/") else {
            return;
        };
        let check = match field {
            "FaultCounts/Brownout" => BROWN,
            "FaultCounts/CANBusDown" | "CANBus/OffCount" => CAN,
            "CommsDisableCount" => COMMS,
            _ => return,
        };
        self.state.observed.insert(check);
        if self
            .counters
            .insert(name.to_owned(), n)
            .is_some_and(|old| n > old)
        {
            if check == BROWN {
                self.last_crash_at = Some(now);
            }
            self.fail(check, "");
        }
    }
    fn boolean(&mut self, name: &str, value: bool, now: Instant) {
        if name.ends_with("/SystemStats/BrownedOut") {
            self.state.observed.insert(BROWN);
            if value {
                self.last_crash_at = Some(now);
                self.fail(BROWN, "");
            }
        } else if name.ends_with("Connected") {
            let link = self.links.entry(name.to_owned()).or_insert(Link {
                answered: false,
                down: None,
            });
            if value {
                link.answered = true;
                link.down = None;
                self.state.observed.extend([NEVER, DROP]);
            } else {
                link.down.get_or_insert(now);
            }
        }
    }
    fn tick(&mut self, now: Instant) {
        let mut failed = Vec::new();
        for (name, link) in &self.links {
            let Some(since) = link.down else { continue };
            let (check, secs) = if link.answered { (DROP, 1) } else { (NEVER, 5) };
            if now.duration_since(since) >= Duration::from_secs(secs) {
                failed.push((check, name.trim_start_matches("/AdvantageKit/").to_string()));
            }
        }
        for (check, name) in failed {
            self.fail(check, &name);
        }
    }
    fn console(&mut self, text: &str, source: usize, now: Instant) {
        self.state.observed.insert(CRASH);
        self.console_tail[source].push_str(text);
        // Console chunks can split one line over several NT updates or TCP
        // frames. Bound an unterminated line so broken output can't grow forever.
        let pending = std::mem::take(&mut self.console_tail[source]);
        let end = pending.rfind('\n').map_or(0, |i| i + 1);
        if pending.len() - end < 64 * 1024 {
            self.console_tail[source].push_str(&pending[end..]);
        }
        for line in pending[..end].lines() {
            let lower = line.to_ascii_lowercase();
            if lower.contains("robot program starting")
                && std::mem::replace(&mut self.started[source], true)
            {
                self.handle_restart(now);
            }
            if [
                "exception in thread ",
                "unhandled exception",
                "uncaught exception",
                "robot program quit unexpectedly",
                "robot program has quit unexpectedly",
                "terminate called after throwing",
                "traceback (most recent call last)",
            ]
            .iter()
            .any(|s| lower.contains(s))
            {
                self.last_crash_at = Some(now);
                self.fail(CRASH, "");
            }
            if let Some(bus) = can_presence::bus_disconnected(line) {
                self.fail(DROP, &bus);
            }
            if let Some(r) = can_presence::classify_console_line(line) {
                let subject = r.device.label();
                let answered = self.devices.contains_key(&r.device);
                // A stale signal at startup can belong to a device that never
                // answered. Require observed presence before calling it a dropout.
                if r.problem == Problem::Stale && !answered {
                    continue;
                }
                let check = if answered { DROP } else { NEVER };
                if !self.reported.contains(&(NEVER, subject.clone())) {
                    self.fail(check, &subject);
                }
            }
        }
    }
    fn inventory(&mut self, devices: Vec<PhoenixDevice>) {
        let mut versions = HashMap::new();
        let mut seen = HashSet::new();
        self.state.observed.remove(MIXED);
        for d in devices {
            if d.kind == DeviceType::Other {
                continue;
            }
            let key = DeviceRef {
                kind: d.kind,
                bus: d.bus.unwrap_or_default(),
                id: d.id,
            };
            if !seen.insert(key.clone()) {
                continue;
            }
            self.devices.insert(key, 0);
            if let Some(v) = d.firmware {
                if let Some(first) = versions.get(&d.kind) {
                    self.state.observed.insert(MIXED);
                    if first != &v {
                        self.fail(MIXED, d.kind.key_name());
                    }
                } else {
                    versions.insert(d.kind, v);
                }
            }
        }
        // An empty/failed scan isn't evidence that the entire bus disappeared.
        if seen.is_empty() {
            self.devices.clear();
            return;
        }
        self.state.observed.insert(DROP);
        let mut missing = Vec::new();
        self.devices.retain(|key, misses| {
            if !seen.contains(key) {
                *misses += 1;
            }
            if *misses >= 2 {
                missing.push(key.label());
                false
            } else {
                true
            }
        });
        for label in missing {
            self.fail(DROP, &label);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn console_chunks_and_startup_staleness_do_not_create_false_dropouts() {
        let mut d = Detector::default();
        let now = Instant::now();
        d.console(
            "Error at talon fx 55 (\"rio\"): CAN frame not received/too-stale.\n",
            0,
            now,
        );
        assert!(d.state.failures.is_empty());
        d.console(
            "Error at talon fx 55 (\"rio\"): Device firmware could ",
            0,
            now,
        );
        assert!(d.state.failures.is_empty());
        d.console("not be retrieved.\n", 0, now);
        assert!(d.state.failures[0].starts_with(NEVER));
        d.console("Robot program starting\n", 0, now);
        d.console("Robot program starting\n", 1, now);
        assert_eq!(d.state.failures.len(), 1);
        d.console("Robot program starting\n", 0, now);
        assert_eq!(d.state.failures.len(), 2);
        d.fms(true);
        d.disconnect();
        assert_eq!(d.state.fms, None);
        d.console("Robot program starting\n", 0, now);
        assert!(d.state.failures.is_empty());
    }

    #[test]
    fn inventory_requires_two_missing_scans_and_compares_patch_versions() {
        let baseline = crate::phoenix::parse_devices(include_str!(
            "../../tests/fixtures/phoenix_getdevices_sim.json"
        ))
        .unwrap();
        let mut d = Detector::default();
        d.inventory(baseline.clone());
        assert!(d.state.failures.is_empty());
        assert!(d.state.observed.contains(MIXED));
        let mut missing = baseline.clone();
        missing.remove(0);
        d.inventory(missing.clone());
        assert!(d.state.failures.is_empty());
        d.inventory(missing);
        assert!(d.state.failures[0].starts_with(DROP));
        let mut mixed = baseline;
        mixed[0].firmware = Some("26.70.0.1".into());
        d.inventory(mixed);
        assert!(d.state.failures.iter().any(|f| f.starts_with(MIXED)));
    }

    #[test]
    fn baselines_debounce_recovery_and_run_latches() {
        let mut d = Detector::default();
        let now = Instant::now();
        d.fms(false);
        for value in [7., 7., 0.] {
            d.number("/SystemStats/FaultCounts/CANBusDown", value, now);
        }
        d.boolean("/Drive/Connected", false, now);
        d.tick(now + Duration::from_secs(4));
        assert!(d.state.failures.is_empty());
        d.tick(now + Duration::from_secs(5));
        d.number("/SystemStats/FaultCounts/CANBusDown", 1., now);
        d.number("/SystemStats/FaultCounts/CANBusDown", 2., now);
        assert_eq!(d.state.failures.len(), 2);
        d.boolean("/Drive/Connected", true, now);
        d.fms(true);
        d.boolean("/Drive/Connected", false, now);
        d.boolean("/Drive/Connected", true, now + Duration::from_millis(300));
        d.tick(now + Duration::from_secs(2));
        assert!(d.state.failures.is_empty());
        d.number("/AdvantageKit/Timestamp", 100., now);
        d.disconnect();
        d.number("/AdvantageKit/Timestamp", 1., now);
        assert_eq!(d.state.failures, [REBOOT]);
    }

    #[test]
    fn pit_disabled_restart_and_deploy_auto_clear_while_enabled_and_match_flag_reboot() {
        let mut d = Detector::default();
        let now = Instant::now();
        d.fms(false);
        d.enabled(false, now);
        d.build_date("2026-12-24 15:00:00", now);
        d.number("/AdvantageKit/Timestamp", 50., now);
        d.boolean("/Drive/Connected", false, now);
        d.tick(now + Duration::from_secs(5));
        assert_eq!(d.state.failures.len(), 1);

        // Disabled restart in the pit starts a fresh session without flagging REBOOT.
        d.disconnect();
        d.number("/AdvantageKit/Timestamp", 1., now + Duration::from_secs(8));
        assert!(d.state.failures.is_empty());

        // Enabled restart in the pit still flags REBOOT.
        d.enabled(true, now + Duration::from_secs(12));
        d.number(
            "/AdvantageKit/Timestamp",
            20.,
            now + Duration::from_secs(12),
        );
        d.disconnect();
        d.number("/AdvantageKit/Timestamp", 1., now + Duration::from_secs(15));
        assert_eq!(d.state.failures, [REBOOT]);

        // Manual clear wipes failures and re-baselines timers.
        d.clear(now + Duration::from_secs(16));
        assert!(d.state.failures.is_empty());

        // Immediate boot-loop after a crash stays visible until a new build is deployed.
        d.enabled(false, now + Duration::from_secs(20));
        d.number(
            "/AdvantageKit/Timestamp",
            10.,
            now + Duration::from_secs(20),
        );
        d.console(
            "Exception in thread \"main\" java.lang.NullPointerException\n",
            0,
            now + Duration::from_secs(21),
        );
        d.disconnect();
        d.number("/AdvantageKit/Timestamp", 1., now + Duration::from_secs(23));
        assert!(d.state.failures.iter().any(|f| f == CRASH));
        d.build_date("2026-12-24 15:05:00", now + Duration::from_secs(23));
        assert!(d.state.failures.is_empty());
    }

    #[test]
    fn systemcore_ds_detach_flags_comms_disable_only_when_enabled() {
        let mut d = Detector::default();
        let t0 = Instant::now();
        d.fms(false);
        d.enabled(false, t0);
        d.ds_attached(true, t0);
        assert!(d.state.observed.contains(COMMS));

        // Unplugging DS while disabled in the pit is not a comms disable.
        d.ds_attached(false, t0 + Duration::from_secs(1));
        assert!(d.state.failures.is_empty());

        // Disabling cleanly and then closing DS 1 s later is not a comms disable.
        d.ds_attached(true, t0 + Duration::from_secs(2));
        d.enabled(true, t0 + Duration::from_secs(3));
        d.enabled(false, t0 + Duration::from_secs(4));
        d.ds_attached(false, t0 + Duration::from_secs(5));
        assert!(d.state.failures.is_empty());

        // Losing DS right as Enabled drops (same 20 ms tick / ControlWord flip) fails COMMS.
        d.ds_attached(true, t0 + Duration::from_secs(6));
        d.enabled(true, t0 + Duration::from_secs(7));
        d.enabled(false, t0 + Duration::from_secs(8));
        d.ds_attached(
            false,
            t0 + Duration::from_secs(8) + Duration::from_millis(20),
        );
        assert_eq!(d.state.failures, [COMMS]);

        // Losing DS while still reported Enabled also fails COMMS.
        d.clear(t0 + Duration::from_secs(9));
        d.ds_attached(true, t0 + Duration::from_secs(9));
        d.enabled(true, t0 + Duration::from_secs(10));
        d.ds_attached(false, t0 + Duration::from_secs(11));
        assert_eq!(d.state.failures, [COMMS]);
    }

    #[test]
    fn utility_mode_prefers_direct_nt_topic_and_clears_on_disconnect() {
        let mut d = Detector::default();
        assert!(d.set_utility_mode(
            "/AdvantageKit/RealOutputs/PenguinQuality/UtilityMode",
            "SelfTestFriction",
        ));
        assert_eq!(d.state.utility_mode.as_deref(), Some("SelfTestFriction"));
        assert!(!d.set_utility_mode("/PenguinQuality/UtilityMode", "SelfTestFriction"));
        assert!(d.set_utility_step("/PenguinQuality/Step", "Elevator"));
        assert_eq!(d.state.utility_step.as_deref(), Some("Elevator"));
        // Direct NT4 clearing to "" immediately wins over lagging AKit output.
        assert!(d.set_utility_mode("/PenguinQuality/UtilityMode", ""));
        assert_eq!(d.state.utility_mode, None);
        assert!(d.set_game_piece_prompt("Load a Coral"));
        assert_eq!(d.state.game_piece_prompt.as_deref(), Some("Load a Coral"));
        d.disconnect();
        assert_eq!(d.state.utility_mode, None);
        assert_eq!(d.state.utility_step, None);
        assert_eq!(d.state.game_piece_prompt, None);
    }
}
