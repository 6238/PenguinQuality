//! Wiring Map: locate wiring Failures from the robot's CAN layout.
//!
//! The Names File's `buses:` section lists each CAN bus and its devices in
//! physical wire order. [`diagnose`] reads device evidence (from hoot logs or
//! live NetworkTables) and says where to look first: a chain wire, one
//! device's connector, a whole bus, or power.

use std::collections::{BTreeSet, HashMap};

use serde::{Deserialize, Serialize};

/// Silences shorter than this are never recorded from hoot logs.
pub const MIN_RECORDED_GAP_MS: i64 = 200;
/// Prefix every live wiring topic is published under.
pub const LIVE_PREFIX: &str = "/PenguinQuality/Wiring/";
/// Bus counters AdvantageKit logs for the roboRIO bus.
pub const RIO_STATUS_PREFIX: &str = "/SystemStats/CANBus";
pub const STATUS_LEAVES: [&str; 5] = [
    "Utilization",
    "OffCount",
    "TxFullCount",
    "ReceiveErrorCount",
    "TransmitErrorCount",
];

/// Default length of silence that counts as a dropout.
pub const DEFAULT_MIN_DROPOUT_MS: i64 = 1000;
/// Default time after a log starts during which silences are boot, not dropouts.
pub const DEFAULT_STARTUP_GRACE_MS: i64 = 5000;

// ---------------------------------------------------------------------------
// Layout (from the Names File)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct Layout {
    pub buses: Vec<Bus>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Bus {
    pub name: String,
    pub kind: BusKind,
    /// Part of the hoot file name (or its bus banner) that holds this bus.
    pub hoot: Option<String>,
    /// Signal prefix for bus counters (OffCount, TxFullCount, ...).
    pub status: Option<String>,
    pub terminated: bool,
    /// False when the chain came from the `devices:` list rather than a `buses:` chain:
    /// the drawn order is the file's, not a checked wire order.
    pub ordered: bool,
    /// Devices in physical wire order, from the controller to the terminator.
    pub chain: Vec<Device>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BusKind {
    Rio,
    Canivore,
    /// A SystemCore CAN port (`can_s0`, `can_s1`, ...).
    Systemcore,
}

impl BusKind {
    /// What the pit crew calls the bus controller.
    pub fn label(self) -> &'static str {
        match self {
            BusKind::Canivore => "CANivore",
            BusKind::Rio => "roboRIO",
            BusKind::Systemcore => "SystemCore",
        }
    }

    /// A sensible kind for a bus named only in `devices:`.
    pub fn guess(bus_name: &str) -> Self {
        let n = bus_name.to_ascii_lowercase();
        if n.starts_with("can_s") || n.contains("systemcore") {
            BusKind::Systemcore
        } else if n == "rio" || n.contains("roborio") {
            BusKind::Rio
        } else {
            BusKind::Canivore
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub id: u32,
    pub kind: DeviceType,
    /// The Names File gave `type:`. Without it `kind` is the TalonFX default, used only to
    /// find the device in hoot logs; the map doesn't show it as fact.
    pub typed: bool,
    pub name: String,
    pub pdh: Option<u32>,
    pub group: Option<String>,
    /// A boolean "connected" signal from the Names File `fields:`.
    pub signal: Option<String>,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, Default,
)]
#[serde(rename_all = "lowercase")]
pub enum DeviceType {
    #[default]
    Talonfx,
    Talonfxs,
    Cancoder,
    Pigeon2,
    Candle,
    Canrange,
    Candi,
    Pdh,
    Sparkmax,
    Sparkflex,
    Other,
}

impl DeviceType {
    /// Name used in hoot signal paths (`Phoenix6/TalonFX-55/...`) and live topics.
    pub fn key_name(self) -> &'static str {
        match self {
            DeviceType::Talonfx => "TalonFX",
            DeviceType::Talonfxs => "TalonFXS",
            DeviceType::Cancoder => "CANcoder",
            DeviceType::Pigeon2 => "Pigeon2",
            DeviceType::Candle => "CANdle",
            DeviceType::Canrange => "CANrange",
            DeviceType::Candi => "CANdi",
            DeviceType::Pdh => "PDH",
            DeviceType::Sparkmax => "SparkMax",
            DeviceType::Sparkflex => "SparkFlex",
            DeviceType::Other => "Device",
        }
    }

    /// The type a hoot key or a Phoenix error names: `TalonFX`, `talon fx`, `Pigeon 2`.
    pub fn from_phoenix_name(name: &str) -> Option<Self> {
        let n: String = name
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
            .to_ascii_lowercase();
        Some(match n.as_str() {
            "talonfx" => DeviceType::Talonfx,
            "talonfxs" => DeviceType::Talonfxs,
            "cancoder" => DeviceType::Cancoder,
            "pigeon2" => DeviceType::Pigeon2,
            "candle" => DeviceType::Candle,
            "canrange" => DeviceType::Canrange,
            "candi" => DeviceType::Candi,
            _ => return None,
        })
    }

    /// True when a hoot log records this device.
    pub fn is_phoenix(self) -> bool {
        matches!(
            self,
            DeviceType::Talonfx
                | DeviceType::Talonfxs
                | DeviceType::Cancoder
                | DeviceType::Pigeon2
                | DeviceType::Candle
                | DeviceType::Canrange
                | DeviceType::Candi
        )
    }
}

impl Device {
    /// `TalonFX-55`, the device's key in hoot logs and live topics.
    pub fn key(&self) -> String {
        format!("{}-{}", self.kind.key_name(), self.id)
    }
}

/// `buses:` entry in the Names File.
#[derive(Debug, Clone, Deserialize)]
pub struct BusSpec {
    pub name: String,
    pub kind: BusKind,
    #[serde(default)]
    pub hoot: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default = "yes")]
    pub terminated: bool,
    /// Device names from `devices:`, in physical wire order.
    #[serde(default)]
    pub chain: Vec<String>,
}

fn yes() -> bool {
    true
}

/// What the Names File says about one device, for building the Layout.
pub struct DeviceSpec<'a> {
    pub name: &'a str,
    pub can: Option<u32>,
    pub bus: Option<&'a str>,
    pub kind: Option<DeviceType>,
    pub pdh: Option<u32>,
    pub group: Option<&'a str>,
    pub fields: &'a [String],
}

impl Layout {
    pub fn build(buses: &[BusSpec], devices: &[DeviceSpec<'_>]) -> Result<Option<Layout>, String> {
        if buses.is_empty() {
            return Ok(Self::from_devices(devices));
        }
        let mut names = BTreeSet::new();
        let mut out = Vec::new();
        for spec in buses {
            if !names.insert(spec.name.to_ascii_lowercase()) {
                return Err(format!("bus '{}' is listed twice", spec.name));
            }
            let mut keys = BTreeSet::new();
            let mut chain = Vec::new();
            for wanted in &spec.chain {
                let device = devices
                    .iter()
                    .find(|d| d.name.eq_ignore_ascii_case(wanted))
                    .ok_or_else(|| {
                        format!(
                            "bus '{}': chain names '{wanted}', which is not in devices",
                            spec.name
                        )
                    })?;
                let id = device.can.ok_or_else(|| {
                    format!(
                        "bus '{}': '{}' has no CAN ID (can:)",
                        spec.name, device.name
                    )
                })?;
                if let Some(bus) = device.bus {
                    if !bus.eq_ignore_ascii_case(&spec.name) {
                        return Err(format!(
                            "'{}' is on bus '{bus}' but listed in the chain of '{}'",
                            device.name, spec.name
                        ));
                    }
                }
                let device = Device {
                    id,
                    kind: device.kind.unwrap_or_default(),
                    typed: device.kind.is_some(),
                    name: device.name.to_string(),
                    pdh: device.pdh,
                    group: device.group.map(str::to_string),
                    signal: device.fields.first().cloned(),
                };
                if !keys.insert(device.key()) {
                    return Err(format!(
                        "{} is listed twice on bus '{}'",
                        device.key(),
                        spec.name
                    ));
                }
                chain.push(device);
            }
            out.push(Bus {
                name: spec.name.clone(),
                kind: spec.kind,
                hoot: spec.hoot.clone(),
                status: spec.status.clone(),
                terminated: spec.terminated,
                ordered: true,
                chain,
            });
        }
        Ok(Some(Layout { buses: out }))
    }

    /// No `buses:` section: one bus per `bus:` value, devices in the order `devices:` lists them.
    /// That order isn't known to be the wire order, so the buses are marked unordered.
    fn from_devices(devices: &[DeviceSpec<'_>]) -> Option<Layout> {
        let mut out: Vec<Bus> = Vec::new();
        let mut keys = BTreeSet::new();
        for d in devices {
            let (Some(id), Some(bus)) = (d.can, d.bus) else {
                continue;
            };
            let device = Device {
                id,
                kind: d.kind.unwrap_or_default(),
                typed: d.kind.is_some(),
                name: d.name.to_string(),
                pdh: d.pdh,
                group: d.group.map(str::to_string),
                signal: d.fields.first().cloned(),
            };
            if !keys.insert((bus.to_ascii_lowercase(), device.key())) {
                continue;
            }
            let i = match out.iter().position(|b| b.name.eq_ignore_ascii_case(bus)) {
                Some(i) => i,
                None => {
                    out.push(Bus {
                        name: bus.to_string(),
                        kind: BusKind::guess(bus),
                        hoot: None,
                        status: None,
                        terminated: true,
                        ordered: false,
                        chain: Vec::new(),
                    });
                    out.len() - 1
                }
            };
            out[i].chain.push(device);
        }
        (!out.is_empty()).then_some(Layout { buses: out })
    }

    /// AdvantageKit signals the wiring check reads: device `fields` and bus counters.
    pub fn log_fields(&self) -> Vec<String> {
        let mut out = Vec::new();
        for bus in &self.buses {
            out.extend(bus.chain.iter().filter_map(|d| d.signal.clone()));
            if let Some(prefix) = status_prefix(bus) {
                for leaf in STATUS_LEAVES {
                    out.push(format!("{prefix}/{leaf}"));
                }
            }
        }
        out
    }
}

fn status_prefix(bus: &Bus) -> Option<String> {
    match (&bus.status, bus.kind) {
        (Some(p), _) => Some(p.trim_end_matches('/').to_string()),
        (None, BusKind::Rio) => Some(RIO_STATUS_PREFIX.to_string()),
        (None, BusKind::Canivore | BusKind::Systemcore) => None,
    }
}

// ---------------------------------------------------------------------------
// Evidence
// ---------------------------------------------------------------------------

/// A time the device was gone. `end_ms` is None when it never came back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub start_ms: i64,
    pub end_ms: Option<i64>,
}

impl Span {
    fn duration_ms(&self, end_of_evidence: i64) -> i64 {
        self.end_ms
            .unwrap_or(end_of_evidence)
            .saturating_sub(self.start_ms)
    }
}

/// What a source knows about one device.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeviceEvidence {
    /// False when the device never appeared.
    pub seen: bool,
    pub dropouts: Vec<Span>,
    /// Times the device rebooted (lost power).
    pub reboots: Vec<i64>,
}

