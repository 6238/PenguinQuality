//! CAN IDs: the devices the code controls against the devices that answer.
//!
//! - **Controlled**: devices the robot code addresses. With no robot change, the Phoenix 6
//!   errors in the Driver Station log name them by type, ID, and bus (`talon fx 55 ("rio")`).
//!   They only list devices that misbehaved at some point, so a device absent here may still
//!   be controlled.
//! - **Expected**: the Names File, when there is one.
//! - **Heard**: devices with status signals in the hoot logs, per bus.
//!
//! [`compare`] is pure, with no file I/O, so the live view can feed it the Diagnostic
//! Server's device list instead of hoot logs. Every finding is a Failure; there is no
//! softer tier.
//!
//! Division of labor with the `wiring` Rule: a Names File device that is simply missing,
//! with nothing to pair it with, is a wiring problem and the Wiring Map reports it. This
//! check reports what the Wiring Map can't: the code driving an ID nothing answers at, a
//! device answering at the wrong ID or on the wrong bus, and duplicate IDs.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::wiring::{BusKind, DeviceType, HootScan, Layout};

/// One CAN address. `bus` is already resolved to a common name (see [`resolve_bus`]).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct CanAddr {
    pub bus: String,
    pub kind: DeviceType,
    pub id: u32,
}

impl CanAddr {
    pub fn new(bus: &str, kind: DeviceType, id: u32) -> Self {
        Self {
            bus: bus.to_string(),
            kind,
            id,
        }
    }
}

/// One Names File device with a CAN address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Named {
    pub addr: CanAddr,
    pub name: String,
}

/// What answered. A bus present in `buses` has data (its devices may be none); a bus absent
/// has no data at all.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Heard {
    pub buses: BTreeMap<String, BTreeSet<(DeviceType, u32)>>,
}

impl Heard {
    pub fn has_bus(&self, bus: &str) -> bool {
        self.buses.contains_key(bus)
    }

    pub fn has(&self, bus: &str, kind: DeviceType, id: u32) -> bool {
        self.buses
            .get(bus)
            .is_some_and(|set| set.contains(&(kind, id)))
    }

    pub fn add_bus(&mut self, bus: &str) -> &mut BTreeSet<(DeviceType, u32)> {
        self.buses.entry(bus.to_string()).or_default()
    }

    pub fn is_empty(&self) -> bool {
        self.buses.is_empty()
    }

