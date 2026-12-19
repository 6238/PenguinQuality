//! Which CAN devices the robot code talks to that don't answer, from Phoenix's own errors.
//!
//! Phoenix 6 reports a device that doesn't answer through the Driver Station error path, and
//! names it by type, ID, and bus: `talon fx 55 ("rio")` on roboRIO, `Talon FX 2 ("can_s0")`
//! on SystemCore, sometimes followed by what failed (`Status Signal Position`). The same text
//! reaches the console (`Error at <location>: <details>`) and the Driver Station log
//! (`DsError.location` / `details`).
//!
//! This is the *code* side: devices the code built or read. Shared by Live Watch (console
//! lines) and Postmatch (Driver Station log). The *heard* side (hoot logs, the Phoenix
//! Diagnostic Server) is a separate list; [`Unanswered`] is keyed the same way
//! ([`DeviceRef`]) so the two can be compared.

use std::collections::BTreeMap;

use crate::phoenix;
use crate::wiring::DeviceType;

/// One CTRE device, as code and logs name it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DeviceRef {
    /// Phoenix's bus name: `rio`, `canivore`, `can_s0`. Empty is the default bus.
    pub bus: String,
    pub kind: DeviceType,
    pub id: u32,
}

impl DeviceRef {
    /// `TalonFX-55`, the device's key in hoot logs and on the Wiring Map.
    pub fn key(&self) -> String {
        format!("{}-{}", self.kind.key_name(), self.id)
    }

    /// `TalonFX 55 on rio`.
    pub fn label(&self) -> String {
        let bus = if self.bus.is_empty() {
            "the default bus"
        } else {
            &self.bus
        };
        format!("{} {} on {bus}", self.kind.key_name(), self.id)
    }
}

/// What Phoenix said about a device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Problem {
    /// -10021 `Device firmware could not be retrieved`: it never answered at all.
    NeverAnswered,
    /// -1001 `Could not transmit CAN Frame`: a config or request couldn't go out (usually at
    /// boot, for a device or bus that isn't there).
    TransmitFailed,
    /// -1003 `CAN frame not received/too-stale`: a signal stopped arriving.
    Stale,
}

impl Problem {
    /// Phoenix error code for this problem.
    pub fn code(self) -> i32 {
        match self {
            Problem::NeverAnswered => -10021,
            Problem::TransmitFailed => -1001,
            Problem::Stale => -1003,
        }
    }

    pub fn from_code(code: i32) -> Option<Self> {
        match code {
            -10021 => Some(Problem::NeverAnswered),
            -1001 => Some(Problem::TransmitFailed),
            -1003 => Some(Problem::Stale),
            _ => None,
        }
    }

    /// From Phoenix's message text, for sources that don't carry the code (the console).
    pub fn from_details(details: &str) -> Option<Self> {
        let d = details.to_ascii_lowercase();
        if d.contains("firmware could not be retrieved") {
            Some(Problem::NeverAnswered)
        } else if d.contains("could not transmit can frame") {
            Some(Problem::TransmitFailed)
        } else if d.contains("can frame not received") || d.contains("too-stale") {
            Some(Problem::Stale)
        } else {
            None
        }
    }
}

/// One Phoenix error about one device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhoenixReport {
    pub device: DeviceRef,
    pub problem: Problem,
}

/// `talon fx 55 ("rio")`, `Talon FX 2 ("can_s0") Status Signal Position`,
/// `cancoder 23 ("")`, `Pigeon 2 1 ("canivore") Apply Configs`.
pub fn parse_location(location: &str) -> Option<DeviceRef> {
    let open = location.find("(\"")?;
    let close = open + 2 + location[open + 2..].find("\")")?;
    let bus = location[open + 2..close].to_string();
    let head = location[..open].trim_end();
    let (model, id) = head.rsplit_once(' ')?;
    let id: u32 = id.parse().ok()?;
    let kind = phoenix::device_type(model);
    if kind == DeviceType::Other {
        return None;
    }
    Some(DeviceRef { bus, kind, id })
}

/// A Phoenix error from its location and details (the code wins when there is one).
pub fn classify(code: Option<i32>, location: &str, details: &str) -> Option<PhoenixReport> {
    let problem = code
        .and_then(Problem::from_code)
        .or_else(|| Problem::from_details(details))?;
    Some(PhoenixReport {
        device: parse_location(location)?,
        problem,
    })
}

/// One console line, `Error at <location>: <details>`. Warnings (`Warning at`) aren't
/// failures (Phoenix warns `CAN message is stale` before it errors).
pub fn classify_console_line(line: &str) -> Option<PhoenixReport> {
    let rest = line.trim_start().strip_prefix("Error at ")?;
    // The location holds `("bus")`, so split on the `: ` after it.
    let close = rest.find("\")")? + 2;
    let (location, tail) = rest.split_at(close);
    let tail = tail.trim_start();
    let details = match tail.find(": ") {
        Some(i) => &tail[i + 2..],
        None => tail.trim_start_matches(':'),
    };
    classify(None, location, details.trim())
}