/// Bus counters over the evidence window. None where the signal is missing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BusStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub utilization_max_percent: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bus_off: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tx_full: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receive_errors_max: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transmit_errors_max: Option<i64>,
}

impl BusStatus {
    pub fn is_empty(&self) -> bool {
        self == &BusStatus::default()
    }

    /// (label, value, worrying) chips for the UI.
    pub fn chips(&self) -> Vec<(&'static str, String, bool)> {
        let mut out = Vec::new();
        if let Some(u) = self.utilization_max_percent {
            out.push(("Peak use", format!("{u}%"), u >= 90));
        }
        if let Some(n) = self.bus_off {
            out.push(("Bus off", n.to_string(), n > 0));
        }
        if let Some(n) = self.tx_full {
            out.push(("TX full", n.to_string(), n > 0));
        }
        if let Some(n) = self.receive_errors_max {
            out.push(("RX errors", n.to_string(), n >= 96));
        }
        if let Some(n) = self.transmit_errors_max {
            out.push(("TX errors", n.to_string(), n >= 96));
        }
        out
    }

    fn from_ranges(get: impl Fn(&str) -> Option<(f64, f64)>) -> Self {
        BusStatus {
            utilization_max_percent: get("Utilization").map(|(_, hi)| {
                if hi <= 1.0 {
                    (hi * 100.0).round() as i64
                } else {
                    hi.round() as i64
                }
            }),
            bus_off: get("OffCount").map(|(lo, hi)| (hi - lo).round() as i64),
            tx_full: get("TxFullCount").map(|(lo, hi)| (hi - lo).round() as i64),
            receive_errors_max: get("ReceiveErrorCount").map(|(_, hi)| hi.round() as i64),
            transmit_errors_max: get("TransmitErrorCount").map(|(_, hi)| hi.round() as i64),
        }
    }
}

/// Where device evidence comes from: hoot logs, or the live robot.
pub trait WiringSource {
    /// None when this source cannot observe the device at all.
    fn device(&self, bus: &Bus, device: &Device) -> Option<DeviceEvidence>;
    /// False when this source has nothing for the whole bus.
    fn has_bus(&self, bus: &Bus) -> bool;
    fn bus_status(&self, bus: &Bus) -> BusStatus;
    /// Last moment the evidence covers, for dropouts that never ended.
    fn end_ms(&self) -> i64;
    /// Human label for a moment, such as `1:42.3 after enable` or `12 s ago`.
    fn label(&self, ms: i64) -> String;
    /// What to say when a bus has no data.
    fn no_data(&self, bus: &Bus) -> String;
}

/// Sees nothing: draws the layout with every device grey.
pub struct NoSource;

impl WiringSource for NoSource {
    fn device(&self, _: &Bus, _: &Device) -> Option<DeviceEvidence> {
        None
    }
    fn has_bus(&self, _: &Bus) -> bool {
        true
    }
    fn bus_status(&self, _: &Bus) -> BusStatus {
        BusStatus::default()
    }
    fn end_ms(&self) -> i64 {
        0
    }
    fn label(&self, ms: i64) -> String {
        clock(ms)
    }
    fn no_data(&self, _: &Bus) -> String {
        String::new()
    }
}

// ---------------------------------------------------------------------------
// Diagnosis
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceState {
    Connected,
    /// Dropped out once, or never came back.
    Dropped,
    /// Dropped out more than once.
    Flaky,
    /// Rebooted: lost power.
    Rebooted,
    /// Never appeared.
    Missing,
    /// This source cannot see the device.
    NotMonitored,
}

