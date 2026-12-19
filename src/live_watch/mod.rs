//! Read-only live checks. No dependency on Sync, the UI, a registry or a Names File.
mod sources;
pub use sources::watch;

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
}

#[derive(Default)]
struct Detector {
    state: Snapshot,
    last_fms: Option<bool>,
    reported: HashSet<(&'static str, String)>,
    counters: HashMap<String, f64>,
    links: HashMap<String, Link>,
    last_time: Option<f64>,
    started: [bool; 3],
    console_tail: [String; 3],
    devices: HashMap<DeviceRef, u8>,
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
        self.links.clear();
        self.devices.clear();
        self.counters.clear();
        self.started = [false; 3];
        self.console_tail = Default::default();
    }
    fn fms(&mut self, attached: bool) {
        let previous = self.last_fms.replace(attached);
        if previous.is_some_and(|old| old != attached) || (previous.is_none() && attached) {
            self.reported.clear();
            self.state.failures.clear();
            self.devices.clear();
            self.state.observed.remove(MIXED);
        }
        self.state.fms = Some(attached);
    }
    fn number(&mut self, name: &str, n: f64) {
        if name == "/AdvantageKit/Timestamp" {
            self.state.observed.insert(REBOOT);
            if self.last_time.replace(n).is_some_and(|old| n < old) {
                self.fail(REBOOT, "");
                self.links.clear();
                self.counters.clear();
                self.devices.clear();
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
            self.fail(check, "");
        }
    }
    fn boolean(&mut self, name: &str, value: bool, now: Instant) {
        if name.ends_with("/SystemStats/BrownedOut") {
            self.state.observed.insert(BROWN);
            if value {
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
    fn console(&mut self, text: &str, source: usize) {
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
                self.fail(REBOOT, "");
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
        d.console(
            "Error at talon fx 55 (\"rio\"): CAN frame not received/too-stale.\n",
            0,
        );
        assert!(d.state.failures.is_empty());
        d.console("Error at talon fx 55 (\"rio\"): Device firmware could ", 0);
        assert!(d.state.failures.is_empty());
        d.console("not be retrieved.\n", 0);
        assert!(d.state.failures[0].starts_with(NEVER));
        d.console("Robot program starting\n", 0);
        d.console("Robot program starting\n", 1);
        assert_eq!(d.state.failures.len(), 1);
        d.console("Robot program starting\n", 0);
        assert_eq!(d.state.failures.len(), 2);
        d.fms(true);
        d.disconnect();
        assert_eq!(d.state.fms, None);
        d.console("Robot program starting\n", 0);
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
            d.number("/SystemStats/FaultCounts/CANBusDown", value);
        }
        d.boolean("/Drive/Connected", false, now);
        d.tick(now + Duration::from_secs(4));
        assert!(d.state.failures.is_empty());
        d.tick(now + Duration::from_secs(5));
        d.number("/SystemStats/FaultCounts/CANBusDown", 1.);
        d.number("/SystemStats/FaultCounts/CANBusDown", 2.);
        assert_eq!(d.state.failures.len(), 2);
        d.boolean("/Drive/Connected", true, now);
        d.fms(true);
        d.boolean("/Drive/Connected", false, now);
        d.boolean("/Drive/Connected", true, now + Duration::from_millis(300));
        d.tick(now + Duration::from_secs(2));
        assert!(d.state.failures.is_empty());
        d.number("/AdvantageKit/Timestamp", 100.);
        d.disconnect();
        d.number("/AdvantageKit/Timestamp", 1.);
        assert_eq!(d.state.failures, [REBOOT]);
    }
}