/// A device the code uses that isn't answering, and the worst thing Phoenix said about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unanswered {
    pub device: DeviceRef,
    pub problem: Problem,
    pub count: usize,
}

/// Fold reports into one entry per device, keeping the most serious problem
/// (never answered > transmit failed > stale). Sorted by bus, type, ID.
pub fn unanswered(reports: impl IntoIterator<Item = PhoenixReport>) -> Vec<Unanswered> {
    let mut by: BTreeMap<DeviceRef, Unanswered> = BTreeMap::new();
    for r in reports {
        by.entry(r.device.clone())
            .and_modify(|u| {
                u.problem = u.problem.min(r.problem);
                u.count += 1;
            })
            .or_insert(Unanswered {
                device: r.device,
                problem: r.problem,
                count: 1,
            });
    }
    by.into_values().collect()
}

/// `[phoenix] CAN bus Disconnected: canivore` → `canivore`.
pub fn bus_disconnected(line: &str) -> Option<String> {
    let i = line.find("CAN bus Disconnected:")?;
    let bus = line[i + "CAN bus Disconnected:".len()..].trim();
    let bus = bus.split_whitespace().next().unwrap_or("");
    Some(bus.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_roborio_and_systemcore_locations() {
        let d = parse_location("talon fx 55 (\"rio\")").unwrap();
        assert_eq!(
            (d.bus.as_str(), d.kind, d.id),
            ("rio", DeviceType::Talonfx, 55)
        );
        let d = parse_location("Talon FX 59 (\"can_s1\") Status Signal SupplyCurrent").unwrap();
        assert_eq!((d.bus.as_str(), d.id), ("can_s1", 59));
        let d = parse_location("Pigeon 2 1 (\"canivore\") Apply Configs").unwrap();
        assert_eq!((d.kind, d.id), (DeviceType::Pigeon2, 1));
        let d = parse_location("cancoder 23 (\"\")").unwrap();
        assert_eq!(d.bus, "");
        assert_eq!(d.label(), "CANcoder 23 on the default bus");
        assert!(parse_location("org.wpilib.Foo.bar(Foo.java:20)").is_none());
        assert!(parse_location("Talon FX 2").is_none());
    }

    #[test]
    fn console_errors_classify_and_warnings_dont() {
        let r = classify_console_line(
            "Error at talon fx 55 (\"rio\"): Device firmware could not be retrieved. Check that the device ID is correct.",
        )
        .unwrap();
        assert_eq!(r.problem, Problem::NeverAnswered);
        assert_eq!(r.device.key(), "TalonFX-55");
        let r = classify_console_line(
            "Error at Talon FX 3 (\"canivore\") Apply Configs: Talon FX 3 (\"canivore\") Apply Configs: Could not transmit CAN Frame.",
        )
        .unwrap();
        assert_eq!(r.problem, Problem::TransmitFailed);
        assert!(classify_console_line(
            "Warning at talon fx 59 (\"rio\"): CAN message is stale, data is valid but old."
        )
        .is_none());
        assert!(classify_console_line(
            "Error at org.wpilib.driverstation.DriverStationErrors.reportError(DriverStationErrors.java:20): Could not find any PhotonVision"
        )
        .is_none());
    }

    #[test]
    fn ds_log_codes_win_over_text() {
        let r = classify(
            Some(-1003),
            "Talon FX 59 (\"can_s1\") Status Signal Position",
            "",
        )
        .unwrap();
        assert_eq!(r.problem, Problem::Stale);
        assert!(classify(Some(1000), "talon fx 59 (\"rio\")", "CAN message is stale").is_none());
    }

    #[test]
    fn folds_per_device_keeping_the_worst() {
        let dev = |id| DeviceRef {
            bus: "rio".into(),
            kind: DeviceType::Talonfx,
            id,
        };
        let out = unanswered([
            PhoenixReport {
                device: dev(59),
                problem: Problem::Stale,
            },
            PhoenixReport {
                device: dev(55),
                problem: Problem::Stale,
            },
            PhoenixReport {
                device: dev(55),
                problem: Problem::NeverAnswered,
            },
        ]);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].device.id, 55);
        assert_eq!(out[0].problem, Problem::NeverAnswered);
        assert_eq!(out[0].count, 2);
        assert_eq!(out[1].problem, Problem::Stale);
    }

    #[test]
    fn bus_disconnected_names_the_bus() {
        assert_eq!(
            bus_disconnected("[phoenix] CAN bus Disconnected: canivore").as_deref(),
            Some("canivore")
        );
        assert_eq!(bus_disconnected("all good"), None);
    }
}