impl DeviceState {
    pub fn is_bad(self) -> bool {
        matches!(
            self,
            DeviceState::Dropped
                | DeviceState::Flaky
                | DeviceState::Rebooted
                | DeviceState::Missing
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceView {
    pub id: u32,
    pub kind: DeviceType,
    #[serde(default = "yes")]
    pub typed: bool,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pdh: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    pub state: DeviceState,
    #[serde(default)]
    pub dropouts: usize,
    #[serde(default)]
    pub down_ms: i64,
    /// One line for hover: when it dropped, how long, whether it rebooted.
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BusView {
    pub name: String,
    pub kind: BusKind,
    pub terminated: bool,
    /// Order drawn is from the Names File's `devices:` list, not a checked wire order.
    #[serde(default = "yes")]
    pub ordered: bool,
    pub devices: Vec<DeviceView>,
    /// Every monitored device dropped at once: the bus link itself is suspect.
    #[serde(default)]
    pub hub_down: bool,
    /// Wire to mark, as the index of the device just after it (0 = controller to first device).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marked_wire: Option<usize>,
    #[serde(default)]
    pub status: BusStatus,
    pub has_data: bool,
}

impl BusView {
    pub fn monitored(&self) -> usize {
        self.devices
            .iter()
            .filter(|d| d.state != DeviceState::NotMonitored)
            .count()
    }

    pub fn connected(&self) -> usize {
        self.devices
            .iter()
            .filter(|d| d.state == DeviceState::Connected)
            .count()
    }

    pub fn bad(&self) -> usize {
        self.devices.iter().filter(|d| d.state.is_bad()).count()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FindingKind {
    /// A chain wire: everything after it dropped together.
    WireBreak { bus: usize, wire: usize },
    /// One device's own connector or pigtail.
    Device { bus: usize, device: usize },
    /// The whole bus: controller link, its power, or the terminator.
    BusDown { bus: usize },
    /// Several neighbors dropped together while the rest of the chain stayed up.
    Section { bus: usize },
    /// Power, not CAN.
    Power,
    /// No data for a bus.
    NoData { bus: usize },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub kind: FindingKind,
    /// What dropped and when, in plain words. Facts only, no guessed cause.
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnosis {
    pub buses: Vec<BusView>,
    pub findings: Vec<Finding>,
    /// When devices dropped, as (start, end) on the evidence clock (ms). Not saved in Reports:
    /// a Report keeps these as its Failure's times instead.
    #[serde(skip)]
    pub events_ms: Vec<(i64, i64)>,
}

impl Diagnosis {
    pub fn bad_devices(&self) -> usize {
        self.buses.iter().map(BusView::bad).sum()
    }

    pub fn monitored_devices(&self) -> usize {
        self.buses.iter().map(BusView::monitored).sum()
    }

    pub fn is_clean(&self) -> bool {
        self.findings.is_empty()
    }

    pub fn summary(&self) -> String {
        let bad = self.bad_devices();
        let monitored = self.monitored_devices();
        let on = match self.buses.len() {
            1 => "1 bus".to_string(),
            n => format!("{n} buses"),
        };
        match bad {
            0 if self.findings.is_empty() => {
                format!("{monitored} of {monitored} wired devices stayed connected on {on}")
            }
            0 => format!("no data for some buses ({monitored} devices monitored on {on})"),
            1 => format!("1 of {monitored} wired devices had a problem on {on}"),
            n => format!("{n} of {monitored} wired devices had a problem on {on}"),
        }
    }
}

/// Dropouts that start within this window are one event.
const CLUSTER_WINDOW_MS: i64 = 300;
/// A reboot this close to a dropout belongs to it.
const REBOOT_WINDOW_MS: i64 = 1500;

pub fn diagnose(layout: &Layout, source: &dyn WiringSource) -> Diagnosis {
    let end = source.end_ms();
    let mut buses = Vec::new();
    let mut evidence: Vec<Vec<Option<DeviceEvidence>>> = Vec::new();
    let mut findings = Vec::new();

    for (bus_index, bus) in layout.buses.iter().enumerate() {
        let has_data = source.has_bus(bus);
        if !has_data {
            findings.push(Finding {
                kind: FindingKind::NoData { bus: bus_index },
                text: source.no_data(bus),
            });
        }
        let mut views = Vec::new();
        let mut bus_evidence = Vec::new();
        for device in &bus.chain {
            let ev = if has_data {
                source.device(bus, device)
            } else {
                None
            };
            views.push(device_view(device, ev.as_ref(), source, end));
            bus_evidence.push(ev);
        }
        buses.push(BusView {
            name: bus.name.clone(),
            kind: bus.kind,
            terminated: bus.terminated,
            ordered: bus.ordered,
            devices: views,
            hub_down: false,
            marked_wire: None,
            status: source.bus_status(bus),
            has_data,
        });
        evidence.push(bus_evidence);
    }

    let (located, events_ms) = locate(layout, &evidence, &mut buses, source);
    findings.extend(located);
    Diagnosis {
        buses,
        findings,
        events_ms,
    }
}

fn device_view(
    device: &Device,
    ev: Option<&DeviceEvidence>,
    source: &dyn WiringSource,
    end: i64,
) -> DeviceView {
    let (state, dropouts, down_ms, detail) = match ev {
        None => (DeviceState::NotMonitored, 0, 0, "not monitored".to_string()),
        Some(ev) if !ev.seen => (DeviceState::Missing, 0, 0, "never seen".to_string()),
        Some(ev) => {
            let down: i64 = ev.dropouts.iter().map(|s| s.duration_ms(end)).sum();
            let count = ev.dropouts.len();
            let state = if !ev.reboots.is_empty() {
                DeviceState::Rebooted
            } else if count > 1 {
                DeviceState::Flaky
            } else if count == 1 {
                DeviceState::Dropped
            } else {
                DeviceState::Connected
            };
            let mut parts = Vec::new();
            match count {
                0 => {}
                1 => {
                    let span = ev.dropouts[0];
                    match span.end_ms {
                        None => parts.push(format!(
                            "last seen {}, never came back",
                            source.label(span.start_ms)
                        )),
                        Some(_) => parts.push(format!(
                            "gone {} for {}",
                            source.label(span.start_ms),
                            seconds(down)
                        )),
                    }
                }
                n => parts.push(format!(
                    "dropped out {n} times, {} total, first {}",
                    seconds(down),
                    source.label(ev.dropouts[0].start_ms)
                )),
            }
            if let Some(first) = ev.reboots.first() {
                parts.push(format!("rebooted {}", source.label(*first)));
            }
            if parts.is_empty() {
                parts.push("connected the whole time".to_string());
            }
            (state, count, down, parts.join("; "))
        }
    };
    DeviceView {
        id: device.id,
        kind: device.kind,
        typed: device.typed,
        name: device.name.clone(),
        pdh: device.pdh,
        group: device.group.clone(),
        state,
        dropouts,
        down_ms,
        detail,
    }
}

#[derive(Debug, Clone, Copy)]
struct Event {
    bus: usize,
    device: usize,
    at: i64,
    /// When it came back (or `at` for a reboot with no dropout).
    end: i64,
    rebooted: bool,
}

fn locate(
    layout: &Layout,
    evidence: &[Vec<Option<DeviceEvidence>>],
    buses: &mut [BusView],
    source: &dyn WiringSource,
) -> (Vec<Finding>, Vec<(i64, i64)>) {
    let end_of_evidence = source.end_ms();
    let mut events = Vec::new();
    for (b, bus_ev) in evidence.iter().enumerate() {
        for (d, ev) in bus_ev.iter().enumerate() {
            let Some(ev) = ev else { continue };
            if !ev.seen {
                continue;
            }
            for span in &ev.dropouts {
                let rebooted = ev
                    .reboots
                    .iter()
                    .any(|r| (r - span.start_ms).abs() <= REBOOT_WINDOW_MS);
                events.push(Event {
                    bus: b,
                    device: d,
                    at: span.start_ms,
                    end: span.end_ms.unwrap_or(end_of_evidence).max(span.start_ms),
                    rebooted,
                });
            }
            for reboot in &ev.reboots {
                let near_dropout = ev
                    .dropouts
                    .iter()
                    .any(|s| (reboot - s.start_ms).abs() <= REBOOT_WINDOW_MS);
                if !near_dropout {
                    events.push(Event {
                        bus: b,
                        device: d,
                        at: *reboot,
                        end: *reboot,
                        rebooted: true,
                    });
                }
            }
        }
    }
    events.sort_by_key(|e| e.at);
    let mut times: Vec<(i64, i64)> = Vec::new();

    let mut clusters: Vec<Vec<Event>> = Vec::new();
    for event in events {
        match clusters.last_mut() {
            Some(cluster) if event.at - cluster[0].at <= CLUSTER_WINDOW_MS => {
                if !cluster
                    .iter()
                    .any(|e| e.bus == event.bus && e.device == event.device)
                {
                    cluster.push(event);
                }
            }
            _ => clusters.push(vec![event]),
        }
    }

    // Devices missing for the whole log are one more cluster per bus.
    for (b, bus_ev) in evidence.iter().enumerate() {
        let missing: Vec<Event> = bus_ev
            .iter()
            .enumerate()
            .filter(|(_, ev)| ev.as_ref().is_some_and(|ev| !ev.seen))
            .map(|(d, _)| Event {
                bus: b,
                device: d,
                at: i64::MIN,
                end: i64::MIN,
                rebooted: false,
            })
            .collect();
        if !missing.is_empty() {
            clusters.push(missing);
        }
    }

    // The same devices failing the same way again is one finding, counted.
    type Counted = (Finding, Vec<(usize, usize)>, usize);
    let mut findings: Vec<Counted> = Vec::new();
    for cluster in clusters {
        if cluster[0].at != i64::MIN {
            let end = cluster.iter().map(|e| e.end).max().unwrap_or(cluster[0].at);
            times.push((cluster[0].at, end));
        }
        let finding = classify(layout, evidence, buses, &cluster, source);
        let mut who: Vec<(usize, usize)> = cluster.iter().map(|e| (e.bus, e.device)).collect();
        who.sort_unstable();
        if let Some(existing) = findings
            .iter_mut()
            .find(|(f, w, _)| f.kind == finding.kind && w == &who)
        {
            existing.2 += 1;
        } else {
            findings.push((finding, who, 1));
        }
    }
    let findings = findings
        .into_iter()
        .map(|(mut finding, _, times)| {
            if times > 1 {
                finding.text.push_str(&format!(" (seen {times} times)"));
            }
            finding
        })
        .collect();
    (findings, times)
}

fn monitored_indices(evidence: &[Option<DeviceEvidence>]) -> Vec<usize> {
    evidence
        .iter()
        .enumerate()
        .filter(|(_, ev)| ev.is_some())
        .map(|(i, _)| i)
        .collect()
}

fn controller(kind: BusKind) -> &'static str {
    match kind {
        BusKind::Canivore => "the CANivore",
        BusKind::Rio => "the roboRIO",
        BusKind::Systemcore => "the SystemCore",
    }
}

fn classify(
    layout: &Layout,
    evidence: &[Vec<Option<DeviceEvidence>>],
    buses: &mut [BusView],
    cluster: &[Event],
    source: &dyn WiringSource,
) -> Finding {
    let bus_set: BTreeSet<usize> = cluster.iter().map(|e| e.bus).collect();
    let rebooted = cluster.iter().any(|e| e.rebooted);
    let when = (cluster[0].at != i64::MIN).then(|| source.label(cluster[0].at));
    let devices: Vec<&Device> = cluster
        .iter()
        .map(|e| &layout.buses[e.bus].chain[e.device])
        .collect();

    if bus_set.len() >= 2 || rebooted {
        return power_finding(layout, cluster, &devices, &bus_set, rebooted, when);
    }

    let b = cluster[0].bus;
    let bus = &layout.buses[b];
    let monitored = monitored_indices(&evidence[b]);
    let mut hit: Vec<usize> = cluster.iter().map(|e| e.device).collect();
    hit.sort_unstable();
    let positions: Vec<usize> = hit
        .iter()
        .filter_map(|d| monitored.iter().position(|m| m == d))
        .collect();
    let contiguous = positions.windows(2).all(|w| w[1] == w[0] + 1);
    let went = when
        .as_ref()
        .map(|w| {
            if hit.len() == 1 {
                format!("dropped at {w}")
            } else {
                format!("dropped together at {w}")
            }
        })
        .unwrap_or_else(|| "never showed up in the log".to_string());

    if monitored.len() >= 2 && hit.len() == monitored.len() {
        buses[b].hub_down = true;
        return Finding {
            kind: FindingKind::BusDown { bus: b },
            text: format!("All {} devices on {} {went}.", hit.len(), bus.name),
        };
    }

    if hit.len() == 1 && bus.ordered {
        let device = &bus.chain[hit[0]];
        return Finding {
            kind: FindingKind::Device {
                bus: b,
                device: hit[0],
            },
            text: match when {
                Some(w) => format!(
                    "{} ({}) dropped alone at {w}. Its neighbors stayed connected.",
                    device.name, device.id
                ),
                None => format!(
                    "{} ({}) never showed up in the log. Its neighbors did.",
                    device.name, device.id
                ),
            },
        };
    }

    let reaches_end = positions.last() == Some(&(monitored.len() - 1));
    if bus.ordered && contiguous && reaches_end {
        let first = hit[0];
        buses[b].marked_wire = Some(first);
        let from = if first == 0 {
            controller(bus.kind).to_string()
        } else {
            let prev = &bus.chain[first - 1];
            format!("{} ({})", prev.name, prev.id)
        };
        let to = &bus.chain[first];
        return Finding {
            kind: FindingKind::WireBreak { bus: b, wire: first },
            text: format!(
                "{} ({}) through the end of {} {went}: {} devices. {from} and everything before it stayed up, and nothing rebooted.",
                to.name,
                to.id,
                bus.name,
                hit.len()
            ),
        };
    }

    let names = devices
        .iter()
        .map(|d| format!("{} ({})", d.name, d.id))
        .collect::<Vec<_>>()
        .join(", ");
    let shared = shared_group(&devices)
        .map(|g| format!(" They share group {g}."))
        .unwrap_or_default();
    Finding {
        kind: FindingKind::Section { bus: b },
        text: format!(
            "{names} {went} while the rest of {} stayed up.{shared}",
            bus.name
        ),
    }
}

fn power_finding(
    layout: &Layout,
    cluster: &[Event],
    devices: &[&Device],
    bus_set: &BTreeSet<usize>,
    rebooted: bool,
    when: Option<String>,
) -> Finding {
    let at = when.map(|w| format!(" at {w}")).unwrap_or_default();
    if devices.len() == 1 {
        let d = devices[0];
        let pdh = d.pdh.map(|c| format!(" (PDH ch {c})")).unwrap_or_default();
        return Finding {
            kind: FindingKind::Power,
            text: format!("{} ({}){pdh} rebooted{at}.", d.name, d.id),
        };
    }
    let bus_names: Vec<&str> = bus_set
        .iter()
        .map(|b| layout.buses[*b].name.as_str())
        .collect();
    let mut why = Vec::new();
    if bus_set.len() >= 2 {
        why.push(format!(
            "devices on {} dropped at the same moment",
            bus_names.join(" and ")
        ));
    }
    if rebooted {
        let n = cluster.iter().filter(|e| e.rebooted).count();
        why.push(if n == 1 {
            "one of them rebooted".to_string()
        } else {
            format!("{n} of them rebooted")
        });
    }
    let mut channels: Vec<u32> = devices.iter().filter_map(|d| d.pdh).collect();
    channels.sort_unstable();
    channels.dedup();
    let shared = shared_group(devices)
        .map(|g| format!(" What they share: group {g}."))
        .unwrap_or_default();
    let chans = if channels.is_empty() {
        String::new()
    } else {
        format!(
            " PDH ch {}.",
            channels
                .iter()
                .map(|c| c.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    Finding {
        kind: FindingKind::Power,
        text: format!(
            "{} devices dropped together{at}; {}.{shared}{chans}",
            devices.len(),
            why.join(", and ")
        ),
    }
}

fn shared_group(devices: &[&Device]) -> Option<String> {
    let first = devices.first()?.group.as_ref()?;
    devices
        .iter()
        .all(|d| d.group.as_ref() == Some(first))
        .then(|| first.clone())
}

fn seconds(ms: i64) -> String {
    format!("{:.1} s", ms as f64 / 1000.0)
}

/// `1:42.3`
pub fn clock(ms: i64) -> String {
    let ms = ms.max(0);
    let minutes = ms / 60_000;
    let rest = (ms % 60_000) as f64 / 1000.0;
    format!("{minutes}:{rest:04.1}")
}

// ---------------------------------------------------------------------------
// Hoot scan: per-device timing from a converted hoot wpilog
// ---------------------------------------------------------------------------

/// One Phoenix device's timing in one hoot log (hoot microseconds).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Track {
    pub first_us: u64,
    pub last_us: u64,
    /// Silences of at least [`MIN_RECORDED_GAP_MS`].
    pub gaps: Vec<(u64, u64)>,
    pub reboots: Vec<u64>,
    last_reset: Option<f64>,
    boot_fault: bool,
}

/// What one hoot log says about its devices.
#[derive(Debug, Clone, Default)]
pub struct HootScan {
    pub file: String,
    /// Bus label from the hoot banner: `rio`, `canivore`, or the banner text.
    pub bus: String,
    pub first_us: u64,
    pub last_us: u64,
    /// `RobotEnable` true intervals.
    pub enabled: Vec<(u64, u64)>,
    /// `TalonFX-55` -> timing. In a SystemCore hoot, which holds every bus, the key carries
    /// the bus: `can_s0/TalonFX-55`.
    pub tracks: HashMap<String, Track>,
    /// Buses a SystemCore hoot names (`can_s0`, ...), with or without devices on them.
    pub buses: BTreeSet<String>,
}

/// `TalonFX-55` -> (TalonFX, 55).
pub fn parse_device_key(key: &str) -> Option<(DeviceType, u32)> {
    let (kind, id) = key.rsplit_once('-')?;
    Some((DeviceType::from_phoenix_name(kind)?, id.parse().ok()?))
}

/// `TalonFX-1/Position` -> (`TalonFX-1`, `Position`);
/// `can_s0/TalonFX-1/Position` -> (`can_s0/TalonFX-1`, `Position`). A leaf straight under the
/// bus (`can_s0/CANBusIsUp`) has no device.
fn split_hoot_key(rest: &str) -> Option<(String, &str)> {
    let (first, after) = rest.split_once('/')?;
    if parse_device_key(first).is_some() || !first.starts_with("can_") {
        return Some((first.to_string(), after));
    }
    let (device, leaf) = after.split_once('/')?;
    Some((format!("{first}/{device}"), leaf))
}

enum Leaf {
    Plain,
    Reset,
    BootFault,
}

struct Entry {
    device: usize,
    leaf: Leaf,
    ty: u8, // 0 bool, 1 int64, 2 float, 3 double, 4 other
}

/// Scan a converted hoot (wpilog bytes) for device timing. Never stores values.
pub fn scan_hoot(bytes: &[u8], file: &str, bus: &str) -> Result<HootScan, String> {
    if bytes.len() < 12 || &bytes[0..6] != b"WPILOG" {
        return Err(format!("{file}: not a WPILOG file"));
    }
    let extra = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
    let mut pos = 12 + extra;
    let mut keys: Vec<String> = Vec::new();
    let mut tracks: Vec<Track> = Vec::new();
    let mut entries: HashMap<u32, Entry> = HashMap::new();
    let mut enable_id: Option<u32> = None;
    let mut enabled = Vec::new();
    let mut enable_since: Option<u64> = None;
    let mut first_us = u64::MAX;
    let mut last_us = 0u64;
    let mut buses = BTreeSet::new();
    let gap_us = (MIN_RECORDED_GAP_MS * 1000) as u64;

    while let Some((id, ts, payload)) = next_record(bytes, &mut pos) {
        if id == 0 {
            if payload.first() == Some(&0) {
                if let Some((eid, name, ty)) = start_record(payload) {
                    let ty_code = match ty.as_str() {
                        "boolean" => 0,
                        "int64" => 1,
                        "float" => 2,
                        "double" => 3,
                        _ => 4,
                    };
                    if name == "RobotEnable" || name == "/RobotEnable" {
                        enable_id = Some(eid);
                    } else if let Some(rest) = name.strip_prefix("Phoenix6/") {
                        if let Some((bus, _)) =
                            rest.split_once('/').filter(|(b, _)| b.starts_with("can_"))
                        {
                            buses.insert(bus.to_string());
                        }
                        if let Some((device, leaf)) = split_hoot_key(rest) {
                            let index = match keys.iter().position(|k| *k == device) {
                                Some(i) => i,
                                None => {
                                    keys.push(device.clone());
                                    tracks.push(Track::default());
                                    keys.len() - 1
                                }
                            };
                            let leaf = match leaf {
                                "ResetCount" => Leaf::Reset,
                                "Fault_BootDuringEnable" | "StickyFault_BootDuringEnable" => {
                                    Leaf::BootFault
                                }
                                _ => Leaf::Plain,
                            };
                            entries.insert(
                                eid,
                                Entry {
                                    device: index,
                                    leaf,
                                    ty: ty_code,
                                },
                            );
                        }
                    }
                }
            }
            continue;
        }
        first_us = first_us.min(ts);
        last_us = last_us.max(ts);
        if Some(id) == enable_id {
            let on = payload.first().is_some_and(|b| *b != 0);
            match (on, enable_since) {
                (true, None) => enable_since = Some(ts),
                (false, Some(start)) => {
                    enabled.push((start, ts));
                    enable_since = None;
                }
                _ => {}
            }
            continue;
        }
        let Some(entry) = entries.get(&id) else {
            continue;
        };
        let track = &mut tracks[entry.device];
        if track.last_us == 0 && track.first_us == 0 {
            track.first_us = ts;
            track.last_us = ts;
        } else {
            if ts > track.last_us + gap_us {
                track.gaps.push((track.last_us, ts));
            }
            track.last_us = track.last_us.max(ts);
        }
        match entry.leaf {
            Leaf::Plain => {}
            Leaf::Reset => {
                if let Some(v) = number(entry.ty, payload) {
                    if let Some(prev) = track.last_reset {
                        if v > prev {
                            track.reboots.push(ts);
                        }
                    }
                    track.last_reset = Some(v);
                }
            }
            Leaf::BootFault => {
                let on = number(entry.ty, payload).is_some_and(|v| v != 0.0);
                if on && !track.boot_fault {
                    track.reboots.push(ts);
                }
                track.boot_fault = on;
            }
        }
    }
    if let Some(start) = enable_since {
        enabled.push((start, last_us));
    }
    if first_us == u64::MAX {
        first_us = 0;
    }
    for track in &mut tracks {
        track.reboots.sort_unstable();
        track.reboots.dedup();
    }
    Ok(HootScan {
        file: file.to_ascii_lowercase(),
        bus: bus.to_string(),
        first_us,
        last_us,
        enabled,
        tracks: keys.into_iter().zip(tracks).collect(),
        buses,
    })
}

fn number(ty: u8, payload: &[u8]) -> Option<f64> {
    match ty {
        0 => payload.first().map(|b| *b as f64),
        1 if payload.len() >= 8 => Some(i64::from_le_bytes(payload[..8].try_into().ok()?) as f64),
        2 if payload.len() >= 4 => Some(f32::from_le_bytes(payload[..4].try_into().ok()?) as f64),
        3 if payload.len() >= 8 => Some(f64::from_le_bytes(payload[..8].try_into().ok()?)),
        _ => None,
    }
}

fn next_record<'a>(bytes: &'a [u8], pos: &mut usize) -> Option<(u32, u64, &'a [u8])> {
    let header = *bytes.get(*pos)?;
    let entry_len = (header & 0x3) as usize + 1;
    let size_len = ((header >> 2) & 0x3) as usize + 1;
    let ts_len = ((header >> 4) & 0x7) as usize + 1;
    let mut p = *pos + 1;
    if p + entry_len + size_len + ts_len > bytes.len() {
        return None;
    }
    let uint = |b: &[u8]| b.iter().rev().fold(0u64, |n, x| (n << 8) | *x as u64);
    let id = uint(&bytes[p..p + entry_len]) as u32;
    p += entry_len;
    let len = uint(&bytes[p..p + size_len]) as usize;
    p += size_len;
    let ts = uint(&bytes[p..p + ts_len]);
    p += ts_len;
    if p + len > bytes.len() {
        return None;
    }
    *pos = p + len;
    Some((id, ts, &bytes[p..p + len]))
}

fn start_record(payload: &[u8]) -> Option<(u32, String, String)> {
    let id = u32::from_le_bytes(payload.get(1..5)?.try_into().ok()?);
    let mut p = 5;
    let mut string = || {
        let len = u32::from_le_bytes(payload.get(p..p + 4)?.try_into().ok()?) as usize;
        p += 4;
        let s = String::from_utf8_lossy(payload.get(p..p + len)?).into_owned();
        p += len;
        Some(s)
    };
    let name = string()?;
    let ty = string()?;
    Some((id, name, ty))
}

// ---------------------------------------------------------------------------
// Evidence from logs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LogOptions {
    /// A silence shorter than this is not a dropout.
    pub min_dropout_ms: i64,
    /// Ignore silences that start this soon after a log starts (boot).
    pub startup_grace_ms: i64,
}

impl Default for LogOptions {
    fn default() -> Self {
        Self {
            min_dropout_ms: DEFAULT_MIN_DROPOUT_MS,
            startup_grace_ms: DEFAULT_STARTUP_GRACE_MS,
        }
    }
}

/// Looks up a boolean signal's (ms, value) samples.
pub type BoolSamples<'a> = dyn Fn(&str) -> Option<Vec<(i64, bool)>> + 'a;

/// A hoot log placed on the AdvantageKit clock.
pub struct PlacedHoot<'a> {
    pub scan: &'a HootScan,
    /// AdvantageKit microseconds = hoot microseconds + offset.
    pub offset_us: i64,
}

/// Evidence from one Match or Prematch: hoot logs plus AdvantageKit signals,
/// all in AdvantageKit milliseconds.
pub struct LogEvidence<'a> {
    pub hoots: Vec<PlacedHoot<'a>>,
    /// Windows the Rule samples (AdvantageKit ms). Empty means each hoot's whole file.
    pub windows_ms: Vec<(i64, i64)>,
    /// Boolean signals: (ms, value) samples.
    pub booleans: &'a BoolSamples<'a>,
    /// Numeric signals: (min, max) inside the windows.
    pub numeric_range: &'a dyn Fn(&str) -> Option<(f64, f64)>,
    pub options: LogOptions,
}

pub(crate) fn hoot_matches(bus: &Bus, hoot: &HootScan) -> bool {
    if !hoot.buses.is_empty() {
        return hoot.buses.iter().any(|b| b.eq_ignore_ascii_case(&bus.name));
    }
    // SystemCore writes one hoot for every CAN network.
    if hoot.bus.eq_ignore_ascii_case("all networks") {
        return true;
    }
    if let Some(pattern) = &bus.hoot {
        let p = pattern.to_ascii_lowercase();
        return hoot.file.contains(&p) || hoot.bus.to_ascii_lowercase().contains(&p);
    }
    let is_rio = hoot.bus.eq_ignore_ascii_case("rio") || hoot.file.contains("_rio_");
    match bus.kind {
        BusKind::Rio => is_rio,
        BusKind::Canivore => !is_rio,
        // SystemCore names each port in the hoot (`can_s0`); its combined hoot matched above.
        BusKind::Systemcore => {
            let name = bus.name.to_ascii_lowercase();
            hoot.file.to_ascii_lowercase().contains(&name)
                || hoot.bus.to_ascii_lowercase().contains(&name)
        }
    }
}

impl LogEvidence<'_> {
    fn hoots_for(&self, bus: &Bus) -> Vec<&PlacedHoot<'_>> {
        self.hoots
            .iter()
            .filter(|h| hoot_matches(bus, h.scan))
            .collect()
    }

    /// Windows for one hoot in AdvantageKit ms, clipped to the file.
    fn windows_for(&self, hoot: &PlacedHoot<'_>) -> Vec<(i64, i64)> {
        let to_ms = |us: u64| (us as i64 + hoot.offset_us) / 1000;
        let (lo, hi) = (to_ms(hoot.scan.first_us), to_ms(hoot.scan.last_us));
        if self.windows_ms.is_empty() {
            return vec![(lo, hi)];
        }
        self.windows_ms
            .iter()
            .filter_map(|&(a, b)| {
                let (a, b) = (a.max(lo), b.min(hi));
                (b > a).then_some((a, b))
            })
            .collect()
    }

    fn zero(&self) -> i64 {
        self.windows_ms
            .first()
            .map(|w| w.0)
            .or_else(|| {
                self.hoots
                    .iter()
                    .map(|h| (h.scan.first_us as i64 + h.offset_us) / 1000)
                    .min()
            })
            .unwrap_or(0)
    }

    fn bool_evidence(&self, signal: &str) -> Option<DeviceEvidence> {
        let samples = (self.booleans)(signal)?;
        let min = self.options.min_dropout_ms;
        let first = samples.first()?.0;
        let in_window = |t: i64| {
            self.windows_ms.is_empty() || self.windows_ms.iter().any(|w| t >= w.0 && t < w.1)
        };
        let end = self
            .windows_ms
            .last()
            .map(|w| w.1)
            .unwrap_or_else(|| samples.last().map(|s| s.0).unwrap_or(first));
        let mut ev = DeviceEvidence {
            seen: true,
            ..Default::default()
        };
        let mut down: Option<i64> = None;
        for &(t, v) in &samples {
            match (v, down) {
                (false, None) => down = Some(t),
                (true, Some(start)) => {
                    if t - start >= min
                        && in_window(start)
                        && start >= first + self.options.startup_grace_ms
                    {
                        ev.dropouts.push(Span {
                            start_ms: start,
                            end_ms: Some(t),
                        });
                    }
                    down = None;
                }
                _ => {}
            }
        }
        if let Some(start) = down {
            if end - start >= min && in_window(start) {
                ev.dropouts.push(Span {
                    start_ms: start,
                    end_ms: None,
                });
            }
        }
        Some(ev)
    }
}

impl WiringSource for LogEvidence<'_> {
    fn device(&self, bus: &Bus, device: &Device) -> Option<DeviceEvidence> {
        let hoots = self.hoots_for(bus);
        if !device.kind.is_phoenix() || hoots.is_empty() {
            return device
                .signal
                .as_ref()
                .map(|signal| self.bool_evidence(signal).unwrap_or_default());
        }
        let key = device.key();
        let min = self.options.min_dropout_ms.max(MIN_RECORDED_GAP_MS);
        let grace = self.options.startup_grace_ms;
        let mut ev = DeviceEvidence::default();
        for hoot in hoots {
            let Some(track) = hoot
                .scan
                .tracks
                .get(&key)
                .or_else(|| hoot.scan.tracks.get(&format!("{}/{key}", bus.name)))
            else {
                continue;
            };
            ev.seen = true;
            let to_ms = |us: u64| (us as i64 + hoot.offset_us) / 1000;
            let windows = self.windows_for(hoot);
            let file_start = to_ms(hoot.scan.first_us);
            let inside = |a: i64, b: i64| windows.iter().any(|w| a >= w.0 && b <= w.1);
            for &(a, b) in &track.gaps {
                let (a, b) = (to_ms(a), to_ms(b));
                if b - a >= min && a >= file_start + grace && inside(a, b) {
                    ev.dropouts.push(Span {
                        start_ms: a,
                        end_ms: Some(b),
                    });
                }
            }
            // Gone before the end of the last window and never back in this file.
            let last = to_ms(track.last_us);
            if let Some(w_end) = windows.iter().map(|w| w.1).max() {
                let start = if windows.iter().any(|w| last >= w.0 && last < w.1) {
                    Some(last)
                } else {
                    windows.iter().map(|w| w.0).filter(|s| *s > last).min()
                };
                if let Some(start) = start.filter(|s| w_end - s >= min) {
                    ev.dropouts.push(Span {
                        start_ms: start,
                        end_ms: None,
                    });
                }
            }
            for r in &track.reboots {
                let r = to_ms(*r);
                if windows.iter().any(|w| r >= w.0 && r <= w.1) {
                    ev.reboots.push(r);
                }
            }
        }
        ev.dropouts.sort_by_key(|s| s.start_ms);
        ev.reboots.sort_unstable();
        ev.reboots.dedup();
        Some(ev)
    }

    fn has_bus(&self, bus: &Bus) -> bool {
        !self.hoots_for(bus).is_empty()
            || bus
                .chain
                .iter()
                .filter_map(|d| d.signal.as_deref())
                .any(|s| (self.booleans)(s).is_some())
    }

    fn bus_status(&self, bus: &Bus) -> BusStatus {
        match status_prefix(bus) {
            Some(prefix) => {
                BusStatus::from_ranges(|leaf| (self.numeric_range)(&format!("{prefix}/{leaf}")))
            }
            None => BusStatus::default(),
        }
    }

    fn end_ms(&self) -> i64 {
        self.windows_ms
            .last()
            .map(|w| w.1)
            .or_else(|| {
                self.hoots
                    .iter()
                    .map(|h| (h.scan.last_us as i64 + h.offset_us) / 1000)
                    .max()
            })
            .unwrap_or(0)
    }

    fn label(&self, ms: i64) -> String {
        format!("{} after enable", clock(ms - self.zero()))
    }

    fn no_data(&self, bus: &Bus) -> String {
        let hint = match (&bus.hoot, bus.kind) {
            (Some(p), _) => format!("no hoot log matching '{p}'"),
            (None, BusKind::Rio) => "no rio hoot log".to_string(),
            (None, BusKind::Canivore) => "no CANivore hoot log".to_string(),
            (None, BusKind::Systemcore) => format!("no SystemCore hoot log for {}", bus.name),
        };
        format!(
            "No data for bus {}: {hint} next to this Match. Check that Sync copied it, or set `hoot:` on the bus in the Names File.",
            bus.name
        )
    }
}

// ---------------------------------------------------------------------------
// Evidence from the live robot
// ---------------------------------------------------------------------------

/// How long the live view remembers a dropout after the device came back.
const LIVE_FORGET_MS: i64 = 5_000;

/// Live wiring state built from NetworkTables updates under [`LIVE_PREFIX`].
///
/// Topics (relative to the prefix):
/// - `<bus>/<Type>-<id>/Connected` boolean
/// - `<bus>/<Type>-<id>/Rebooted` boolean (latched)
/// - `<bus>/Status/<Utilization|OffCount|TxFullCount|ReceiveErrorCount|TransmitErrorCount>`
#[derive(Debug, Clone, Default)]
pub struct LiveWiring {
    devices: HashMap<String, LiveDevice>,
    /// Recent `(ms, value)` samples per counter, oldest first; always keeps the latest.
    numbers: HashMap<String, Vec<(i64, f64)>>,
    now_ms: i64,
}

#[derive(Debug, Clone, Default)]
struct LiveDevice {
    connected: Option<bool>,
    spans: Vec<Span>,
    rebooted_at: Option<i64>,
}

impl LiveWiring {
    pub fn is_empty(&self) -> bool {
        self.devices.is_empty() && self.numbers.is_empty()
    }