    pub fn device_count(&self) -> usize {
        self.buses.values().map(BTreeSet::len).sum()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FindingKind {
    /// Controlled or expected IDs silent while unexpected devices of the same type answer
    /// on that bus: replacements that were never re-flashed.
    Reflash {
        bus: String,
        device: DeviceType,
        /// IDs that answered and nothing expects.
        from: Vec<u32>,
        /// IDs that never answered.
        to: Vec<u32>,
        /// A Names File says the `from` devices are unexpected. Without one they are only the
        /// same-type devices heard on that bus.
        sure: bool,
    },
    /// Expected on one bus, answers on another.
    WrongBus {
        device: DeviceType,
        id: u32,
        expected_bus: String,
        heard_bus: String,
        /// The code drives the wrong bus (the Names File and the robot agree).
        code_wrong: bool,
    },
    /// The code drives an ID nothing answers at, and nothing explains it.
    Silent { addr: CanAddr },
    /// The code drives devices on a bus where nothing answered at all.
    BusSilent { bus: String, devices: Vec<CanAddr> },
    /// The code drives devices on a bus no hoot log covers.
    NoData { bus: String, devices: Vec<CanAddr> },
    /// Two devices share one type, ID, and bus.
    DuplicateId { addr: CanAddr, names: Vec<String> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub kind: FindingKind,
    /// What happened and the fix, in pit-crew words.
    pub text: String,
}

#[derive(Debug, Default, Clone)]
struct Expect {
    name: Option<String>,
    by_code: bool,
    by_names: bool,
}

/// Compare what the code controls, what the Names File expects, and what answered.
pub fn compare(
    controlled: &BTreeSet<CanAddr>,
    heard: &Heard,
    names: Option<&[Named]>,
) -> Vec<Finding> {
    let mut findings = Vec::new();
    let mut expected: BTreeMap<CanAddr, Expect> = BTreeMap::new();
    for addr in controlled {
        expected.entry(addr.clone()).or_default().by_code = true;
    }
    let names = names.unwrap_or(&[]);
    let mut by_addr: BTreeMap<&CanAddr, Vec<&str>> = BTreeMap::new();
    for n in names {
        by_addr.entry(&n.addr).or_default().push(&n.name);
        let e = expected.entry(n.addr.clone()).or_default();
        e.by_names = true;
        e.name.get_or_insert_with(|| n.name.clone());
    }
    for (addr, list) in &by_addr {
        if list.len() > 1 {
            findings.push(Finding {
                text: format!(
                    "The Names File gives {} on {} to {}. A CAN ID must be unique for its type on \
                     one bus: fix the Names File, or if the devices really share it, re-flash one \
                     of them in Phoenix Tuner X.",
                    addr_label(addr.kind, addr.id),
                    addr.bus,
                    join_and(list)
                ),
                kind: FindingKind::DuplicateId {
                    addr: (*addr).clone(),
                    names: list.iter().map(|s| s.to_string()).collect(),
                },
            });
        }
    }

    let label = |addr: &CanAddr| -> String {
        let base = addr_label(addr.kind, addr.id);
        match expected.get(addr).and_then(|e| e.name.as_deref()) {
            Some(name) => format!("{base} ({name})"),
            None => base,
        }
    };

    // Expected devices on buses that have data, that never answered.
    let mut silent: Vec<CanAddr> = expected
        .keys()
        .filter(|a| heard.has_bus(&a.bus) && !heard.has(&a.bus, a.kind, a.id))
        .cloned()
        .collect();
    // Devices that answered where nothing expects them.
    let mut unexpected: BTreeSet<CanAddr> = BTreeSet::new();
    for (bus, set) in &heard.buses {
        for &(kind, id) in set {
            let addr = CanAddr::new(bus, kind, id);
            if !expected.contains_key(&addr) {
                unexpected.insert(addr);
            }
        }
    }

    // The code drives devices on a bus with no data at all.
    let mut no_data: BTreeMap<String, Vec<CanAddr>> = BTreeMap::new();
    for (addr, e) in &expected {
        if e.by_code && !heard.has_bus(&addr.bus) {
            no_data
                .entry(addr.bus.clone())
                .or_default()
                .push(addr.clone());
        }
    }
    for (bus, devices) in no_data {
        findings.push(Finding {
            text: format!(
                "The code drives {} on bus '{bus}', but no hoot log covers that bus, so nothing \
                 says whether they answered. Check the bus name in the code, and that Sync \
                 copied that bus's hoot log.",
                join_and(&devices.iter().map(&label).collect::<Vec<_>>())
            ),
            kind: FindingKind::NoData { bus, devices },
        });
    }

    // Wrong bus: answers on another bus where it isn't expected, or the code drives a bus the
    // Names File and the robot disagree with.
    let mut explained: BTreeSet<CanAddr> = BTreeSet::new();
    for addr in &silent {
        let e = &expected[addr];
        let elsewhere = unexpected
            .iter()
            .find(|u| u.bus != addr.bus && u.kind == addr.kind && u.id == addr.id)
            .cloned();
        let (heard_bus, code_wrong) = if let Some(u) = elsewhere {
            unexpected.remove(&u);
            (u.bus, false)
        } else if e.by_code && !e.by_names {
            let named_on = names.iter().find(|n| {
                n.addr.kind == addr.kind
                    && n.addr.id == addr.id
                    && n.addr.bus != addr.bus
                    && heard.has(&n.addr.bus, n.addr.kind, n.addr.id)
            });
            match named_on {
                Some(n) => (n.addr.bus.clone(), true),
                None => continue,
            }
        } else {
            continue;
        };
        explained.insert(addr.clone());
        let device = label(addr);
        let text = if code_wrong {
            format!(
                "The code drives {device} on {}, but the Names File and the robot have it on \
                 {heard_bus}. Fix the CAN bus for this device in the code.",
                addr.bus
            )
        } else {
            let who = if e.by_code {
                "the code drives it"
            } else {
                "the Names File puts it"
            };
            let fix_in = if e.by_code {
                "the code"
            } else {
                "the Names File"
            };
            format!(
                "{device} answers on {heard_bus}, but {who} on {}. Move its CAN wire to {}, or \
                 fix the bus in {fix_in}.",
                addr.bus, addr.bus
            )
        };
        findings.push(Finding {
            kind: FindingKind::WrongBus {
                device: addr.kind,
                id: addr.id,
                expected_bus: addr.bus.clone(),
                heard_bus,
                code_wrong,
            },
            text,
        });
    }
    silent.retain(|a| !explained.contains(a));

    // Likely un-flashed replacements: silent and unexpected of the same type on one bus.
    let mut groups: BTreeMap<(String, DeviceType), (Vec<CanAddr>, Vec<u32>)> = BTreeMap::new();
    for a in &silent {
        groups
            .entry((a.bus.clone(), a.kind))
            .or_default()
            .0
            .push(a.clone());
    }
    for u in &unexpected {
        if let Some(g) = groups.get_mut(&(u.bus.clone(), u.kind)) {
            g.1.push(u.id);
        }
    }
    // Without a Names File, nothing says which heard devices are spare: the Driver Station
    // only names devices that misbehaved. The pairing is then a lead, not a finding of fact.

    for ((bus, kind), (missing, from)) in groups {
        if from.is_empty() {
            continue;
        }
        let sure = names
            .iter()
            .any(|n| n.addr.bus == bus && n.addr.kind == kind);
        let type_name = kind.key_name();
        let missing_labels: Vec<String> = missing.iter().map(&label).collect();
        let ids = |v: &[u32]| v.iter().map(u32::to_string).collect::<Vec<_>>();
        let to_ids = join_and(&ids(&missing.iter().map(|a| a.id).collect::<Vec<_>>()));
        let text = if sure && missing.len() == 1 && from.len() == 1 {
            format!(
                "{} never answered on {bus}, but an unexpected {type_name} {} did. Likely a replacement that was never re-flashed: in Phoenix Tuner X, change {type_name} {} on {bus} to ID {}.",
                missing_labels[0], from[0], from[0], missing[0].id
            )
        } else if sure {
            format!(
                "{} never answered on {bus}, but unexpected {type_name} {} did. Likely replacements that were never re-flashed: in Phoenix Tuner X, find which is which and change them to ID {to_ids}.",
                join_and(&missing_labels),
                join_or(&ids(&from))
            )
        } else {
            format!(
                "{} never answered on {bus}. {type_name} {} answer there; one that the code doesn't use is likely a replacement that was never re-flashed: in Phoenix Tuner X, change it to ID {to_ids}. If the code uses them all, check the missing device's wiring and power.",
                join_and(&missing_labels),
                join_and(&ids(&from))
            )
        };
        for a in &missing {
            explained.insert(a.clone());
        }
        findings.push(Finding {
            kind: FindingKind::Reflash {
                bus,
                device: kind,
                from,
                to: missing.iter().map(|a| a.id).collect(),
                sure,
            },
            text,
        });
    }
    silent.retain(|a| !explained.contains(a));

    // What's left that the code drives: a dead bus, or one silent ID.
    let mut by_bus: BTreeMap<String, Vec<CanAddr>> = BTreeMap::new();
    for a in silent.into_iter().filter(|a| expected[a].by_code) {
        by_bus.entry(a.bus.clone()).or_default().push(a);
    }
    for (bus, devices) in by_bus {
        let bus_empty = heard.buses.get(&bus).is_none_or(BTreeSet::is_empty);
        if bus_empty {
            findings.push(Finding {
                text: format!(
                    "Nothing answered on {bus}, but the code drives {} there. Check the bus: its \
                     link to the controller, its power, and its terminator.",
                    join_and(&devices.iter().map(&label).collect::<Vec<_>>())
                ),
                kind: FindingKind::BusSilent { bus, devices },
            });
            continue;
        }
        for addr in devices {
            findings.push(Finding {
                text: format!(
                    "The code drives {} on {bus}, but nothing answered at that ID, and no \
                     unexpected {} answered there either. Check its ID in Phoenix Tuner X, then \
                     its CAN wiring and power.",
                    label(&addr),
                    addr.kind.key_name()
                ),
                kind: FindingKind::Silent { addr },
            });
        }
    }
    findings
}

fn addr_label(kind: DeviceType, id: u32) -> String {
    format!("{} {id}", kind.key_name())
}

fn join_with(items: &[impl AsRef<str>], word: &str) -> String {
    let items: Vec<&str> = items.iter().map(AsRef::as_ref).collect();
    match items.len() {
        0 => String::new(),
        1 => items[0].to_string(),
        2 => format!("{} {word} {}", items[0], items[1]),
        n => format!("{}, {word} {}", items[..n - 1].join(", "), items[n - 1]),
    }
}

fn join_and(items: &[impl AsRef<str>]) -> String {
    join_with(items, "and")
}

fn join_or(items: &[impl AsRef<str>]) -> String {
    join_with(items, "or")
}

// ---------------------------------------------------------------------------
// Inputs, still pure: parsing and naming
// ---------------------------------------------------------------------------

/// The device a Phoenix 6 error names in its location, as (type, ID, raw bus name):
/// `talon fx 55 ("rio")`, `Talon FX 2 ("can_s0")`, `cancoder 23 ("") Status Signal ...`.
pub fn parse_location(location: &str) -> Option<(DeviceType, u32, String)> {
    let open = location.find(" (\"")?;
    let head = location[..open].trim();
    let rest = &location[open + 3..];
    let bus = &rest[..rest.find("\")")?];
    let (kind, id) = head.rsplit_once(' ')?;
    let id: u32 = id.parse().ok()?;
    let kind = DeviceType::from_phoenix_name(kind)?;
    Some((kind, id, bus.to_string()))
}

/// A CANivore named by serial number (32 hex digits) rather than by name.
fn is_serial(s: &str) -> bool {
    s.len() == 32 && s.chars().all(|c| c.is_ascii_hexdigit())
}

/// The common name for a bus that a hoot log, a Phoenix error, or the Diagnostic Server
/// gives as `raw`. `known` are the buses this robot has, as (name, kind): the Names File's,
/// or else the ones the hoot logs heard.
///
/// - a known name (any case) is itself
/// - `""`, `rio`, or a roboRIO banner is the robot's roboRIO bus
/// - `*` or a CANivore serial number is the robot's only CANivore
pub fn resolve_bus(raw: &str, known: &[(String, BusKind)]) -> String {
    let t = raw.trim();
    if let Some((name, _)) = known.iter().find(|(n, _)| n.eq_ignore_ascii_case(t)) {
        return name.clone();
    }
    let lower = t.to_ascii_lowercase();
    let only = |kind: BusKind| -> Option<String> {
        let mut it = known.iter().filter(|(_, k)| *k == kind);
        match (it.next(), it.next()) {
            (Some((n, _)), None) => Some(n.clone()),
            _ => None,
        }
    };
    if lower.is_empty() || lower == "rio" || lower.contains("roborio") {
        return only(BusKind::Rio).unwrap_or_else(|| "rio".into());
    }
    if lower == "*" || is_serial(t) {
        if let Some(n) = only(BusKind::Canivore) {
            return n;
        }
    }
    lower
}

/// The devices Phoenix errors name, with buses resolved. Repeats collapse.
pub fn controlled_from_locations<'a>(
    locations: impl IntoIterator<Item = &'a str>,
    known: &[(String, BusKind)],
) -> BTreeSet<CanAddr> {
    locations
        .into_iter()
        .filter_map(parse_location)
        .map(|(kind, id, bus)| CanAddr::new(&resolve_bus(&bus, known), kind, id))
        .collect()
}

/// Owlet --scan lists status signals as Device-ID/Signal (C19) or
/// Phoenix6/bus/Device-ID/Signal (C21). Ignore metadata and bus-level signals.
pub fn add_signals(
    heard: &mut Heard,
    scan: &HootScan,
    signals: &str,
    layout: Option<&Layout>,
) -> Result<(), String> {
    let known: Vec<_> = layout
        .into_iter()
        .flat_map(|l| &l.buses)
        .map(|b| (b.name.clone(), b.kind))
        .collect();
    let mut matches = layout
        .into_iter()
        .flat_map(|l| &l.buses)
        .filter(|b| crate::wiring::hoot_matches(b, scan));
    let default_bus = match (matches.next(), matches.next()) {
        (Some(bus), None) => bus.name.clone(),
        _ => resolve_bus(&scan.bus, &known),
    };
    let mut any = false;
    for line in signals.lines() {
        let Some((path, _)) = line.split_once(':') else {
            continue;
        };
        let path = path.trim().trim_start_matches('/');
        let path = path.strip_prefix("Phoenix6/").unwrap_or(path);
        let Some((first, rest)) = path.split_once('/') else {
            continue;
        };
        let (bus, key) = if crate::wiring::parse_device_key(first).is_some() {
            (default_bus.clone(), first)
        } else if let Some((device, _)) = rest.split_once('/') {
            (resolve_bus(first, &known), device)
        } else {
            if rest == "CANBusIsUp" {
                heard.add_bus(&resolve_bus(first, &known));
            }
            continue;
        };
        if let Some(pair) = crate::wiring::parse_device_key(key) {
            heard.add_bus(&bus).insert(pair);
            any = true;
        }
    }
    if !any {
        return Err(format!("{} has no Phoenix device signals", scan.file));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use DeviceType::*;

    fn a(bus: &str, kind: DeviceType, id: u32) -> CanAddr {
        CanAddr::new(bus, kind, id)
    }

    fn named(bus: &str, kind: DeviceType, id: u32, name: &str) -> Named {
        Named {
            addr: a(bus, kind, id),
            name: name.into(),
        }
    }

    fn heard(list: &[(&str, &[(DeviceType, u32)])]) -> Heard {
        let mut h = Heard::default();
        for (bus, devices) in list {
            let set = h.add_bus(bus);
            set.extend(devices.iter().copied());
        }
        h
    }

    /// Houston, 2026-04-29 to 05-01: the intake follower (TalonFX 55 on rio) was replaced
    /// with a Kraken still at ID 39. The Flywheel is TalonFX 39 on the CANivore.
    fn houston_names() -> Vec<Named> {
        vec![
            named("canivore", Talonfx, 11, "FL drive"),
            named("canivore", Talonfx, 39, "Flywheel"),
            named("canivore", Talonfx, 40, "Flywheel 2"),
            named("rio", Talonfx, 59, "Intake roller"),
            named("rio", Talonfx, 55, "Intake roller follower"),
        ]
    }

    fn houston_heard() -> Heard {
        heard(&[
            ("canivore", &[(Talonfx, 11), (Talonfx, 39), (Talonfx, 40)]),
            ("rio", &[(Talonfx, 39), (Talonfx, 59)]),
        ])
    }

    #[test]
    fn houston_is_a_reflash_from_the_names_file_alone() {
        let names = houston_names();
        let f = compare(&BTreeSet::new(), &houston_heard(), Some(&names));
        assert_eq!(f.len(), 1, "{f:#?}");
        assert_eq!(
            f[0].kind,
            FindingKind::Reflash {
                bus: "rio".into(),
                device: Talonfx,
                from: vec![39],
                to: vec![55],
                sure: true,
            }
        );
        assert!(f[0]
            .text
            .contains("TalonFX 55 (Intake roller follower) never answered on rio"));
        assert!(f[0]
            .text
            .contains("in Phoenix Tuner X, change TalonFX 39 on rio to ID 55"));
    }

    #[test]
    fn houston_is_a_reflash_from_the_driver_station_alone() {
        let controlled = controlled_from_locations(
            [
                "talon fx 55 (\"rio\")",
                "talon fx 55 (\"rio\") Status Signal Position",
            ],
            &[
                ("rio".into(), BusKind::Rio),
                ("canivore".into(), BusKind::Canivore),
            ],
        );
        let f = compare(&controlled, &houston_heard(), None);
        assert_eq!(f.len(), 1, "{f:#?}");
        // Without the Names File, the healthy roller (59) can't be told from the spare (39).
        assert!(
            matches!(&f[0].kind, FindingKind::Reflash { from, to, sure: false, .. } if from == &vec![39, 59] && to == &vec![55])
        );
        assert!(f[0].text.starts_with("TalonFX 55 never answered on rio"));
        assert!(f[0].text.contains("in Phoenix Tuner X, change it to ID 55"));
    }

    #[test]
    fn a_healthy_robot_has_no_findings() {
        let names = houston_names();
        let ok = heard(&[
            ("canivore", &[(Talonfx, 11), (Talonfx, 39), (Talonfx, 40)]),
            ("rio", &[(Talonfx, 55), (Talonfx, 59)]),
        ]);
        let controlled: BTreeSet<CanAddr> = [a("rio", Talonfx, 55)].into();
        assert!(compare(&controlled, &ok, Some(&names)).is_empty());
    }

    #[test]
    fn a_names_file_device_simply_missing_is_left_to_wiring() {
        let names = houston_names();
        let h = heard(&[
            ("canivore", &[(Talonfx, 11), (Talonfx, 39), (Talonfx, 40)]),
            ("rio", &[(Talonfx, 59)]),
        ]);
        assert!(compare(&BTreeSet::new(), &h, Some(&names)).is_empty());
    }

    #[test]
    fn code_driving_a_silent_id_fails_and_names_the_fix() {
        let h = heard(&[("rio", &[(Cancoder, 59)])]);
        let controlled: BTreeSet<CanAddr> = [a("rio", Talonfx, 55)].into();
        let f = compare(&controlled, &h, None);
        assert_eq!(f.len(), 1);
        assert_eq!(
            f[0].kind,
            FindingKind::Silent {
                addr: a("rio", Talonfx, 55)
            }
        );
        assert!(f[0].text.contains("Check its ID in Phoenix Tuner X"));
    }

    #[test]
    fn a_dead_bus_is_one_finding() {
        let h = heard(&[("rio", &[])]);
        let controlled: BTreeSet<CanAddr> = [a("rio", Talonfx, 55), a("rio", Talonfx, 59)].into();
        let f = compare(&controlled, &h, None);
        assert_eq!(f.len(), 1);
        assert!(matches!(&f[0].kind, FindingKind::BusSilent { devices, .. } if devices.len() == 2));
    }

    #[test]
    fn a_bus_with_no_hoot_says_it_cannot_tell() {
        let h = heard(&[("rio", &[(Talonfx, 59)])]);
        let controlled: BTreeSet<CanAddr> = [a("canivore2", Talonfx, 3)].into();
        let f = compare(&controlled, &h, None);
        assert_eq!(f.len(), 1);
        assert!(matches!(&f[0].kind, FindingKind::NoData { bus, .. } if bus == "canivore2"));
    }

    #[test]
    fn wired_to_the_wrong_bus() {
        let names = [named("rio", Talonfx, 55, "Intake roller follower")];
        let h = heard(&[("rio", &[]), ("canivore", &[(Talonfx, 55)])]);
        let f = compare(&BTreeSet::new(), &h, Some(&names));
        assert_eq!(f.len(), 1, "{f:#?}");
        assert_eq!(
            f[0].kind,
            FindingKind::WrongBus {
                device: Talonfx,
                id: 55,
                expected_bus: "rio".into(),
                heard_bus: "canivore".into(),
                code_wrong: false,
            }
        );
        assert!(f[0].text.contains("Move its CAN wire to rio"));
    }

    #[test]
    fn code_on_the_wrong_bus() {
        let names = [named("canivore", Talonfx, 55, "Intake roller follower")];
        let h = heard(&[("rio", &[]), ("canivore", &[(Talonfx, 55)])]);
        let controlled: BTreeSet<CanAddr> = [a("rio", Talonfx, 55)].into();
        let f = compare(&controlled, &h, Some(&names));
        assert_eq!(f.len(), 1, "{f:#?}");
        assert!(matches!(
            f[0].kind,
            FindingKind::WrongBus {
                code_wrong: true,
                ..
            }
        ));
        assert!(f[0]
            .text
            .contains("Fix the CAN bus for this device in the code"));
    }

    #[test]
    fn a_device_on_another_bus_that_belongs_there_is_not_a_wrong_bus() {
        // Houston: TalonFX 39 answering on the CANivore is the Flywheel, not the follower.
        let names = houston_names();
        let h = heard(&[
            ("canivore", &[(Talonfx, 11), (Talonfx, 39), (Talonfx, 40)]),
            ("rio", &[(Talonfx, 59)]),
        ]);
        let controlled: BTreeSet<CanAddr> = [a("rio", Talonfx, 55)].into();
        let f = compare(&controlled, &h, Some(&names));
        assert_eq!(f.len(), 1, "{f:#?}");
        assert!(matches!(f[0].kind, FindingKind::Silent { .. }), "{f:#?}");
    }

    #[test]
    fn types_do_not_pair() {
        // A CANdle at 46 does not explain a missing TalonFX.
        let names = [named("canivore", Talonfx, 46, "Hopper top indexer")];
        let h = heard(&[("canivore", &[(Candle, 45)])]);
        let controlled: BTreeSet<CanAddr> = [a("canivore", Talonfx, 46)].into();
        let f = compare(&controlled, &h, Some(&names));
        assert!(matches!(f[0].kind, FindingKind::Silent { .. }), "{f:#?}");
    }

    #[test]
    fn several_candidates_are_all_listed() {
        let names = [
            named("rio", Talonfx, 55, "A"),
            named("rio", Talonfx, 56, "B"),
        ];
        let h = heard(&[("rio", &[(Talonfx, 1), (Talonfx, 2)])]);
        let f = compare(&BTreeSet::new(), &h, Some(&names));
        assert_eq!(f.len(), 1);
        assert!(
            f[0].text.contains("TalonFX 55 (A) and TalonFX 56 (B)"),
            "{}",
            f[0].text
        );
        assert!(
            f[0].text.contains("unexpected TalonFX 1 or 2"),
            "{}",
            f[0].text
        );
    }

    #[test]
    fn duplicate_ids_in_the_names_file() {
        let names = [
            named("canivore", Talonfx, 46, "Hopper top indexer"),
            named("canivore", Talonfx, 46, "Feeder"),
            named("canivore", Candle, 46, "LEDs 46"),
        ];
        let h = heard(&[("canivore", &[(Talonfx, 46), (Candle, 46)])]);
        let f = compare(&BTreeSet::new(), &h, Some(&names));
        assert_eq!(f.len(), 1, "{f:#?}");
        assert!(matches!(&f[0].kind, FindingKind::DuplicateId { names, .. } if names.len() == 2));
    }

    #[test]
    fn systemcore_keeps_bus_boundaries_and_rejects_empty_inventory() {
        let mut h = Heard::default();
        let scan = HootScan::default();
        assert!(add_signals(&mut h, &scan, "RobotEnable: ff0001", None).is_err());
        add_signals(
            &mut h,
            &scan,
            "Phoenix6/can_s0/TalonFX-39/Position: 1\nPhoenix6/can_s1/TalonFX-55/Position: 2",
            None,
        )
        .unwrap();
        assert!(h.has("can_s1", Talonfx, 55));
        assert!(!h.has("can_s0", Talonfx, 55));
        assert_eq!(h.device_count(), 2);
    }

    #[test]
    fn locations_parse() {
        assert_eq!(
            parse_location("talon fx 55 (\"rio\")"),
            Some((Talonfx, 55, "rio".into()))
        );
        assert_eq!(
            parse_location("Talon FX 2 (\"can_s0\")"),
            Some((Talonfx, 2, "can_s0".into()))
        );
        assert_eq!(
            parse_location("cancoder 23 (\"\") Status Signal AbsolutePosition"),
            Some((Cancoder, 23, "".into()))
        );
        assert_eq!(
            parse_location("Pigeon 2 1 (\"canivore\")"),
            Some((Pigeon2, 1, "canivore".into()))
        );
        assert_eq!(parse_location("frc.robot.Robot.robotInit"), None);
        assert_eq!(parse_location("spark max 3 (\"\")"), None);
    }

    #[test]
    fn buses_resolve_to_the_robots_names() {
        let known = vec![
            ("rio".to_string(), BusKind::Rio),
            ("drive".to_string(), BusKind::Canivore),
        ];
        assert_eq!(resolve_bus("", &known), "rio");
        assert_eq!(resolve_bus("RIO", &known), "rio");
        assert_eq!(resolve_bus("*", &known), "drive");
        assert_eq!(
            resolve_bus("84833E27463847532020204B1A400DFF", &known),
            "drive"
        );
        assert_eq!(resolve_bus("Drive", &known), "drive");
        assert_eq!(resolve_bus("other", &known), "other");
        assert_eq!(resolve_bus("can_s1", &[]), "can_s1");
    }
}