    /// Move the clock without a value, so "ago" labels stay fresh.
    pub fn tick(&mut self, now_ms: i64) {
        self.now_ms = self.now_ms.max(now_ms);
    }

    pub fn set_bool(&mut self, topic: &str, value: bool, now_ms: i64) {
        self.tick(now_ms);
        let Some(rest) = topic.strip_prefix(LIVE_PREFIX) else {
            return;
        };
        if let Some(key) = rest.strip_suffix("/Connected") {
            let device = self.devices.entry(key.to_string()).or_default();
            match (device.connected, value) {
                (Some(true), false) | (None, false) => device.spans.push(Span {
                    start_ms: now_ms,
                    end_ms: None,
                }),
                (Some(false), true) => {
                    if let Some(last) = device.spans.last_mut() {
                        last.end_ms.get_or_insert(now_ms);
                    }
                }
                _ => {}
            }
            device.connected = Some(value);
        } else if let Some(key) = rest.strip_suffix("/Rebooted") {
            let device = self.devices.entry(key.to_string()).or_default();
            if value && device.rebooted_at.is_none() {
                device.rebooted_at = Some(now_ms);
            }
            if !value {
                device.rebooted_at = None;
            }
        }
    }

    pub fn set_number(&mut self, topic: &str, value: f64, now_ms: i64) {
        self.tick(now_ms);
        let Some(rest) = topic.strip_prefix(LIVE_PREFIX) else {
            return;
        };
        let samples = self.numbers.entry(rest.to_string()).or_default();
        samples.push((now_ms, value));
        let keep_from = samples
            .iter()
            .position(|(t, _)| now_ms - t < LIVE_FORGET_MS)
            .unwrap_or(samples.len() - 1);
        // Keep one sample from before the window so a counter's rise across it still shows.
        samples.drain(..keep_from.saturating_sub(1));
    }

    fn key(bus: &Bus, device: &Device) -> String {
        format!("{}/{}", bus.name, device.key())
    }
}

impl WiringSource for LiveWiring {
    fn device(&self, bus: &Bus, device: &Device) -> Option<DeviceEvidence> {
        let live = self.devices.get(&Self::key(bus, device))?;
        let connected = live.connected?;
        // Live shows the robot as it is now: a dropout that ended a while ago is forgotten,
        // so a device plugged back in turns green. Recent ones stay, so a flicker reads Flaky.
        let dropouts: Vec<Span> = live
            .spans
            .iter()
            .filter(|s| {
                s.end_ms
                    .is_none_or(|end| self.now_ms - end < LIVE_FORGET_MS)
            })
            .copied()
            .collect();
        Some(DeviceEvidence {
            seen: connected || !live.spans.is_empty(),
            dropouts,
            reboots: live.rebooted_at.into_iter().collect(),
        })
    }

    fn has_bus(&self, bus: &Bus) -> bool {
        let prefix = format!("{}/", bus.name);
        self.devices.keys().any(|k| k.starts_with(&prefix))
            || self.numbers.keys().any(|k| k.starts_with(&prefix))
    }

    fn bus_status(&self, bus: &Bus) -> BusStatus {
        BusStatus::from_ranges(|leaf| {
            let samples = self.numbers.get(&format!("{}/Status/{leaf}", bus.name))?;
            // A counter that stopped changing reads as its latest value, not its old peak.
            let recent: Vec<f64> = samples
                .iter()
                .filter(|(t, _)| self.now_ms - t < LIVE_FORGET_MS)
                .map(|(_, v)| *v)
                .collect();
            let last = samples.last()?.1;
            let lo = recent.iter().copied().fold(last, f64::min);
            let hi = recent.iter().copied().fold(last, f64::max);
            Some((lo, hi))
        })
    }

    fn end_ms(&self) -> i64 {
        self.now_ms
    }

    fn label(&self, ms: i64) -> String {
        let ago = (self.now_ms - ms).max(0) / 1000;
        if ago < 1 {
            "just now".to_string()
        } else {
            format!("{ago} s ago")
        }
    }

    fn no_data(&self, bus: &Bus) -> String {
        format!(
            "No live data for bus {0}: the robot isn't publishing under {LIVE_PREFIX}{0}/. See docs/wiring.md for the robot-side publisher.",
            bus.name
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout() -> Layout {
        let buses: Vec<BusSpec> = serde_yaml::from_str(
            r#"
- name: canivore
  kind: canivore
  chain: [A, B, C, D, E]
- name: rio
  kind: rio
  chain: [PDH, R]
"#,
        )
        .unwrap();
        let none: &[String] = &[];
        let d = |name: &'static str, can: u32, bus: &'static str, kind: DeviceType| DeviceSpec {
            name,
            can: Some(can),
            bus: Some(bus),
            kind: Some(kind),
            pdh: None,
            group: None,
            fields: none,
        };
        let mut devices = vec![
            d("A", 1, "canivore", DeviceType::Talonfx),
            d("B", 2, "canivore", DeviceType::Talonfx),
            d("C", 3, "canivore", DeviceType::Cancoder),
            d("D", 4, "canivore", DeviceType::Talonfx),
            d("E", 5, "canivore", DeviceType::Talonfx),
            d("PDH", 1, "rio", DeviceType::Pdh),
            d("R", 9, "rio", DeviceType::Talonfx),
        ];
        devices[2].group = Some("arm");
        devices[2].pdh = Some(4);
        devices[6].group = Some("arm");
        devices[6].pdh = Some(5);
        Layout::build(&buses, &devices).unwrap().unwrap()
    }

    #[derive(Default)]
    struct Fake {
        ev: HashMap<String, DeviceEvidence>,
    }

    impl Fake {
        fn with(mut self, bus: &str, key: &str, ev: DeviceEvidence) -> Self {
            self.ev.insert(format!("{bus}/{key}"), ev);
            self
        }
    }

    fn ok() -> DeviceEvidence {
        DeviceEvidence {
            seen: true,
            ..Default::default()
        }
    }

    fn drop_at(at: i64, end: Option<i64>) -> DeviceEvidence {
        DeviceEvidence {
            seen: true,
            dropouts: vec![Span {
                start_ms: at,
                end_ms: end,
            }],
            reboots: vec![],
        }
    }

    impl WiringSource for Fake {
        fn device(&self, bus: &Bus, device: &Device) -> Option<DeviceEvidence> {
            if !device.kind.is_phoenix() {
                return None;
            }
            Some(
                self.ev
                    .get(&format!("{}/{}", bus.name, device.key()))
                    .cloned()
                    .unwrap_or_else(ok),
            )
        }
        fn has_bus(&self, _bus: &Bus) -> bool {
            true
        }
        fn bus_status(&self, _bus: &Bus) -> BusStatus {
            BusStatus::default()
        }
        fn end_ms(&self) -> i64 {
            100_000
        }
        fn label(&self, ms: i64) -> String {
            clock(ms)
        }
        fn no_data(&self, _: &Bus) -> String {
            String::new()
        }
    }

    #[test]
    fn all_connected_is_clean() {
        let d = diagnose(&layout(), &Fake::default());
        assert!(d.is_clean());
        assert_eq!(d.monitored_devices(), 6);
        assert_eq!(d.buses[1].devices[0].state, DeviceState::NotMonitored);
    }

    #[test]
    fn tail_of_chain_dropping_marks_the_wire_before_it() {
        let src = Fake::default()
            .with("canivore", "TalonFX-4", drop_at(50_000, None))
            .with("canivore", "TalonFX-5", drop_at(50_100, None));
        let d = diagnose(&layout(), &src);
        assert_eq!(d.buses[0].marked_wire, Some(3));
        assert_eq!(
            d.findings[0].kind,
            FindingKind::WireBreak { bus: 0, wire: 3 }
        );
        assert!(d.findings[0]
            .text
            .contains("D (4) through the end of canivore"));
    }

    #[test]
    fn no_buses_section_draws_buses_from_devices_in_file_order() {
        let none: &[String] = &[];
        let d = |name: &'static str, can: Option<u32>, bus: Option<&'static str>| DeviceSpec {
            name,
            can,
            bus,
            kind: None,
            pdh: None,
            group: None,
            fields: none,
        };
        let devices = [
            d("Front", Some(10), Some("can_s0")),
            d("Roller", Some(59), Some("can_s1")),
            d("Camera", None, None),
            d("Back", Some(11), Some("can_s0")),
            d("Shooter", Some(12), Some("can_s0")),
        ];
        let layout = Layout::build(&[], &devices).unwrap().unwrap();
        assert_eq!(layout.buses.len(), 2);
        let s0 = &layout.buses[0];
        assert_eq!(s0.name, "can_s0");
        assert_eq!(s0.kind, BusKind::Systemcore);
        assert!(!s0.ordered);
        let names: Vec<&str> = s0.chain.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["Front", "Back", "Shooter"]);

        // The tail dropping says nothing about a wire when the order isn't checked.
        let src = Fake::default()
            .with("can_s0", "TalonFX-11", drop_at(50_000, None))
            .with("can_s0", "TalonFX-12", drop_at(50_100, None));
        let diag = diagnose(&layout, &src);
        assert_eq!(diag.buses[0].marked_wire, None);
        assert!(!diag.buses[0].ordered);
        assert_eq!(diag.findings[0].kind, FindingKind::Section { bus: 0 });
        assert!(!diag.findings[0].text.contains("through the end"));

        assert!(Layout::build(&[], &[d("Camera", None, None)])
            .unwrap()
            .is_none());
    }

    #[test]
    fn one_device_with_neighbors_up_is_its_own_connector() {
        let src = Fake::default().with("canivore", "TalonFX-2", drop_at(10_000, Some(10_500)));
        let d = diagnose(&layout(), &src);
        assert_eq!(
            d.findings[0].kind,
            FindingKind::Device { bus: 0, device: 1 }
        );
        assert_eq!(d.buses[0].marked_wire, None);
    }

    #[test]
    fn repeated_single_dropouts_are_one_finding_and_flaky() {
        let ev = DeviceEvidence {
            seen: true,
            dropouts: vec![
                Span {
                    start_ms: 10_000,
                    end_ms: Some(11_000),
                },
                Span {
                    start_ms: 20_000,
                    end_ms: Some(21_000),
                },
            ],
            reboots: vec![],
        };
        let d = diagnose(
            &layout(),
            &Fake::default().with("canivore", "TalonFX-2", ev),
        );
        assert_eq!(d.findings.len(), 1);
        assert!(d.findings[0].text.contains("seen 2 times"));
        assert_eq!(d.buses[0].devices[1].state, DeviceState::Flaky);
    }

    #[test]
    fn whole_bus_dropping_is_bus_down() {
        let mut src = Fake::default();
        for key in [
            "TalonFX-1",
            "TalonFX-2",
            "CANcoder-3",
            "TalonFX-4",
            "TalonFX-5",
        ] {
            src = src.with("canivore", key, drop_at(30_000, None));
        }
        let d = diagnose(&layout(), &src);
        assert!(d.buses[0].hub_down);
        assert_eq!(d.findings[0].kind, FindingKind::BusDown { bus: 0 });
    }

    #[test]
    fn same_moment_on_two_buses_is_power_with_shared_group() {
        let src = Fake::default()
            .with("canivore", "CANcoder-3", drop_at(40_000, Some(40_400)))
            .with("rio", "TalonFX-9", drop_at(40_050, Some(40_400)));
        let d = diagnose(&layout(), &src);
        assert_eq!(d.findings[0].kind, FindingKind::Power);
        assert!(d.findings[0].text.contains("group arm"));
        assert!(d.findings[0].text.contains("PDH ch 4, 5"));
    }

    #[test]
    fn reboot_on_one_bus_is_power() {
        let ev = DeviceEvidence {
            seen: true,
            dropouts: vec![Span {
                start_ms: 40_000,
                end_ms: Some(40_400),
            }],
            reboots: vec![40_300],
        };
        let d = diagnose(
            &layout(),
            &Fake::default().with("canivore", "TalonFX-2", ev),
        );
        assert_eq!(d.findings[0].kind, FindingKind::Power);
        assert_eq!(d.buses[0].devices[1].state, DeviceState::Rebooted);
    }

    #[test]
    fn middle_section_dropping_is_a_section() {
        let src = Fake::default()
            .with("canivore", "TalonFX-2", drop_at(5_000, Some(6_000)))
            .with("canivore", "CANcoder-3", drop_at(5_010, Some(6_000)));
        let d = diagnose(&layout(), &src);
        assert_eq!(d.findings[0].kind, FindingKind::Section { bus: 0 });
    }

    #[test]
    fn never_seen_devices_are_missing() {
        let src = Fake::default().with("canivore", "TalonFX-5", DeviceEvidence::default());
        let d = diagnose(&layout(), &src);
        assert_eq!(d.buses[0].devices[4].state, DeviceState::Missing);
        assert_eq!(
            d.findings[0].kind,
            FindingKind::Device { bus: 0, device: 4 }
        );
    }

    #[test]
    fn chain_must_name_known_devices_once() {
        let buses: Vec<BusSpec> =
            serde_yaml::from_str("- { name: a, kind: rio, chain: [X, X] }").unwrap();
        let none: &[String] = &[];
        let x = DeviceSpec {
            name: "X",
            can: Some(1),
            bus: None,
            kind: None,
            pdh: None,
            group: None,
            fields: none,
        };
        assert!(Layout::build(&buses, &[x]).unwrap_err().contains("twice"));
        let buses: Vec<BusSpec> =
            serde_yaml::from_str("- { name: a, kind: rio, chain: [Y] }").unwrap();
        assert!(Layout::build(&buses, &[])
            .unwrap_err()
            .contains("not in devices"));
    }

    #[test]
    fn diagnosis_round_trips_through_json() {
        let src = Fake::default().with("canivore", "TalonFX-2", drop_at(10_000, Some(10_500)));
        let mut d = diagnose(&layout(), &src);
        assert_eq!(d.events_ms, vec![(10_000, 10_500)]);
        let back: Diagnosis = serde_json::from_str(&serde_json::to_string(&d).unwrap()).unwrap();
        // Drop times live on the Report's Failure, not in the saved map.
        d.events_ms.clear();
        assert_eq!(back, d);
    }

    #[test]
    fn live_transitions_become_spans() {
        let layout = layout();
        let mut live = LiveWiring::default();
        let t = format!("{LIVE_PREFIX}canivore/TalonFX-2/Connected");
        live.set_bool(&t, true, 0);
        live.set_bool(&t, false, 1_000);
        live.set_bool(&t, true, 2_500);
        let ev = live
            .device(&layout.buses[0], &layout.buses[0].chain[1])
            .unwrap();
        assert_eq!(
            ev.dropouts,
            vec![Span {
                start_ms: 1_000,
                end_ms: Some(2_500)
            }]
        );
        assert!(live
            .device(&layout.buses[0], &layout.buses[0].chain[0])
            .is_none());
    }

    #[test]
    fn live_forgets_a_dropout_once_the_device_is_back() {
        let layout = layout();
        let bus = &layout.buses[0];
        let mut live = LiveWiring::default();
        let t = format!("{LIVE_PREFIX}canivore/TalonFX-2/Connected");
        live.set_bool(&t, true, 0);
        live.set_bool(&t, false, 1_000);
        live.set_bool(&t, true, 2_000);
        let state = |live: &LiveWiring| diagnose(&layout, live).buses[0].devices[1].state;
        assert_eq!(state(&live), DeviceState::Dropped, "just came back");
        live.tick(2_000 + LIVE_FORGET_MS);
        assert_eq!(
            state(&live),
            DeviceState::Connected,
            "plugged back in a while ago"
        );

        // Bus errors that stopped read as the latest count, not the old peak.
        let rx = format!("{LIVE_PREFIX}canivore/Status/ReceiveErrorCount");
        live.set_number(&rx, 40.0, 3_000);
        live.set_number(&rx, 0.0, 4_000);
        live.tick(4_000 + LIVE_FORGET_MS);
        assert_eq!(live.bus_status(bus).receive_errors_max, Some(0));
    }

    // --- hoot scan --------------------------------------------------------

    fn record(id: u32, ts: u64, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![0b0111_1111u8]; // 4-byte id, 4-byte size, 8-byte ts
        out.extend((id).to_le_bytes());
        out.extend((payload.len() as u32).to_le_bytes());
        out.extend(ts.to_le_bytes());
        out.extend(payload);
        out
    }

    fn start(id: u32, name: &str, ty: &str) -> Vec<u8> {
        let mut p = vec![0u8];
        p.extend(id.to_le_bytes());
        p.extend((name.len() as u32).to_le_bytes());
        p.extend(name.as_bytes());
        p.extend((ty.len() as u32).to_le_bytes());
        p.extend(ty.as_bytes());
        p.extend(0u32.to_le_bytes());
        record(0, 0, &p)
    }

    #[test]
    fn systemcore_scan_keeps_identical_ids_separate() {
        let mut bytes = b"WPILOG".to_vec();
        bytes.extend(0x0100u16.to_le_bytes());
        bytes.extend(0u32.to_le_bytes());
        for id in [1, 2] {
            bytes.extend(start(
                id,
                &format!("Phoenix6/can_s{}/TalonFX-55/Position", id - 1),
                "double",
            ));
            bytes.extend(record(id, id as u64 * 1000, &1.0f64.to_le_bytes()));
        }
        let scan = scan_hoot(&bytes, "combined.hoot", "all networks").unwrap();
        assert_eq!(scan.tracks["can_s0/TalonFX-55"].first_us, 1000);
        assert_eq!(scan.tracks["can_s1/TalonFX-55"].first_us, 2000);
    }

    /// 50 Hz samples for `TalonFX-1`, with a 2 s hole and a reset at 30 s.
    fn hoot() -> Vec<u8> {
        let mut out = b"WPILOG".to_vec();
        out.extend(0x0100u16.to_le_bytes());
        out.extend(0u32.to_le_bytes());
        out.extend(start(1, "RobotEnable", "boolean"));
        out.extend(start(2, "Phoenix6/TalonFX-1/Position", "double"));
        out.extend(start(3, "Phoenix6/TalonFX-1/ResetCount", "int64"));
        out.extend(start(4, "Phoenix6/TalonFX-2/Position", "double"));
        out.extend(record(1, 1_000_000, &[1]));
        let mut t = 1_000_000u64;
        while t < 60_000_000 {
            if !(20_000_000..22_000_000).contains(&t) {
                out.extend(record(2, t, &1.0f64.to_le_bytes()));
                let resets: i64 = if t >= 30_000_000 { 2 } else { 1 };
                out.extend(record(3, t, &resets.to_le_bytes()));
            }
            if t < 40_000_000 {
                out.extend(record(4, t, &1.0f64.to_le_bytes()));
            }
            t += 20_000;
        }
        out.extend(record(1, 60_000_000, &[0]));
        out
    }

    #[test]
    fn scan_finds_gaps_resets_and_enable() {
        let scan = scan_hoot(&hoot(), "x_rio_y.hoot", "rio").unwrap();
        assert_eq!(scan.enabled, vec![(1_000_000, 60_000_000)]);
        let t1 = &scan.tracks["TalonFX-1"];
        assert_eq!(t1.gaps.len(), 1);
        assert_eq!(t1.reboots, vec![30_000_000]);
        assert!(scan.tracks["TalonFX-2"].last_us < 40_000_000);
    }

    #[test]
    fn log_evidence_turns_a_scan_into_dropouts() {
        let scan = scan_hoot(&hoot(), "x_rio_y.hoot", "rio").unwrap();
        let buses: Vec<BusSpec> =
            serde_yaml::from_str("- { name: rio, kind: rio, chain: [M1, M2, M3] }").unwrap();
        let none: &[String] = &[];
        let d = |name: &'static str, can: u32| DeviceSpec {
            name,
            can: Some(can),
            bus: Some("rio"),
            kind: None,
            pdh: None,
            group: None,
            fields: none,
        };
        let layout = Layout::build(&buses, &[d("M1", 1), d("M2", 2), d("M3", 3)])
            .unwrap()
            .unwrap();
        let no_bools = |_: &str| None;
        let no_nums = |_: &str| None;
        let src = LogEvidence {
            hoots: vec![PlacedHoot {
                scan: &scan,
                offset_us: 0,
            }],
            windows_ms: vec![(1_000, 60_000)],
            booleans: &no_bools,
            numeric_range: &no_nums,
            options: LogOptions::default(),
        };
        let m1 = src
            .device(&layout.buses[0], &layout.buses[0].chain[0])
            .unwrap();
        assert_eq!(m1.dropouts.len(), 1);
        assert_eq!(m1.dropouts[0].start_ms / 1000, 19);
        assert_eq!(m1.reboots, vec![30_000]);
        let m2 = src
            .device(&layout.buses[0], &layout.buses[0].chain[1])
            .unwrap();
        assert_eq!(m2.dropouts.last().unwrap().end_ms, None);
        let m3 = src
            .device(&layout.buses[0], &layout.buses[0].chain[2])
            .unwrap();
        assert!(!m3.seen);
        let diagnosis = diagnose(&layout, &src);
        assert_eq!(diagnosis.buses[0].devices[0].state, DeviceState::Rebooted);
        assert_eq!(diagnosis.buses[0].devices[2].state, DeviceState::Missing);
        assert!(src.label(31_000).starts_with("0:30.0"));
    }
}
