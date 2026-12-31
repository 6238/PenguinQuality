//! Rules evaluation and Report files. Independent of the UI.

use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::error::Error;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime};

use crate::baseline::{self, BaselineComparison, BaselineMissing, BaselineSpec, BaselineStore};
use crate::timeline::{self, Timeline, TimelineReport};
use crate::versions::{self, VersionExpect, VersionInventory, VersionVerdict};
use crate::wiring::{self, Diagnosis};

pub type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// Embedded smart default Rules used whenever no `rules.yaml` is found on the robot or deploy cache.
pub const BUILTIN_RULES_YAML: &str = include_str!("../rules/builtin.yaml");

/// Where the active Ruleset was loaded from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RulesSource {
    Override,
    RobotCache,
    BuiltinDefault,
}

pub const PREMATCH_REPORT: &str = "prematch.json";
pub const POSTMATCH_REPORT: &str = "postmatch.json";
pub const UTILITY_MODE_FIELD: &str = "/PenguinQuality/UtilityMode";
pub const REAL_OUTPUTS_UTILITY_MODE_FIELD: &str = "/RealOutputs/PenguinQuality/UtilityMode";
pub const DEFAULT_PRACTICE_MATCH_MODE: &str = "PracticeMatch";
pub const FMS_ATTACHED_FIELD: &str = "/DriverStation/FMSAttached";
/// AdvantageKit's autonomous flag, for the auto / teleop split on a Report's time axis.
pub const AUTONOMOUS_FIELD: &str = "/DriverStation/Autonomous";

/// PowerShell turns `"C:\foo\"` into `C:\foo"` (the `\"` escapes the quote).
pub fn clean_user_path(raw: &str) -> PathBuf {
    let mut s = raw.trim().to_string();
    while s.ends_with('"') {
        s.pop();
    }
    while s.ends_with('\\') || s.ends_with('/') {
        s.pop();
    }
    PathBuf::from(s)
}

pub fn load_ruleset(path: &Path) -> Result<Ruleset> {
    let text = fs::read_to_string(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    let mut ruleset =
        parse_ruleset(&text).map_err(|e| format!("parsing {}: {e}", path.display()))?;
    ruleset.dir = path.parent().map(Path::to_path_buf);
    Ok(ruleset)
}

pub fn parse_ruleset(text: &str) -> Result<Ruleset> {
    let mut ruleset: Ruleset = serde_yaml::from_str(text)?;
    if ruleset.rules.is_empty() {
        return Err("ruleset has no rules".into());
    }
    ruleset.compile_rules()?;
    Ok(ruleset)
}

/// Load the embedded built-in default Ruleset (covers Prematch, Postmatch, Live Watch, and
/// version/firmware checks out of the box).
pub fn builtin_ruleset() -> Ruleset {
    let mut rs = parse_ruleset(BUILTIN_RULES_YAML).expect("built-in rules/builtin.yaml must parse");
    rs.using_builtin = true;
    rs
}

#[derive(Debug, Default)]
pub struct Names {
    by_field: HashMap<String, String>,
    devices: Vec<Device>,
    /// CAN layout from the Names File `buses:` section, for the Wiring Map.
    pub wiring: Option<wiring::Layout>,
    /// Bus names from the `buses:` section, in file order.
    bus_names: Vec<String>,
}

/// One `devices:` entry, as the Phoenix import sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct NamedDevice {
    pub name: String,
    pub can: Option<u32>,
    pub bus: Option<String>,
    /// `type:`, or None when the file leaves it out (TalonFX by default).
    pub kind: Option<wiring::DeviceType>,
}

impl Names {
    /// Every `devices:` entry, in file order.
    pub fn named_devices(&self) -> Vec<NamedDevice> {
        self.devices
            .iter()
            .map(|d| NamedDevice {
                name: d.name.clone(),
                can: d.can,
                bus: d.bus.clone(),
                kind: d.kind,
            })
            .collect()
    }

    /// Every bus the file names, from `buses:` and from devices' `bus:`, first seen first.
    pub fn known_buses(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let from_devices = self.devices.iter().filter_map(|d| d.bus.clone());
        for bus in self.bus_names.iter().cloned().chain(from_devices) {
            if !out.iter().any(|b| b.eq_ignore_ascii_case(&bus)) {
                out.push(bus);
            }
        }
        out
    }

    pub fn field(&self, key: &str) -> String {
        self.by_field
            .get(key)
            .cloned()
            .unwrap_or_else(|| fallback_name(key))
    }

    fn can_device(&self, id: u32, bus: &str) -> Option<&Device> {
        let bus_lower = bus.to_ascii_lowercase();
        if let Some(d) = self.devices.iter().find(|d| {
            d.can == Some(id)
                && d.bus
                    .as_deref()
                    .is_some_and(|b| b.to_ascii_lowercase() == bus_lower)
        }) {
            return Some(d);
        }
        if let Some(d) = self
            .devices
            .iter()
            .find(|d| d.can == Some(id) && d.bus.is_none())
        {
            return Some(d);
        }
        // SystemCore hoot logs use "All networks" for combined CAN buses; fall back to a
        // unique CAN ID match when no bus-specific match exists.
        if bus_lower == "all networks" {
            let mut matches = self.devices.iter().filter(|d| d.can == Some(id));
            if let (Some(first), None) = (matches.next(), matches.next()) {
                return Some(first);
            }
        }
        None
    }
}

fn fallback_name(field: &str) -> String {
    field
        .trim_start_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(field)
        .to_string()
}

#[derive(Debug, Deserialize)]
struct NamesFile {
    #[serde(default)]
    devices: Vec<Device>,
    #[serde(default)]
    buses: Vec<wiring::BusSpec>,
}

#[derive(Debug, Clone, Deserialize)]
struct Device {
    name: String,
    can: Option<u32>,
    bus: Option<String>,
    #[serde(default)]
    fields: Vec<String>,
    #[serde(rename = "type", default)]
    kind: Option<wiring::DeviceType>,
    #[serde(default)]
    pdh: Option<u32>,
    #[serde(default)]
    group: Option<String>,
}

/// Where the Names File for this Rules File lives: the Rules File's `names:`, else
/// `names.yaml` beside it. The file may not exist yet.
pub fn names_path(rules_path: &Path, ruleset: &Ruleset) -> PathBuf {
    let dir = rules_path.parent().unwrap_or(Path::new("."));
    match &ruleset.names {
        Some(rel) => dir.join(rel),
        None => dir.join("names.yaml"),
    }
}

/// Parse Names File text the way Reports do, so an edit can be checked before it's saved.
pub fn parse_names(text: &str) -> Result<Names> {
    let file: NamesFile = serde_yaml::from_str(text)?;
    names_from_file(file)
}

pub fn load_names(rules_path: &Path, ruleset: &Ruleset) -> Result<Names> {
    let path = names_path(rules_path, ruleset);
    if ruleset.names.is_none() && !path.is_file() {
        return Ok(Names::default());
    }
    let text = fs::read_to_string(&path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    let file: NamesFile =
        serde_yaml::from_str(&text).map_err(|e| format!("parsing {}: {e}", path.display()))?;
    names_from_file(file).map_err(|e| format!("{}: {e}", path.display()).into())
}

fn names_from_file(file: NamesFile) -> Result<Names> {
    let mut names = Names::default();
    let specs: Vec<wiring::DeviceSpec<'_>> = file
        .devices
        .iter()
        .map(|d| wiring::DeviceSpec {
            name: &d.name,
            can: d.can,
            bus: d.bus.as_deref(),
            kind: d.kind,
            pdh: d.pdh,
            group: d.group.as_deref(),
            fields: &d.fields,
        })
        .collect();
    names.wiring = wiring::Layout::build(&file.buses, &specs)?;
    names.bus_names = file.buses.iter().map(|b| b.name.clone()).collect();
    for device in file.devices {
        for field in &device.fields {
            names.by_field.insert(field.clone(), device.name.clone());
        }
        names.devices.push(device);
    }
    Ok(names)
}

#[derive(Debug)]
struct HootFile {
    path: PathBuf,
    bus: String,
    file_name: String,
}

fn sibling_hoots(wpilog: &Path) -> Vec<HootFile> {
    let Some(dir) = wpilog.parent() else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        if !name.ends_with(".hoot") {
            continue;
        }
        if let (Some(log_t), Some(hoot_t)) = (
            wpilog
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(timeline::parse_stamp),
            timeline::parse_stamp(&name),
        ) {
            if (log_t - hoot_t).abs() > 30 * 60 {
                continue;
            }
        }
        out.push(HootFile {
            path: path.clone(),
            bus: hoot_bus_label(&path, &name),
            file_name: name,
        });
    }
    out.sort_by(|a, b| a.bus.cmp(&b.bus));
    out
}

fn hoot_bus_label(path: &Path, file_name: &str) -> String {
    if let Ok(mut file) = fs::File::open(path) {
        let mut buf = [0u8; 256];
        if let Ok(n) = file.read(&mut buf) {
            if let Some(banner) = first_ascii_run(&buf[..n], 4) {
                return shorten_bus_banner(&banner);
            }
        }
    }
    if file_name.contains("_rio_") {
        "rio".into()
    } else {
        "canivore".into()
    }
}

fn shorten_bus_banner(banner: &str) -> String {
    let lower = banner.to_ascii_lowercase();
    if lower.contains("roborio") {
        "rio".into()
    } else if lower.contains("canivore") {
        "canivore".into()
    } else {
        banner.to_string()
    }
}

fn first_ascii_run(bytes: &[u8], min: usize) -> Option<String> {
    let mut start = None;
    for (i, b) in bytes.iter().enumerate() {
        let ok = *b >= 32 && *b <= 126;
        if ok && start.is_none() {
            start = Some(i);
        } else if !ok {
            if let Some(s) = start {
                if i - s >= min {
                    return Some(String::from_utf8_lossy(&bytes[s..i]).into_owned());
                }
            }
            start = None;
        }
    }
    None
}

pub fn discover_wpilogs(path: &Path) -> Result<Vec<PathBuf>> {
    if path.is_file() {
        return Ok(vec![path.to_path_buf()]);
    }
    if !path.is_dir() {
        return Err(format!("path not found: {}", path.display()).into());
    }
    let mut akit = Vec::new();
    let mut any = Vec::new();
    visit_wpilogs(path, &mut akit, &mut any)?;
    akit.sort();
    any.sort();
    if !akit.is_empty() {
        Ok(akit)
    } else {
        Ok(any)
    }
}

fn visit_wpilogs(dir: &Path, akit: &mut Vec<PathBuf>, any: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            visit_wpilogs(&path, akit, any)?;
            continue;
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if !name.ends_with(".wpilog") {
            continue;
        }
        any.push(path.clone());
        if name.starts_with("akit_") {
            akit.push(path);
        }
    }
    Ok(())
}

// --- ruleset ---------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum PhotonHostSpec {
    Host(String),
    Detailed {
        host: String,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        user: Option<String>,
        #[serde(default)]
        password: Option<String>,
        #[serde(default)]
        logs: Option<String>,
    },
}

#[derive(Debug, Deserialize)]
pub struct Ruleset {
    name: String,
    #[serde(default)]
    names: Option<String>,
    #[serde(default)]
    pub photon: Vec<PhotonHostSpec>,
    #[serde(default)]
    header: HeaderFields,
    #[serde(default)]
    practice_match_mode: Option<String>,
    #[serde(default)]
    practice_match_modes: Vec<String>,
    enabled_field: Option<String>,
    #[serde(default)]
    only_when_enabled: bool,
    /// When `None` (default), older `rules.yaml` files that define no `when: live` rules fall
    /// back to the built-in Live Watch rules. Set `live_defaults: false` to disable Live Watch
    /// rules completely when none are listed.
    #[serde(default)]
    pub live_defaults: Option<bool>,
    rules: Vec<Rule>,
    /// Folder the rules file came from (the Deploy Directory), for finding the robot project.
    #[serde(skip)]
    dir: Option<PathBuf>,
    /// True when loaded from the embedded built-in default ruleset (no `rules.yaml` on disk).
    #[serde(skip)]
    pub using_builtin: bool,
}

impl Ruleset {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    pub fn set_dir(&mut self, dir: Option<PathBuf>) {
        self.dir = dir;
    }

    /// True if this Ruleset explicitly defines at least one Live Watch rule (`when: live` / `all`).
    pub fn has_live_rules(&self) -> bool {
        self.rules.iter().any(|r| r.applies.runs_live())
    }

    /// Whether Live Watch should fall back to built-in Live Watch rules for this Ruleset
    /// (true when `rules.yaml` has no `when: live` rules and `live_defaults != Some(false)`).
    pub fn uses_builtin_live_fallback(&self) -> bool {
        !self.has_live_rules() && self.live_defaults != Some(false)
    }
}

const VAR_VALUE: u64 = 1 << 0;
const VAR_MIN: u64 = 1 << 1;
const VAR_MAX: u64 = 1 << 2;
const VAR_LAST: u64 = 1 << 3;
const VAR_FIRST: u64 = 1 << 4;
const VAR_DELTA: u64 = 1 << 5;
const VAR_COUNT: u64 = 1 << 6;
const VAR_FIELD: u64 = 1 << 7;
const VAR_NAME: u64 = 1 << 8;
const VAR_BAD_S: u64 = 1 << 9;
const VAR_TRUE_S: u64 = 1 << 10;
const VAR_FALSE_S: u64 = 1 << 11;
const VAR_OK: u64 = 1 << 12;
const VAR_OHMS: u64 = 1 << 13;
const VAR_MOHMS: u64 = 1 << 14;
const VAR_WINDOWS: u64 = 1 << 15;
const VAR_DEVICE: u64 = 1 << 16;
const VAR_CAN: u64 = 1 << 17;
const VAR_BUS: u64 = 1 << 18;
const VAR_REBOOTS: u64 = 1 << 19;
const VAR_SESSIONS: u64 = 1 << 20;
const VAR_GAP_S: u64 = 1 << 21;
const VAR_MAX_GAP_S: u64 = 1 << 22;
const VAR_GAP_COUNT: u64 = 1 << 23;
const VAR_COVERED_S: u64 = 1 << 24;
const VAR_WINDOW_S: u64 = 1 << 25;
const VAR_FILES: u64 = 1 << 26;
const VAR_MISSING: u64 = 1 << 27;
const VAR_SOURCE: u64 = 1 << 28;
const VAR_PLAY_REBOOTS: u64 = 1 << 29;
const VAR_PLAY_MAX_GAP_S: u64 = 1 << 30;
const VAR_EARLY_REBOOTS: u64 = 1 << 31;
const VAR_I_STATIC_A: u64 = 1 << 32;
const VAR_VISCOUS: u64 = 1 << 33;
const VAR_RIPPLE_A: u64 = 1 << 34;
const VAR_R2: u64 = 1 << 35;
const VAR_TEMP_C: u64 = 1 << 36;
const VAR_LEVELS: u64 = 1 << 37;
const VAR_ASYM_A: u64 = 1 << 38;
const VAR_ERRORS: u64 = 1 << 39;
const VAR_WARNINGS: u64 = 1 << 40;
const VAR_CRASHES: u64 = 1 << 41;
const VAR_CODES: u64 = 1 << 42;
const VAR_HAS_BASELINE: u64 = 1 << 43;
const VAR_BASELINE: u64 = 1 << 44;
const VAR_BASELINE_DELTA: u64 = 1 << 45;
const VAR_BASELINE_PCT: u64 = 1 << 46;

#[derive(Debug)]
struct CompiledExpr {
    program: cel::Program,
    vars: u64,
}

impl CompiledExpr {
    fn compile(src: &str) -> std::result::Result<Self, String> {
        let program = cel::Program::compile(src).map_err(|e| e.to_string())?;
        let mut vars = 0u64;
        for v in program.references().variables() {
            vars |= match v {
                "value" => VAR_VALUE,
                "min" => VAR_MIN,
                "max" => VAR_MAX,
                "last" => VAR_LAST,
                "first" => VAR_FIRST,
                "delta" => VAR_DELTA,
                "count" => VAR_COUNT,
                "field" => VAR_FIELD,
                "name" => VAR_NAME,
                "bad_s" => VAR_BAD_S,
                "true_s" => VAR_TRUE_S,
                "false_s" => VAR_FALSE_S,
                "ok" => VAR_OK,
                "ohms" => VAR_OHMS,
                "mohms" => VAR_MOHMS,
                "windows" => VAR_WINDOWS,
                "device" => VAR_DEVICE,
                "can" => VAR_CAN,
                "bus" => VAR_BUS,
                "reboots" => VAR_REBOOTS,
                "sessions" => VAR_SESSIONS,
                "gap_s" => VAR_GAP_S,
                "max_gap_s" => VAR_MAX_GAP_S,
                "gap_count" => VAR_GAP_COUNT,
                "covered_s" => VAR_COVERED_S,
                "window_s" => VAR_WINDOW_S,
                "files" => VAR_FILES,
                "missing" => VAR_MISSING,
                "source" => VAR_SOURCE,
                "play_reboots" => VAR_PLAY_REBOOTS,
                "play_max_gap_s" => VAR_PLAY_MAX_GAP_S,
                "early_reboots" => VAR_EARLY_REBOOTS,
                "i_static_a" => VAR_I_STATIC_A,
                "viscous" => VAR_VISCOUS,
                "ripple_a" => VAR_RIPPLE_A,
                "r2" => VAR_R2,
                "temp_c" => VAR_TEMP_C,
                "levels" => VAR_LEVELS,
                "asym_a" => VAR_ASYM_A,
                "errors" => VAR_ERRORS,
                "warnings" => VAR_WARNINGS,
                "crashes" => VAR_CRASHES,
                "codes" => VAR_CODES,
                "has_baseline" => VAR_HAS_BASELINE,
                "baseline" => VAR_BASELINE,
                "baseline_delta" => VAR_BASELINE_DELTA,
                "baseline_pct" => VAR_BASELINE_PCT,
                _ => 0,
            };
        }
        Ok(Self { program, vars })
    }
}

impl Ruleset {
    fn compile_rules(&mut self) -> Result<()> {
        let mut dedup: HashMap<String, Arc<CompiledExpr>> = HashMap::new();
        for rule in &mut self.rules {
            if let Some(explicit) = rule.when_raw {
                rule.applies = explicit;
            } else if rule.check.is_live_only() {
                rule.applies = RuleWhen::LIVE;
            } else {
                rule.applies = RuleWhen::BOTH;
            }
            if rule.check == CheckKind::Versions && rule.version_components().is_empty() {
                return Err(format!(
                    "rule '{}': versions check requires component or components",
                    rule.id
                )
                .into());
            }
            if rule.check == CheckKind::Friction {
                if rule.motors.is_empty() {
                    return Err(format!("rule '{}': friction needs motors", rule.id).into());
                }
                for m in &mut rule.motors {
                    m.resolve()
                        .map_err(|e| format!("rule '{}': {e}", rule.id))?;
                }
            }
            if let Some(spec) = &rule.baseline {
                spec.validate(&rule.id)?;
            }
            if let Some(expr) = &rule.expr {
                if rule.op.is_some() || rule.value.is_some() {
                    return Err(format!(
                        "rule '{}': cannot specify both expr and op/value",
                        rule.id
                    )
                    .into());
                }
                let compiled = if let Some(existing) = dedup.get(expr) {
                    Arc::clone(existing)
                } else {
                    let c = Arc::new(CompiledExpr::compile(expr).map_err(|e| {
                        format!("rule '{}': invalid CEL expr '{}': {e}", rule.id, expr)
                    })?);
                    dedup.insert(expr.clone(), Arc::clone(&c));
                    c
                };
                rule.compiled_expr = Some(compiled);
            } else if matches!(
                rule.check,
                CheckKind::Min | CheckKind::Max | CheckKind::Last | CheckKind::Delta
            ) && (rule.op.is_none() || rule.value.is_none())
                && !rule
                    .baseline
                    .as_ref()
                    .is_some_and(BaselineSpec::has_thresholds)
            {
                return Err(format!(
                    "rule '{}': numeric check requires expr, op+value, or baseline thresholds",
                    rule.id
                )
                .into());
            }
        }
        Ok(())
    }

    /// AdvantageScope / WPILib signal paths associated with a Rule (for jumping straight from a
    /// Failure into AdvantageScope).
    pub fn rule_fields(&self, rule_id: &str, names: Option<&Names>) -> Vec<String> {
        let Some(rule) = self.rules.iter().find(|r| r.id == rule_id) else {
            return Vec::new();
        };
        let mut out: Vec<String> = Vec::new();
        let mut push = |f: String| {
            if !f.is_empty() && !out.iter().any(|e| e == &f) {
                out.push(f);
            }
        };
        for f in rule.field_names() {
            push(f.to_string());
        }
        match rule.check {
            CheckKind::PathResistance => {
                push("/SystemStats/BatteryVoltage".into());
                push("/PowerDistribution/Voltage".into());
            }
            CheckKind::Reboot => {
                if let Some(f) = &self.enabled_field {
                    push(f.clone());
                } else {
                    push("/DriverStation/Enabled".into());
                }
                push(FMS_ATTACHED_FIELD.into());
                push("/SystemStats/BatteryVoltage".into());
            }
            CheckKind::Wiring => {
                if let Some(layout) = names.and_then(|n| n.wiring.as_ref()) {
                    for f in layout.log_fields() {
                        push(f);
                    }
                }
            }
            CheckKind::PhotonVersion if rule.field.is_none() => {
                push(GIT_SHA_FIELD.into());
            }
            _ => {}
        }
        out
    }
}

#[derive(Debug, Default, Clone, Deserialize)]
struct HeaderFields {
    event: Option<String>,
    match_number: Option<String>,
    #[serde(rename = "match")]
    match_alias: Option<String>,
    #[serde(default)]
    utility_mode: Option<String>,
    #[serde(default)]
    utility_modes: Vec<String>,
    #[serde(default)]
    practice_match_mode: Option<String>,
    #[serde(default)]
    practice_match_modes: Vec<String>,
}

impl Ruleset {
    /// Utility Mode names that run Postmatch checks without FMS. Defaults to `["PracticeMatch"]`.
    /// Setting `practice_match_mode: ""` or `"none"` with no `practice_match_modes` disables it.
    pub fn practice_match_modes(&self) -> Vec<String> {
        let single = self
            .header
            .practice_match_mode
            .as_deref()
            .or(self.practice_match_mode.as_deref());
        let list_configured =
            !self.header.practice_match_modes.is_empty() || !self.practice_match_modes.is_empty();
        if single.is_none() && !list_configured {
            return vec![DEFAULT_PRACTICE_MATCH_MODE.to_string()];
        }
        let mut out: Vec<String> = Vec::new();
        for raw in single
            .into_iter()
            .chain(self.header.practice_match_modes.iter().map(String::as_str))
            .chain(self.practice_match_modes.iter().map(String::as_str))
        {
            let t = raw.trim();
            if !t.is_empty()
                && !t.eq_ignore_ascii_case("none")
                && !t.eq_ignore_ascii_case("false")
                && !out.iter().any(|m| m.eq_ignore_ascii_case(t))
            {
                out.push(t.to_string());
            }
        }
        out
    }

    pub fn is_practice_match_mode(&self, raw: &str) -> bool {
        let t = raw.trim();
        if t.is_empty() || t.eq_ignore_ascii_case("none") || t.eq_ignore_ascii_case("false") {
            return false;
        }
        self.practice_match_modes()
            .iter()
            .any(|m| m.eq_ignore_ascii_case(t))
    }
}

pub fn is_practice_match_mode(ruleset: Option<&Ruleset>, raw: &str) -> bool {
    match ruleset {
        Some(rs) => rs.is_practice_match_mode(raw),
        None => raw.trim().eq_ignore_ascii_case(DEFAULT_PRACTICE_MATCH_MODE),
    }
}

pub fn default_practice_match_mode(ruleset: Option<&Ruleset>) -> String {
    ruleset
        .and_then(|rs| rs.practice_match_modes().into_iter().next())
        .unwrap_or_else(|| DEFAULT_PRACTICE_MATCH_MODE.to_string())
}

pub fn practice_match_label(seq: usize, start_unix: i64) -> String {
    if let Some(hm) = timeline::pacific_hm(start_unix) {
        format!("Practice Match #{seq} · {hm}")
    } else {
        format!("Practice Match #{seq}")
    }
}

impl HeaderFields {
    fn match_field(&self) -> Option<&str> {
        self.match_number.as_deref().or(self.match_alias.as_deref())
    }

    fn utility_mode_field(&self) -> &str {
        self.utility_mode.as_deref().unwrap_or(UTILITY_MODE_FIELD)
    }

    fn is_utility_mode_active(&self, raw: &str) -> bool {
        let t = raw.trim();
        if t.is_empty() || t.eq_ignore_ascii_case("none") || t.eq_ignore_ascii_case("false") {
            return false;
        }
        if self.utility_modes.is_empty() {
            true
        } else {
            self.utility_modes.iter().any(|m| m.eq_ignore_ascii_case(t))
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SampleWindow {
    Enabled,
    Full,
    UtilityMode,
}

#[derive(Debug, Deserialize)]
pub struct Rule {
    pub id: String,
    pub title: String,
    #[allow(dead_code)]
    #[serde(default)]
    severity: Severity,
    pub(crate) field: Option<String>,
    #[serde(default)]
    pub(crate) fields: Vec<String>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    sources: Vec<String>,
    pub(crate) check: CheckKind,
    pub(crate) op: Option<Op>,
    pub(crate) value: Option<f64>,
    #[serde(default)]
    expr: Option<String>,
    #[serde(skip)]
    compiled_expr: Option<Arc<CompiledExpr>>,
    #[serde(default)]
    window: Option<SampleWindow>,
    when_enabled: Option<bool>,
    #[serde(rename = "when", default)]
    when_raw: Option<RuleWhen>,
    #[serde(skip)]
    pub(crate) applies: RuleWhen,
    /// Only run this Prematch Rule for a matching Utility Mode (case-insensitive).
    #[serde(default)]
    utility_mode: Option<String>,
    #[serde(default)]
    utility_modes: Vec<String>,
    #[serde(default)]
    pub(crate) on_missing: OnMissing,
    pub(crate) note: Option<String>,
    /// `photon`: when this Rule fails in a Match, explain each failure from the PhotonVision
    /// coprocessor's own logs (lost power, crashed, network, camera).
    #[serde(default)]
    explain: Option<String>,
    /// `versions`: single component to verify (e.g. `os_image`, `java`, `photonvision`, `phoenix_firmware`).
    #[serde(default)]
    pub(crate) component: Option<String>,
    /// `versions`: multiple components to verify under one Rule.
    #[serde(default)]
    pub(crate) components: Vec<String>,
    /// `versions`: expectations (`match`, `year_of`, `compatible_with`, `pinned`, `min`, `min_of`, `same_per_model`, ...).
    #[serde(default)]
    pub(crate) expect: VersionExpect,
    /// Live Watch (`never_answered`, `device_dropout`): seconds before latching failure.
    #[serde(default)]
    pub(crate) timeout_s: Option<f64>,
    /// Live Watch (`comms_disable`): grace window (ms) after disable before DS detach is ignored.
    #[serde(default)]
    pub(crate) grace_ms: Option<u64>,
    /// Live Watch (`device_dropout`): consecutive missing opt-in diag scans before failing.
    #[serde(default)]
    pub(crate) missing_scans: Option<u8>,
    /// Live Watch: optional case-insensitive substrings to ignore for subject matching.
    #[serde(default)]
    pub(crate) ignore_patterns: Vec<String>,
    min_amps: Option<f64>,
    min_drop_volts: Option<f64>,
    max_current_cv: Option<f64>,
    window_ms: Option<u64>,
    /// `wiring`: a silence at least this long is a dropout.
    min_dropout_ms: Option<u64>,
    /// `wiring`: ignore silences this soon after a hoot log starts (boot).
    startup_grace_ms: Option<u64>,
    /// `friction`: the motors to fit.
    #[serde(default)]
    motors: Vec<FrictionMotor>,
    /// `friction`: ignore the start of each voltage level while the motor settles.
    settle_ms: Option<u64>,
    /// `friction`: a voltage level shorter than this (settle included) is not used.
    min_level_ms: Option<u64>,
    /// `friction`: levels below this many volts are ignored (the motor may not turn).
    min_volts: Option<f64>,
    /// `ds_errors`: error codes that never count (e.g. a known, harmless vendor warning).
    #[serde(default)]
    ignore_codes: Vec<i32>,
    /// Optional display unit for numeric measurements (e.g. "V", "A", "Ω").
    #[serde(default)]
    unit: Option<String>,
    /// Optional opt-in baseline comparison (for Prematch friction/wear checks).
    /// Leave unset for feedforward and normal rules that never depend on baselines.
    #[serde(default)]
    baseline: Option<BaselineSpec>,
}

/// One motor for the `friction` check. `prefix` fills in AdvantageKit-style fields
/// (`{prefix}Velocity`, `{prefix}StatorCurrent`, `{prefix}AppliedVoltage`, `{prefix}TempCelsius`);
/// any field given explicitly wins.
#[derive(Debug, Clone, Deserialize)]
struct FrictionMotor {
    name: String,
    #[serde(default)]
    prefix: Option<String>,
    #[serde(default)]
    velocity: Option<String>,
    #[serde(default)]
    current: Option<String>,
    #[serde(default)]
    voltage: Option<String>,
    #[serde(default)]
    temp: Option<String>,
}

impl FrictionMotor {
    /// Fill missing fields from `prefix`. Temperature stays optional.
    fn resolve(&mut self) -> std::result::Result<(), String> {
        if let Some(p) = self.prefix.clone() {
            self.velocity.get_or_insert_with(|| format!("{p}Velocity"));
            self.current
                .get_or_insert_with(|| format!("{p}StatorCurrent"));
            self.voltage
                .get_or_insert_with(|| format!("{p}AppliedVoltage"));
            self.temp.get_or_insert_with(|| format!("{p}TempCelsius"));
        }
        if self.velocity.is_none() || self.current.is_none() || self.voltage.is_none() {
            return Err(format!(
                "friction motor '{}' needs prefix or velocity/current/voltage fields",
                self.name
            ));
        }
        Ok(())
    }
}

impl Rule {
    pub(crate) fn field_names(&self) -> Vec<&str> {
        let mut names = Vec::new();
        if let Some(f) = self.field.as_deref() {
            names.push(f);
        }
        for f in &self.fields {
            names.push(f.as_str());
        }
        for m in &self.motors {
            for f in [&m.velocity, &m.current, &m.voltage, &m.temp]
                .into_iter()
                .flatten()
            {
                names.push(f.as_str());
            }
        }
        names
    }

    pub(crate) fn version_components(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(c) = &self.component {
            let norm = versions::normalize_component_name(c);
            if !norm.is_empty() {
                out.push(norm);
            }
        }
        for c in &self.components {
            let norm = versions::normalize_component_name(c);
            if !norm.is_empty() && !out.contains(&norm) {
                out.push(norm);
            }
        }
        out
    }

    fn source_names(&self) -> Vec<&str> {
        let mut names = Vec::new();
        if let Some(s) = self.source.as_deref() {
            names.push(s);
        }
        for s in &self.sources {
            names.push(s.as_str());
        }
        names
    }

    fn effective_window(&self, ruleset: &Ruleset) -> SampleWindow {
        if let Some(w) = self.window {
            return w;
        }
        if self.when_enabled.unwrap_or(ruleset.only_when_enabled) {
            SampleWindow::Enabled
        } else {
            SampleWindow::Full
        }
    }

    fn has_utility_mode_filter(&self) -> bool {
        self.utility_mode.is_some() || !self.utility_modes.is_empty()
    }

    fn matches_utility_mode_name(&self, mode: &str) -> bool {
        self.utility_mode
            .as_deref()
            .is_some_and(|m| m.eq_ignore_ascii_case(mode))
            || self
                .utility_modes
                .iter()
                .any(|m| m.eq_ignore_ascii_case(mode))
    }

    fn matches_utility_mode(&self, active_mode: Option<&str>, log_modes: &[String]) -> bool {
        if !self.has_utility_mode_filter() {
            return true;
        }
        match active_mode {
            Some(m) => self.matches_utility_mode_name(m),
            None => log_modes.iter().any(|m| self.matches_utility_mode_name(m)),
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
enum Severity {
    #[default]
    Fail,
    Warn,
    Info,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportKind {
    Prematch,
    Postmatch,
}

impl ReportKind {
    pub fn file_name(self) -> &'static str {
        match self {
            Self::Prematch => PREMATCH_REPORT,
            Self::Postmatch => POSTMATCH_REPORT,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuleWhen {
    pub prematch: bool,
    pub postmatch: bool,
    pub live: bool,
}

impl Default for RuleWhen {
    fn default() -> Self {
        Self::BOTH
    }
}

impl RuleWhen {
    pub const PREMATCH: Self = Self {
        prematch: true,
        postmatch: false,
        live: false,
    };
    pub const POSTMATCH: Self = Self {
        prematch: false,
        postmatch: true,
        live: false,
    };
    pub const BOTH: Self = Self {
        prematch: true,
        postmatch: true,
        live: false,
    };
    pub const LIVE: Self = Self {
        prematch: false,
        postmatch: false,
        live: true,
    };
    pub const ALL: Self = Self {
        prematch: true,
        postmatch: true,
        live: true,
    };

    pub fn runs(self, kind: ReportKind) -> bool {
        match kind {
            ReportKind::Prematch => self.prematch,
            ReportKind::Postmatch => self.postmatch,
        }
    }

    pub fn runs_live(self) -> bool {
        self.live
    }

    pub fn runs_offline(self) -> bool {
        self.prematch || self.postmatch
    }

    fn from_token(s: &str) -> std::result::Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "prematch" => Ok(Self::PREMATCH),
            "postmatch" => Ok(Self::POSTMATCH),
            "both" => Ok(Self::BOTH),
            "live" | "live_watch" => Ok(Self::LIVE),
            "all" => Ok(Self::ALL),
            other => Err(format!(
                "unknown when: '{other}' (expected prematch, postmatch, both, live, or all)"
            )),
        }
    }
}

impl<'de> Deserialize<'de> for RuleWhen {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum RawWhen {
            One(String),
            Many(Vec<String>),
        }
        match RawWhen::deserialize(deserializer)? {
            RawWhen::One(s) => RuleWhen::from_token(&s).map_err(serde::de::Error::custom),
            RawWhen::Many(list) => {
                if list.is_empty() {
                    return Err(serde::de::Error::custom("when list cannot be empty"));
                }
                let mut acc = RuleWhen {
                    prematch: false,
                    postmatch: false,
                    live: false,
                };
                for item in list {
                    let w = RuleWhen::from_token(&item).map_err(serde::de::Error::custom)?;
                    acc.prematch |= w.prematch;
                    acc.postmatch |= w.postmatch;
                    acc.live |= w.live;
                }
                Ok(acc)
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CheckKind {
    Min,
    Max,
    Last,
    Delta,
    NeverTrue,
    AlwaysTrue,
    PathResistance,
    Reboot,
    SourceGap,
    Wiring,
    CanIds,
    Friction,
    /// Legacy alias for `check: versions` on `photonvision` vs `photonlib`.
    PhotonVersion,
    /// Unified version & firmware checks across OS image, WPILib, Java, PhotonVision, and Phoenix devices.
    Versions,
    /// Errors the Driver Station logged (`DS:/Dscomm/Console/ErrorInfo`), Postmatch only.
    DsErrors,
    /// Live Watch checks (also configurable in `rules.yaml` with `when: live`).
    NeverAnswered,
    DeviceDropout,
    Brownout,
    CanBusOff,
    CommsDisable,
    CodeCrash,
}

impl CheckKind {
    pub(crate) fn is_live_only(self) -> bool {
        matches!(
            self,
            Self::NeverAnswered
                | Self::DeviceDropout
                | Self::Brownout
                | Self::CanBusOff
                | Self::CommsDisable
                | Self::CodeCrash
        )
    }
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Op {
    Gte,
    Lte,
    Gt,
    Lt,
    Eq,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub(crate) enum OnMissing {
    Skip,
    #[default]
    Fail,
}

// --- wpilog ----------------------------------------------------------------

#[derive(Debug, Clone)]
enum Series {
    Bool(Vec<(u64, bool)>),
    Number(Vec<(u64, f64)>),
    Text(Vec<(u64, String)>),
}

impl Series {
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn len(&self) -> usize {
        match self {
            Series::Bool(v) => v.len(),
            Series::Number(v) => v.len(),
            Series::Text(v) => v.len(),
        }
    }

    fn extend_from(&mut self, other: Series) {
        match (self, other) {
            (Series::Bool(a), Series::Bool(b)) => a.extend(b),
            (Series::Number(a), Series::Number(b)) => a.extend(b),
            (Series::Text(a), Series::Text(b)) => a.extend(b),
            _ => {}
        }
    }

    fn ts_at(&self, i: usize) -> u64 {
        match self {
            Series::Bool(v) => v[i].0,
            Series::Number(v) => v[i].0,
            Series::Text(v) => v[i].0,
        }
    }

    fn bool_at(&self, i: usize) -> Option<bool> {
        match self {
            Series::Bool(v) => Some(v[i].1),
            Series::Number(v) => Some(v[i].1 != 0.0),
            Series::Text(v) => text_as_bool(&v[i].1),
        }
    }

    fn text_at(&self, i: usize) -> String {
        match self {
            Series::Text(v) => v[i].1.clone(),
            Series::Number(v) => format_number(v[i].1),
            Series::Bool(v) => v[i].1.to_string(),
        }
    }

    fn last_text(&self) -> Option<String> {
        let len = self.len();
        if len == 0 {
            None
        } else {
            Some(self.text_at(len - 1))
        }
    }

    fn any_true(&self) -> bool {
        match self {
            Series::Bool(v) => v.iter().any(|(_, b)| *b),
            Series::Number(v) => v.iter().any(|(_, n)| *n != 0.0),
            Series::Text(v) => v.iter().any(|(_, s)| text_as_bool(s) == Some(true)),
        }
    }

    fn as_numeric_cow(&self) -> Cow<'_, [(u64, f64)]> {
        match self {
            Series::Number(v) => Cow::Borrowed(v.as_slice()),
            Series::Bool(v) => Cow::Owned(
                v.iter()
                    .map(|&(ts, b)| (ts, if b { 1.0 } else { 0.0 }))
                    .collect(),
            ),
            Series::Text(v) => Cow::Owned(
                v.iter()
                    .filter_map(|(ts, s)| s.parse::<f64>().ok().map(|n| (*ts, n)))
                    .collect(),
            ),
        }
    }
}

fn text_as_bool(s: &str) -> Option<bool> {
    match s.to_ascii_lowercase().as_str() {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

struct LogData {
    leftover: usize,
    series: BTreeMap<String, Series>,
}

fn read_wpilog(path: &Path, wanted: &HashSet<String>) -> Result<LogData> {
    read_wpilog_with(path, |name| wanted.contains(name))
}

fn read_wpilog_with<F>(path: &Path, keep_name: F) -> Result<LogData>
where
    F: Fn(&str) -> bool,
{
    let bytes = fs::read(path).map_err(|e| format!("opening {}: {e}", path.display()))?;
    parse_wpilog_with(&bytes, keep_name)
}

#[cfg(test)]
fn parse_wpilog(bytes: &[u8], wanted: &HashSet<String>) -> Result<LogData> {
    parse_wpilog_with(bytes, |name| wanted.contains(name))
}

#[derive(Clone, Copy)]
enum EntryType {
    Bool,
    Int64,
    Float,
    Double,
    Text,
}

impl EntryType {
    fn from_str(ty: &str) -> Option<Self> {
        match ty {
            "boolean" => Some(Self::Bool),
            "int64" => Some(Self::Int64),
            "float" => Some(Self::Float),
            "double" => Some(Self::Double),
            "string" => Some(Self::Text),
            _ => None,
        }
    }

    fn new_series(self) -> Series {
        match self {
            Self::Bool => Series::Bool(Vec::new()),
            Self::Int64 | Self::Float | Self::Double => Series::Number(Vec::new()),
            Self::Text => Series::Text(Vec::new()),
        }
    }
}

struct KeptEntry {
    name: String,
    ty: EntryType,
    active: bool,
    series: Series,
}

impl KeptEntry {
    #[inline]
    fn push_record(&mut self, ts: u64, payload: &[u8]) {
        match (self.ty, &mut self.series) {
            (EntryType::Bool, Series::Bool(v)) => {
                if let Some(&b) = payload.first() {
                    v.push((ts, b != 0));
                }
            }
            (EntryType::Double, Series::Number(v)) if payload.len() >= 8 => {
                let n = f64::from_le_bytes(payload[0..8].try_into().unwrap());
                v.push((ts, n));
            }
            (EntryType::Float, Series::Number(v)) if payload.len() >= 4 => {
                let n = f32::from_le_bytes(payload[0..4].try_into().unwrap()) as f64;
                v.push((ts, n));
            }
            (EntryType::Int64, Series::Number(v)) if payload.len() >= 8 => {
                let n = i64::from_le_bytes(payload[0..8].try_into().unwrap()) as f64;
                v.push((ts, n));
            }
            (EntryType::Text, Series::Text(v)) => {
                v.push((ts, String::from_utf8_lossy(payload).into_owned()));
            }
            _ => {}
        }
    }
}

fn parse_wpilog_with<F>(bytes: &[u8], keep_name: F) -> Result<LogData>
where
    F: Fn(&str) -> bool,
{
    if bytes.len() < 12 || &bytes[0..6] != b"WPILOG" {
        return Err("not a WPILOG file (missing magic)".into());
    }
    let version = u16::from_le_bytes([bytes[6], bytes[7]]);
    let major = version >> 8;
    if major != 1 {
        return Err(format!("unsupported WPILOG version {major}.x").into());
    }
    let extra_len = u32::from_le_bytes(bytes[8..12].try_into()?) as usize;
    let mut pos = 12;
    if pos + extra_len > bytes.len() {
        return Err("truncated WPILOG header".into());
    }
    pos += extra_len;

    const FAST_LIMIT: usize = 65_536;
    let mut fast: Vec<Option<KeptEntry>> = Vec::new();
    let mut overflow: HashMap<u32, KeptEntry> = HashMap::new();

    while pos < bytes.len() {
        match read_record(bytes, &mut pos) {
            Ok(None) => break,
            Ok(Some(rec)) => {
                if rec.entry_id == 0 {
                    apply_control(
                        rec.payload,
                        &mut fast,
                        &mut overflow,
                        FAST_LIMIT,
                        &keep_name,
                    );
                    continue;
                }
                let idx = rec.entry_id as usize;
                let slot = if idx < fast.len() {
                    fast[idx].as_mut()
                } else if idx >= FAST_LIMIT {
                    overflow.get_mut(&rec.entry_id)
                } else {
                    None
                };
                if let Some(entry) = slot {
                    if entry.active {
                        entry.push_record(rec.timestamp, rec.payload);
                    }
                }
            }
            Err(RecordError::Truncated) => break,
        }
    }

    let mut series: BTreeMap<String, Series> = BTreeMap::new();
    for entry in fast.into_iter().flatten().chain(overflow.into_values()) {
        if !entry.series.is_empty() {
            match series.get_mut(&entry.name) {
                Some(existing) => existing.extend_from(entry.series),
                None => {
                    series.insert(entry.name, entry.series);
                }
            }
        }
    }

    Ok(LogData {
        leftover: bytes.len().saturating_sub(pos),
        series,
    })
}

struct Record<'a> {
    entry_id: u32,
    timestamp: u64,
    payload: &'a [u8],
}

enum RecordError {
    Truncated,
}

#[inline]
fn read_record<'a>(
    bytes: &'a [u8],
    pos: &mut usize,
) -> std::result::Result<Option<Record<'a>>, RecordError> {
    if *pos >= bytes.len() {
        return Ok(None);
    }
    let header = bytes[*pos];
    *pos += 1;
    let entry_len = (header & 0x3) as usize + 1;
    let size_len = ((header >> 2) & 0x3) as usize + 1;
    let ts_len = ((header >> 4) & 0x7) as usize + 1;
    let need = entry_len + size_len + ts_len;
    if *pos + need > bytes.len() {
        return Err(RecordError::Truncated);
    }
    let entry_id = read_uint(&bytes[*pos..*pos + entry_len]) as u32;
    *pos += entry_len;
    let payload_len = read_uint(&bytes[*pos..*pos + size_len]) as usize;
    *pos += size_len;
    let timestamp = read_uint(&bytes[*pos..*pos + ts_len]);
    *pos += ts_len;
    if *pos + payload_len > bytes.len() {
        return Err(RecordError::Truncated);
    }
    let payload = &bytes[*pos..*pos + payload_len];
    *pos += payload_len;
    Ok(Some(Record {
        entry_id,
        timestamp,
        payload,
    }))
}

#[inline]
fn read_uint(bytes: &[u8]) -> u64 {
    match bytes.len() {
        1 => bytes[0] as u64,
        2 => u16::from_le_bytes([bytes[0], bytes[1]]) as u64,
        4 => u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as u64,
        8 => u64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]),
        _ => {
            let mut n = 0u64;
            for (i, b) in bytes.iter().enumerate() {
                n |= (*b as u64) << (8 * i);
            }
            n
        }
    }
}

fn apply_control<F>(
    payload: &[u8],
    fast: &mut Vec<Option<KeptEntry>>,
    overflow: &mut HashMap<u32, KeptEntry>,
    fast_limit: usize,
    keep_name: &F,
) where
    F: Fn(&str) -> bool,
{
    if payload.is_empty() {
        return;
    }
    match payload[0] {
        0 => {
            // start
            if payload.len() < 13 {
                return;
            }
            let id = u32::from_le_bytes(payload[1..5].try_into().unwrap());
            let mut p = 5;
            let Some(name) = read_len_string(payload, &mut p) else {
                return;
            };
            let Some(ty_str) = read_len_string(payload, &mut p) else {
                return;
            };
            if !keep_name(&name) {
                return;
            }
            let Some(ty) = EntryType::from_str(&ty_str) else {
                return;
            };
            let entry = KeptEntry {
                name,
                ty,
                active: true,
                series: ty.new_series(),
            };
            let idx = id as usize;
            if idx < fast_limit {
                if idx >= fast.len() {
                    fast.resize_with(idx + 1, || None);
                }
                fast[idx] = Some(entry);
            } else {
                overflow.insert(id, entry);
            }
        }
        1 => {
            if payload.len() >= 5 {
                let id = u32::from_le_bytes(payload[1..5].try_into().unwrap());
                let idx = id as usize;
                if idx < fast.len() {
                    if let Some(e) = &mut fast[idx] {
                        e.active = false;
                    }
                } else if idx >= fast_limit {
                    if let Some(e) = overflow.get_mut(&id) {
                        e.active = false;
                    }
                }
            }
        }
        _ => {}
    }
}

fn read_len_string(bytes: &[u8], pos: &mut usize) -> Option<String> {
    if *pos + 4 > bytes.len() {
        return None;
    }
    let len = u32::from_le_bytes(bytes[*pos..*pos + 4].try_into().ok()?) as usize;
    *pos += 4;
    if *pos + len > bytes.len() {
        return None;
    }
    let s = String::from_utf8_lossy(&bytes[*pos..*pos + len]).into_owned();
    *pos += len;
    Some(s)
}

// --- evaluation ------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Pass,
    Fail,
    Skip,
}

#[derive(Debug, Clone)]
struct FieldOutcome {
    field: String,
    ok: bool,
    status: FieldStatus,
    unit: Option<String>,
    baseline_eligible: bool,
    baseline: Option<BaselineComparison>,
    baseline_reason: Option<String>,
    baseline_missing_failed: bool,
}

impl FieldOutcome {
    fn plain(field: String, ok: bool, status: FieldStatus) -> Self {
        Self {
            field,
            ok,
            status,
            unit: None,
            baseline_eligible: false,
            baseline: None,
            baseline_reason: None,
            baseline_missing_failed: false,
        }
    }
}

#[derive(Debug, Clone)]
enum FieldStatus {
    Missing,
    NoSamples,
    Bool {
        bad_s: f64,
        dropped: bool,
        expr: Option<String>,
    },
    Numeric {
        stat: &'static str,
        measured: f64,
        op: Op,
        threshold: f64,
    },
    ExprNumeric {
        stat: &'static str,
        measured: f64,
        expr: String,
    },
    BaselineOnly {
        measured: f64,
    },
}

#[derive(Debug, Clone, Copy)]
struct NumericStats {
    count: usize,
    first: f64,
    last: f64,
    min: f64,
    max: f64,
    delta: f64,
}

#[derive(Debug, Clone, Copy)]
struct BoolStats {
    count: usize,
    true_s: f64,
    false_s: f64,
}

struct LoadedHoot {
    bus: String,
    series: BTreeMap<String, Series>,
}

#[derive(Debug, Clone)]
struct PathResEntry {
    name: String,
    can: u32,
    bus: String,
    ohms: f64,
    windows: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum WindowKey {
    Full,
    Enabled,
    UtilityMode,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct PathResKey {
    min_amps: u64,
    min_drop: u64,
    max_cv: u64,
    window_us: u64,
    window: WindowKey,
}

#[derive(Default)]
struct EvalCache {
    numeric: HashMap<(String, WindowKey), Option<NumericStats>>,
    bools: HashMap<(String, WindowKey), Option<BoolStats>>,
    hoots: Option<std::result::Result<Vec<LoadedHoot>, String>>,
    hoot_firmware: Option<std::result::Result<Vec<versions::DeviceFirmware>, String>>,
    path_res: HashMap<PathResKey, (Vec<PathResEntry>, Vec<String>)>,
    source_cov: HashMap<String, timeline::SourceCoverage>,
    reboot: Option<timeline::RebootStats>,
    hoot_scans: Option<std::result::Result<Vec<wiring::HootScan>, String>>,
    version_inventory: VersionInventory,
}

struct TimelineEvalCtx<'a> {
    timeline: &'a Timeline,
    start: i64,
    end: i64,
    match_pieces: usize,
    /// First enable in the Match (unix seconds): Auto, or the first moment the robot could play.
    play_start: Option<i64>,
}

/// A robot back this long before its first enable rebooted before Auto: it sat disabled
/// waiting for the field. Back mid-Match, the field enables it within seconds of robotInit.
const EARLY_REBOOT_MARGIN_S: i64 = 30;

#[derive(Debug, Clone, Default)]
pub struct MeasurementMeta {
    pub unit: Option<String>,
    pub baseline_eligible: bool,
    pub baseline: Option<BaselineComparison>,
}

#[derive(Debug, Clone)]
pub struct RuleResult {
    pub rule_id: String,
    pub title: String,
    pub verdict: Verdict,
    pub detail: String,
    pub note: Option<String>,
    pub measured: Vec<(String, f64)>,
    /// Optional per-measurement display unit and baseline comparison metadata.
    pub measurement_meta: HashMap<String, MeasurementMeta>,
    /// Set by the `wiring` check.
    pub wiring: Option<Box<Diagnosis>>,
    /// When a Failure happened, as (start, end) unix seconds. Empty when it can't be placed.
    pub when_unix: Vec<(f64, f64)>,
    /// The same, per field (e.g. per motor), named, when the Rule watches more than one.
    pub lanes_unix: Vec<(String, Vec<(f64, f64)>)>,
    /// Why it failed, when another source can say (e.g. the PhotonVision logs).
    pub cause: Option<String>,
    /// `photon_version`: the robot code's PhotonLib version, or why it's unknown.
    photonlib: Option<std::result::Result<String, String>>,
    /// Log signal paths relevant to this Rule failure (for AdvantageScope lookup).
    pub fields: Vec<String>,
}

#[derive(Debug)]
pub struct Report {
    pub log_path: PathBuf,
    /// Every `.wpilog` evaluated for this Report (usually 1; multiple when a Match spans reboots).
    pub log_paths: Vec<PathBuf>,
    pub ruleset_name: String,
    /// True when built-in default Rules were used (no `rules.yaml` found).
    pub using_builtin_rules: bool,
    pub event: Option<String>,
    pub match_number: Option<String>,
    pub enabled_s: Option<f64>,
    leftover: usize,
    hoots: Vec<HootFile>,
    pub results: Vec<RuleResult>,
    /// Enabled time in the window, as unix seconds.
    pub enabled_unix: Vec<(f64, f64)>,
    /// Autonomous enabled time in the window, as unix seconds.
    pub auto_unix: Vec<(f64, f64)>,
    /// Version & firmware inventory collected from log/deploy/hoot/PV/DS sources.
    pub(crate) version_inventory: VersionInventory,
    /// First-enable timestamp on the primary `.wpilog` clock (seconds), for AdvantageScope.
    pub first_enable_log_s: Option<f64>,
    /// Code/deploy identity read from `/RealMetadata/*`, if present in the log.
    pub deploy: Option<crate::deploy::DeployInfo>,
}

impl Report {
    /// The Report's time axis: second 0 is the first enable.
    pub fn clock(&self) -> Option<MatchClock> {
        let start = self.enabled_unix.iter().map(|w| w.0).reduce(f64::min)?;
        let end = self.enabled_unix.iter().map(|w| w.1).reduce(f64::max)?;
        if end <= start {
            return None;
        }
        // Autonomous counts only when it opens the Match (a Prematch may not have one).
        let auto_s = self
            .auto_unix
            .iter()
            .filter(|w| w.0 - start < 2.0)
            .map(|w| w.1 - start)
            .reduce(f64::max)
            .filter(|s| *s > 0.0);
        Some(MatchClock {
            length_s: end - start,
            auto_s,
            start_log_s: self.first_enable_log_s.map(round_tenth),
        })
    }

    /// Unix-second spans as `[start, end]` seconds on `clock()`, clipped to it, in order.
    pub fn clock_spans(&self, spans: &[(f64, f64)]) -> Vec<[f64; 2]> {
        let (Some(start), Some(clock)) = (
            self.enabled_unix.iter().map(|w| w.0).reduce(f64::min),
            self.clock(),
        ) else {
            return Vec::new();
        };
        let mut out: Vec<[f64; 2]> = spans
            .iter()
            .map(|&(a, b)| [(a - start).max(0.0), (b - start).min(clock.length_s)])
            .filter(|s| s[1] >= s[0] && s[0] <= clock.length_s)
            .map(|s| [round_tenth(s[0]), round_tenth(s[1])])
            .collect();
        out.sort_by(|a, b| a[0].total_cmp(&b[0]));
        // Overlapping (or touching) stretches are one event, not several stacked ones.
        let mut merged: Vec<[f64; 2]> = Vec::with_capacity(out.len());
        for s in out {
            match merged.last_mut() {
                Some(last) if s[0] <= last[1] + 0.1 => last[1] = last[1].max(s[1]),
                _ => merged.push(s),
            }
        }
        merged
    }
    pub fn red(&self) -> bool {
        self.results.iter().any(|r| r.verdict == Verdict::Fail)
    }

    pub fn failures(&self) -> Vec<&RuleResult> {
        self.results
            .iter()
            .filter(|r| r.verdict == Verdict::Fail)
            .collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedReport {
    pub kind: String,
    pub verdict: String,
    pub event: Option<String>,
    pub match_number: Option<String>,
    pub utility_mode: Option<String>,
    pub failures: Vec<SavedFailure>,
    /// Failures a pit-crew Silence kept from turning this Verdict Red.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub silenced: Vec<SilencedFailure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eval_ms: Option<u64>,
    /// The Wiring Map, when a `wiring` Rule ran. Kept on Green too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wiring: Option<Diagnosis>,
    /// The enabled span the Failure times are measured on. Missing on older Reports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clock: Option<MatchClock>,
    /// Every number a Rule measured (passing or not), kept so later Reports can compare.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub measurements: Vec<SavedMeasurement>,
    /// True when built-in default Rules were used because no `rules.yaml` was present.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub using_builtin_rules: bool,
    /// Basenames of the Log Files this Report was evaluated from (for "Open in AdvantageScope").
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub log_files: Vec<String>,
    /// Code/deploy identity for this session (informational only; never affects PASS/FAIL).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deploy: Option<crate::deploy::DeployInfo>,
}

/// One measured number from one Rule, e.g. `friction` / "Hopper indexer i_static_a".
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedMeasurement {
    pub rule_id: String,
    pub name: String,
    pub value: f64,
    /// Optional display unit (e.g. "V", "A", "Ω").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    /// Human-readable title of the Rule that produced this measurement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_title: Option<String>,
    /// True when this measurement belongs to a Rule with opt-in `baseline:` configured.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub baseline_eligible: bool,
    /// Baseline comparison computed when this Report was evaluated, if an accepted baseline existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline: Option<BaselineComparison>,
}

/// The time axis of a Report: second 0 is the first enable.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MatchClock {
    /// First enable to last disable, reboot gaps included.
    pub length_s: f64,
    /// How long autonomous ran, when the log says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_s: Option<f64>,
    /// Primary `.wpilog` timestamp (seconds) corresponding to match clock 0:00.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_log_s: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedFailure {
    /// The Rule's `id`, so the pit crew can Silence it. Missing on older Reports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_id: Option<String>,
    pub title: String,
    pub detail: String,
    pub note: Option<String>,
    /// Why it happened, when another source can say (e.g. the PhotonVision logs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<String>,
    /// This Failure came from the `wiring` Rule; its map is `SavedReport::wiring`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub wiring: bool,
    /// When it happened, as `[start, end]` seconds on the Report's `clock`. Overlaps merged.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub when: Vec<[f64; 2]>,
    /// Which part failed when (e.g. each motor), for Rules that watch several fields.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lanes: Vec<Lane>,
    /// Relevant WPILib / AdvantageKit signal paths for this Failure.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<String>,
}

/// One named field of a Failure and when it was bad, on the Report's `clock`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Lane {
    pub name: String,
    pub when: Vec<[f64; 2]>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SilencedFailure {
    pub rule_id: String,
    pub title: String,
    pub detail: String,
    /// Matches the Silence still covers after this Report.
    pub matches_left: u32,
    /// Would this Rule have failed without the Silence? Older Reports only listed failures.
    #[serde(default = "yes")]
    pub failed: bool,
}

fn yes() -> bool {
    true
}

fn round_tenth(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

const UNIX_MICROS: u64 = 1_000_000_000_000_000;

/// Maps a wpilog's microsecond timestamps onto unix seconds.
#[derive(Debug, Clone, Copy)]
struct LogClock {
    file_start: f64,
    min_ts: u64,
}

impl LogClock {
    fn of(path: &Path, timeline: Option<&Timeline>) -> Self {
        let min_ts = timeline::wpilog_bounds(path).map(|b| b.0).unwrap_or(0);
        let file_start = timeline
            .and_then(|t| t.file_start(path))
            .or_else(|| timeline::wpilog_clock_start(path))
            .or_else(|| {
                path.file_name()
                    .and_then(|n| n.to_str())
                    .and_then(timeline::parse_stamp)
            })
            .unwrap_or(0);
        Self {
            file_start: file_start as f64,
            min_ts,
        }
    }

    fn unix(&self, ts: u64) -> f64 {
        if self.min_ts >= UNIX_MICROS {
            ts as f64 / 1e6
        } else {
            self.file_start + ts.saturating_sub(self.min_ts) as f64 / 1e6
        }
    }

    fn spans(&self, spans: &[(u64, u64)]) -> Vec<(f64, f64)> {
        spans
            .iter()
            .map(|&(a, b)| (self.unix(a), self.unix(b)))
            .collect()
    }
}

impl SavedReport {
    pub fn from_eval(kind: ReportKind, report: &Report, utility_mode: Option<String>) -> Self {
        Self {
            kind: match kind {
                ReportKind::Prematch => "prematch".into(),
                ReportKind::Postmatch => "postmatch".into(),
            },
            verdict: if report.red() {
                "red".into()
            } else {
                "green".into()
            },
            event: if kind == ReportKind::Prematch {
                None
            } else {
                report.event.clone()
            },
            match_number: if kind == ReportKind::Prematch {
                None
            } else {
                report.match_number.clone()
            },
            utility_mode,
            failures: report
                .failures()
                .into_iter()
                .map(|f| SavedFailure {
                    rule_id: Some(f.rule_id.clone()),
                    title: f.title.clone(),
                    detail: f.detail.clone(),
                    note: f.note.clone(),
                    cause: f.cause.clone(),
                    wiring: f.wiring.is_some(),
                    when: report.clock_spans(&f.when_unix),
                    lanes: f
                        .lanes_unix
                        .iter()
                        .map(|(name, spans)| Lane {
                            name: name.clone(),
                            when: report.clock_spans(spans),
                        })
                        .filter(|l| !l.when.is_empty())
                        .collect(),
                    fields: f.fields.clone(),
                })
                .collect(),
            silenced: Vec::new(),
            eval_ms: None,
            wiring: report
                .results
                .iter()
                .find_map(|r| r.wiring.as_deref().cloned()),
            clock: report.clock(),
            measurements: report
                .results
                .iter()
                .flat_map(|r| {
                    r.measured.iter().map(|(name, value)| {
                        let meta = r.measurement_meta.get(name);
                        SavedMeasurement {
                            rule_id: r.rule_id.clone(),
                            name: name.clone(),
                            value: *value,
                            unit: meta.and_then(|m| m.unit.clone()),
                            rule_title: Some(r.title.clone()),
                            baseline_eligible: meta.is_some_and(|m| m.baseline_eligible),
                            baseline: meta.and_then(|m| m.baseline.clone()),
                        }
                    })
                })
                .filter(|m| m.value.is_finite())
                .collect(),
            using_builtin_rules: report.using_builtin_rules,
            log_files: {
                let mut files: Vec<String> = Vec::new();
                let source_paths: Vec<&PathBuf> = if report.log_paths.is_empty() {
                    vec![&report.log_path]
                } else {
                    report.log_paths.iter().collect()
                };
                for p in source_paths {
                    if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                        if !name.is_empty() && !files.iter().any(|f| f == name) {
                            files.push(name.to_string());
                        }
                    }
                }
                files
            },
            deploy: report.deploy.clone(),
        }
    }

    pub fn is_red(&self) -> bool {
        self.verdict == "red"
    }

    pub fn is_practice_match(&self) -> bool {
        self.kind == "postmatch"
            && self
                .utility_mode
                .as_deref()
                .map(str::trim)
                .is_some_and(|s| !s.is_empty())
    }

    pub fn load(path: &Path) -> Option<Self> {
        let text = fs::read_to_string(path).ok()?;
        serde_json::from_str(&text).ok()
    }

    pub fn write(&self, path: &Path) -> Result<()> {
        let text = serde_json::to_string_pretty(self)?;
        fs::write(path, text).map_err(|e| format!("writing {}: {e}", path.display()).into())
    }
}

fn baselines_for_ruleset(ruleset: &Ruleset, dir: Option<&Path>) -> BaselineStore {
    if !ruleset.rules.iter().any(|r| r.baseline.is_some()) {
        return BaselineStore::default();
    }
    if let Some(d) = dir {
        if let Some(parent) = d.parent() {
            let candidate = parent.join(baseline::BASELINES_FILE);
            if candidate.is_file() {
                return baseline::load_from(&candidate);
            }
        }
        let direct = d.join(baseline::BASELINES_FILE);
        if direct.is_file() {
            return baseline::load_from(&direct);
        }
    }
    baseline::load()
}

pub fn evaluate_log(path: &Path, ruleset: &Ruleset, names: &Names) -> Result<Report> {
    let baselines = baselines_for_ruleset(ruleset, path.parent());
    evaluate_log_with_baselines(path, ruleset, names, &baselines)
}

pub fn evaluate_log_with_baselines(
    path: &Path,
    ruleset: &Ruleset,
    names: &Names,
    baselines: &BaselineStore,
) -> Result<Report> {
    let needs_timeline = ruleset.rules.iter().any(|r| {
        r.applies.runs_offline()
            && matches!(
                r.check,
                CheckKind::Reboot | CheckKind::SourceGap | CheckKind::CanIds | CheckKind::Versions
            )
    });
    let tl = if needs_timeline {
        path.parent().map(timeline::scan_dir_readonly)
    } else {
        None
    };
    let span = tl.as_ref().and_then(|t| t.file_span(path));
    let tl_ctx = match (&tl, span) {
        (Some(timeline), Some((start, end))) => Some(TimelineEvalCtx {
            timeline,
            start,
            end,
            match_pieces: 1,
            play_start: None,
        }),
        _ => None,
    };
    let mut report = evaluate_log_filtered(
        path,
        ruleset,
        names,
        None,
        None,
        None,
        tl_ctx.as_ref(),
        baselines,
    )?;
    if let Some(ctx) = tl_ctx.as_ref() {
        if ruleset.rules.iter().any(|r| {
            r.applies.runs_offline()
                && matches!(r.check, CheckKind::Versions | CheckKind::PhotonVersion)
        }) {
            if let Some(day) = path.parent() {
                enrich_versions_from_photon_window(
                    &mut report,
                    day,
                    ruleset,
                    (ctx.start, ctx.end),
                );
            }
        }
        if ruleset.rules.iter().any(|r| {
            r.applies.runs_offline() && matches!(r.check, CheckKind::CanIds | CheckKind::Versions)
        }) {
            ds_errors_from_logs(
                &mut report,
                &[(path.to_owned(), 0, 0)],
                ctx.timeline,
                ruleset,
                names,
                ctx.start,
                Some(ctx.end),
            );
        }
    }
    Ok(report)
}

fn is_version_wpilog_field(name: &str) -> bool {
    name == GIT_SHA_FIELD
        || name == "/RealMetadata/GitDirty"
        || name == "/RealMetadata/GitBranch"
        || versions::parse_version_topic(name).is_some()
        || versions::parse_firmware_topic(name).is_some()
        || versions::parse_phoenix_version_signal(name).is_some()
        || versions::is_photonvision_version_topic(name)
}

fn collect_log_versions(
    log: &LogData,
    ruleset: &Ruleset,
    names: &Names,
    wpilog: &Path,
    needs_hoot_firmware: bool,
    cache: &mut EvalCache,
) -> VersionInventory {
    let mut inv = VersionInventory::default();

    // 1. Direct version topics from the AdvantageKit/WPILib log.
    let mut fw_parts = versions::FirmwarePartsAccumulator::default();
    for (key, series) in &log.series {
        if versions::is_photonvision_version_topic(key) {
            if let Some(v) = series.last_text() {
                inv.add_photonvision(key.clone(), v);
            }
            continue;
        }
        if let Some(comp) = versions::parse_version_topic(key) {
            if let Some(v) = series.last_text() {
                inv.set_component(comp, v);
            }
            continue;
        }
        if let Some((model, id, dev_key)) = versions::parse_firmware_topic(key) {
            if let Some(v) = series.last_text() {
                inv.add_device_firmware(versions::DeviceFirmware {
                    model,
                    id,
                    bus: None,
                    key: dev_key,
                    version: v,
                });
            }
            continue;
        }
        if let Some((model, id, part)) = versions::parse_phoenix_version_signal(key) {
            let nums = series.as_numeric_cow();
            if let Some(&(_, last_val)) = nums.last() {
                let display = id
                    .and_then(|can| names.can_device(can, "all networks").map(|d| d.name.clone()))
                    .unwrap_or_else(|| match id {
                        Some(can) => format!("{model}-{can}"),
                        None => model.clone(),
                    });
                fw_parts.record(None, model, id, display, part, last_val);
            }
        }
    }
    for dev in fw_parts.devices() {
        inv.add_device_firmware(dev);
    }

    // 2. Deploy manifest (`pq-versions.json`), SSH `robot-info.json`, `build.gradle`, `vendordeps/`.
    let sha = last_text(log, Some(GIT_SHA_FIELD));
    let deploy_inv = versions::collect_from_deploy(ruleset.dir.as_deref(), sha.as_deref());
    inv.merge_fallback(&deploy_inv);

    // 3. Phoenix `.hoot` device firmware signals (Major/Minor/Bugfix/Build via owlet).
    if needs_hoot_firmware {
        match load_hoot_firmware_cached(wpilog, names, cache) {
            Ok(devs) => {
                for d in devs {
                    inv.add_device_firmware(d.clone());
                }
            }
            Err(err) => {
                inv.source_errors
                    .entry("phoenix_firmware".into())
                    .or_insert(err);
            }
        }
    }

    inv
}

fn load_hoot_firmware_cached<'a>(
    wpilog: &Path,
    names: &Names,
    cache: &'a mut EvalCache,
) -> std::result::Result<&'a [versions::DeviceFirmware], String> {
    if cache.hoot_firmware.is_none() {
        let loaded = (|| -> std::result::Result<Vec<versions::DeviceFirmware>, String> {
            let hoots = recording_hoots(wpilog);
            if hoots.is_empty() {
                return Err("no .hoot files for firmware check".into());
            }
            let multi_bus = hoots.len() > 1;
            let mut acc = versions::FirmwarePartsAccumulator::default();
            for hoot in &hoots {
                let converted = crate::owlet::convert(&hoot.path)
                    .map_err(|err| format!("converting {}: {err}", hoot.file_name))?;
                let log = read_wpilog_with(&converted, versions::is_hoot_version_key)
                    .map_err(|err| format!("reading converted {}: {err}", hoot.file_name))?;
                for (key, series) in &log.series {
                    let Some((model, id, part)) = versions::parse_phoenix_version_signal(key)
                    else {
                        continue;
                    };
                    let nums = series.as_numeric_cow();
                    // Prefer the last non-zero value if present, else last value.
                    let val = nums
                        .iter()
                        .rev()
                        .find(|&&(_, v)| v.is_finite() && v != 0.0)
                        .or_else(|| nums.last())
                        .map(|&(_, v)| v);
                    let Some(val) = val else { continue };
                    let display = id
                        .and_then(|can| names.can_device(can, &hoot.bus).map(|d| d.name.clone()))
                        .unwrap_or_else(|| match id {
                            Some(can) if multi_bus => format!("{} {model}-{can}", hoot.bus),
                            Some(can) => format!("{model}-{can}"),
                            None => model.clone(),
                        });
                    acc.record(
                        Some(hoot.bus.clone()),
                        model,
                        id,
                        display,
                        part,
                        val,
                    );
                }
            }
            Ok(acc.devices())
        })();
        cache.hoot_firmware = Some(loaded);
    }
    match cache.hoot_firmware.as_ref().unwrap() {
        Ok(v) => Ok(v.as_slice()),
        Err(e) => Err(e.clone()),
    }
}

#[allow(clippy::too_many_arguments)]
fn evaluate_log_filtered(
    path: &Path,
    ruleset: &Ruleset,
    names: &Names,
    kind: Option<ReportKind>,
    utility_mode: Option<&str>,
    range: Option<&[(u64, u64)]>,
    tl_ctx: Option<&TimelineEvalCtx<'_>>,
    baselines: &BaselineStore,
) -> Result<Report> {
    let mut wanted = HashSet::new();
    wanted.insert(ruleset.header.utility_mode_field().to_string());
    wanted.insert(REAL_OUTPUTS_UTILITY_MODE_FIELD.into());
    wanted.insert(FMS_ATTACHED_FIELD.into());
    wanted.insert(AUTONOMOUS_FIELD.into());
    wanted.insert(GIT_SHA_FIELD.into());
    wanted.insert(GIT_BRANCH_FIELD.into());
    wanted.insert(GIT_DIRTY_FIELD.into());
    wanted.insert(BUILD_DATE_FIELD.into());
    wanted.insert(PROJECT_NAME_FIELD.into());
    if let Some(f) = &ruleset.enabled_field {
        wanted.insert(f.clone());
    }
    if let Some(f) = &ruleset.header.event {
        wanted.insert(f.clone());
    }
    if let Some(f) = ruleset.header.match_field() {
        wanted.insert(f.to_string());
    }
    let mut needs_versions = false;
    let mut needs_hoot_firmware = false;
    for rule in &ruleset.rules {
        if let Some(k) = kind {
            if !rule.applies.runs(k) {
                continue;
            }
        } else if !rule.applies.runs_offline() {
            continue;
        }
        if let Some(mode) = utility_mode {
            if !rule.matches_utility_mode(Some(mode), &[]) {
                continue;
            }
        }
        for f in rule.field_names() {
            wanted.insert(f.to_string());
        }
        if rule.check == CheckKind::Wiring {
            if let Some(layout) = &names.wiring {
                wanted.extend(layout.log_fields());
            }
        }
        if rule.check == CheckKind::PhotonVersion && rule.field.is_none() {
            wanted.insert(GIT_SHA_FIELD.into());
        }
        if rule.check == CheckKind::Versions {
            needs_versions = true;
            if rule
                .version_components()
                .iter()
                .any(|c| c == "phoenix_firmware")
            {
                needs_hoot_firmware = true;
            }
        }
        if rule.check == CheckKind::PathResistance {
            wanted.insert("/PowerDistribution/Voltage".into());
            wanted.insert("/RealOutputs/PDH/Voltage".into());
            wanted.insert("/SystemStats/BatteryVoltage".into());
        }
    }

    let log = if needs_versions {
        read_wpilog_with(path, |name| {
            wanted.contains(name) || is_version_wpilog_field(name)
        })?
    } else {
        read_wpilog(path, &wanted)?
    };
    let enabled = ruleset
        .enabled_field
        .as_ref()
        .and_then(|f| log.series.get(f))
        .map(|s| true_intervals(s))
        .unwrap_or_default();
    let all_utility_spans = utility_mode_spans_opts(&log, ruleset, true);
    let log_modes: Vec<String> = all_utility_spans.iter().map(|p| p.mode.clone()).collect();
    let utility_windows: Vec<(u64, u64)> = all_utility_spans
        .into_iter()
        .map(|p| (p.start_us, p.end_us))
        .collect();
    let has_enabled = has_enabled_series(&log, ruleset);
    let display_windows = match range {
        Some(r) if has_enabled => intersect_intervals(&enabled, r),
        Some(r) => r.to_vec(),
        None => enabled.clone(),
    };
    let enabled_s = if display_windows.is_empty() {
        None
    } else {
        Some(
            display_windows
                .iter()
                .map(|(a, b)| us_to_s(b.saturating_sub(*a)))
                .sum(),
        )
    };

    let event = last_text(&log, ruleset.header.event.as_deref());
    let match_number = last_text(&log, ruleset.header.match_field());
    let deploy = crate::deploy::DeployInfo::from_akit_metadata(
        last_text(&log, Some(GIT_SHA_FIELD)).as_deref(),
        last_text(&log, Some(GIT_BRANCH_FIELD)).as_deref(),
        last_text(&log, Some(GIT_DIRTY_FIELD)).as_deref(),
        last_text(&log, Some(BUILD_DATE_FIELD)).as_deref(),
        last_text(&log, Some(PROJECT_NAME_FIELD)).as_deref(),
    );

    let clock = LogClock::of(path, tl_ctx.map(|c| c.timeline));
    let auto_windows = if display_windows.is_empty() {
        Vec::new()
    } else {
        let play_span = [(
            display_windows.iter().map(|w| w.0).min().unwrap(),
            display_windows.iter().map(|w| w.1).max().unwrap(),
        )];
        log.series
            .get(AUTONOMOUS_FIELD)
            .map(|s| intersect_intervals(&true_intervals(s), &play_span))
            .unwrap_or_default()
    };

    let mut cache = EvalCache::default();
    if needs_versions {
        cache.version_inventory =
            collect_log_versions(&log, ruleset, names, path, needs_hoot_firmware, &mut cache);
    }

    let mut results = Vec::new();
    for rule in &ruleset.rules {
        if let Some(k) = kind {
            if !rule.applies.runs(k) {
                continue;
            }
        } else if !rule.applies.runs_offline() {
            continue;
        }
        if !rule.matches_utility_mode(utility_mode, &log_modes) {
            continue;
        }
        let mut result = eval_rule(
            rule,
            ruleset,
            &log,
            &enabled,
            range,
            &utility_windows,
            names,
            path,
            tl_ctx,
            baselines,
            &mut cache,
        );
        if result.verdict == Verdict::Fail {
            let lanes = failure_spans(
                rule,
                ruleset,
                &log,
                &enabled,
                range,
                &utility_windows,
                &result,
            );
            result.when_unix = clock.spans(
                &lanes
                    .iter()
                    .flat_map(|(_, s)| s.iter().copied())
                    .collect::<Vec<_>>(),
            );
            if lanes.len() > 1 {
                result.lanes_unix = lanes
                    .iter()
                    .filter(|(_, s)| !s.is_empty())
                    .map(|(field, s)| (names.field(field), clock.spans(s)))
                    .collect();
            }
            let failing_fields: Vec<String> = lanes
                .iter()
                .filter(|(f, s)| !f.is_empty() && !s.is_empty())
                .map(|(f, _)| f.clone())
                .collect();
            result.fields = if failing_fields.is_empty() {
                ruleset.rule_fields(&rule.id, Some(names))
            } else {
                failing_fields
            };
        }
        results.push(result);
    }

    let first_enable_log_s = display_windows.iter().map(|w| w.0).min().map(us_to_s);

    Ok(Report {
        log_path: path.to_path_buf(),
        log_paths: vec![path.to_path_buf()],
        ruleset_name: ruleset.name.clone(),
        using_builtin_rules: ruleset.using_builtin,
        event,
        match_number,
        enabled_s,
        leftover: log.leftover,
        hoots: sibling_hoots(path),
        results,
        enabled_unix: clock.spans(&display_windows),
        auto_unix: clock.spans(&auto_windows),
        version_inventory: cache.version_inventory,
        first_enable_log_s,
        deploy,
    })
}

/// When a failed Rule went bad, in log microseconds. Facts from the samples only: bad boolean
/// stretches, values past the threshold, counters going up, devices dropping.
fn failure_spans(
    rule: &Rule,
    ruleset: &Ruleset,
    log: &LogData,
    enabled: &[(u64, u64)],
    range: Option<&[(u64, u64)]>,
    utility_windows: &[(u64, u64)],
    result: &RuleResult,
) -> Vec<(String, Vec<(u64, u64)>)> {
    if let Some(d) = &result.wiring {
        let spans = d
            .events_ms
            .iter()
            .map(|&(a, b)| ((a.max(0) as u64) * 1000, (b.max(0) as u64) * 1000))
            .collect();
        return vec![(String::new(), spans)];
    }
    let has_enabled = has_enabled_series(log, ruleset);
    let (mut windows, _) =
        rule_windows(rule, ruleset, enabled, has_enabled, range, utility_windows);
    if has_enabled && rule.effective_window(ruleset) == SampleWindow::Enabled && windows.is_empty()
    {
        return Vec::new();
    }
    if windows.is_empty() {
        windows = range.map(|r| r.to_vec()).unwrap_or_default();
    }
    if windows.is_empty() {
        return Vec::new();
    }
    let mut lanes = Vec::new();
    for field in rule.field_names() {
        let Some(series) = log.series.get(field) else {
            continue;
        };
        let mut out = match rule.check {
            CheckKind::AlwaysTrue => held_spans(series, &windows, |v| v == Some(false)),
            CheckKind::NeverTrue => held_spans(series, &windows, |v| v == Some(true)),
            CheckKind::Min | CheckKind::Max => match (rule.op, rule.value) {
                (Some(op), Some(threshold)) => {
                    numeric_spans(&series.as_numeric_cow(), &windows, |v| {
                        !compare(v, op, threshold)
                    })
                }
                _ => Vec::new(),
            },
            CheckKind::Last | CheckKind::Delta => increases(&series.as_numeric_cow(), &windows),
            _ => Vec::new(),
        };
        out.sort_unstable();
        lanes.push((field.to_string(), out));
    }
    lanes
}

/// Stretches inside `windows` where a held boolean sample is `bad`.
fn held_spans<F: Fn(Option<bool>) -> bool>(
    series: &Series,
    windows: &[(u64, u64)],
    bad: F,
) -> Vec<(u64, u64)> {
    let n = series.len();
    let mut out = Vec::new();
    for &(start, end) in windows {
        let idx = partition_ts(series, start);
        let held = if idx > 0 {
            series.bool_at(idx - 1)
        } else {
            None
        };
        let mut open = bad(held).then_some(start);
        for i in idx..n {
            let ts = series.ts_at(i);
            if ts >= end {
                break;
            }
            if bad(series.bool_at(i)) {
                open.get_or_insert(ts);
            } else if let Some(o) = open.take() {
                out.push((o, ts));
            }
        }
        if let Some(o) = open {
            out.push((o, end));
        }
    }
    out
}

/// Stretches inside `windows` where a held numeric sample is `bad`.
fn numeric_spans<F: Fn(f64) -> bool>(
    nums: &[(u64, f64)],
    windows: &[(u64, u64)],
    bad: F,
) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    for &(start, end) in windows {
        let idx = nums.partition_point(|&(ts, _)| ts <= start);
        let mut open = (idx > 0 && bad(nums[idx - 1].1)).then_some(start);
        for &(ts, v) in &nums[idx..] {
            if ts >= end {
                break;
            }
            if bad(v) {
                open.get_or_insert(ts);
            } else if let Some(o) = open.take() {
                out.push((o, ts));
            }
        }
        if let Some(o) = open {
            out.push((o, end));
        }
    }
    out
}

/// Moments inside `windows` where a counter went up.
fn increases(nums: &[(u64, f64)], windows: &[(u64, u64)]) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    for &(start, end) in windows {
        let idx = nums.partition_point(|&(ts, _)| ts <= start);
        let mut prev = if idx > 0 { Some(nums[idx - 1].1) } else { None };
        for &(ts, v) in &nums[idx..] {
            if ts >= end {
                break;
            }
            if prev.is_some_and(|p| v > p) {
                out.push((ts, ts));
            }
            prev = Some(v);
        }
    }
    out
}

fn partition_ts(series: &Series, ts: u64) -> usize {
    let (mut lo, mut hi) = (0usize, series.len());
    while lo < hi {
        let mid = (lo + hi) / 2;
        if series.ts_at(mid) <= ts {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

pub fn rules_path_in_deploy(deploy: &Path) -> Option<PathBuf> {
    for name in ["rules.yaml", "default.yaml"] {
        let p = deploy.join(name);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

pub fn load_deploy(deploy: &Path) -> Result<(Ruleset, Names)> {
    let rules_path = rules_path_in_deploy(deploy).ok_or_else(|| {
        format!(
            "no rules.yaml or default.yaml in Deploy Directory {}",
            deploy.display()
        )
    })?;
    let ruleset = load_ruleset(&rules_path)?;
    let names = load_names(&rules_path, &ruleset)?;
    Ok((ruleset, names))
}

/// Load Rules + Names from `deploy` when a `rules.yaml` / `default.yaml` is present, otherwise
/// automatically fall back to the embedded built-in default Ruleset (still reading `names.yaml`,
/// `pq-versions.json`, `vendordeps/`, etc. from `deploy` or the robot deploy cache when present).
pub fn load_deploy_or_builtin(deploy: Option<&Path>) -> Result<(Ruleset, Names, RulesSource)> {
    if let Some(dir) = deploy {
        if let Some(rules_path) = rules_path_in_deploy(dir) {
            let ruleset = load_ruleset(&rules_path)?;
            let names = load_names(&rules_path, &ruleset)?;
            let cache = crate::settings::robot_deploy_cache_dir();
            let source = if dir == cache {
                RulesSource::RobotCache
            } else {
                RulesSource::Override
            };
            return Ok((ruleset, names, source));
        }
    }
    let cache = crate::settings::robot_deploy_cache_dir();
    if deploy.is_none() {
        if let Some(rules_path) = rules_path_in_deploy(&cache) {
            let ruleset = load_ruleset(&rules_path)?;
            let names = load_names(&rules_path, &ruleset)?;
            return Ok((ruleset, names, RulesSource::RobotCache));
        }
    }
    let mut ruleset = builtin_ruleset();
    let dir = deploy
        .filter(|d| d.is_dir())
        .map(Path::to_path_buf)
        .or_else(|| cache.is_dir().then_some(cache));
    let names = dir
        .as_deref()
        .map(|d| d.join("names.yaml"))
        .filter(|p| p.is_file())
        .and_then(|p| fs::read_to_string(&p).ok())
        .and_then(|t| parse_names(&t).ok())
        .unwrap_or_default();
    ruleset.dir = dir;
    Ok((ruleset, names, RulesSource::BuiltinDefault))
}

pub fn ruleset_utility_mode_field(ruleset: &Ruleset) -> &str {
    ruleset.header.utility_mode_field()
}

/// Whether any Prematch Rule in `ruleset` reads `.hoot` files (`wiring`, `path_resistance`, or
/// `versions` with `phoenix_firmware`).
pub fn ruleset_prematch_needs_hoot(ruleset: &Ruleset) -> bool {
    ruleset.rules.iter().any(|r| {
        r.applies.runs(ReportKind::Prematch)
            && (matches!(r.check, CheckKind::Wiring | CheckKind::PathResistance)
                || (r.check == CheckKind::Versions
                    && r.version_components()
                        .iter()
                        .any(|c| c == "phoenix_firmware")))
    })
}

pub(crate) fn ruleset_rules(ruleset: &Ruleset) -> &[Rule] {
    &ruleset.rules
}

/// Parse a candidate Rules File or a standalone single-Rule YAML snippet (inheriting header/enabled from `base`).
pub(crate) fn parse_candidate_ruleset(yaml: &str, base: Option<&Ruleset>) -> Result<Ruleset> {
    if let Ok(mut rs) = parse_ruleset(yaml) {
        rs.dir = base.and_then(|b| b.dir.clone());
        return Ok(rs);
    }
    let single: Rule =
        serde_yaml::from_str(yaml).map_err(|e| format!("parsing candidate rule YAML: {e}"))?;
    let mut rs = Ruleset {
        name: base
            .map(|b| b.name.clone())
            .unwrap_or_else(|| "candidate".into()),
        names: base.and_then(|b| b.names.clone()),
        photon: Vec::new(),
        header: base
            .map(|b| b.header.clone())
            .unwrap_or_else(|| HeaderFields {
                event: Some("/DriverStation/EventName".into()),
                match_number: Some("/DriverStation/MatchNumber".into()),
                match_alias: None,
                utility_mode: None,
                utility_modes: Vec::new(),
                practice_match_mode: None,
                practice_match_modes: Vec::new(),
            }),
        practice_match_mode: base.and_then(|b| b.practice_match_mode.clone()),
        practice_match_modes: base
            .map(|b| b.practice_match_modes.clone())
            .unwrap_or_default(),
        enabled_field: base
            .and_then(|b| b.enabled_field.clone())
            .or_else(|| Some("/DriverStation/Enabled".into())),
        only_when_enabled: base.map(|b| b.only_when_enabled).unwrap_or(true),
        live_defaults: None,
        rules: vec![single],
        dir: base.and_then(|b| b.dir.clone()),
        using_builtin: false,
    };
    rs.compile_rules()?;
    Ok(rs)
}

pub(crate) fn filter_ruleset_by_id(mut ruleset: Ruleset, rule_id: &str) -> Result<Ruleset> {
    ruleset.rules.retain(|r| r.id == rule_id);
    if ruleset.rules.is_empty() {
        return Err(format!("no rule with id '{rule_id}' in ruleset").into());
    }
    Ok(ruleset)
}

fn any_true(log: &LogData, field: &str) -> bool {
    log.series.get(field).is_some_and(Series::any_true)
}

fn utility_mode_name(log: &LogData, ruleset: &Ruleset) -> Option<String> {
    let field = ruleset.header.utility_mode_field();
    let text = last_text(log, Some(field))
        .or_else(|| last_text(log, Some(REAL_OUTPUTS_UTILITY_MODE_FIELD)))?;
    let t = text.trim();
    if !ruleset.is_practice_match_mode(t) && ruleset.header.is_utility_mode_active(t) {
        Some(t.to_string())
    } else {
        None
    }
}

fn practice_match_mode_name(log: &LogData, ruleset: &Ruleset) -> Option<String> {
    let field = ruleset.header.utility_mode_field();
    let text = last_text(log, Some(field))
        .or_else(|| last_text(log, Some(REAL_OUTPUTS_UTILITY_MODE_FIELD)))?;
    let t = text.trim();
    ruleset.is_practice_match_mode(t).then(|| t.to_string())
}

fn nonempty(value: &Option<String>) -> bool {
    value
        .as_ref()
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
}

fn detect_kind(
    log: &LogData,
    ruleset: &Ruleset,
    event: &Option<String>,
    match_number: &Option<String>,
) -> Option<ReportKind> {
    let has_match = nonempty(match_number) && match_number.as_deref().map(str::trim) != Some("0");
    let fms = any_true(log, FMS_ATTACHED_FIELD);
    // Older AdvantageKit logs may lack FMSAttached but still carry EventName + MatchNumber.
    if has_match && (fms || nonempty(event)) {
        return Some(ReportKind::Postmatch);
    }
    if !practice_match_spans_opts(log, ruleset, true).is_empty()
        || practice_match_mode_name(log, ruleset).is_some()
    {
        return Some(ReportKind::Postmatch);
    }
    if !prematch_spans(log, ruleset).is_empty() || utility_mode_name(log, ruleset).is_some() {
        return Some(ReportKind::Prematch);
    }
    None
}

pub fn maybe_write_session_reports(
    session: &Path,
    deploy: &Path,
) -> Result<Option<(ReportKind, SavedReport)>> {
    maybe_write_session_reports_or_builtin(session, Some(deploy))
}

pub fn maybe_write_session_reports_or_builtin(
    session: &Path,
    deploy: Option<&Path>,
) -> Result<Option<(ReportKind, SavedReport)>> {
    let logs = discover_wpilogs(session)?;
    let Some(wpilog) = logs.first() else {
        return Ok(None);
    };
    let (ruleset, names, _) = load_deploy_or_builtin(deploy)?;
    let probe_log = {
        let mut wanted = HashSet::new();
        wanted.insert(ruleset.header.utility_mode_field().to_string());
        wanted.insert(REAL_OUTPUTS_UTILITY_MODE_FIELD.into());
        wanted.insert(FMS_ATTACHED_FIELD.into());
        if let Some(f) = &ruleset.header.event {
            wanted.insert(f.clone());
        }
        if let Some(f) = ruleset.header.match_field() {
            wanted.insert(f.to_string());
        }
        read_wpilog(wpilog, &wanted)?
    };
    let event = last_text(&probe_log, ruleset.header.event.as_deref());
    let match_number = last_text(&probe_log, ruleset.header.match_field());
    let kind = detect_kind(&probe_log, &ruleset, &event, &match_number);
    let Some(kind) = kind else {
        return Ok(None);
    };
    let dest = session.join(kind.file_name());
    if dest.exists() {
        if let Some(saved) = SavedReport::load(&dest) {
            return Ok(Some((kind, saved)));
        }
    }
    let tl = timeline::scan_dir_readonly(session);
    let has_fms_match = nonempty(&match_number)
        && match_number.as_deref().map(str::trim) != Some("0")
        && (any_true(&probe_log, FMS_ATTACHED_FIELD) || nonempty(&event));
    let practice_spans = practice_match_spans_opts(&probe_log, &ruleset, true);
    let is_practice_match =
        kind == ReportKind::Postmatch && !has_fms_match && !practice_spans.is_empty();
    let saved = if is_practice_match {
        let span = practice_spans.last().unwrap();
        let pieces = vec![(wpilog.clone(), span.start_us, span.end_us)];
        let (unix_start, _) = report_unix_range(&tl, &pieces);
        let label = practice_match_label(1, unix_start);
        let found = FoundMatch {
            event: None,
            match_number: label,
            pieces,
            play: 1,
            practice_mode: Some(span.mode.clone()),
        };
        let (report, _, _) = evaluate_match_pieces(&found, &tl, &ruleset, &names)?;
        SavedReport::from_eval(ReportKind::Postmatch, &report, Some(span.mode.clone()))
    } else {
        let tl_ctx = tl.file_span(wpilog).map(|(start, end)| TimelineEvalCtx {
            timeline: &tl,
            start,
            end,
            match_pieces: 1,
            play_start: None,
        });
        let pre_spans = prematch_spans(&probe_log, &ruleset);
        let pre_range: Vec<(u64, u64)> = pre_spans.iter().map(|s| (s.start_us, s.end_us)).collect();
        let range_arg = if kind == ReportKind::Prematch && !pre_range.is_empty() {
            Some(pre_range.as_slice())
        } else {
            None
        };
        let mode = if kind == ReportKind::Prematch {
            pre_spans
                .last()
                .map(|s| s.mode.clone())
                .or_else(|| utility_mode_name(&probe_log, &ruleset))
        } else {
            None
        };
        let baselines = baselines_for_ruleset(&ruleset, Some(session));
        let report = evaluate_log_filtered(
            wpilog,
            &ruleset,
            &names,
            Some(kind),
            mode.as_deref(),
            range_arg,
            tl_ctx.as_ref(),
            &baselines,
        )?;
        SavedReport::from_eval(kind, &report, mode)
    };
    if let Err(err) = saved.write(&dest) {
        eprintln!("could not write {}: {err}", dest.display());
    }
    Ok(Some((kind, saved)))
}

/// Read-only discovery of all FMS Matches in one directory (never writes files).
pub(crate) fn discover_dir_matches(
    dir: &Path,
    ruleset: &Ruleset,
) -> Result<(Timeline, Vec<FoundMatch>)> {
    let timeline = timeline::scan_dir_readonly(dir);
    let logs = discover_wpilogs_flat(dir)?;
    let mut matches: Vec<FoundMatch> = Vec::new();
    for wpilog in &logs {
        let mut wanted = HashSet::new();
        wanted.insert(FMS_ATTACHED_FIELD.into());
        if let Some(f) = &ruleset.header.event {
            wanted.insert(f.clone());
        }
        if let Some(f) = ruleset.header.match_field() {
            wanted.insert(f.to_string());
        }
        let Ok(log) = read_wpilog(wpilog, &wanted) else {
            continue;
        };
        for span in match_spans_in(&log, ruleset, wpilog) {
            if let Some(existing) = matches
                .iter_mut()
                .find(|m| m.match_number == span.match_number && m.event == span.event)
            {
                existing
                    .pieces
                    .push((wpilog.clone(), span.start_us, span.end_us));
            } else {
                matches.push(FoundMatch {
                    event: span.event,
                    match_number: span.match_number,
                    pieces: vec![(wpilog.clone(), span.start_us, span.end_us)],
                    play: 1,
                    practice_mode: None,
                });
            }
        }
    }
    let matches = split_plays(matches, &timeline);
    Ok((timeline, matches))
}

fn discover_wpilogs_flat(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut akit = Vec::new();
    let mut any = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if !name.ends_with(".wpilog") {
            continue;
        }
        any.push(path.clone());
        if name.starts_with("akit_") {
            akit.push(path);
        }
    }
    akit.sort();
    any.sort();
    if !akit.is_empty() {
        Ok(akit)
    } else {
        Ok(any)
    }
}

/// Read-only evaluation of one Match across all its pieces (used by both Postmatch and Backtest).
/// When the robot was first enabled inside the Match pieces (unix seconds).
fn first_enable_unix(
    pieces: &[(PathBuf, u64, u64)],
    timeline: &Timeline,
    ruleset: &Ruleset,
) -> Option<i64> {
    let field = ruleset.enabled_field.as_deref()?;
    let wanted: HashSet<String> = [field.to_string()].into();
    pieces
        .iter()
        .filter_map(|(p, lo, hi)| {
            let log = read_wpilog(p, &wanted).ok()?;
            let series = log.series.get(field)?;
            let ts = (0..series.len())
                .find(|&i| {
                    let t = series.ts_at(i);
                    t >= *lo && t <= *hi && series.bool_at(i) == Some(true)
                })
                .map(|i| series.ts_at(i))?;
            Some(LogClock::of(p, Some(timeline)).unix(ts) as i64)
        })
        .min()
}

pub(crate) fn evaluate_match_pieces(
    found: &FoundMatch,
    timeline: &Timeline,
    ruleset: &Ruleset,
    names: &Names,
) -> Result<(Report, i64, Option<i64>)> {
    let (unix_start, unix_end) = report_unix_range(timeline, &found.pieces);
    let play_start = first_enable_unix(&found.pieces, timeline, ruleset);
    let tl_ctx = unix_end.map(|end| TimelineEvalCtx {
        timeline,
        start: unix_start,
        end,
        play_start,
        // Robot logs, not FMS windows: FMS can drop and reattach inside one log without a reboot.
        match_pieces: found
            .pieces
            .iter()
            .map(|(p, _, _)| p)
            .collect::<HashSet<_>>()
            .len(),
    });
    let baselines = baselines_for_ruleset(
        ruleset,
        found.pieces.first().and_then(|(p, _, _)| p.parent()),
    );
    let mut merged: Option<Report> = None;
    for (wpilog, start, end) in &found.pieces {
        let range = [(*start, *end)];
        let mut report = evaluate_log_filtered(
            wpilog,
            ruleset,
            names,
            Some(ReportKind::Postmatch),
            found.practice_mode.as_deref(),
            Some(&range),
            tl_ctx.as_ref(),
            &baselines,
        )?;
        report.event = found.event.clone();
        report.match_number = Some(found.match_number.clone());
        merged = Some(match merged {
            Some(prev) => merge_eval(prev, report),
            None => report,
        });
    }
    let mut report = merged.ok_or("match had no pieces")?;
    // A reboot is the stretch between one robot log ending and the next starting.
    let mut logs: Vec<(f64, f64)> = found
        .pieces
        .iter()
        .map(|(p, _, _)| p)
        .collect::<HashSet<_>>()
        .into_iter()
        .filter_map(|p| {
            let (lo, hi) = timeline::wpilog_bounds(p)?;
            let clock = LogClock::of(p, Some(timeline));
            Some((clock.unix(lo), clock.unix(hi)))
        })
        .collect();
    logs.sort_by(|a, b| a.0.total_cmp(&b.0));
    let gaps: Vec<(f64, f64)> = logs
        .windows(2)
        .map(|w| (w[0].1, w[1].0.max(w[0].1)))
        .collect();
    explain_from_photon(&mut report, found, ruleset, unix_start, unix_end);
    ds_errors_from_logs(
        &mut report,
        &found.pieces,
        timeline,
        ruleset,
        names,
        unix_start,
        unix_end,
    );
    for r in &mut report.results {
        let is_reboot = ruleset
            .rules
            .iter()
            .any(|rule| rule.id == r.rule_id && rule.check == CheckKind::Reboot);
        if is_reboot && r.verdict == Verdict::Fail {
            r.when_unix = gaps.clone();
        }
    }
    Ok((report, unix_start, unix_end))
}

const GIT_SHA_FIELD: &str = "/RealMetadata/GitSHA";
const GIT_BRANCH_FIELD: &str = "/RealMetadata/GitBranch";
const GIT_DIRTY_FIELD: &str = "/RealMetadata/GitDirty";
const BUILD_DATE_FIELD: &str = "/RealMetadata/BuildDate";
const PROJECT_NAME_FIELD: &str = "/RealMetadata/ProjectName";

/// Fill in what only the PhotonVision coprocessor's logs know: why a vision Rule failed
/// (`explain: photon`), and whether its PhotonVision version matches the robot's PhotonLib.
fn explain_from_photon(
    report: &mut Report,
    found: &FoundMatch,
    ruleset: &Ruleset,
    unix_start: i64,
    unix_end: Option<i64>,
) {
    let rule_of = |id: &str| ruleset.rules.iter().find(|r| r.id == id);
    let wants = report.results.iter().any(|r| {
        rule_of(&r.rule_id).is_some_and(|rule| {
            rule.check == CheckKind::PhotonVersion
                || (rule.check == CheckKind::Versions
                    && rule
                        .version_components()
                        .iter()
                        .any(|c| c == "photonvision"))
                || (r.verdict == Verdict::Fail && rule.explain.as_deref() == Some("photon"))
        })
    });
    let Some(day) = found.pieces.first().and_then(|(p, _, _)| p.parent()) else {
        return;
    };
    if !wants {
        return;
    }
    let all = crate::photon_log::sessions_near(day);
    let pv_match_number = if found.practice_mode.is_some() {
        ""
    } else {
        found.match_number.as_str()
    };
    let sessions = crate::photon_log::for_match(
        &all,
        found.event.as_deref(),
        pv_match_number,
        (unix_start, unix_end.unwrap_or(unix_start)),
    );
    add_photon_sessions_to_inventory(&mut report.version_inventory, &sessions);
    let enabled = report.enabled_unix.clone();
    let inv_snapshot = report.version_inventory.clone();
    for r in &mut report.results {
        let Some(rule) = rule_of(&r.rule_id) else {
            continue;
        };
        if rule.check == CheckKind::PhotonVersion {
            let lib = r.photonlib.take();
            let (verdict, detail) = photon_version_verdict(&sessions, lib);
            r.verdict = verdict;
            r.detail = detail;
        } else if rule.check == CheckKind::Versions
            && rule
                .version_components()
                .iter()
                .any(|c| c == "photonvision")
        {
            let (verdict, detail) = eval_versions_rule(rule, &inv_snapshot);
            r.verdict = verdict;
            r.detail = detail;
        } else if r.verdict == Verdict::Fail && rule.explain.as_deref() == Some("photon") {
            let mut spans = r.when_unix.clone();
            spans.sort_by(|a, b| a.0.total_cmp(&b.0));
            // Cameras dropping a few seconds apart (or blinking as they come back) are one event.
            let mut merged: Vec<(f64, f64)> = Vec::new();
            for s in spans {
                match merged.last_mut() {
                    Some(last) if s.0 <= last.1 + 5.0 => last.1 = last.1.max(s.1),
                    _ => merged.push(s),
                }
            }
            let spans = merged;
            let mut causes: Vec<String> = Vec::new();
            for span in &spans {
                let why = crate::photon_log::explain(&sessions, &enabled, *span);
                if !causes.contains(&why) {
                    causes.push(why);
                }
            }
            if spans.is_empty() {
                causes.push(if sessions.is_empty() {
                    "No PhotonVision log for this Match, so the cause is unknown.".into()
                } else {
                    "The failure has no times to line up with the PhotonVision log.".into()
                });
            }
            r.cause = Some(causes.join("\n"));
        }
    }
}

fn add_photon_sessions_to_inventory(
    inv: &mut VersionInventory,
    sessions: &[Arc<crate::photon_log::PvSession>],
) {
    for (idx, s) in sessions.iter().enumerate() {
        let Some(v) = &s.version else { continue };
        let label = s
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string)
            .unwrap_or_else(|| format!("photonvision-{}", idx + 1));
        inv.add_photonvision(label, v.clone());
    }
}

/// Enrich a Prematch or standalone-log Report with PhotonVision logs overlapping `window`.
fn enrich_versions_from_photon_window(
    report: &mut Report,
    day: &Path,
    ruleset: &Ruleset,
    window: (i64, i64),
) {
    let rule_of = |id: &str| ruleset.rules.iter().find(|r| r.id == id);
    let wants = report.results.iter().any(|r| {
        rule_of(&r.rule_id).is_some_and(|rule| {
            rule.check == CheckKind::PhotonVersion
                || (rule.check == CheckKind::Versions
                    && rule
                        .version_components()
                        .iter()
                        .any(|c| c == "photonvision"))
        })
    });
    if !wants {
        return;
    }
    let all = crate::photon_log::sessions_near(day);
    let sessions = crate::photon_log::for_window(&all, window);
    if sessions.is_empty() {
        return;
    }
    add_photon_sessions_to_inventory(&mut report.version_inventory, &sessions);
    let inv_snapshot = report.version_inventory.clone();
    for r in &mut report.results {
        let Some(rule) = rule_of(&r.rule_id) else {
            continue;
        };
        if rule.check == CheckKind::PhotonVersion {
            let lib = r.photonlib.take();
            let (verdict, detail) = photon_version_verdict(&sessions, lib);
            r.verdict = verdict;
            r.detail = detail;
        } else if rule.check == CheckKind::Versions
            && rule
                .version_components()
                .iter()
                .any(|c| c == "photonvision")
        {
            let (verdict, detail) = eval_versions_rule(rule, &inv_snapshot);
            r.verdict = verdict;
            r.detail = detail;
        }
    }
}

/// Share the same time-filtered Driver Station entries between `ds_errors`, `can_ids`, and
/// `versions` (Phoenix firmware / PhotonVision mismatch alerts).
fn ds_errors_from_logs(
    report: &mut Report,
    pieces: &[(PathBuf, u64, u64)],
    timeline: &Timeline,
    ruleset: &Ruleset,
    names: &Names,
    unix_start: i64,
    unix_end: Option<i64>,
) {
    let rules: Vec<&Rule> = ruleset
        .rules
        .iter()
        .filter(|r| {
            matches!(
                r.check,
                CheckKind::DsErrors | CheckKind::CanIds | CheckKind::Versions
            )
        })
        .collect();
    let wanted = |id: &str| rules.iter().copied().find(|r| r.id == id);
    if !report.results.iter().any(|r| wanted(&r.rule_id).is_some()) {
        return;
    }
    let Some(day) = pieces.first().and_then(|(p, _, _)| p.parent()) else {
        return;
    };
    let mut entries: Vec<(f64, crate::ds_log::DsError)> = Vec::new();
    let mut seen: HashSet<(u64, u32, i32, bool)> = HashSet::new();
    let mut read_error = None;
    let mut read_any = false;
    if let Some(end) = unix_end {
        for f in timeline.files.iter().filter(|f| f.kind == "ds") {
            if f.end.unwrap_or(f.start) < unix_start || f.start > end {
                continue;
            }
            let path = day.join(&f.name);
            let log = match crate::ds_log::read(&path) {
                Ok(log) => log,
                Err(e) => {
                    read_error = Some(e.to_string());
                    continue;
                }
            };
            read_any = true;
            // Driver Station log time runs across files: the file opened at its base time,
            // which is the time in its name.
            let opened = timeline
                .file_start(&path)
                .or_else(|| timeline::parse_stamp(&f.name))
                .unwrap_or(f.start) as f64;
            for e in log.errors {
                let t = opened + e.ts.saturating_sub(log.base_ts) as f64 / 1e6;
                if t < unix_start as f64 || t > end as f64 {
                    continue;
                }
                // Two files can hold the same entry; the robot's timestamp and sequence tell.
                if e.robot_ts != 0 && !seen.insert((e.robot_ts, e.seq, e.code, e.crash)) {
                    continue;
                }
                entries.push((t, e));
            }
        }
    }
    entries.sort_by(|a, b| a.0.total_cmp(&b.0));

    // Feed any Phoenix firmware / PhotonVision version mismatch alerts from DS logs into inventory.
    let mut added_version_alert = false;
    for (_, e) in &entries {
        if let Some(alert) = versions::classify_version_error_text(&e.location, &e.details) {
            match alert {
                versions::ConsoleVersionAlert::PhoenixFirmware(msg) => {
                    report.version_inventory.add_phoenix_alert(msg);
                    added_version_alert = true;
                }
                versions::ConsoleVersionAlert::PhotonVision(msg) => {
                    report.version_inventory.add_photon_alert(msg);
                    added_version_alert = true;
                }
            }
        }
    }
    let inv_snapshot = if added_version_alert {
        Some(report.version_inventory.clone())
    } else {
        None
    };

    for r in &mut report.results {
        let Some(rule) = wanted(&r.rule_id) else {
            continue;
        };
        if rule.check == CheckKind::Versions {
            if let Some(inv) = &inv_snapshot {
                let (verdict, detail) = eval_versions_rule(rule, inv);
                r.verdict = verdict;
                r.detail = detail;
            }
            continue;
        }
        *r = if let Some(error) = &read_error {
            finish_rule(rule, Verdict::Fail, error.clone())
        } else if rule.check == CheckKind::CanIds {
            let mut files = Vec::new();
            for (path, _, _) in pieces {
                for hoot in recording_hoots(path) {
                    if !files.iter().any(|f: &HootFile| f.path == hoot.path) {
                        files.push(hoot);
                    }
                }
            }
            eval_can_ids(rule, names, &files, &entries, read_any)
        } else if read_any {
            eval_ds_errors(rule, &entries)
        } else if rule.on_missing == OnMissing::Skip {
            finish_rule(
                rule,
                Verdict::Skip,
                "no Driver Station log for this Match".into(),
            )
        } else {
            finish_rule(
                rule,
                Verdict::Fail,
                "no Driver Station log for this Match (source_gap reports a missing log)".into(),
            )
        };
    }
}

/// `message` with its numbers blanked, so repeats with different numbers group together.
fn blank_numbers(message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    let mut in_number = false;
    for c in message.chars() {
        if c.is_ascii_digit() {
            if !in_number {
                out.push('#');
            }
            in_number = true;
        } else {
            in_number = false;
            out.push(c);
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clip(text: &str, max: usize) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    if line.chars().count() <= max {
        line.to_string()
    } else {
        format!("{}…", line.chars().take(max).collect::<String>())
    }
}

/// Errors and warnings from the Driver Station log, already limited to the Match.
fn eval_ds_errors(rule: &Rule, entries: &[(f64, crate::ds_log::DsError)]) -> RuleResult {
    struct Kind {
        error: bool,
        crash: bool,
        code: i32,
        key: String,
        details: String,
        places: Vec<String>,
        count: u64,
        first: f64,
    }
    let mut kinds: Vec<Kind> = Vec::new();
    let mut error_times: Vec<f64> = Vec::new();
    for (t, e) in entries {
        if !e.crash && rule.ignore_codes.contains(&e.code) {
            continue;
        }
        let error = e.is_error || e.crash;
        let key = blank_numbers(&clip(&e.details, 400));
        // Phoenix names the device, then the signal: keep the device.
        let place = e
            .location
            .split(" Status Signal ")
            .next()
            .unwrap_or("")
            .trim()
            .to_string();
        let kind = match kinds.iter_mut().position(|k| {
            k.error == error && k.crash == e.crash && k.code == e.code && k.key == key
        }) {
            Some(i) => &mut kinds[i],
            None => {
                kinds.push(Kind {
                    error,
                    crash: e.crash,
                    code: e.code,
                    key,
                    details: e.details.clone(),
                    places: Vec::new(),
                    count: 0,
                    first: *t,
                });
                kinds.last_mut().unwrap()
            }
        };
        kind.count += u64::from(e.occurrences);
        if !place.is_empty() && !kind.places.contains(&place) {
            kind.places.push(place);
        }
        if error {
            error_times.push(*t);
        }
    }
    let sum =
        |f: &dyn Fn(&Kind) -> bool| kinds.iter().filter(|k| f(k)).map(|k| k.count).sum::<u64>();
    let errors = sum(&|k| k.error && !k.crash);
    let crashes = sum(&|k| k.crash);
    let warnings = sum(&|k| !k.error);
    let mut codes: Vec<i64> = Vec::new();
    for k in kinds.iter().filter(|k| k.error && !k.crash) {
        if !codes.contains(&i64::from(k.code)) {
            codes.push(i64::from(k.code));
        }
    }
    let measured = vec![
        ("errors".to_string(), errors as f64),
        ("warnings".to_string(), warnings as f64),
        ("crashes".to_string(), crashes as f64),
    ];
    let ok = if rule.expr.is_some() {
        match eval_cel_with(rule, |ctx, vars| {
            if vars & (VAR_ERRORS | VAR_VALUE) != 0 {
                ctx.add_variable_from_value("errors", errors as i64);
                ctx.add_variable_from_value("value", errors as i64);
            }
            if vars & VAR_WARNINGS != 0 {
                ctx.add_variable_from_value("warnings", warnings as i64);
            }
            if vars & VAR_CRASHES != 0 {
                ctx.add_variable_from_value("crashes", crashes as i64);
            }
            if vars & VAR_CODES != 0 {
                ctx.add_variable_from_value("codes", codes.clone());
            }
        }) {
            Ok(b) => b,
            Err(err) => return finish_rule(rule, Verdict::Skip, err.to_string()),
        }
    } else {
        compare(
            (errors + crashes) as f64,
            rule.op.unwrap_or(Op::Lte),
            rule.value.unwrap_or(0.0),
        )
    };

    let describe = |k: &Kind| {
        // 0 and 1 are the generic codes (info, and WPILib's reportError/reportWarning).
        let mut line = if k.crash {
            format!("crash: {}", clip(&k.details, 140))
        } else if k.code == 0 || k.code == 1 {
            clip(&k.details, 140)
        } else {
            format!("{} {}", k.code, clip(&k.details, 140))
        };
        if k.count > 1 {
            line.push_str(&format!(" ×{}", k.count));
        }
        if !k.places.is_empty() {
            let mut places = k
                .places
                .iter()
                .take(3)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            if k.places.len() > 3 {
                places.push_str(&format!(", +{} more", k.places.len() - 3));
            }
            line.push_str(&format!(" ({places})"));
        }
        line
    };
    let mut by_count: Vec<&Kind> = kinds.iter().collect();
    by_count.sort_by(|a, b| b.count.cmp(&a.count).then(a.first.total_cmp(&b.first)));
    let mut parts = Vec::new();
    let bad: Vec<&&Kind> = by_count.iter().filter(|k| k.error).collect();
    if !bad.is_empty() {
        let mut list: Vec<String> = bad.iter().take(5).map(|k| describe(k)).collect();
        if bad.len() > 5 {
            list.push(format!("+{} more kinds", bad.len() - 5));
        }
        let mut head = format!("{errors} error{}", if errors == 1 { "" } else { "s" });
        if crashes > 0 {
            head.push_str(&format!(
                ", {crashes} crash{}",
                if crashes == 1 { "" } else { "es" }
            ));
        }
        parts.push(format!("{head}: {}", list.join("; ")));
    }
    let warn: Vec<&&Kind> = by_count.iter().filter(|k| !k.error).collect();
    if !warn.is_empty() {
        let list: Vec<String> = warn.iter().take(3).map(|k| describe(k)).collect();
        parts.push(format!(
            "{warnings} warning{}: {}{}",
            if warnings == 1 { "" } else { "s" },
            list.join("; "),
            if warn.len() > 3 {
                format!("; +{} more kinds", warn.len() - 3)
            } else {
                String::new()
            }
        ));
    }
    let detail = if parts.is_empty() {
        "no errors or warnings from the Driver Station".to_string()
    } else {
        parts.join(" | ")
    };
    let verdict = if ok { Verdict::Pass } else { Verdict::Fail };
    let mut result = finish_rule_measured(rule, verdict, detail, measured);
    if verdict == Verdict::Fail {
        // Errors seconds apart are one stretch on the Match timeline.
        for t in error_times {
            match result.when_unix.last_mut() {
                Some(last) if t <= last.1 + 2.0 => last.1 = last.1.max(t),
                _ => result.when_unix.push((t, t)),
            }
        }
    }
    result
}

fn photon_version_verdict(
    sessions: &[Arc<crate::photon_log::PvSession>],
    photonlib: Option<std::result::Result<String, String>>,
) -> (Verdict, String) {
    use crate::photon_log::{normalize_version, version_year};
    let mut pv: Vec<String> = Vec::new();
    for v in sessions.iter().filter_map(|s| s.version.clone()) {
        if !pv.contains(&v) {
            pv.push(v);
        }
    }
    if pv.is_empty() {
        return (
            Verdict::Fail,
            "no PhotonVision log for this Match, so the coprocessor's version is unknown".into(),
        );
    }
    let lib = match photonlib {
        Some(Ok(v)) => v,
        Some(Err(why)) => return (Verdict::Fail, why),
        None => return (Verdict::Fail, "robot log not read".into()),
    };
    let bad: Vec<&String> = pv
        .iter()
        .filter(|v| normalize_version(v) != normalize_version(&lib))
        .collect();
    if bad.is_empty() {
        return (
            Verdict::Pass,
            format!(
                "coprocessor PhotonVision {} matches robot PhotonLib {lib}",
                pv.join(", ")
            ),
        );
    }
    let mut detail = format!(
        "coprocessor runs PhotonVision {}, robot code uses PhotonLib {lib}",
        bad.iter()
            .map(|v| v.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );
    if bad.iter().any(|v| version_year(v) != version_year(&lib)) {
        detail.push_str(" (different seasons; they won't work together)");
    }
    (Verdict::Fail, detail)
}

type PhotonLibCache = HashMap<(PathBuf, String), std::result::Result<String, String>>;
static PHOTONLIB: std::sync::Mutex<Option<PhotonLibCache>> = std::sync::Mutex::new(None);

/// PhotonLib version the robot code was built with: `vendordeps/photonlib.json` at the commit
/// the robot log names (`/RealMetadata/GitSHA`), or the working copy when the log has none.
fn photonlib_version(
    deploy: Option<&Path>,
    sha: Option<&str>,
) -> std::result::Result<String, String> {
    let deploy = deploy.ok_or("no Deploy Directory, so the robot project is unknown")?;
    let root = deploy
        .ancestors()
        .find(|d| d.join(".git").exists())
        .ok_or("the Deploy Directory isn't in a git repo")?;
    let vendordeps = deploy
        .ancestors()
        .take_while(|d| d.starts_with(root))
        .map(|d| d.join("vendordeps").join("photonlib.json"))
        .find(|p| p.is_file())
        .ok_or("the robot project has no vendordeps/photonlib.json")?;
    let rel = vendordeps
        .strip_prefix(root)
        .map_err(|_| "vendordeps outside the repo")?
        .to_string_lossy()
        .replace('\\', "/");
    let sha = sha.map(str::trim).filter(|s| !s.is_empty());
    let key = (root.to_path_buf(), sha.unwrap_or("").to_string());
    if let Some(hit) = PHOTONLIB
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(HashMap::new)
        .get(&key)
    {
        return hit.clone();
    }
    let text = match sha {
        None => fs::read_to_string(&vendordeps).map_err(|e| e.to_string()),
        Some(sha) => {
            let mut cmd = std::process::Command::new("git");
            cmd.arg("-C")
                .arg(root)
                .arg("show")
                .arg(format!("{sha}:{rel}"));
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                cmd.creation_flags(CREATE_NO_WINDOW);
            }
            match cmd.output() {
                Ok(out) if out.status.success() => {
                    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
                }
                _ => Err(format!(
                    "the robot ran commit {}, which isn't in {} (or has no {rel}), so its PhotonLib \
                     version is unknown",
                    &sha[..sha.len().min(7)],
                    root.file_name().and_then(|n| n.to_str()).unwrap_or("the robot repo")
                )),
            }
        }
    };
    let version = text.and_then(|t| {
        serde_json::from_str::<serde_json::Value>(&t)
            .ok()
            .and_then(|v| v.get("version")?.as_str().map(str::to_string))
            .ok_or_else(|| format!("{rel} has no version"))
    });
    PHOTONLIB
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(HashMap::new)
        .insert(key, version.clone());
    version
}

/// A Match, Practice Match, or Prematch window found inside one wpilog, in log timestamps (microseconds).
#[derive(Debug, Clone)]
pub struct LogSpan {
    pub event: Option<String>,
    pub match_number: Option<String>,
    pub utility_mode: Option<String>,
    pub practice_match: bool,
    pub start_us: u64,
    pub end_us: u64,
}

/// The Matches, Practice Matches, and Prematch Utility Modes in a wpilog, read the same way Sync finds them.
pub fn log_spans(wpilog: &Path, ruleset: &Ruleset) -> Result<Vec<LogSpan>> {
    let mut wanted = HashSet::new();
    wanted.insert(ruleset.header.utility_mode_field().to_string());
    wanted.insert(REAL_OUTPUTS_UTILITY_MODE_FIELD.into());
    wanted.insert(FMS_ATTACHED_FIELD.into());
    if let Some(f) = &ruleset.header.event {
        wanted.insert(f.clone());
    }
    if let Some(f) = ruleset.header.match_field() {
        wanted.insert(f.to_string());
    }
    let log = read_wpilog(wpilog, &wanted)?;
    let fms_spans = match_spans_in(&log, ruleset, wpilog);
    let mut out: Vec<LogSpan> = fms_spans
        .iter()
        .map(|m| LogSpan {
            event: m.event.clone(),
            match_number: Some(m.match_number.clone()),
            utility_mode: None,
            practice_match: false,
            start_us: m.start_us,
            end_us: m.end_us,
        })
        .collect();
    out.extend(
        practice_match_spans_opts(&log, ruleset, true)
            .into_iter()
            .filter(|p| {
                !fms_spans
                    .iter()
                    .any(|m| m.start_us < p.end_us && p.start_us < m.end_us)
            })
            .map(|p| LogSpan {
                event: None,
                match_number: None,
                utility_mode: Some(p.mode),
                practice_match: true,
                start_us: p.start_us,
                end_us: p.end_us,
            }),
    );
    out.extend(prematch_spans(&log, ruleset).into_iter().map(|p| LogSpan {
        event: None,
        match_number: None,
        utility_mode: Some(p.mode),
        practice_match: false,
        start_us: p.start_us,
        end_us: p.end_us,
    }));
    out.sort_by_key(|s| s.start_us);
    Ok(out)
}

/// A value a test log can write for one field.
#[derive(Debug, Clone, PartialEq)]
pub enum SampleValue {
    Bool(bool),
    Double(f64),
}

/// For a test Prematch log (Match Simulator): each field a Prematch Rule reads, with a first and
/// last value that passes the Rule's `op`/`value`. Rules that read hoots or the Timeline, and
/// CEL-only numeric checks, are left out — a test log can't satisfy those honestly.
pub fn healthy_prematch_samples(ruleset: &Ruleset) -> Vec<(String, SampleValue, SampleValue)> {
    healthy_samples_for_kind(ruleset, ReportKind::Prematch)
}

/// Like [`healthy_prematch_samples`], for a synthetic Practice Match (Postmatch) test log.
pub fn healthy_postmatch_samples(ruleset: &Ruleset) -> Vec<(String, SampleValue, SampleValue)> {
    healthy_samples_for_kind(ruleset, ReportKind::Postmatch)
}

fn healthy_samples_for_kind(
    ruleset: &Ruleset,
    kind: ReportKind,
) -> Vec<(String, SampleValue, SampleValue)> {
    let mut out: Vec<(String, SampleValue, SampleValue)> = Vec::new();
    for rule in &ruleset.rules {
        if !rule.applies.runs(kind) {
            continue;
        }
        let target = |v: f64| match rule.op {
            Some(Op::Gt) => v + 1.0,
            Some(Op::Lt) => v - 1.0,
            _ => v,
        };
        let pair = match rule.check {
            CheckKind::AlwaysTrue => (SampleValue::Bool(true), SampleValue::Bool(true)),
            CheckKind::NeverTrue => (SampleValue::Bool(false), SampleValue::Bool(false)),
            CheckKind::Min | CheckKind::Max | CheckKind::Last => match rule.value {
                Some(v) => (
                    SampleValue::Double(target(v)),
                    SampleValue::Double(target(v)),
                ),
                None => continue,
            },
            CheckKind::Delta => match rule.value {
                Some(v) => (SampleValue::Double(0.0), SampleValue::Double(target(v))),
                None => continue,
            },
            _ => continue,
        };
        for f in rule.field_names() {
            if !out.iter().any(|(name, _, _)| name == f) {
                out.push((f.to_string(), pair.0.clone(), pair.1.clone()));
            }
        }
    }
    out
}

/// The field a Rules File uses for "the robot is enabled" (default `/DriverStation/Enabled`).
pub fn ruleset_enabled_field(ruleset: &Ruleset) -> &str {
    ruleset
        .enabled_field
        .as_deref()
        .unwrap_or("/DriverStation/Enabled")
}

pub fn maybe_write_day_reports(day: &Path, deploy: &Path) -> Result<Option<SavedReport>> {
    maybe_write_day_reports_with_open_or_builtin(day, Some(deploy), &HashSet::new())
}

/// Like [`maybe_write_day_reports`], falling back to built-in default Rules when `deploy` is
/// `None` or has no `rules.yaml`.
pub fn maybe_write_day_reports_or_builtin(
    day: &Path,
    deploy: Option<&Path>,
) -> Result<Option<SavedReport>> {
    maybe_write_day_reports_with_open_or_builtin(day, deploy, &HashSet::new())
}

/// Write any missing Postmatch/Prematch Reports in `day`. For `.wpilog` files listed in
/// `open_wpilogs` (still actively being written by the live robot), trailing unclosed Utility Mode
/// spans are skipped until the robot finishes the mode and clears `UtilityMode`, preventing a
/// partial mid-run report from freezing on disk.
pub fn maybe_write_day_reports_with_open(
    day: &Path,
    deploy: &Path,
    open_wpilogs: &HashSet<String>,
) -> Result<Option<SavedReport>> {
    maybe_write_day_reports_with_open_or_builtin(day, Some(deploy), open_wpilogs)
}

pub fn maybe_write_day_reports_with_open_or_builtin(
    day: &Path,
    deploy: Option<&Path>,
    open_wpilogs: &HashSet<String>,
) -> Result<Option<SavedReport>> {
    let (ruleset, _, _) = load_deploy_or_builtin(deploy)?;
    let baselines = baselines_for_ruleset(&ruleset, Some(day));
    maybe_write_day_reports_with_baselines_or_builtin(day, deploy, open_wpilogs, &baselines)
}

pub fn maybe_write_day_reports_with_baselines(
    day: &Path,
    deploy: &Path,
    open_wpilogs: &HashSet<String>,
    baselines: &BaselineStore,
) -> Result<Option<SavedReport>> {
    maybe_write_day_reports_with_baselines_or_builtin(day, Some(deploy), open_wpilogs, baselines)
}

pub fn maybe_write_day_reports_with_baselines_or_builtin(
    day: &Path,
    deploy: Option<&Path>,
    open_wpilogs: &HashSet<String>,
    baselines: &BaselineStore,
) -> Result<Option<SavedReport>> {
    let (ruleset, names, _) = load_deploy_or_builtin(deploy)?;
    let mut timeline = timeline::rebuild(day)?;
    let logs = discover_wpilogs(day)?;
    let mut matches: Vec<FoundMatch> = Vec::new();
    let mut practice_spans_found: Vec<FoundPracticeSpan> = Vec::new();
    let mut prematches: Vec<FoundPrematch> = Vec::new();
    for wpilog in &logs {
        let mut wanted = HashSet::new();
        wanted.insert(ruleset.header.utility_mode_field().to_string());
        wanted.insert(REAL_OUTPUTS_UTILITY_MODE_FIELD.into());
        wanted.insert(FMS_ATTACHED_FIELD.into());
        if let Some(f) = &ruleset.header.event {
            wanted.insert(f.clone());
        }
        if let Some(f) = ruleset.header.match_field() {
            wanted.insert(f.to_string());
        }
        if let Some(f) = &ruleset.enabled_field {
            wanted.insert(f.clone());
        }
        let log = read_wpilog(wpilog, &wanted)?;
        let fms_spans = match_spans_in(&log, &ruleset, wpilog);
        for span in &fms_spans {
            if let Some(existing) = matches
                .iter_mut()
                .find(|m| m.match_number == span.match_number && m.event == span.event)
            {
                existing
                    .pieces
                    .push((wpilog.clone(), span.start_us, span.end_us));
            } else {
                matches.push(FoundMatch {
                    event: span.event.clone(),
                    match_number: span.match_number.clone(),
                    pieces: vec![(wpilog.clone(), span.start_us, span.end_us)],
                    play: 1,
                    practice_mode: None,
                });
            }
        }
        let include_unclosed = !wpilog
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| open_wpilogs.contains(n));
        for pm in practice_match_spans_opts(&log, &ruleset, include_unclosed) {
            if fms_spans
                .iter()
                .any(|m| m.start_us < pm.end_us && pm.start_us < m.end_us)
            {
                continue;
            }
            practice_spans_found.push(FoundPracticeSpan {
                mode: pm.mode,
                start_us: pm.start_us,
                end_us: pm.end_us,
                open: pm.open,
                wpilog: wpilog.clone(),
            });
        }
        for pre in prematch_spans_opts(&log, &ruleset, include_unclosed) {
            prematches.push(FoundPrematch {
                mode: pre.mode,
                start_us: pre.start_us,
                end_us: pre.end_us,
                wpilog: wpilog.clone(),
            });
        }
    }

    let mut latest_written: Option<(i64, SavedReport)> = None;
    let archived_deploys = deploys_near_day(day);
    let active_deploy_info = deploy.and_then(crate::deploy::read_deploy_dir_info);

    for found in split_plays(matches, &timeline) {
        let file = report_file_name(
            ReportKind::Postmatch,
            found.event.as_deref(),
            Some(&found.match_number),
            None,
            (found.play > 1).then_some(found.play),
        );
        let dest = day.join(&file);
        if dest.exists() {
            continue;
        }
        let started = Instant::now();
        let (report, unix_start, unix_end) =
            evaluate_match_pieces(&found, &timeline, &ruleset, &names)?;
        let mut saved = SavedReport::from_eval(ReportKind::Postmatch, &report, None);
        enrich_report_deploy(
            &mut saved,
            unix_start,
            &archived_deploys,
            active_deploy_info.as_ref(),
        );
        let day_name = day.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let mut match_key = format!(
            "{day_name}|{}|{}",
            found.event.as_deref().unwrap_or(""),
            found.match_number
        );
        if found.play > 1 {
            match_key.push_str(&format!("#{}", found.play));
        }
        crate::silence::apply(&mut saved, Some(&match_key), unix_end);
        saved.eval_ms = Some(started.elapsed().as_millis() as u64);
        saved.write(&dest)?;
        if latest_written
            .as_ref()
            .is_none_or(|(t, _)| unix_start >= *t)
        {
            latest_written = Some((unix_start, saved));
        }
        timeline.upsert_report(TimelineReport {
            file,
            kind: "postmatch".into(),
            event: found.event,
            match_number: Some(found.match_number),
            start: unix_start,
            end: unix_end,
        });
    }

    let mut practice_mode_counts: HashMap<String, usize> = HashMap::new();
    for (seq_idx, (mode, pieces)) in group_practice_matches(practice_spans_found, &timeline)
        .into_iter()
        .enumerate()
    {
        let seq = seq_idx + 1;
        let mode_idx = {
            let c = practice_mode_counts
                .entry(mode.to_ascii_lowercase())
                .or_insert(0);
            *c += 1;
            *c
        };
        let suffix = (mode_idx > 1).then_some(mode_idx);
        let file = report_file_name(ReportKind::Postmatch, None, None, Some(&mode), suffix);
        let dest = day.join(&file);
        if dest.exists() {
            continue;
        }
        let started = Instant::now();
        let (unix_start, _) = report_unix_range(&timeline, &pieces);
        let label = practice_match_label(seq, unix_start);
        let found = FoundMatch {
            event: None,
            match_number: label.clone(),
            pieces,
            play: mode_idx,
            practice_mode: Some(mode.clone()),
        };
        let (report, unix_start, unix_end) =
            evaluate_match_pieces(&found, &timeline, &ruleset, &names)?;
        let mut saved = SavedReport::from_eval(ReportKind::Postmatch, &report, Some(mode.clone()));
        let day_name = day.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let match_key = format!("{day_name}|practice|{mode}#{mode_idx}");
        crate::silence::apply(&mut saved, Some(&match_key), unix_end);
        saved.eval_ms = Some(started.elapsed().as_millis() as u64);
        saved.write(&dest)?;
        if latest_written
            .as_ref()
            .is_none_or(|(t, _)| unix_start >= *t)
        {
            latest_written = Some((unix_start, saved));
        }
        timeline.upsert_report(TimelineReport {
            file,
            kind: "postmatch".into(),
            event: None,
            match_number: Some(label),
            start: unix_start,
            end: unix_end,
        });
    }

    let mut mode_counts: HashMap<String, usize> = HashMap::new();
    for found in prematches {
        let idx = {
            let c = mode_counts.entry(found.mode.clone()).or_insert(0);
            *c += 1;
            *c
        };
        let suffix = if idx > 1 { Some(idx) } else { None };
        let file = report_file_name(ReportKind::Prematch, None, None, Some(&found.mode), suffix);
        let dest = day.join(&file);
        if dest.exists() {
            continue;
        }
        let started = Instant::now();
        let pieces = [(found.wpilog.clone(), found.start_us, found.end_us)];
        let (unix_start, unix_end) = report_unix_range(&timeline, &pieces);
        let tl_ctx = unix_end.map(|end| TimelineEvalCtx {
            timeline: &timeline,
            start: unix_start,
            end,
            match_pieces: 1,
            play_start: None,
        });
        let range = [(found.start_us, found.end_us)];
        let mut report = evaluate_log_filtered(
            &found.wpilog,
            &ruleset,
            &names,
            Some(ReportKind::Prematch),
            Some(&found.mode),
            Some(&range),
            tl_ctx.as_ref(),
            baselines,
        )?;
        enrich_versions_from_photon_window(
            &mut report,
            day,
            &ruleset,
            (unix_start, unix_end.unwrap_or(unix_start)),
        );
        ds_errors_from_logs(
            &mut report,
            &pieces,
            &timeline,
            &ruleset,
            &names,
            unix_start,
            unix_end,
        );
        let mut saved =
            SavedReport::from_eval(ReportKind::Prematch, &report, Some(found.mode.clone()));
        enrich_report_deploy(
            &mut saved,
            unix_start,
            &archived_deploys,
            active_deploy_info.as_ref(),
        );
        crate::silence::apply(&mut saved, None, unix_end);
        saved.eval_ms = Some(started.elapsed().as_millis() as u64);
        saved.write(&dest)?;
        if latest_written
            .as_ref()
            .is_none_or(|(t, _)| unix_start >= *t)
        {
            latest_written = Some((unix_start, saved));
        }
        timeline.upsert_report(TimelineReport {
            file,
            kind: "prematch".into(),
            event: None,
            match_number: None,
            start: unix_start,
            end: unix_end,
        });
    }

    timeline.save(day)?;
    Ok(latest_written.map(|(_, r)| r))
}

fn report_unix_range(timeline: &Timeline, pieces: &[(PathBuf, u64, u64)]) -> (i64, Option<i64>) {
    let mut start = i64::MAX;
    let mut end = i64::MIN;
    let mut any = false;
    for (wpilog, t0, t1) in pieces {
        let file_start = timeline
            .file_start(wpilog)
            .or_else(|| {
                wpilog
                    .file_name()
                    .and_then(|n| n.to_str())
                    .and_then(timeline::parse_stamp)
            })
            .unwrap_or(0);
        if let Some((a, b)) = timeline::map_range(wpilog, file_start, *t0, *t1) {
            any = true;
            start = start.min(a);
            end = end.max(b);
        }
    }
    if any {
        (start, Some(end))
    } else {
        (0, None)
    }
}

pub(crate) struct FoundMatch {
    pub event: Option<String>,
    pub match_number: String,
    pub pieces: Vec<(PathBuf, u64, u64)>,
    /// 1 for the first time this Match was played today, 2 for a replay, and so on.
    pub play: usize,
    /// Set when this Match came from a Practice Match Utility Mode instead of FMS.
    pub practice_mode: Option<String>,
}

/// A gap this long between pieces of the same event and Match number means the Match was played
/// again (a replay, or the simulator), not that the robot rebooted mid-Match.
const REPLAY_GAP_S: i64 = 120;

/// Split each Match into separate plays by wall-clock time, oldest first, numbering them.
fn split_plays(matches: Vec<FoundMatch>, timeline: &Timeline) -> Vec<FoundMatch> {
    let mut out = Vec::new();
    for found in matches {
        let mut pieces: Vec<((i64, i64), (PathBuf, u64, u64))> = found
            .pieces
            .into_iter()
            .map(|p| {
                let (a, b) = report_unix_range(timeline, std::slice::from_ref(&p));
                ((a, b.unwrap_or(a)), p)
            })
            .collect();
        pieces.sort_by_key(|((a, _), _)| *a);
        let mut plays: Vec<(i64, Vec<(PathBuf, u64, u64)>)> = Vec::new();
        for ((a, b), p) in pieces {
            match plays.last_mut() {
                // Unknown wall-clock times (0) stay with the play they came with.
                Some((end, list)) if a == 0 || a - *end <= REPLAY_GAP_S => {
                    *end = (*end).max(b);
                    list.push(p);
                }
                _ => plays.push((b, vec![p])),
            }
        }
        for (i, (_, pieces)) in plays.into_iter().enumerate() {
            out.push(FoundMatch {
                event: found.event.clone(),
                match_number: found.match_number.clone(),
                pieces,
                play: i + 1,
                practice_mode: found.practice_mode.clone(),
            });
        }
    }
    out
}

struct FoundPracticeSpan {
    mode: String,
    start_us: u64,
    end_us: u64,
    open: bool,
    wpilog: PathBuf,
}

/// Order Practice Match spans chronologically, merging two spans across a mid-Practice-Match
/// reboot (previous log ended while the Practice Match Utility Mode was still open, and the next
/// log resumed the same mode within `REPLAY_GAP_S`). Cleanly ended back-to-back Practice Matches
/// stay separate.
fn group_practice_matches(
    spans: Vec<FoundPracticeSpan>,
    timeline: &Timeline,
) -> Vec<(String, Vec<(PathBuf, u64, u64)>)> {
    let mut items: Vec<((i64, i64), FoundPracticeSpan)> = spans
        .into_iter()
        .map(|s| {
            let p = (s.wpilog.clone(), s.start_us, s.end_us);
            let (a, b) = report_unix_range(timeline, std::slice::from_ref(&p));
            ((a, b.unwrap_or(a)), s)
        })
        .collect();
    items.sort_by(|((a1, _), s1), ((a2, _), s2)| {
        a1.cmp(a2)
            .then_with(|| s1.wpilog.cmp(&s2.wpilog))
            .then_with(|| s1.start_us.cmp(&s2.start_us))
    });
    let mut grouped: Vec<(String, i64, bool, Vec<(PathBuf, u64, u64)>)> = Vec::new();
    for ((a, b), span) in items {
        let piece = (span.wpilog, span.start_us, span.end_us);
        let merge = grouped.last().is_some_and(|(mode, end, prev_open, list)| {
            *prev_open
                && mode.eq_ignore_ascii_case(&span.mode)
                && list.last().is_some_and(|(p, _, _)| *p != piece.0)
                && (a == 0 || a.saturating_sub(*end) <= REPLAY_GAP_S)
        });
        if merge {
            let last = grouped.last_mut().unwrap();
            last.1 = last.1.max(b);
            last.2 = span.open;
            last.3.push(piece);
        } else {
            grouped.push((span.mode, b, span.open, vec![piece]));
        }
    }
    grouped
        .into_iter()
        .map(|(mode, _, _, pieces)| (mode, pieces))
        .collect()
}

struct FoundPrematch {
    mode: String,
    start_us: u64,
    end_us: u64,
    wpilog: PathBuf,
}

#[derive(Debug, Clone)]
struct MatchSpan {
    event: Option<String>,
    match_number: String,
    start_us: u64,
    end_us: u64,
    /// Still FMS-attached when the log's last FMS / number / event change came.
    open: bool,
}

#[derive(Debug, Clone)]
struct PrematchSpan {
    mode: String,
    start_us: u64,
    end_us: u64,
    open: bool,
}

fn report_file_name(
    kind: ReportKind,
    event: Option<&str>,
    match_number: Option<&str>,
    utility: Option<&str>,
    suffix: Option<usize>,
) -> String {
    let prefix = match kind {
        ReportKind::Prematch => "prematch",
        ReportKind::Postmatch => "postmatch",
    };
    let mut parts = vec![prefix.to_string()];
    if let Some(e) = event {
        let s = sanitize_label(e);
        if !s.is_empty() {
            parts.push(s);
        }
    }
    if let Some(n) = match_number {
        let s = sanitize_label(n);
        if !s.is_empty() {
            parts.push(s);
        }
    }
    if let Some(u) = utility {
        let s = sanitize_label(u);
        if !s.is_empty() {
            parts.push(s);
        }
    }
    if let Some(n) = suffix {
        parts.push(n.to_string());
    }
    format!("{}.json", parts.join("-"))
}

fn sanitize_label(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

fn merge_eval(mut a: Report, b: Report) -> Report {
    let mut by_id: HashMap<String, RuleResult> = HashMap::new();
    for result in a.results.into_iter().chain(b.results) {
        match by_id.get(&result.rule_id) {
            None => {
                by_id.insert(result.rule_id.clone(), result);
            }
            Some(prev) => {
                let both_failed = prev.verdict == Verdict::Fail && result.verdict == Verdict::Fail;
                let later_when = result.when_unix.clone();
                let later_lanes = result.lanes_unix.clone();
                let later_fields = result.fields.clone();
                let mut keep = match (prev.verdict, result.verdict) {
                    (Verdict::Fail, _) => prev.clone(),
                    (_, Verdict::Fail) => result,
                    (Verdict::Pass, _) => prev.clone(),
                    _ => result,
                };
                if both_failed {
                    keep.when_unix.extend(later_when);
                    for (name, spans) in later_lanes {
                        match keep.lanes_unix.iter_mut().find(|(n, _)| *n == name) {
                            Some((_, have)) => have.extend(spans),
                            None => keep.lanes_unix.push((name, spans)),
                        }
                    }
                    for field in later_fields {
                        if !keep.fields.iter().any(|f| f == &field) {
                            keep.fields.push(field);
                        }
                    }
                }
                by_id.insert(keep.rule_id.clone(), keep);
            }
        }
    }
    a.results = by_id.into_values().collect();
    for p in b.log_paths {
        if !a.log_paths.iter().any(|existing| existing == &p) {
            a.log_paths.push(p);
        }
    }
    let a_first_unix = a.enabled_unix.iter().map(|w| w.0).reduce(f64::min);
    let b_first_unix = b.enabled_unix.iter().map(|w| w.0).reduce(f64::min);
    let b_is_primary = match (a_first_unix, b_first_unix) {
        (None, Some(_)) => true,
        (Some(au), Some(bu)) => bu < au,
        _ => false,
    };
    if b_is_primary {
        a.first_enable_log_s = b.first_enable_log_s;
        a.log_path = b.log_path.clone();
        if let Some(idx) = a.log_paths.iter().position(|p| p == &b.log_path) {
            let primary = a.log_paths.remove(idx);
            a.log_paths.insert(0, primary);
        }
    } else if a.first_enable_log_s.is_none() {
        a.first_enable_log_s = b.first_enable_log_s;
    }
    a.leftover += b.leftover;
    a.enabled_unix.extend(b.enabled_unix);
    a.auto_unix.extend(b.auto_unix);
    a.hoots.extend(b.hoots);
    a.version_inventory.merge_fallback(&b.version_inventory);
    if a.enabled_s.is_none() {
        a.enabled_s = b.enabled_s;
    } else if let (Some(x), Some(y)) = (a.enabled_s, b.enabled_s) {
        a.enabled_s = Some(x + y);
    }
    match (&mut a.deploy, &b.deploy) {
        (Some(cur), Some(other)) => cur.merge_from(other),
        (None, Some(other)) => a.deploy = Some(other.clone()),
        _ => {}
    }
    a
}

/// `match_spans` for a whole log file: a Match still open at the last FMS change runs to the
/// log's last record, so a reboot gap is measured from when the log really stopped.
fn match_spans_in(log: &LogData, ruleset: &Ruleset, wpilog: &Path) -> Vec<MatchSpan> {
    let mut spans = match_spans(log, ruleset);
    if let Some((_, last)) = timeline::wpilog_bounds(wpilog) {
        for span in spans.iter_mut().filter(|s| s.open) {
            span.end_us = span.end_us.max(last);
        }
    }
    spans
}

fn match_spans(log: &LogData, ruleset: &Ruleset) -> Vec<MatchSpan> {
    let Some(match_field) = ruleset.header.match_field() else {
        return Vec::new();
    };
    let numbers = log.series.get(match_field);
    let events = ruleset
        .header
        .event
        .as_deref()
        .and_then(|f| log.series.get(f));
    let fms = log.series.get(FMS_ATTACHED_FIELD);
    if let Some(fms) = fms {
        return spans_from_held(Some(fms), numbers, events, true);
    }
    if nonempty(&last_text(log, ruleset.header.event.as_deref()))
        && nonempty(&last_text(log, Some(match_field)))
    {
        return spans_from_held(None, numbers, events, false);
    }
    Vec::new()
}

fn prematch_spans(log: &LogData, ruleset: &Ruleset) -> Vec<PrematchSpan> {
    prematch_spans_opts(log, ruleset, true)
}

fn prematch_spans_opts(
    log: &LogData,
    ruleset: &Ruleset,
    include_unclosed: bool,
) -> Vec<PrematchSpan> {
    utility_mode_spans_opts(log, ruleset, include_unclosed)
        .into_iter()
        .filter(|s| {
            !ruleset.is_practice_match_mode(&s.mode)
                && ruleset.header.is_utility_mode_active(&s.mode)
        })
        .collect()
}

fn practice_match_spans_opts(
    log: &LogData,
    ruleset: &Ruleset,
    include_unclosed: bool,
) -> Vec<PrematchSpan> {
    utility_mode_spans_opts(log, ruleset, include_unclosed)
        .into_iter()
        .filter(|s| ruleset.is_practice_match_mode(&s.mode))
        .collect()
}

fn utility_mode_spans_opts(
    log: &LogData,
    ruleset: &Ruleset,
    include_unclosed: bool,
) -> Vec<PrematchSpan> {
    let Some(series) = log
        .series
        .get(ruleset.header.utility_mode_field())
        .or_else(|| log.series.get(REAL_OUTPUTS_UTILITY_MODE_FIELD))
    else {
        return Vec::new();
    };
    if series.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut cur: Option<(u64, String)> = None;
    let mut last_ts = series.ts_at(0);
    for i in 0..series.len() {
        let ts = series.ts_at(i);
        last_ts = ts;
        let text = series.text_at(i);
        let active =
            ruleset.header.is_utility_mode_active(&text) || ruleset.is_practice_match_mode(&text);
        let mode = text.trim().to_string();
        match (cur.take(), active) {
            (None, true) => cur = Some((ts, mode)),
            (Some((t0, prev_mode)), true) if prev_mode == mode => cur = Some((t0, prev_mode)),
            (Some((t0, prev_mode)), true) => {
                out.push(PrematchSpan {
                    mode: prev_mode,
                    start_us: t0,
                    end_us: ts.max(t0 + 1),
                    open: false,
                });
                cur = Some((ts, mode));
            }
            (Some((t0, prev_mode)), false) => {
                out.push(PrematchSpan {
                    mode: prev_mode,
                    start_us: t0,
                    end_us: ts.max(t0 + 1),
                    open: false,
                });
            }
            (None, false) => {}
        }
    }
    if include_unclosed {
        if let Some((t0, mode)) = cur {
            out.push(PrematchSpan {
                mode,
                start_us: t0,
                end_us: last_ts.max(t0 + 1),
                open: true,
            });
        }
    }
    out
}

fn spans_from_held(
    fms: Option<&Series>,
    numbers: Option<&Series>,
    events: Option<&Series>,
    require_fms: bool,
) -> Vec<MatchSpan> {
    let mut stamps = Vec::new();
    if let Some(s) = fms {
        stamps.extend((0..s.len()).map(|i| s.ts_at(i)));
    }
    if let Some(s) = numbers {
        stamps.extend((0..s.len()).map(|i| s.ts_at(i)));
    }
    if let Some(s) = events {
        stamps.extend((0..s.len()).map(|i| s.ts_at(i)));
    }
    stamps.sort_unstable();
    stamps.dedup();
    if stamps.is_empty() {
        return Vec::new();
    }

    let mut fms_held = false;
    let mut num_held = String::new();
    let mut event_held = String::new();
    let mut fi = 0;
    let mut ni = 0;
    let mut ei = 0;
    let mut cur: Option<MatchSpan> = None;
    let mut out = Vec::new();

    for ts in &stamps {
        let ts = *ts;
        if let Some(s) = fms {
            while fi < s.len() && s.ts_at(fi) <= ts {
                fms_held = s.bool_at(fi) == Some(true);
                fi += 1;
            }
        }
        if let Some(s) = numbers {
            while ni < s.len() && s.ts_at(ni) <= ts {
                num_held = s.text_at(ni);
                ni += 1;
            }
        }
        if let Some(s) = events {
            while ei < s.len() && s.ts_at(ei) <= ts {
                event_held = s.text_at(ei);
                ei += 1;
            }
        }
        let num_trimmed = num_held.trim();
        let num_ok = !num_trimmed.is_empty() && num_trimmed != "0";
        let active = num_ok && (!require_fms || fms_held);
        let event = if event_held.trim().is_empty() {
            None
        } else {
            Some(event_held.clone())
        };
        match (cur.as_mut(), active) {
            (None, true) => {
                cur = Some(MatchSpan {
                    event,
                    match_number: num_held.clone(),
                    start_us: ts,
                    end_us: ts,
                    open: false,
                });
            }
            (Some(span), true) if span.match_number != num_held || span.event != event => {
                span.end_us = ts;
                out.push(span.clone());
                cur = Some(MatchSpan {
                    event,
                    match_number: num_held.clone(),
                    start_us: ts,
                    end_us: ts,
                    open: false,
                });
            }
            (Some(span), true) => span.end_us = ts,
            (Some(span), false) => {
                span.end_us = ts;
                out.push(span.clone());
                cur = None;
            }
            (None, false) => {}
        }
    }
    if let Some(mut span) = cur {
        span.open = true;
        if let Some(last) = stamps.last() {
            span.end_us = span.end_us.max(*last);
        }
        if span.end_us == span.start_us {
            span.end_us = span.start_us + 1;
        }
        out.push(span);
    }
    out
}

/// Load Reports from a folder, evaluating and writing the first one if missing.
pub fn session_with_reports(dir: &Path, deploy: Option<&Path>) -> Result<SessionEntry> {
    if is_day_folder(dir) {
        let _ = maybe_write_day_reports_or_builtin(dir, deploy.filter(|d| d.is_dir()));
        if let Some(entry) = scan_day(dir).into_iter().find(|e| e.postmatch.is_some()) {
            return Ok(entry);
        }
        if let Some(entry) = scan_day(dir).into_iter().next() {
            return Ok(entry);
        }
    }
    let mut entry = SessionEntry::from_dir(dir);
    if entry.latest_report().is_some() {
        return Ok(entry);
    }
    if let Some((kind, saved)) =
        maybe_write_session_reports_or_builtin(dir, deploy.filter(|d| d.is_dir()))?
    {
        match kind {
            ReportKind::Prematch => {
                entry.kind = "Prematch".into();
                entry.prematch = Some(saved);
            }
            ReportKind::Postmatch => {
                entry.kind = "Match".into();
                entry.postmatch = Some(saved);
            }
        }
    }
    Ok(entry)
}

#[derive(Debug, Clone)]
pub struct SessionEntry {
    pub path: PathBuf,
    pub label: String,
    pub kind: String,
    pub prematch: Option<SavedReport>,
    pub postmatch: Option<SavedReport>,
    pub ended_unix: Option<i64>,
    /// Basename of the report JSON inside `path`, when loaded from disk (e.g. `postmatch-q12.json`).
    pub report_file: Option<String>,
}

impl SessionEntry {
    pub fn latest_report(&self) -> Option<&SavedReport> {
        self.postmatch.as_ref().or(self.prematch.as_ref())
    }

    pub fn from_dir(path: &Path) -> Self {
        let prematch_path = path.join(PREMATCH_REPORT);
        let postmatch_path = path.join(POSTMATCH_REPORT);
        let prematch = SavedReport::load(&prematch_path);
        let postmatch = SavedReport::load(&postmatch_path);
        let (ended_unix, report_file) = if postmatch.is_some() {
            (
                file_mtime_unix(&postmatch_path),
                Some(POSTMATCH_REPORT.to_string()),
            )
        } else if prematch.is_some() {
            (
                file_mtime_unix(&prematch_path),
                Some(PREMATCH_REPORT.to_string()),
            )
        } else {
            (None, None)
        };
        let kind = if postmatch.is_some() {
            "Match".into()
        } else if prematch.is_some() {
            "Prematch".into()
        } else {
            "Work".into()
        };
        let label = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("session")
            .to_string();
        Self {
            path: path.to_path_buf(),
            label,
            kind,
            prematch,
            postmatch,
            ended_unix,
            report_file,
        }
    }
}

fn file_mtime_unix(path: &Path) -> Option<i64> {
    path.metadata()
        .ok()?
        .modified()
        .ok()?
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs() as i64)
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn recent_match(library: &Path, max_age_secs: i64) -> Option<SessionEntry> {
    let cutoff = now_unix().saturating_sub(max_age_secs);
    scan_library(library)
        .into_iter()
        .find(|s| s.postmatch.is_some() && s.ended_unix.is_some_and(|t| t >= cutoff))
}

pub fn recent_prematch(library: &Path, max_age_secs: i64) -> Option<SessionEntry> {
    let cutoff = now_unix().saturating_sub(max_age_secs);
    scan_library(library)
        .into_iter()
        .find(|s| s.prematch.is_some() && s.ended_unix.is_some_and(|t| t >= cutoff))
}

pub fn scan_library(library: &Path) -> Vec<SessionEntry> {
    let mut out = Vec::new();
    let Ok(days) = fs::read_dir(library) else {
        return out;
    };
    let mut days: Vec<_> = days
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    days.sort();
    days.reverse();
    for day in days {
        let mut found = scan_day(&day);
        if found.is_empty() {
            found = scan_legacy_times(&day);
        }
        out.extend(found);
    }
    out
}

pub fn is_day_folder(dir: &Path) -> bool {
    Timeline::path(dir).is_file()
        || dir
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(timeline::is_day_name)
}

/// Every Report in a Day, newest first.
pub fn scan_day(day: &Path) -> Vec<SessionEntry> {
    let mut out = Vec::new();
    let day_deploys = crate::deploy::scan_day_deploys(day);
    if let Some(tl) = Timeline::load(day) {
        for report in tl.reports.iter().rev() {
            let tl_end = report
                .end
                .filter(|&t| t > 0)
                .or_else(|| (report.start > 0).then_some(report.start));
            if let Some(mut entry) = entry_from_report_file(day, &report.file, tl_end) {
                let fallback_deploy = tl.deploy_at(report.start, report.end);
                let run_unix = if report.start > 0 {
                    report.start
                } else {
                    entry.ended_unix.unwrap_or(0)
                };
                backfill_entry_deploy(
                    &mut entry,
                    run_unix,
                    fallback_deploy.as_ref(),
                    &day_deploys,
                );
                out.push(entry);
            }
        }
        if !out.is_empty() {
            return out;
        }
    }
    let Ok(entries) = fs::read_dir(day) else {
        return out;
    };
    let mut files: Vec<_> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .collect();
    files.sort();
    files.reverse();
    for path in files {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if !(name.starts_with("prematch") || name.starts_with("postmatch"))
            || !name.ends_with(".json")
        {
            continue;
        }
        if let Some(mut entry) = entry_from_report_file(day, name, None) {
            let run_unix = entry.ended_unix.unwrap_or(0);
            backfill_entry_deploy(&mut entry, run_unix, None, &day_deploys);
            out.push(entry);
        }
    }
    out
}

fn deploys_near_day(day: &Path) -> Vec<crate::deploy::ArchivedDeploy> {
    let mut out = crate::deploy::scan_day_deploys(day);
    for neighbor in timeline::neighbor_days(day) {
        if neighbor.is_dir() {
            out.extend(crate::deploy::scan_day_deploys(&neighbor));
        }
    }
    out
}

fn enrich_report_deploy(
    saved: &mut SavedReport,
    run_unix: i64,
    archived: &[crate::deploy::ArchivedDeploy],
    active_deploy_info: Option<&crate::deploy::DeployInfo>,
) {
    if let Some(arch) =
        crate::deploy::match_archived_deploy(saved.deploy.as_ref(), run_unix, archived)
    {
        match &mut saved.deploy {
            Some(cur) => cur.merge_from(&arch.info),
            None => saved.deploy = Some(arch.info.clone()),
        }
    } else if let Some(active) = active_deploy_info {
        let compatible = match &saved.deploy {
            Some(cur) => cur.same_commit(active) || cur.git_sha.is_none(),
            None => active
                .deployed_at_unix
                .is_none_or(|t| run_unix == 0 || t <= run_unix + 60),
        };
        if compatible {
            match &mut saved.deploy {
                Some(cur) => cur.merge_from(active),
                None => saved.deploy = Some(active.clone()),
            }
        }
    }
}

fn backfill_entry_deploy(
    entry: &mut SessionEntry,
    run_unix: i64,
    timeline_deploy: Option<&crate::deploy::DeployInfo>,
    day_deploys: &[crate::deploy::ArchivedDeploy],
) {
    let target = entry.postmatch.as_mut().or(entry.prematch.as_mut());
    let Some(rep) = target else {
        return;
    };
    if let Some(tl_d) = timeline_deploy {
        match &mut rep.deploy {
            Some(cur) => cur.merge_from(tl_d),
            None => rep.deploy = Some(tl_d.clone()),
        }
    }
    if let Some(arch) =
        crate::deploy::match_archived_deploy(rep.deploy.as_ref(), run_unix, day_deploys)
    {
        match &mut rep.deploy {
            Some(cur) => cur.merge_from(&arch.info),
            None => rep.deploy = Some(arch.info.clone()),
        }
    }
}

fn scan_legacy_times(day: &Path) -> Vec<SessionEntry> {
    let mut out = Vec::new();
    let Ok(times) = fs::read_dir(day) else {
        return out;
    };
    let mut times: Vec<_> = times
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    times.sort();
    times.reverse();
    let day_s = day
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_string();
    for time in times {
        let time_s = time
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        let mut entry = SessionEntry::from_dir(&time);
        entry.label = format!("{day_s} {time_s}");
        out.push(entry);
    }
    out
}

fn entry_from_report_file(day: &Path, file: &str, ended_unix: Option<i64>) -> Option<SessionEntry> {
    let full = day.join(file);
    let saved = SavedReport::load(&full)?;
    let kind = if saved.kind == "prematch" {
        "Prematch"
    } else {
        "Match"
    };
    let label = match (&saved.event, &saved.match_number) {
        (Some(e), Some(n)) => format!("{e} {n}"),
        (None, Some(n)) => n.clone(),
        (Some(e), None) => e.clone(),
        (None, None) => saved
            .utility_mode
            .clone()
            .unwrap_or_else(|| file.to_string()),
    };
    let mut entry = SessionEntry {
        path: day.to_path_buf(),
        label,
        kind: kind.into(),
        prematch: None,
        postmatch: None,
        ended_unix: ended_unix.or_else(|| file_mtime_unix(&full)),
        report_file: Some(file.to_string()),
    };
    if saved.kind == "prematch" {
        entry.prematch = Some(saved);
    } else {
        entry.postmatch = Some(saved);
    }
    Some(entry)
}

fn is_hoot_power_key(name: &str) -> bool {
    name == "RobotEnable"
        || name == "/RobotEnable"
        || (name.starts_with("Phoenix6/TalonFX-")
            && (name.ends_with("/SupplyVoltage") || name.ends_with("/SupplyCurrent")))
}

fn parse_talon_can_id(key: &str) -> Option<u32> {
    let rest = key.strip_prefix("Phoenix6/TalonFX-")?;
    let (id_str, _) = rest.split_once('/')?;
    id_str.parse().ok()
}

fn load_hoots_cached<'a>(
    wpilog: &Path,
    cache: &'a mut EvalCache,
) -> std::result::Result<&'a [LoadedHoot], String> {
    if cache.hoots.is_none() {
        let loaded = (|| -> std::result::Result<Vec<LoadedHoot>, String> {
            let hoots = sibling_hoots(wpilog);
            if hoots.is_empty() {
                return Err("no .hoot files in match folder".into());
            }
            let mut out = Vec::new();
            for hoot in &hoots {
                let converted = crate::owlet::convert(&hoot.path)
                    .map_err(|err| format!("converting {}: {err}", hoot.file_name))?;
                let log = read_wpilog_with(&converted, is_hoot_power_key)
                    .map_err(|err| format!("reading converted {}: {err}", hoot.file_name))?;
                out.push(LoadedHoot {
                    bus: hoot.bus.clone(),
                    series: log.series,
                });
            }
            Ok(out)
        })();
        cache.hoots = Some(loaded);
    }
    match cache.hoots.as_ref().unwrap() {
        Ok(v) => Ok(v.as_slice()),
        Err(e) => Err(e.clone()),
    }
}

/// One steady voltage level from the `friction` check, after the settle time.
#[derive(Debug, Clone, Copy, PartialEq)]
struct FrictionLevel {
    volts: f64,
    speed: f64,
    amps: f64,
    /// Current swing at steady speed (95th - 5th percentile), the sign of a tight spot.
    ripple_a: f64,
}

/// What `friction` measured for one motor.
#[derive(Debug, Clone, PartialEq)]
struct FrictionFit {
    /// Current at zero speed (Coulomb friction), in amps.
    i_static_a: f64,
    /// Extra current per unit of speed (viscous friction), in amps per logged speed unit.
    viscous: f64,
    /// Worst current ripple over the levels.
    ripple_a: f64,
    r2: f64,
    /// |forward static - reverse static| when both directions have two levels, else 0.
    asym_a: f64,
    levels: Vec<FrictionLevel>,
}

struct FrictionParams {
    settle_us: u64,
    min_level_us: u64,
    min_volts: f64,
    /// Samples within this many volts of a level's first sample belong to it.
    level_tol: f64,
}

fn in_windows(ts: u64, windows: &[(u64, u64)]) -> bool {
    windows.is_empty() || windows.iter().any(|&(a, b)| ts >= a && ts <= b)
}

/// Settled spans where applied voltage held one level: (start, end, mean volts).
fn voltage_levels(volts: &[(u64, f64)], p: &FrictionParams) -> Vec<(u64, u64, f64)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < volts.len() {
        let (t0, v0) = volts[i];
        let mut j = i + 1;
        while j < volts.len() && (volts[j].1 - v0).abs() <= p.level_tol {
            j += 1;
        }
        let t_end = volts[j - 1].0;
        if v0.abs() >= p.min_volts && t_end.saturating_sub(t0) >= p.min_level_us {
            let start = t0 + p.settle_us;
            let vs: Vec<f64> = volts[i..j]
                .iter()
                .filter(|(t, _)| *t >= start)
                .map(|(_, v)| *v)
                .collect();
            if !vs.is_empty() {
                out.push((start, t_end, vs.iter().sum::<f64>() / vs.len() as f64));
            }
        }
        i = j;
    }
    out
}

fn percentile(sorted: &[f64], q: f64) -> f64 {
    let idx = ((sorted.len() - 1) as f64 * q).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

/// Least squares `I = a + b·ω` (or `I = a·sign(ω) + b·ω` when `signed`).
fn fit_line(levels: &[FrictionLevel], signed: bool) -> Option<(f64, f64, f64)> {
    if levels.len() < 2 {
        return None;
    }
    let x1 = |l: &FrictionLevel| if signed { l.speed.signum() } else { 1.0 };
    let (mut s11, mut s12, mut s22, mut s1y, mut s2y) = (0.0, 0.0, 0.0, 0.0, 0.0);
    for l in levels {
        let (a, b, y) = (x1(l), l.speed, l.amps);
        s11 += a * a;
        s12 += a * b;
        s22 += b * b;
        s1y += a * y;
        s2y += b * y;
    }
    let det = s11 * s22 - s12 * s12;
    if det.abs() < 1e-12 {
        return None;
    }
    let a = (s1y * s22 - s2y * s12) / det;
    let b = (s11 * s2y - s12 * s1y) / det;
    let mean = levels.iter().map(|l| l.amps).sum::<f64>() / levels.len() as f64;
    let (mut ss_res, mut ss_tot) = (0.0, 0.0);
    for l in levels {
        let pred = a * x1(l) + b * l.speed;
        ss_res += (l.amps - pred).powi(2);
        ss_tot += (l.amps - mean).powi(2);
    }
    let r2 = if ss_tot > 1e-12 {
        1.0 - ss_res / ss_tot
    } else {
        1.0
    };
    Some((a, b, r2))
}

/// Find the steady voltage levels a Controlled Actuation test held, and fit friction to them.
fn friction_fit(
    velocity: &[(u64, f64)],
    current: &[(u64, f64)],
    volts: &[(u64, f64)],
    windows: &[(u64, u64)],
    p: &FrictionParams,
) -> Option<FrictionFit> {
    let volts: Vec<(u64, f64)> = volts
        .iter()
        .copied()
        .filter(|(t, _)| in_windows(*t, windows))
        .collect();
    let mut levels = Vec::new();
    for (a, b, v) in voltage_levels(&volts, p) {
        let speeds: Vec<f64> = velocity
            .iter()
            .filter(|(t, _)| *t >= a && *t <= b)
            .map(|(_, x)| *x)
            .collect();
        let mut amps: Vec<f64> = current
            .iter()
            .filter(|(t, _)| *t >= a && *t <= b)
            .map(|(_, x)| *x)
            .collect();
        if speeds.len() < 3 || amps.len() < 3 {
            continue;
        }
        let speed = speeds.iter().sum::<f64>() / speeds.len() as f64;
        if speed.abs() < 1e-6 {
            // Stalled at this voltage: no friction line through it.
            continue;
        }
        // Sign by the applied voltage, so a motor whose logged velocity or current has the
        // opposite sign convention (inverted followers, unsigned current) still fits.
        let dir = v.signum();
        let speed = dir * speed.abs();
        let mean_a = dir * (amps.iter().sum::<f64>() / amps.len() as f64).abs();
        amps.sort_by(|x, y| x.partial_cmp(y).unwrap_or(std::cmp::Ordering::Equal));
        levels.push(FrictionLevel {
            volts: v,
            speed,
            amps: mean_a,
            ripple_a: percentile(&amps, 0.95) - percentile(&amps, 0.05),
        });
    }
    let (i_static_a, viscous, r2) = fit_line(&levels, true)?;
    let fwd: Vec<FrictionLevel> = levels.iter().copied().filter(|l| l.speed > 0.0).collect();
    let rev: Vec<FrictionLevel> = levels.iter().copied().filter(|l| l.speed < 0.0).collect();
    let asym_a = match (fit_line(&fwd, false), fit_line(&rev, false)) {
        // Reverse current is negative: its static part is -a.
        (Some((af, _, _)), Some((ar, _, _))) => (af - (-ar)).abs(),
        _ => 0.0,
    };
    let ripple_a = levels.iter().map(|l| l.ripple_a).fold(0.0, f64::max);
    Some(FrictionFit {
        i_static_a,
        viscous,
        ripple_a,
        r2,
        asym_a,
        levels,
    })
}

fn bind_baseline_vars(
    ctx: &mut cel::Context<'_, '_>,
    vars: u64,
    cmp: Option<&BaselineComparison>,
) {
    if vars & VAR_HAS_BASELINE != 0 {
        ctx.add_variable_from_value("has_baseline", cmp.is_some());
    }
    if vars & VAR_BASELINE != 0 {
        ctx.add_variable_from_value(
            "baseline",
            cmp.map(|c| c.baseline_value).unwrap_or(0.0),
        );
    }
    if vars & VAR_BASELINE_DELTA != 0 {
        ctx.add_variable_from_value("baseline_delta", cmp.map(|c| c.delta).unwrap_or(0.0));
    }
    if vars & VAR_BASELINE_PCT != 0 {
        ctx.add_variable_from_value(
            "baseline_pct",
            cmp.and_then(|c| c.pct_delta).unwrap_or(0.0),
        );
    }
}

fn friction_metric_unit(metric: &str) -> Option<&'static str> {
    match metric {
        "i_static_a" | "ripple_a" | "asym_a" => Some("A"),
        "temp_c" => Some("°C"),
        _ => None,
    }
}

fn eval_friction(
    rule: &Rule,
    akit: &LogData,
    windows: &[(u64, u64)],
    baselines: &BaselineStore,
) -> RuleResult {
    let params = FrictionParams {
        settle_us: rule.settle_ms.unwrap_or(400).saturating_mul(1000),
        min_level_us: rule.min_level_ms.unwrap_or(700).saturating_mul(1000),
        min_volts: rule.min_volts.unwrap_or(1.0),
        level_tol: 0.3,
    };
    let numeric = |f: &Option<String>| {
        f.as_deref()
            .and_then(|f| akit.series.get(f))
            .map(Series::as_numeric_cow)
    };
    let checked_metrics: Vec<&str> = match &rule.baseline {
        Some(spec) if !spec.metrics.is_empty() => spec.metrics.iter().map(String::as_str).collect(),
        Some(_) => vec!["i_static_a"],
        None => Vec::new(),
    };
    let mut passed = Vec::new();
    let mut failed = Vec::new();
    let mut skipped = Vec::new();
    let mut measured: Vec<(String, f64)> = Vec::new();
    let mut meta: HashMap<String, MeasurementMeta> = HashMap::new();
    for m in &rule.motors {
        let (Some(vel), Some(cur), Some(volt)) = (
            numeric(&m.velocity),
            numeric(&m.current),
            numeric(&m.voltage),
        ) else {
            if rule.on_missing == OnMissing::Fail {
                failed.push(format!("{} missing velocity/current/voltage", m.name));
            } else {
                skipped.push(format!("{} not logged", m.name));
            }
            continue;
        };
        let Some(fit) = friction_fit(&vel, &cur, &volt, windows, &params) else {
            skipped.push(format!("{} no steady voltage levels", m.name));
            continue;
        };
        let temp_c = numeric(&m.temp)
            .map(|t| {
                t.iter()
                    .filter(|(ts, _)| in_windows(*ts, windows))
                    .map(|(_, v)| *v)
                    .fold(f64::NAN, f64::max)
            })
            .unwrap_or(f64::NAN);

        let mut metric_entries: Vec<(&str, String, f64)> = vec![
            ("i_static_a", format!("{} i_static_a", m.name), fit.i_static_a),
            ("viscous", format!("{} viscous", m.name), fit.viscous),
            ("ripple_a", format!("{} ripple_a", m.name), fit.ripple_a),
            ("r2", format!("{} r2", m.name), fit.r2),
            ("asym_a", format!("{} asym_a", m.name), fit.asym_a),
        ];
        if temp_c.is_finite() {
            metric_entries.push(("temp_c", format!("{} temp_c", m.name), temp_c));
        }

        let mut baseline_ok = true;
        let mut baseline_fail_notes: Vec<String> = Vec::new();
        let mut metric_cmps: HashMap<&str, BaselineComparison> = HashMap::new();
        for (metric, key, val) in &metric_entries {
            measured.push((key.clone(), *val));
            let unit = friction_metric_unit(metric);
            let eligible = rule.baseline.is_some() && checked_metrics.contains(metric);
            let mut cmp_opt = None;
            if let Some(spec) = &rule.baseline {
                if eligible {
                    if let Some((bl_val, bl_entry)) = baselines.value(&rule.id, key) {
                        let (cmp, reason) = spec.evaluate(
                            *val,
                            bl_val,
                            bl_entry.accepted_unix,
                            bl_entry.note.as_deref(),
                            unit,
                        );
                        if !cmp.ok {
                            baseline_ok = false;
                            if let Some(r) = reason {
                                baseline_fail_notes.push(format!("{metric}: {r}"));
                            }
                        }
                        metric_cmps.insert(metric, cmp.clone());
                        cmp_opt = Some(cmp);
                    } else if spec.when_missing == BaselineMissing::Fail {
                        baseline_ok = false;
                        baseline_fail_notes.push("no accepted baseline yet".into());
                    }
                }
            }
            meta.insert(
                key.clone(),
                MeasurementMeta {
                    unit: unit.map(str::to_string),
                    baseline_eligible: eligible,
                    baseline: cmp_opt,
                },
            );
        }

        let primary_cmp = checked_metrics
            .first()
            .and_then(|m_name| metric_cmps.get(m_name));

        let base_ok = if rule.expr.is_some() {
            match eval_cel_with(rule, |ctx, vars| {
                if vars & VAR_VALUE != 0 {
                    ctx.add_variable_from_value("value", fit.i_static_a);
                }
                if vars & VAR_I_STATIC_A != 0 {
                    ctx.add_variable_from_value("i_static_a", fit.i_static_a);
                }
                if vars & VAR_VISCOUS != 0 {
                    ctx.add_variable_from_value("viscous", fit.viscous);
                }
                if vars & VAR_RIPPLE_A != 0 {
                    ctx.add_variable_from_value("ripple_a", fit.ripple_a);
                }
                if vars & VAR_R2 != 0 {
                    ctx.add_variable_from_value("r2", fit.r2);
                }
                if vars & VAR_ASYM_A != 0 {
                    ctx.add_variable_from_value("asym_a", fit.asym_a);
                }
                if vars & VAR_TEMP_C != 0 {
                    ctx.add_variable_from_value("temp_c", temp_c);
                }
                if vars & VAR_LEVELS != 0 {
                    ctx.add_variable_from_value("levels", fit.levels.len() as i64);
                }
                if vars & VAR_NAME != 0 {
                    ctx.add_variable_from_value("name", m.name.clone());
                }
                bind_baseline_vars(ctx, vars, primary_cmp);
            }) {
                Ok(b) => b,
                Err(err) => return finish_rule(rule, Verdict::Skip, err.to_string()),
            }
        } else if rule.op.is_some() || rule.value.is_some() {
            compare(
                fit.i_static_a,
                rule.op.unwrap_or(Op::Lte),
                rule.value.unwrap_or(f64::INFINITY),
            )
        } else {
            true
        };
        let ok = base_ok && baseline_ok;
        let fmt_m = |metric: &str, val: f64, unit: Option<&str>| -> String {
            match metric_cmps.get(metric) {
                Some(cmp) => baseline::format_with_baseline(val, unit, cmp),
                None => baseline::format_value(val, unit),
            }
        };
        let temp = if temp_c.is_finite() {
            format!(", {temp_c:.0}°C")
        } else {
            String::new()
        };
        let mut line = format!(
            "{} static {}, ripple {}, asym {}, r² {:.2} ({} levels{temp})",
            m.name,
            fmt_m("i_static_a", fit.i_static_a, Some("A")),
            fmt_m("ripple_a", fit.ripple_a, Some("A")),
            fmt_m("asym_a", fit.asym_a, Some("A")),
            fit.r2,
            fit.levels.len()
        );
        if !baseline_fail_notes.is_empty() {
            baseline_fail_notes.sort();
            baseline_fail_notes.dedup();
            line.push_str(&format!(" [{}]", baseline_fail_notes.join("; ")));
        }
        if ok {
            passed.push(line);
        } else {
            failed.push(line);
        }
    }
    if !failed.is_empty() {
        let mut detail = failed.join("; ");
        if let Some(expr) = &rule.expr {
            detail.push_str(&format!(" (expr: {expr})"));
        }
        return finish_rule_with_meta(rule, Verdict::Fail, detail, measured, meta);
    }
    if passed.is_empty() {
        let why = if skipped.is_empty() {
            "no motors".to_string()
        } else {
            skipped.join(", ")
        };
        return finish_rule(
            rule,
            Verdict::Skip,
            format!("{why} (run Controlled Actuation)"),
        );
    }
    let mut detail = passed.join("; ");
    if !skipped.is_empty() {
        detail.push_str(&format!("; skipped: {}", skipped.join(", ")));
    }
    finish_rule_with_meta(rule, Verdict::Pass, detail, measured, meta)
}

#[allow(clippy::too_many_arguments)]
fn eval_path_resistance(
    rule: &Rule,
    names: &Names,
    akit: &LogData,
    enabled: &[(u64, u64)],
    wpilog: &Path,
    window_key: WindowKey,
    baselines: &BaselineStore,
    cache: &mut EvalCache,
) -> RuleResult {
    let pdh = rule
        .field
        .as_deref()
        .and_then(|f| akit.series.get(f))
        .or_else(|| akit.series.get("/PowerDistribution/Voltage"))
        .or_else(|| akit.series.get("/RealOutputs/PDH/Voltage"))
        .or_else(|| akit.series.get("/SystemStats/BatteryVoltage"))
        .map(Series::as_numeric_cow)
        .unwrap_or_else(|| Cow::Borrowed(&[]));
    if pdh.is_empty() {
        return finish_rule(
            rule,
            Verdict::Skip,
            "missing PDH/battery voltage in akit log".into(),
        );
    }

    let min_amps = rule.min_amps.unwrap_or(20.0);
    let min_drop = rule.min_drop_volts.unwrap_or(0.2);
    let max_cv = rule.max_current_cv.unwrap_or(0.2);
    let window_us = rule.window_ms.unwrap_or(200).saturating_mul(1000);
    let key = PathResKey {
        min_amps: min_amps.to_bits(),
        min_drop: min_drop.to_bits(),
        max_cv: max_cv.to_bits(),
        window_us,
        window: window_key,
    };

    if !cache.path_res.contains_key(&key) {
        let hoots = match load_hoots_cached(wpilog, cache) {
            Ok(h) => h,
            Err(msg) => {
                let verdict = if rule.on_missing == OnMissing::Skip {
                    Verdict::Skip
                } else {
                    Verdict::Fail
                };
                return finish_rule(rule, verdict, msg);
            }
        };
        let multi_bus = hoots.len() > 1;
        let mut measured: Vec<PathResEntry> = Vec::new();
        let mut skipped: Vec<String> = Vec::new();
        let mut seen_can_bus: HashSet<(u32, String)> = HashSet::new();

        for hoot in hoots {
            let hoot_enabled = hoot
                .series
                .get("RobotEnable")
                .or_else(|| hoot.series.get("/RobotEnable"))
                .map(|s| true_intervals(s))
                .unwrap_or_default();
            let offset = enable_offset(enabled, &hoot_enabled);

            // Discover all TalonFX CAN IDs present in this hoot file (even if absent from Names File).
            let mut ids: Vec<u32> = hoot
                .series
                .keys()
                .filter_map(|k| parse_talon_can_id(k))
                .collect();
            ids.sort_unstable();
            ids.dedup();

            for id in ids {
                if !seen_can_bus.insert((id, hoot.bus.clone())) {
                    continue;
                }
                let label = names
                    .can_device(id, &hoot.bus)
                    .map(|d| d.name.clone())
                    .unwrap_or_else(|| {
                        if multi_bus {
                            format!("{} TalonFX-{id}", hoot.bus)
                        } else {
                            format!("TalonFX-{id}")
                        }
                    });
                let v_key = format!("Phoenix6/TalonFX-{id}/SupplyVoltage");
                let i_key = format!("Phoenix6/TalonFX-{id}/SupplyCurrent");
                let Some(volts) = hoot.series.get(&v_key).map(Series::as_numeric_cow) else {
                    skipped.push(label);
                    continue;
                };
                let Some(amps) = hoot.series.get(&i_key).map(Series::as_numeric_cow) else {
                    skipped.push(label);
                    continue;
                };
                match estimate_resistance(
                    &amps, &volts, &pdh, offset, window_us, min_amps, min_drop, max_cv,
                ) {
                    Some((r, n)) => measured.push(PathResEntry {
                        name: label,
                        can: id,
                        bus: hoot.bus.clone(),
                        ohms: r,
                        windows: n,
                    }),
                    None => skipped.push(format!("{label} no steady current")),
                }
            }
        }
        measured.sort_by(|a, b| {
            b.ohms
                .partial_cmp(&a.ohms)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        cache.path_res.insert(key.clone(), (measured, skipped));
    }

    let (measured, skipped) = cache.path_res.get(&key).unwrap();
    if measured.is_empty() {
        let extra = if skipped.is_empty() {
            String::new()
        } else {
            format!(" ({})", skipped.join(", "))
        };
        return finish_rule(rule, Verdict::Skip, format!("no resistance windows{extra}"));
    }

    let mut failed: Vec<(&PathResEntry, Option<BaselineComparison>, Option<String>, bool)> =
        Vec::new();
    let mut meta: HashMap<String, MeasurementMeta> = HashMap::new();
    let unit_str = rule.unit.as_deref().unwrap_or("Ω");
    for entry in measured {
        let mut cmp_opt = None;
        let mut bl_reason = None;
        let mut bl_missing_fail = false;
        let mut baseline_ok = true;
        if let Some(spec) = &rule.baseline {
            if let Some((bl_val, bl_entry)) = baselines.value(&rule.id, &entry.name) {
                let (cmp, reason) = spec.evaluate(
                    entry.ohms,
                    bl_val,
                    bl_entry.accepted_unix,
                    bl_entry.note.as_deref(),
                    Some(unit_str),
                );
                baseline_ok = cmp.ok;
                cmp_opt = Some(cmp);
                bl_reason = reason;
            } else if spec.when_missing == BaselineMissing::Fail {
                baseline_ok = false;
                bl_missing_fail = true;
            }
        }
        meta.insert(
            entry.name.clone(),
            MeasurementMeta {
                unit: Some(unit_str.to_string()),
                baseline_eligible: rule.baseline.is_some(),
                baseline: cmp_opt.clone(),
            },
        );
        let base_ok = if rule.expr.is_some() {
            match eval_cel_with(rule, |ctx, vars| {
                if vars & VAR_VALUE != 0 {
                    ctx.add_variable_from_value("value", entry.ohms);
                }
                if vars & VAR_OHMS != 0 {
                    ctx.add_variable_from_value("ohms", entry.ohms);
                }
                if vars & VAR_MOHMS != 0 {
                    ctx.add_variable_from_value("mohms", entry.ohms * 1000.0);
                }
                if vars & VAR_WINDOWS != 0 {
                    ctx.add_variable_from_value("windows", entry.windows as i64);
                }
                if vars & VAR_NAME != 0 {
                    ctx.add_variable_from_value("name", entry.name.clone());
                }
                if vars & VAR_DEVICE != 0 {
                    ctx.add_variable_from_value("device", entry.name.clone());
                }
                if vars & VAR_CAN != 0 {
                    ctx.add_variable_from_value("can", entry.can as i64);
                }
                if vars & VAR_BUS != 0 {
                    ctx.add_variable_from_value("bus", entry.bus.clone());
                }
                bind_baseline_vars(ctx, vars, cmp_opt.as_ref());
            }) {
                Ok(b) => b,
                Err(err) => return finish_rule(rule, Verdict::Skip, err.to_string()),
            }
        } else if rule.op.is_some() || rule.value.is_some() || rule.baseline.is_none() {
            let threshold = rule.value.unwrap_or(0.05);
            let op = rule.op.unwrap_or(Op::Lte);
            compare(entry.ohms, op, threshold)
        } else {
            true
        };
        if !(base_ok && baseline_ok) {
            failed.push((entry, cmp_opt, bl_reason, bl_missing_fail));
        }
    }

    let measured_vals: Vec<(String, f64)> =
        measured.iter().map(|e| (e.name.clone(), e.ohms)).collect();
    if failed.is_empty() {
        finish_rule_with_meta(
            rule,
            Verdict::Pass,
            format!("{} paths ok", measured.len()),
            measured_vals,
            meta,
        )
    } else {
        let detail = failed
            .iter()
            .map(|(e, cmp, reason, missing_fail)| {
                let mut s = format!("{} {:.0} mΩ", e.name, e.ohms * 1000.0);
                if let Some(c) = cmp {
                    let delta = baseline::format_delta_summary(c, Some(unit_str));
                    if let Some(r) = reason {
                        s.push_str(&format!(" ({delta}; {r})"));
                    } else {
                        s.push_str(&format!(" ({delta})"));
                    }
                } else if *missing_fail {
                    s.push_str(" (no accepted baseline yet)");
                }
                s.push_str(&format!(" (n={})", e.windows));
                s
            })
            .collect::<Vec<_>>()
            .join(", ");
        let suffix = if let Some(expr) = &rule.expr {
            format!(" (expr: {expr})")
        } else if rule.op.is_some() || rule.value.is_some() || rule.baseline.is_none() {
            let threshold = rule.value.unwrap_or(0.05);
            let op = rule.op.unwrap_or(Op::Lte);
            format!(" (need {} {:.0} mΩ)", op_label(op), threshold * 1000.0)
        } else {
            String::new()
        };
        finish_rule_with_meta(
            rule,
            Verdict::Fail,
            format!("{detail}{suffix}"),
            measured_vals,
            meta,
        )
    }
}

fn load_hoot_scans<'a>(
    wpilog: &Path,
    cache: &'a mut EvalCache,
) -> std::result::Result<&'a [wiring::HootScan], String> {
    if cache.hoot_scans.is_none() {
        let loaded = (|| -> std::result::Result<Vec<wiring::HootScan>, String> {
            let hoots = sibling_hoots(wpilog);
            if hoots.is_empty() {
                return Ok(Vec::new());
            }
            let mut out = Vec::new();
            for hoot in &hoots {
                let converted = crate::owlet::convert(&hoot.path)
                    .map_err(|err| format!("converting {}: {err}", hoot.file_name))?;
                let bytes = fs::read(&converted)
                    .map_err(|err| format!("reading converted {}: {err}", hoot.file_name))?;
                out.push(wiring::scan_hoot(&bytes, &hoot.file_name, &hoot.bus)?);
            }
            Ok(out)
        })();
        cache.hoot_scans = Some(loaded);
    }
    match cache.hoot_scans.as_ref().unwrap() {
        Ok(v) => Ok(v.as_slice()),
        Err(e) => Err(e.clone()),
    }
}

// A Day can contain many runs. Pair each robot boot with the nearest recording
// on each network, keeping both the rio and CANivore from the same Match.
fn recording_hoots(path: &Path) -> Vec<HootFile> {
    let mut files = sibling_hoots(path);
    if let Some(start) = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(timeline::parse_stamp)
    {
        files.sort_by_key(|f| {
            (
                f.bus.clone(),
                timeline::parse_stamp(&f.file_name).map_or(u64::MAX, |t| t.abs_diff(start)),
            )
        });
        files.dedup_by(|a, b| a.bus == b.bus);
    }
    files
}

fn eval_can_ids(
    rule: &Rule,
    names: &Names,
    files: &[HootFile],
    entries: &[(f64, crate::ds_log::DsError)],
    read_ds: bool,
) -> RuleResult {
    let mut heard = crate::can_ids::Heard::default();
    let mut errors = Vec::new();
    for file in files {
        let scan = wiring::HootScan {
            bus: file.bus.clone(),
            file: file.file_name.clone(),
            ..Default::default()
        };
        if let Err(e) = crate::owlet::signals(&file.path).and_then(|signals| {
            crate::can_ids::add_signals(&mut heard, &scan, &signals, names.wiring.as_ref())
        }) {
            errors.push(e);
        }
    }
    if files.is_empty() {
        errors.push("No hoot log for this recording".into());
    }
    can_result(rule, names, &heard, entries, read_ds, errors)
}

fn can_result(
    rule: &Rule,
    names: &Names,
    heard: &crate::can_ids::Heard,
    entries: &[(f64, crate::ds_log::DsError)],
    read_ds: bool,
    mut errors: Vec<String>,
) -> RuleResult {
    use crate::can_ids::{self, CanAddr, Named};
    let known: Vec<_> = heard
        .buses
        .keys()
        .map(|b| (b.clone(), wiring::BusKind::guess(b)))
        .collect();
    let named: Vec<_> = names
        .devices
        .iter()
        .filter_map(|d| {
            let kind = d.kind.unwrap_or_default();
            if !kind.is_phoenix() {
                return None;
            }
            let bus = d.bus.as_deref().or_else(|| {
                names
                    .wiring
                    .as_ref()?
                    .buses
                    .iter()
                    .find(|b| b.chain.iter().any(|device| device.name == d.name))
                    .map(|b| b.name.as_str())
            })?;
            Some(Named {
                addr: CanAddr::new(&can_ids::resolve_bus(bus, &known), kind, d.can?),
                name: d.name.clone(),
            })
        })
        .collect();
    if !read_ds && named.is_empty() {
        errors.push("No Driver Station log or named CAN devices to compare".into());
    }
    let mut duplicate = std::collections::BTreeSet::new();
    let locations = entries.iter().filter_map(|(_, e)| {
        let detail = e.details.to_ascii_lowercase();
        if detail.contains("duplicate can id") || detail.contains("duplicate device id") {
            duplicate.insert(format!(
                "{} {}. Check for duplicate IDs in Phoenix Tuner X.",
                e.location, e.details
            ));
        }
        (matches!(e.code, -1003 | -10021)
            || [
                "can frame not received",
                "could not transmit can frame",
                "device not found",
                "device is not present",
                "device could not be found",
                "could not find device",
                "device is not connected",
            ]
            .iter()
            .any(|s| detail.contains(s)))
        .then_some(e.location.as_str())
    });
    let controlled = can_ids::controlled_from_locations(locations, &known);
    errors.extend(duplicate);
    errors.extend(
        can_ids::compare(&controlled, heard, Some(&named))
            .into_iter()
            .map(|f| f.text),
    );
    if errors.is_empty() {
        finish_rule(
            rule,
            Verdict::Pass,
            format!(
                "{} devices heard, {} IDs in Phoenix errors, {} named devices",
                heard.device_count(),
                controlled.len(),
                named.len()
            ),
        )
    } else {
        finish_rule(rule, Verdict::Fail, errors.join("\n"))
    }
}

fn eval_wiring(
    rule: &Rule,
    names: &Names,
    akit: &LogData,
    enabled: &[(u64, u64)],
    windows: &[(u64, u64)],
    wpilog: &Path,
    cache: &mut EvalCache,
) -> RuleResult {
    let Some(layout) = &names.wiring else {
        return finish_rule(
            rule,
            Verdict::Fail,
            "no buses: in the Names File, so there is no Wiring Map".into(),
        );
    };
    let scans = match load_hoot_scans(wpilog, cache) {
        Ok([]) => return finish_rule(rule, Verdict::Fail, "No hoot log for the Wiring Map".into()),
        Ok(s) => s,
        Err(msg) => return finish_rule(rule, Verdict::Fail, msg),
    };
    let hoots: Vec<wiring::PlacedHoot<'_>> = scans
        .iter()
        .map(|scan| wiring::PlacedHoot {
            scan,
            offset_us: enable_offset(enabled, &scan.enabled),
        })
        .collect();
    let windows_ms: Vec<(i64, i64)> = windows
        .iter()
        .map(|&(a, b)| (a as i64 / 1000, b as i64 / 1000))
        .collect();
    let booleans = |field: &str| -> Option<Vec<(i64, bool)>> {
        let series = akit.series.get(field)?;
        Some(
            (0..series.len())
                .filter_map(|i| {
                    series
                        .bool_at(i)
                        .map(|b| ((series.ts_at(i) / 1000) as i64, b))
                })
                .collect(),
        )
    };
    let numeric_range = |field: &str| -> Option<(f64, f64)> {
        let series = akit.series.get(field)?.as_numeric_cow();
        let mut range: Option<(f64, f64)> = None;
        for &(ts, v) in series.iter() {
            if !windows.is_empty() && !windows.iter().any(|w| ts >= w.0 && ts <= w.1) {
                continue;
            }
            range = Some(match range {
                None => (v, v),
                Some((lo, hi)) => (lo.min(v), hi.max(v)),
            });
        }
        range
    };
    let defaults = wiring::LogOptions::default();
    let source = wiring::LogEvidence {
        hoots,
        windows_ms,
        booleans: &booleans,
        numeric_range: &numeric_range,
        options: wiring::LogOptions {
            min_dropout_ms: rule
                .min_dropout_ms
                .map_or(defaults.min_dropout_ms, |v| v as i64),
            startup_grace_ms: rule
                .startup_grace_ms
                .map_or(defaults.startup_grace_ms, |v| v as i64),
        },
    };
    let diagnosis = wiring::diagnose(layout, &source);
    let bad = diagnosis.bad_devices();
    let ok = if rule.expr.is_some() {
        match eval_cel_with(rule, |ctx, vars| {
            if vars & VAR_VALUE != 0 {
                ctx.add_variable_from_value("value", bad as i64);
            }
            if vars & VAR_OK != 0 {
                ctx.add_variable_from_value("ok", diagnosis.is_clean());
            }
        }) {
            Ok(b) => b,
            Err(err) => return finish_rule(rule, Verdict::Fail, err.to_string()),
        }
    } else {
        diagnosis.is_clean()
    };
    let detail = if ok {
        diagnosis.summary()
    } else {
        let mut lines = vec![diagnosis.summary()];
        lines.extend(diagnosis.findings.iter().map(|f| f.text.clone()));
        lines.join("\n")
    };
    let mut result = finish_rule_measured(
        rule,
        if ok { Verdict::Pass } else { Verdict::Fail },
        detail,
        vec![("bad devices".into(), bad as f64)],
    );
    result.wiring = Some(Box::new(diagnosis));
    result
}

fn enable_offset(akit: &[(u64, u64)], hoot: &[(u64, u64)]) -> i64 {
    match (akit.first(), hoot.first()) {
        (Some((a, _)), Some((h, _))) => *a as i64 - *h as i64,
        _ => 0,
    }
}

fn estimate_resistance(
    amps: &[(u64, f64)],
    volts: &[(u64, f64)],
    pdh: &[(u64, f64)],
    offset: i64,
    window_us: u64,
    min_amps: f64,
    min_drop: f64,
    max_cv: f64,
) -> Option<(f64, usize)> {
    let mut aligned = Vec::new();
    let mut vi = 0usize;
    let mut pi = 0usize;
    for &(ts, i) in amps {
        if i < min_amps {
            continue;
        }
        while vi < volts.len() && volts[vi].0 <= ts {
            vi += 1;
        }
        if vi == 0 {
            continue;
        }
        let vs = volts[vi - 1].1;
        let akit_t = ts.saturating_add_signed(offset);
        while pi < pdh.len() && pdh[pi].0 <= akit_t {
            pi += 1;
        }
        if pi == 0 {
            continue;
        }
        let vp = pdh[pi - 1].1;
        if vp < 8.0 {
            continue;
        }
        aligned.push((ts, i, vs, vp));
    }
    if aligned.len() < 4 {
        return None;
    }

    // Running sums make the sliding window O(N) instead of O(N * W).
    let mut rs = Vec::new();
    let mut i0 = 0usize;
    let mut sum_i = 0.0f64;
    let mut sum_i2 = 0.0f64;
    let mut sum_drop = 0.0f64;
    for i1 in 0..aligned.len() {
        let (t1, cur_i, cur_vs, cur_vp) = aligned[i1];
        sum_i += cur_i;
        sum_i2 += cur_i * cur_i;
        sum_drop += cur_vp - cur_vs;
        while t1.saturating_sub(aligned[i0].0) > window_us {
            let (_, old_i, old_vs, old_vp) = aligned[i0];
            sum_i -= old_i;
            sum_i2 -= old_i * old_i;
            sum_drop -= old_vp - old_vs;
            i0 += 1;
        }
        let n = i1 - i0 + 1;
        if n < 4 {
            continue;
        }
        let nf = n as f64;
        let mean_i = sum_i / nf;
        if mean_i < min_amps {
            continue;
        }
        let var = (sum_i2 / nf - mean_i * mean_i).max(0.0);
        if var.sqrt() / mean_i > max_cv {
            continue;
        }
        let mean_drop = sum_drop / nf;
        if mean_drop < min_drop {
            continue;
        }
        rs.push(mean_drop / mean_i);
    }
    if rs.is_empty() {
        return None;
    }
    rs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    Some((rs[rs.len() / 2], rs.len()))
}

thread_local! {
    static CEL_ROOT: cel::Context<'static, 'static> = cel::Context::default();
}

fn eval_cel_with<F>(rule: &Rule, bind: F) -> Result<bool>
where
    F: FnOnce(&mut cel::Context<'_, '_>, u64),
{
    let compiled_tmp;
    let compiled = match &rule.compiled_expr {
        Some(c) => c.as_ref(),
        None => {
            let src = rule.expr.as_deref().ok_or("missing expr")?;
            compiled_tmp =
                CompiledExpr::compile(src).map_err(|e| format!("compiling expr '{}': {e}", src))?;
            &compiled_tmp
        }
    };
    CEL_ROOT.with(|root| {
        let mut ctx = root.new_inner_scope();
        bind(&mut ctx, compiled.vars);
        match compiled.program.execute(&ctx) {
            Ok(cel::Value::Bool(b)) => Ok(b),
            Ok(other) => Err(format!(
                "expr '{}' returned {:?}, expected bool",
                rule.expr.as_deref().unwrap_or(""),
                other
            )
            .into()),
            Err(err) => Err(format!("expr '{}': {err}", rule.expr.as_deref().unwrap_or("")).into()),
        }
    })
}

fn eval_reboot(
    rule: &Rule,
    tl_ctx: Option<&TimelineEvalCtx<'_>>,
    cache: &mut EvalCache,
) -> RuleResult {
    let Some(tl) = tl_ctx else {
        return finish_rule(
            rule,
            Verdict::Skip,
            "no Timeline window for reboot check".into(),
        );
    };
    let stats = cache
        .reboot
        .get_or_insert_with(|| tl.timeline.reboot_stats(tl.match_pieces, tl.start, tl.end))
        .clone();
    // Reboots the robot recovered from well before its first enable (before Auto) don't
    // cost play; `play_*` leaves them out.
    let gaps = tl.timeline.akit_gaps(tl.start, tl.end);
    let early: Vec<(i64, i64)> = match tl.play_start {
        Some(play) => gaps
            .iter()
            .copied()
            .filter(|&(_, back)| back + EARLY_REBOOT_MARGIN_S <= play)
            .collect(),
        None => Vec::new(),
    };
    let early_reboots = early.len().min(stats.reboots);
    let play_reboots = stats.reboots - early_reboots;
    let play_max_gap_s = if early.is_empty() {
        stats.max_gap_s
    } else {
        gaps.iter()
            .filter(|g| !early.contains(g))
            .map(|&(a, b)| (b - a).max(0) as f64)
            .fold(0.0, f64::max)
    };
    let early_gap_s: f64 = early.iter().map(|&(a, b)| (b - a).max(0) as f64).sum();

    let ok = if rule.expr.is_some() {
        match eval_cel_with(rule, |ctx, vars| {
            if vars & VAR_VALUE != 0 {
                ctx.add_variable_from_value("value", stats.reboots as f64);
            }
            if vars & VAR_REBOOTS != 0 {
                ctx.add_variable_from_value("reboots", stats.reboots as i64);
            }
            if vars & VAR_SESSIONS != 0 {
                ctx.add_variable_from_value("sessions", stats.sessions as i64);
            }
            if vars & VAR_GAP_S != 0 {
                ctx.add_variable_from_value("gap_s", stats.gap_s);
            }
            if vars & VAR_MAX_GAP_S != 0 {
                ctx.add_variable_from_value("max_gap_s", stats.max_gap_s);
            }
            if vars & VAR_OK != 0 {
                ctx.add_variable_from_value("ok", stats.reboots == 0 && stats.gap_s == 0.0);
            }
            if vars & VAR_PLAY_REBOOTS != 0 {
                ctx.add_variable_from_value("play_reboots", play_reboots as i64);
            }
            if vars & VAR_PLAY_MAX_GAP_S != 0 {
                ctx.add_variable_from_value("play_max_gap_s", play_max_gap_s);
            }
            if vars & VAR_EARLY_REBOOTS != 0 {
                ctx.add_variable_from_value("early_reboots", early_reboots as i64);
            }
        }) {
            Ok(b) => b,
            Err(err) => return finish_rule(rule, Verdict::Skip, err.to_string()),
        }
    } else if let (Some(op), Some(threshold)) = (rule.op, rule.value) {
        compare(stats.reboots as f64, op, threshold)
    } else {
        stats.reboots == 0
    };

    let measured_vals = vec![("reboots".into(), stats.reboots as f64)];
    let early_note = (early_reboots > 0).then(|| {
        format!(
            "{early_reboots} reboot(s) before Auto ({early_gap_s:.1}s down), robot back before the Match started"
        )
    });
    if ok {
        let detail = match &early_note {
            Some(note) if play_reboots == 0 => format!("No reboot during play; {note}"),
            _ if stats.reboots == 0 => format!("{} session(s), no reboot", stats.sessions),
            _ => format!("{} reboot(s), allowed by expr", stats.reboots),
        };
        finish_rule_measured(rule, Verdict::Pass, detail, measured_vals)
    } else {
        let mut detail = if stats.reboots > 0 {
            if stats.gap_s > 0.0 {
                format!(
                    "{} reboot(s) ({} sessions, {:.1}s gap)",
                    stats.reboots, stats.sessions, stats.gap_s
                )
            } else {
                format!("{} reboot(s) ({} sessions)", stats.reboots, stats.sessions)
            }
        } else {
            format!(
                "robot log gap {:.1}s (max {:.1}s)",
                stats.gap_s, stats.max_gap_s
            )
        };
        if let Some(expr) = &rule.expr {
            detail.push_str(&format!(" (expr: {expr})"));
        }
        finish_rule_measured(rule, Verdict::Fail, detail, measured_vals)
    }
}

fn eval_source_gap(
    rule: &Rule,
    tl_ctx: Option<&TimelineEvalCtx<'_>>,
    cache: &mut EvalCache,
) -> RuleResult {
    let sources = rule.source_names();
    if sources.is_empty() {
        return finish_rule(rule, Verdict::Skip, "rule has no source".into());
    }
    let Some(tl) = tl_ctx else {
        return finish_rule(
            rule,
            Verdict::Skip,
            "no Timeline window for Gap check".into(),
        );
    };

    let mut passed_labels = Vec::new();
    let mut failed_labels = Vec::new();
    let mut measured_vals = Vec::new();
    for raw_source in sources {
        let norm = timeline::normalize_source(raw_source);
        let cov = cache
            .source_cov
            .entry(norm.clone())
            .or_insert_with(|| tl.timeline.source_coverage(&norm, tl.start, tl.end))
            .clone();
        measured_vals.push((raw_source.to_string(), cov.gap_s));

        let ok = if rule.expr.is_some() {
            match eval_cel_with(rule, |ctx, vars| {
                if vars & VAR_VALUE != 0 {
                    ctx.add_variable_from_value("value", cov.gap_s);
                }
                if vars & VAR_SOURCE != 0 {
                    ctx.add_variable_from_value("source", cov.source.clone());
                }
                if vars & VAR_MISSING != 0 {
                    ctx.add_variable_from_value("missing", cov.missing);
                }
                if vars & VAR_GAP_S != 0 {
                    ctx.add_variable_from_value("gap_s", cov.gap_s);
                }
                if vars & VAR_MAX_GAP_S != 0 {
                    ctx.add_variable_from_value("max_gap_s", cov.max_gap_s);
                }
                if vars & VAR_GAP_COUNT != 0 {
                    ctx.add_variable_from_value("gap_count", cov.gap_count as i64);
                }
                if vars & VAR_COVERED_S != 0 {
                    ctx.add_variable_from_value("covered_s", cov.covered_s);
                }
                if vars & VAR_WINDOW_S != 0 {
                    ctx.add_variable_from_value("window_s", cov.window_s);
                }
                if vars & VAR_FILES != 0 {
                    ctx.add_variable_from_value("files", cov.files as i64);
                }
                if vars & VAR_OK != 0 {
                    ctx.add_variable_from_value("ok", !cov.missing && cov.gap_s == 0.0);
                }
            }) {
                Ok(b) => b,
                Err(err) => return finish_rule(rule, Verdict::Skip, err.to_string()),
            }
        } else if let (Some(op), Some(threshold)) = (rule.op, rule.value) {
            !cov.missing && compare(cov.gap_s, op, threshold)
        } else {
            !cov.missing && cov.gap_s == 0.0
        };

        if ok {
            passed_labels.push(raw_source.to_string());
        } else if cov.missing {
            failed_labels.push(format!("{raw_source} missing"));
        } else {
            failed_labels.push(format!(
                "{raw_source} gap {:.1}s (max {:.1}s)",
                cov.gap_s, cov.max_gap_s
            ));
        }
    }

    if failed_labels.is_empty() {
        finish_rule_measured(rule, Verdict::Pass, passed_labels.join(", "), measured_vals)
    } else {
        let mut detail = failed_labels.join(", ");
        if let Some(expr) = &rule.expr {
            detail.push_str(&format!(" (expr: {expr})"));
        } else if let (Some(op), Some(threshold)) = (rule.op, rule.value) {
            detail.push_str(&format!(
                " (need {} {}s)",
                op_label(op),
                format_number(threshold)
            ));
        }
        finish_rule_measured(rule, Verdict::Fail, detail, measured_vals)
    }
}

fn eval_versions_rule(rule: &Rule, inv: &VersionInventory) -> (Verdict, String) {
    let comps = rule.version_components();
    let on_missing_fail = rule.on_missing == OnMissing::Fail;
    let (v, detail) = versions::evaluate(&comps, &rule.expect, on_missing_fail, inv);
    let verdict = match v {
        VersionVerdict::Pass => Verdict::Pass,
        VersionVerdict::Fail => Verdict::Fail,
        VersionVerdict::Skip => Verdict::Skip,
    };
    (verdict, detail)
}

#[allow(clippy::too_many_arguments)]
fn eval_rule(
    rule: &Rule,
    ruleset: &Ruleset,
    log: &LogData,
    enabled: &[(u64, u64)],
    range: Option<&[(u64, u64)]>,
    utility_windows: &[(u64, u64)],
    names: &Names,
    wpilog: &Path,
    tl_ctx: Option<&TimelineEvalCtx<'_>>,
    baselines: &BaselineStore,
    cache: &mut EvalCache,
) -> RuleResult {
    match rule.check {
        CheckKind::Reboot => return eval_reboot(rule, tl_ctx, cache),
        CheckKind::SourceGap => return eval_source_gap(rule, tl_ctx, cache),
        CheckKind::Versions => {
            let (verdict, detail) = eval_versions_rule(rule, &cache.version_inventory);
            return finish_rule(rule, verdict, detail);
        }
        CheckKind::NeverAnswered
        | CheckKind::DeviceDropout
        | CheckKind::Brownout
        | CheckKind::CanBusOff
        | CheckKind::CommsDisable
        | CheckKind::CodeCrash => {
            return finish_rule(rule, Verdict::Skip, "live watch rule only".into());
        }
        _ => {}
    }
    let has_enabled = has_enabled_series(log, ruleset);
    let (windows, window_key) =
        rule_windows(rule, ruleset, enabled, has_enabled, range, utility_windows);
    let scoped = !windows.is_empty();
    if rule.check == CheckKind::PathResistance {
        return eval_path_resistance(
            rule, names, log, &windows, wpilog, window_key, baselines, cache,
        );
    }
    if rule.check == CheckKind::Wiring {
        return eval_wiring(rule, names, log, enabled, &windows, wpilog, cache);
    }
    if rule.check == CheckKind::Friction {
        return eval_friction(rule, log, &windows, baselines);
    }
    if rule.check == CheckKind::CanIds {
        if tl_ctx.is_some() {
            return finish_rule(rule, Verdict::Fail, "Needs Match logs".into());
        }
        return eval_can_ids(rule, names, &recording_hoots(wpilog), &[], false);
    }
    if rule.check == CheckKind::DsErrors {
        return finish_rule(
            rule,
            Verdict::Skip,
            "needs a Match and its Driver Station log".into(),
        );
    }
    if rule.check == CheckKind::PhotonVersion {
        let sha = last_text(log, Some(rule.field.as_deref().unwrap_or(GIT_SHA_FIELD)));
        let mut r = finish_rule(
            rule,
            Verdict::Skip,
            "needs a Match and its PhotonVision log".into(),
        );
        r.photonlib = Some(photonlib_version(ruleset.dir.as_deref(), sha.as_deref()));
        return r;
    }
    if has_enabled && rule.effective_window(ruleset) == SampleWindow::Enabled && windows.is_empty()
    {
        return finish_rule(
            rule,
            Verdict::Skip,
            "robot was not enabled in this window".into(),
        );
    }
    let fields = rule.field_names();
    if fields.is_empty() {
        return finish_rule(rule, Verdict::Skip, "rule has no field".into());
    }

    let mut outcomes = Vec::new();
    let mut missing = Vec::new();
    for field in fields {
        match log.series.get(field) {
            None => missing.push(FieldOutcome::plain(
                field.to_string(),
                false,
                FieldStatus::Missing,
            )),
            Some(samples) => {
                match check_field_cached(
                    rule, field, samples, &windows, scoped, window_key, names, baselines, cache,
                ) {
                    Ok(o) => outcomes.push(o),
                    Err(detail) => {
                        return finish_rule(rule, Verdict::Skip, detail.to_string());
                    }
                }
            }
        }
    }

    let measured_vals = outcomes_measured(names, &outcomes);
    let meta = outcomes_meta(names, &outcomes);

    if !missing.is_empty() && outcomes.is_empty() {
        let detail = format_outcomes(names, &missing);
        let verdict = match rule.on_missing {
            OnMissing::Skip => Verdict::Skip,
            OnMissing::Fail => Verdict::Fail,
        };
        return finish_rule_with_meta(rule, verdict, detail, measured_vals, meta);
    }

    let failed: Vec<_> = outcomes.iter().filter(|o| !o.ok).cloned().collect();
    if failed.is_empty() && (missing.is_empty() || rule.on_missing == OnMissing::Skip) {
        finish_rule_with_meta(
            rule,
            Verdict::Pass,
            format_outcomes(names, &outcomes),
            measured_vals,
            meta,
        )
    } else {
        let mut shown = failed;
        if rule.on_missing == OnMissing::Fail {
            shown.extend(missing);
        }
        finish_rule_with_meta(
            rule,
            Verdict::Fail,
            format_outcomes(names, &shown),
            measured_vals,
            meta,
        )
    }
}

fn outcomes_measured(names: &Names, outcomes: &[FieldOutcome]) -> Vec<(String, f64)> {
    let mut out = Vec::new();
    for o in outcomes {
        let label = names.field(&o.field);
        match &o.status {
            FieldStatus::Numeric { measured, .. }
            | FieldStatus::ExprNumeric { measured, .. }
            | FieldStatus::BaselineOnly { measured } => {
                out.push((label, *measured));
            }
            FieldStatus::Bool { bad_s, .. } => {
                out.push((label, *bad_s));
            }
            FieldStatus::Missing | FieldStatus::NoSamples => {}
        }
    }
    out
}

fn outcomes_meta(names: &Names, outcomes: &[FieldOutcome]) -> HashMap<String, MeasurementMeta> {
    let mut out = HashMap::new();
    for o in outcomes {
        if o.unit.is_none() && !o.baseline_eligible && o.baseline.is_none() {
            continue;
        }
        let label = names.field(&o.field);
        out.insert(
            label,
            MeasurementMeta {
                unit: o.unit.clone(),
                baseline_eligible: o.baseline_eligible,
                baseline: o.baseline.clone(),
            },
        );
    }
    out
}

fn format_outcomes(names: &Names, outcomes: &[FieldOutcome]) -> String {
    outcomes
        .iter()
        .map(|o| format_outcome(names, o))
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_outcome(names: &Names, outcome: &FieldOutcome) -> String {
    let name = names.field(&outcome.field);
    let unit = outcome.unit.as_deref();
    let baseline_suffix = |cmp: Option<&BaselineComparison>,
                           reason: Option<&str>,
                           missing_failed: bool|
     -> String {
        if let Some(c) = cmp {
            let delta = baseline::format_delta_summary(c, unit);
            match reason {
                Some(r) => format!(" ({delta}; {r})"),
                None => format!(" ({delta})"),
            }
        } else if missing_failed {
            " (no accepted baseline yet)".to_string()
        } else {
            String::new()
        }
    };
    match &outcome.status {
        FieldStatus::Missing => format!("{name} missing"),
        FieldStatus::NoSamples => format!("{name} no samples"),
        FieldStatus::Bool {
            bad_s,
            dropped,
            expr,
        } => {
            if outcome.ok {
                name
            } else {
                let base = if *dropped {
                    format!("{name} down {bad_s:.2}s")
                } else {
                    format!("{name} true {bad_s:.2}s")
                };
                match expr {
                    Some(e) => format!("{base} (expr: {e})"),
                    None => base,
                }
            }
        }
        FieldStatus::Numeric {
            stat,
            measured,
            op,
            threshold,
        } => {
            let val = if unit.is_some() {
                baseline::format_value(*measured, unit)
            } else {
                format_number(*measured)
            };
            let bl = baseline_suffix(
                outcome.baseline.as_ref(),
                outcome.baseline_reason.as_deref(),
                outcome.baseline_missing_failed,
            );
            format!(
                "{name} {stat}={val}{bl} (need {} {})",
                op_label(*op),
                format_number(*threshold)
            )
        }
        FieldStatus::ExprNumeric {
            stat,
            measured,
            expr,
        } => {
            let val = if unit.is_some() {
                baseline::format_value(*measured, unit)
            } else {
                format_number(*measured)
            };
            let bl = baseline_suffix(
                outcome.baseline.as_ref(),
                outcome.baseline_reason.as_deref(),
                outcome.baseline_missing_failed,
            );
            format!("{name} {stat}={val}{bl} (expr: {expr})")
        }
        FieldStatus::BaselineOnly { measured } => {
            let val = baseline::format_value(*measured, unit);
            let bl = baseline_suffix(
                outcome.baseline.as_ref(),
                outcome.baseline_reason.as_deref(),
                outcome.baseline_missing_failed,
            );
            if bl.is_empty() {
                format!("{name} {val} (no baseline yet)")
            } else {
                format!("{name} {val}{bl}")
            }
        }
    }
}

fn finish_rule(rule: &Rule, verdict: Verdict, detail: String) -> RuleResult {
    finish_rule_measured(rule, verdict, detail, Vec::new())
}

fn finish_rule_measured(
    rule: &Rule,
    verdict: Verdict,
    detail: String,
    measured: Vec<(String, f64)>,
) -> RuleResult {
    finish_rule_with_meta(rule, verdict, detail, measured, HashMap::new())
}

fn finish_rule_with_meta(
    rule: &Rule,
    verdict: Verdict,
    detail: String,
    measured: Vec<(String, f64)>,
    measurement_meta: HashMap<String, MeasurementMeta>,
) -> RuleResult {
    RuleResult {
        rule_id: rule.id.clone(),
        title: rule.title.clone(),
        verdict,
        detail,
        note: rule.note.clone(),
        measured,
        measurement_meta,
        wiring: None,
        when_unix: Vec::new(),
        lanes_unix: Vec::new(),
        cause: None,
        photonlib: None,
        fields: Vec::new(),
    }
}

fn compute_numeric_stats(series: &Series) -> Option<NumericStats> {
    let nums = series.as_numeric_cow();
    if nums.is_empty() {
        return None;
    }
    let first = nums[0].1;
    let last = nums[nums.len() - 1].1;
    let mut min = first;
    let mut max = first;
    for &(_, n) in &nums[1..] {
        if n < min {
            min = n;
        }
        if n > max {
            max = n;
        }
    }
    Some(NumericStats {
        count: nums.len(),
        first,
        last,
        min,
        max,
        delta: last - first,
    })
}

/// Zero-copy O(log N + K) numeric stats over hold-last-value scoped intervals.
fn compute_numeric_stats_in_scope(
    series: &Series,
    intervals: &[(u64, u64)],
) -> (Option<NumericStats>, bool) {
    let nums = series.as_numeric_cow();
    let any_sample = !series.is_empty();
    if nums.is_empty() {
        return (None, any_sample);
    }
    let mut count = 0usize;
    let mut first = 0.0f64;
    let mut last = 0.0f64;
    let mut min = f64::INFINITY;
    let mut max = f64::NEG_INFINITY;
    let mut push = |n: f64| {
        if count == 0 {
            first = n;
        }
        last = n;
        if n < min {
            min = n;
        }
        if n > max {
            max = n;
        }
        count += 1;
    };

    for &(start, end) in intervals {
        let idx = nums.partition_point(|&(ts, _)| ts <= start);
        let mut held = if idx > 0 { Some(nums[idx - 1].1) } else { None };
        let mut last_ts = None;
        if let Some(v) = held {
            push(v);
            last_ts = Some(start);
        }
        for &(ts, v) in &nums[idx..] {
            if ts >= end {
                break;
            }
            push(v);
            held = Some(v);
            last_ts = Some(ts);
        }
        if let Some(v) = held {
            if last_ts != Some(end) {
                push(v);
            }
        }
    }

    if count == 0 {
        (None, false)
    } else {
        (
            Some(NumericStats {
                count,
                first,
                last,
                min,
                max,
                delta: last - first,
            }),
            true,
        )
    }
}

fn compute_bool_stats(series: &Series) -> Option<BoolStats> {
    if series.is_empty() {
        return None;
    }
    let mut true_us = 0u64;
    let mut false_us = 0u64;
    match series {
        Series::Bool(v) => {
            for w in v.windows(2) {
                let dt = w[1].0.saturating_sub(w[0].0);
                if w[0].1 {
                    true_us += dt;
                } else {
                    false_us += dt;
                }
            }
        }
        _ => {
            for i in 1..series.len() {
                let dt = series.ts_at(i).saturating_sub(series.ts_at(i - 1));
                match series.bool_at(i - 1) {
                    Some(true) => true_us += dt,
                    Some(false) => false_us += dt,
                    None => {}
                }
            }
        }
    }
    Some(BoolStats {
        count: series.len(),
        true_s: us_to_s(true_us),
        false_s: us_to_s(false_us),
    })
}

/// Zero-copy O(log N + K) bool duration stats over hold-last-value scoped intervals.
fn compute_bool_stats_in_scope(series: &Series, intervals: &[(u64, u64)]) -> Option<BoolStats> {
    if series.is_empty() {
        return None;
    }
    let mut count = 0usize;
    let mut true_us = 0u64;
    let mut false_us = 0u64;

    if let Series::Bool(v) = series {
        for &(start, end) in intervals {
            let mut prev: Option<(u64, bool)> = None;
            let mut push = |ts: u64, b: bool| {
                if let Some((pts, pb)) = prev {
                    let dt = ts.saturating_sub(pts);
                    if pb {
                        true_us += dt;
                    } else {
                        false_us += dt;
                    }
                }
                prev = Some((ts, b));
                count += 1;
            };
            let idx = v.partition_point(|&(ts, _)| ts <= start);
            let mut held = if idx > 0 { Some(v[idx - 1].1) } else { None };
            let mut last_ts = None;
            if let Some(b) = held {
                push(start, b);
                last_ts = Some(start);
            }
            for &(ts, b) in &v[idx..] {
                if ts >= end {
                    break;
                }
                push(ts, b);
                held = Some(b);
                last_ts = Some(ts);
            }
            if let Some(b) = held {
                if last_ts != Some(end) {
                    push(end, b);
                }
            }
        }
    } else {
        for &(start, end) in intervals {
            let mut prev: Option<(u64, Option<bool>)> = None;
            let mut push = |ts: u64, b: Option<bool>| {
                if let Some((pts, pb)) = prev {
                    let dt = ts.saturating_sub(pts);
                    match pb {
                        Some(true) => true_us += dt,
                        Some(false) => false_us += dt,
                        None => {}
                    }
                }
                prev = Some((ts, b));
                count += 1;
            };
            let n = series.len();
            let mut lo = 0usize;
            let mut hi = n;
            while lo < hi {
                let mid = (lo + hi) / 2;
                if series.ts_at(mid) <= start {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            let idx = lo;
            let mut held = if idx > 0 {
                Some(series.bool_at(idx - 1))
            } else {
                None
            };
            let mut last_ts = None;
            if let Some(b) = held {
                push(start, b);
                last_ts = Some(start);
            }
            for i in idx..n {
                let ts = series.ts_at(i);
                if ts >= end {
                    break;
                }
                let b = series.bool_at(i);
                push(ts, b);
                held = Some(b);
                last_ts = Some(ts);
            }
            if let Some(b) = held {
                if last_ts != Some(end) {
                    push(end, b);
                }
            }
        }
    }

    if count == 0 {
        None
    } else {
        Some(BoolStats {
            count,
            true_s: us_to_s(true_us),
            false_s: us_to_s(false_us),
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn check_field_cached(
    rule: &Rule,
    field: &str,
    raw_series: &Series,
    windows: &[(u64, u64)],
    scoped: bool,
    window_key: WindowKey,
    names: &Names,
    baselines: &BaselineStore,
    cache: &mut EvalCache,
) -> Result<FieldOutcome> {
    let key = (field.to_string(), window_key);
    match rule.check {
        CheckKind::NeverTrue | CheckKind::AlwaysTrue => {
            let stats = *cache.bools.entry(key).or_insert_with(|| {
                if scoped {
                    compute_bool_stats_in_scope(raw_series, windows)
                } else {
                    compute_bool_stats(raw_series)
                }
            });
            let Some(stats) = stats else {
                return Ok(FieldOutcome::plain(field.into(), false, FieldStatus::NoSamples));
            };
            eval_bool_stats(rule, field, stats, names)
        }
        CheckKind::Min | CheckKind::Max | CheckKind::Last | CheckKind::Delta => {
            let mut any_sample = !raw_series.is_empty();
            let stats = *cache.numeric.entry(key).or_insert_with(|| {
                if scoped {
                    let (st, any) = compute_numeric_stats_in_scope(raw_series, windows);
                    any_sample = any;
                    st
                } else {
                    compute_numeric_stats(raw_series)
                }
            });
            let Some(stats) = stats else {
                if !any_sample {
                    return Ok(FieldOutcome::plain(field.into(), false, FieldStatus::NoSamples));
                }
                return Err(format!("{field}: not numeric").into());
            };
            eval_numeric_stats(rule, field, stats, names, baselines)
        }
        CheckKind::PathResistance
        | CheckKind::Reboot
        | CheckKind::SourceGap
        | CheckKind::Wiring
        | CheckKind::Friction
        | CheckKind::PhotonVersion
        | CheckKind::Versions
        | CheckKind::CanIds
        | CheckKind::DsErrors
        | CheckKind::NeverAnswered
        | CheckKind::DeviceDropout
        | CheckKind::Brownout
        | CheckKind::CanBusOff
        | CheckKind::CommsDisable
        | CheckKind::CodeCrash => {
            unreachable!("not a per-field check")
        }
    }
}

fn eval_bool_stats(
    rule: &Rule,
    field: &str,
    stats: BoolStats,
    names: &Names,
) -> Result<FieldOutcome> {
    let dropped = rule.check == CheckKind::AlwaysTrue;
    let bad_s = if dropped { stats.false_s } else { stats.true_s };
    let default_ok = bad_s == 0.0;
    let ok = if rule.expr.is_some() {
        eval_cel_with(rule, |ctx, vars| {
            if vars & VAR_BAD_S != 0 {
                ctx.add_variable_from_value("bad_s", bad_s);
            }
            if vars & VAR_TRUE_S != 0 {
                ctx.add_variable_from_value("true_s", stats.true_s);
            }
            if vars & VAR_FALSE_S != 0 {
                ctx.add_variable_from_value("false_s", stats.false_s);
            }
            if vars & VAR_OK != 0 {
                ctx.add_variable_from_value("ok", default_ok);
            }
            if vars & VAR_COUNT != 0 {
                ctx.add_variable_from_value("count", stats.count as i64);
            }
            if vars & VAR_FIELD != 0 {
                ctx.add_variable_from_value("field", field.to_string());
            }
            if vars & VAR_NAME != 0 {
                ctx.add_variable_from_value("name", names.field(field));
            }
        })?
    } else {
        default_ok
    };
    Ok(FieldOutcome::plain(
        field.into(),
        ok,
        FieldStatus::Bool {
            bad_s,
            dropped,
            expr: rule.expr.clone(),
        },
    ))
}

fn eval_numeric_stats(
    rule: &Rule,
    field: &str,
    stats: NumericStats,
    names: &Names,
    baselines: &BaselineStore,
) -> Result<FieldOutcome> {
    let measured = match rule.check {
        CheckKind::Min => stats.min,
        CheckKind::Max => stats.max,
        CheckKind::Last => stats.last,
        CheckKind::Delta => stats.delta,
        _ => unreachable!(),
    };
    let label = names.field(field);
    let unit = rule.unit.as_deref();
    let baseline_eligible = rule.baseline.is_some();
    let mut baseline_cmp = None;
    let mut baseline_reason = None;
    let mut baseline_missing_failed = false;
    let mut baseline_ok = true;
    if let Some(spec) = &rule.baseline {
        if let Some((bl_val, bl_entry)) = baselines.value(&rule.id, &label) {
            let (cmp, reason) = spec.evaluate(
                measured,
                bl_val,
                bl_entry.accepted_unix,
                bl_entry.note.as_deref(),
                unit,
            );
            baseline_ok = cmp.ok;
            baseline_cmp = Some(cmp);
            baseline_reason = reason;
        } else if spec.when_missing == BaselineMissing::Fail {
            baseline_ok = false;
            baseline_missing_failed = true;
        }
    }

    if let Some(expr) = &rule.expr {
        let base_ok = eval_cel_with(rule, |ctx, vars| {
            if vars & VAR_VALUE != 0 {
                ctx.add_variable_from_value("value", measured);
            }
            if vars & VAR_MIN != 0 {
                ctx.add_variable_from_value("min", stats.min);
            }
            if vars & VAR_MAX != 0 {
                ctx.add_variable_from_value("max", stats.max);
            }
            if vars & VAR_LAST != 0 {
                ctx.add_variable_from_value("last", stats.last);
            }
            if vars & VAR_FIRST != 0 {
                ctx.add_variable_from_value("first", stats.first);
            }
            if vars & VAR_DELTA != 0 {
                ctx.add_variable_from_value("delta", stats.delta);
            }
            if vars & VAR_COUNT != 0 {
                ctx.add_variable_from_value("count", stats.count as i64);
            }
            if vars & VAR_FIELD != 0 {
                ctx.add_variable_from_value("field", field.to_string());
            }
            if vars & VAR_NAME != 0 {
                ctx.add_variable_from_value("name", label.clone());
            }
            bind_baseline_vars(ctx, vars, baseline_cmp.as_ref());
        })?;
        return Ok(FieldOutcome {
            field: field.into(),
            ok: base_ok && baseline_ok,
            status: FieldStatus::ExprNumeric {
                stat: check_label(rule.check),
                measured,
                expr: expr.clone(),
            },
            unit: rule.unit.clone(),
            baseline_eligible,
            baseline: baseline_cmp,
            baseline_reason,
            baseline_missing_failed,
        });
    }
    if let (Some(op), Some(threshold)) = (rule.op, rule.value) {
        let base_ok = compare(measured, op, threshold);
        return Ok(FieldOutcome {
            field: field.into(),
            ok: base_ok && baseline_ok,
            status: FieldStatus::Numeric {
                stat: check_label(rule.check),
                measured,
                op,
                threshold,
            },
            unit: rule.unit.clone(),
            baseline_eligible,
            baseline: baseline_cmp,
            baseline_reason,
            baseline_missing_failed,
        });
    }
    if rule.baseline.is_some() {
        return Ok(FieldOutcome {
            field: field.into(),
            ok: baseline_ok,
            status: FieldStatus::BaselineOnly { measured },
            unit: rule.unit.clone(),
            baseline_eligible: true,
            baseline: baseline_cmp,
            baseline_reason,
            baseline_missing_failed,
        });
    }
    Err("numeric check needs op+value, expr, or baseline:".into())
}

#[cfg(test)]
fn check_samples(rule: &Rule, field: &str, series: &Series) -> Result<FieldOutcome> {
    if series.is_empty() {
        return Ok(FieldOutcome::plain(field.into(), false, FieldStatus::NoSamples));
    }
    let names = Names::default();
    let baselines = BaselineStore::default();
    match rule.check {
        CheckKind::NeverTrue | CheckKind::AlwaysTrue => {
            let stats = compute_bool_stats(series).unwrap();
            eval_bool_stats(rule, field, stats, &names)
        }
        CheckKind::Min | CheckKind::Max | CheckKind::Last | CheckKind::Delta => {
            let stats =
                compute_numeric_stats(series).ok_or_else(|| format!("{field}: not numeric"))?;
            eval_numeric_stats(rule, field, stats, &names, &baselines)
        }
        CheckKind::PathResistance
        | CheckKind::Reboot
        | CheckKind::SourceGap
        | CheckKind::Wiring
        | CheckKind::Friction
        | CheckKind::PhotonVersion
        | CheckKind::Versions
        | CheckKind::CanIds
        | CheckKind::DsErrors
        | CheckKind::NeverAnswered
        | CheckKind::DeviceDropout
        | CheckKind::Brownout
        | CheckKind::CanBusOff
        | CheckKind::CommsDisable
        | CheckKind::CodeCrash => {
            unreachable!("not a per-field check")
        }
    }
}

fn compare(measured: f64, op: Op, threshold: f64) -> bool {
    const EPS: f64 = 1e-9;
    match op {
        Op::Gte => measured + EPS >= threshold,
        Op::Lte => measured <= threshold + EPS,
        Op::Gt => measured > threshold,
        Op::Lt => measured < threshold,
        Op::Eq => (measured - threshold).abs() <= EPS,
    }
}

fn check_label(check: CheckKind) -> &'static str {
    match check {
        CheckKind::Min => "min",
        CheckKind::Max => "max",
        CheckKind::Last => "last",
        CheckKind::Delta => "delta",
        CheckKind::NeverTrue
        | CheckKind::AlwaysTrue
        | CheckKind::PathResistance
        | CheckKind::Reboot
        | CheckKind::SourceGap
        | CheckKind::Wiring
        | CheckKind::Friction
        | CheckKind::PhotonVersion
        | CheckKind::Versions
        | CheckKind::CanIds
        | CheckKind::DsErrors
        | CheckKind::NeverAnswered
        | CheckKind::DeviceDropout
        | CheckKind::Brownout
        | CheckKind::CanBusOff
        | CheckKind::CommsDisable
        | CheckKind::CodeCrash => "",
    }
}

fn op_label(op: Op) -> &'static str {
    match op {
        Op::Gte => ">=",
        Op::Lte => "<=",
        Op::Gt => ">",
        Op::Lt => "<",
        Op::Eq => "==",
    }
}

fn last_text(log: &LogData, field: Option<&str>) -> Option<String> {
    let field = field?;
    log.series.get(field)?.last_text()
}

fn has_enabled_series(log: &LogData, ruleset: &Ruleset) -> bool {
    ruleset
        .enabled_field
        .as_ref()
        .is_some_and(|f| log.series.contains_key(f))
}

fn rule_windows(
    rule: &Rule,
    ruleset: &Ruleset,
    enabled: &[(u64, u64)],
    has_enabled: bool,
    range: Option<&[(u64, u64)]>,
    utility_windows: &[(u64, u64)],
) -> (Vec<(u64, u64)>, WindowKey) {
    match rule.effective_window(ruleset) {
        SampleWindow::Enabled => {
            let w = match range {
                None => enabled.to_vec(),
                Some(r) if has_enabled => intersect_intervals(enabled, r),
                Some(r) => r.to_vec(),
            };
            (w, WindowKey::Enabled)
        }
        SampleWindow::Full => {
            let w = range.map(|r| r.to_vec()).unwrap_or_default();
            (w, WindowKey::Full)
        }
        SampleWindow::UtilityMode => {
            let base = if !utility_windows.is_empty() {
                match range {
                    Some(r) => intersect_intervals(utility_windows, r),
                    None => utility_windows.to_vec(),
                }
            } else {
                range.map(|r| r.to_vec()).unwrap_or_default()
            };
            let w = if rule.when_enabled == Some(false) || enabled.is_empty() {
                base
            } else if base.is_empty() {
                enabled.to_vec()
            } else {
                intersect_intervals(enabled, &base)
            };
            (w, WindowKey::UtilityMode)
        }
    }
}

fn intersect_intervals(a: &[(u64, u64)], b: &[(u64, u64)]) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    for &(as_, ae) in a {
        for &(bs, be) in b {
            let start = as_.max(bs);
            let end = ae.min(be);
            if start < end {
                out.push((start, end));
            }
        }
    }
    out
}

fn true_intervals(series: &Series) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    let mut start: Option<u64> = None;
    match series {
        Series::Bool(v) => {
            for &(ts, b) in v {
                match (start, b) {
                    (None, true) => start = Some(ts),
                    (Some(s), false) => {
                        out.push((s, ts));
                        start = None;
                    }
                    _ => {}
                }
            }
            if let Some(s) = start {
                if let Some(&(last_ts, _)) = v.last() {
                    out.push((s, last_ts));
                }
            }
        }
        _ => {
            for i in 0..series.len() {
                let Some(b) = series.bool_at(i) else {
                    continue;
                };
                let ts = series.ts_at(i);
                match (start, b) {
                    (None, true) => start = Some(ts),
                    (Some(s), false) => {
                        out.push((s, ts));
                        start = None;
                    }
                    _ => {}
                }
            }
            if let Some(s) = start {
                if !series.is_empty() {
                    out.push((s, series.ts_at(series.len() - 1)));
                }
            }
        }
    }
    out
}

fn us_to_s(us: u64) -> f64 {
    us as f64 / 1_000_000.0
}

fn format_number(n: f64) -> String {
    if n.fract().abs() < 1e-9 {
        format!("{n:.0}")
    } else if n.abs() >= 10.0 {
        format!("{n:.2}")
    } else {
        format!("{n:.3}")
    }
}

// --- report ----------------------------------------------------------------

pub fn print_report(report: &Report) {
    let match_label = match (&report.event, &report.match_number) {
        (Some(e), Some(n)) => format!("{e} Q{n}"),
        (Some(e), None) => e.clone(),
        (None, Some(n)) => format!("match {n}"),
        (None, None) => report
            .log_path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "unknown".into()),
    };

    let overall = if report.red() { "FAIL" } else { "PASS" };

    println!("Penguin Quality");
    println!("{}", color_line(overall, &format!("Verdict:  {overall}")));
    if report.using_builtin_rules {
        println!("Ruleset:  {} (built-in defaults — no rules.yaml found)", report.ruleset_name);
    } else {
        println!("Ruleset:  {}", report.ruleset_name);
    }
    println!("Match:    {match_label}");
    println!("Log:      {}", report.log_path.display());
    if !report.hoots.is_empty() {
        let listed = report
            .hoots
            .iter()
            .map(|h| format!("{} ({})", h.bus, h.file_name))
            .collect::<Vec<_>>()
            .join(", ");
        println!("Hoot:     {listed}");
    }
    if let Some(s) = report.enabled_s {
        println!("Enabled:  {s:.1}s");
    } else {
        println!("Enabled:  (no /DriverStation/Enabled window)");
    }
    if report.leftover > 1024 {
        println!(
            "Warning:  log tail unreadable ({} leftover bytes)",
            report.leftover
        );
    }
    println!();

    let mut fails = 0;
    let mut passes = 0;
    let mut skips = 0;
    for result in &report.results {
        let tag = match result.verdict {
            Verdict::Fail => {
                fails += 1;
                "FAIL"
            }
            Verdict::Pass => {
                passes += 1;
                "PASS"
            }
            Verdict::Skip => {
                skips += 1;
                "SKIP"
            }
        };
        let line = format!("[{tag}] {} ({})", result.title, result.rule_id);
        println!("{}", color_line(tag, &line));
        println!("      {}", result.detail.replace('\n', "\n      "));
        if result.verdict == Verdict::Fail {
            if let Some(note) = &result.note {
                println!("      {note}");
            }
        }
    }
    println!();
    println!(
        "Score: {} fail, {} pass, {skips} skip",
        paint(RED, &fails.to_string()),
        paint(GREEN, &passes.to_string())
    );
}

const RED: &str = "\x1b[31m";
const GREEN: &str = "\x1b[32m";
const RESET: &str = "\x1b[0m";

fn paint(color: &str, text: &str) -> String {
    format!("{color}{text}{RESET}")
}

fn color_line(tag: &str, line: &str) -> String {
    match tag {
        "FAIL" | "RED" => paint(RED, line),
        "PASS" | "GREEN" => paint(GREEN, line),
        _ => line.to_string(),
    }
}

pub fn enable_ansi() {
    #[cfg(windows)]
    {
        extern "system" {
            fn GetStdHandle(n_std_handle: i32) -> *mut std::ffi::c_void;
            fn GetConsoleMode(handle: *mut std::ffi::c_void, mode: *mut u32) -> i32;
            fn SetConsoleMode(handle: *mut std::ffi::c_void, mode: u32) -> i32;
        }
        const STD_OUTPUT_HANDLE: i32 = -11;
        const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;
        unsafe {
            let handle = GetStdHandle(STD_OUTPUT_HANDLE);
            let mut mode = 0;
            if GetConsoleMode(handle, &mut mode) != 0 {
                SetConsoleMode(handle, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING);
            }
        }
    }
}

// --- tests -----------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn header_byte(entry_len: usize, size_len: usize, ts_len: usize) -> u8 {
        ((entry_len - 1) as u8) | (((size_len - 1) as u8) << 2) | (((ts_len - 1) as u8) << 4)
    }

    fn push_u32(buf: &mut Vec<u8>, n: u32) {
        buf.extend_from_slice(&n.to_le_bytes());
    }

    fn push_u64(buf: &mut Vec<u8>, n: u64) {
        buf.extend_from_slice(&n.to_le_bytes());
    }

    fn write_record(buf: &mut Vec<u8>, entry_id: u32, ts: u64, payload: &[u8]) {
        buf.push(header_byte(4, 4, 8));
        push_u32(buf, entry_id);
        push_u32(buf, payload.len() as u32);
        push_u64(buf, ts);
        buf.extend_from_slice(payload);
    }

    fn write_start(buf: &mut Vec<u8>, id: u32, name: &str, ty: &str) {
        let mut payload = vec![0u8];
        push_u32(&mut payload, id);
        push_u32(&mut payload, name.len() as u32);
        payload.extend_from_slice(name.as_bytes());
        push_u32(&mut payload, ty.len() as u32);
        payload.extend_from_slice(ty.as_bytes());
        push_u32(&mut payload, 0);
        write_record(buf, 0, 0, &payload);
    }

    fn tiny_log() -> Vec<u8> {
        let mut buf = b"WPILOG".to_vec();
        buf.extend_from_slice(&0x0100u16.to_le_bytes());
        push_u32(&mut buf, 0);
        write_start(&mut buf, 1, "/DriverStation/Enabled", "boolean");
        write_start(&mut buf, 2, "/SystemStats/BatteryVoltage", "double");
        write_start(&mut buf, 3, "/SystemStats/BrownedOut", "boolean");
        write_record(&mut buf, 1, 0, &[1]);
        write_record(&mut buf, 2, 0, &11.5f64.to_le_bytes());
        write_record(&mut buf, 3, 0, &[0]);
        write_record(&mut buf, 2, 1_000_000, &8.2f64.to_le_bytes());
        write_record(&mut buf, 3, 1_000_000, &[1]);
        write_record(&mut buf, 1, 2_000_000, &[0]);
        buf
    }

    #[test]
    fn parses_battery_and_brownout() {
        let bytes = tiny_log();
        let wanted = HashSet::from([
            "/SystemStats/BatteryVoltage".into(),
            "/SystemStats/BrownedOut".into(),
            "/DriverStation/Enabled".into(),
        ]);
        let log = parse_wpilog(&bytes, &wanted).unwrap();
        let volts = log.series.get("/SystemStats/BatteryVoltage").unwrap();
        assert_eq!(volts.len(), 2);
        assert!((volts.as_numeric_cow()[1].1 - 8.2).abs() < 1e-9);
        let enabled = true_intervals(log.series.get("/DriverStation/Enabled").unwrap());
        assert_eq!(enabled, vec![(0, 2_000_000)]);
    }

    #[test]
    fn hold_last_carries_connected_into_enabled_window() {
        let series = Series::Bool(vec![(1_000, true)]);
        let stats = compute_bool_stats_in_scope(&series, &[(100_000, 200_000)]).unwrap();
        assert_eq!(stats.count, 2);
        assert!((stats.true_s - 0.1).abs() < 1e-9);
        assert_eq!(stats.false_s, 0.0);
        let rule = Rule {
            id: "gyro".into(),
            title: "Gyro".into(),
            explain: None,
            severity: Severity::Fail,
            field: Some("/Drive/Gyro/Connected".into()),
            fields: vec![],
            source: None,
            sources: vec![],
            check: CheckKind::AlwaysTrue,
            op: None,
            value: None,
            expr: None,
            compiled_expr: None,
            window: None,
            when_enabled: Some(true),
            when_raw: None,
            applies: RuleWhen::BOTH,
            utility_mode: None,
            utility_modes: Vec::new(),
            on_missing: OnMissing::Skip,
            note: None,
            component: None,
            components: Vec::new(),
            expect: VersionExpect::default(),
            timeout_s: None,
            grace_ms: None,
            missing_scans: None,
            ignore_patterns: Vec::new(),
            min_amps: None,
            min_drop_volts: None,
            max_current_cv: None,
            window_ms: None,
            min_dropout_ms: None,
            startup_grace_ms: None,
            motors: Vec::new(),
            settle_ms: None,
            min_level_ms: None,
            min_volts: None,
            ignore_codes: Vec::new(),
            unit: None,
            baseline: None,
        };
        let out =
            eval_bool_stats(&rule, "/Drive/Gyro/Connected", stats, &Names::default()).unwrap();
        assert!(out.ok);
    }

    #[test]
    fn min_check_fails_below_threshold() {
        let rule = Rule {
            id: "batt".into(),
            title: "Battery".into(),
            explain: None,
            severity: Severity::Fail,
            field: Some("/SystemStats/BatteryVoltage".into()),
            fields: vec![],
            source: None,
            sources: vec![],
            check: CheckKind::Min,
            op: Some(Op::Gte),
            value: Some(9.0),
            expr: None,
            compiled_expr: None,
            window: None,
            when_enabled: Some(true),
            when_raw: None,
            applies: RuleWhen::BOTH,
            utility_mode: None,
            utility_modes: Vec::new(),
            on_missing: OnMissing::Skip,
            note: None,
            component: None,
            components: Vec::new(),
            expect: VersionExpect::default(),
            timeout_s: None,
            grace_ms: None,
            missing_scans: None,
            ignore_patterns: Vec::new(),
            min_amps: None,
            min_drop_volts: None,
            max_current_cv: None,
            window_ms: None,
            min_dropout_ms: None,
            startup_grace_ms: None,
            motors: Vec::new(),
            settle_ms: None,
            min_level_ms: None,
            min_volts: None,
            ignore_codes: Vec::new(),
            unit: None,
            baseline: None,
        };
        let series = Series::Number(vec![(0, 11.0), (10, 8.0)]);
        let out = check_samples(&rule, "/SystemStats/BatteryVoltage", &series).unwrap();
        assert!(!out.ok);
    }

    /// A Controlled Actuation log: ±2/±4/±6 V levels, 1.2 s each with 0.3 s off between, at 50 Hz.
    /// Motor: I = static·sign(ω) + 0.02·ω, ω = 10·V - 5·sign(V), plus a once-per-loop wobble.
    fn friction_log(
        static_a: f64,
        wobble_a: f64,
    ) -> (Vec<(u64, f64)>, Vec<(u64, f64)>, Vec<(u64, f64)>) {
        let (mut vel, mut cur, mut volt) = (Vec::new(), Vec::new(), Vec::new());
        let mut t: u64 = 0;
        for v in [2.0, 4.0, 6.0, -2.0, -4.0, -6.0_f64] {
            for k in 0..60 {
                let w = 10.0 * v - 5.0 * v.signum();
                let wobble = wobble_a * (k as f64 * 0.9).sin();
                vel.push((t, w));
                cur.push((t, static_a * w.signum() + 0.02 * w + wobble));
                volt.push((t, v));
                t += 20_000;
            }
            for _ in 0..15 {
                vel.push((t, 0.0));
                cur.push((t, 0.0));
                volt.push((t, 0.0));
                t += 20_000;
            }
        }
        (vel, cur, volt)
    }

    fn friction_params() -> FrictionParams {
        FrictionParams {
            settle_us: 400_000,
            min_level_us: 700_000,
            min_volts: 1.0,
            level_tol: 0.3,
        }
    }

    #[test]
    fn friction_fit_recovers_static_and_viscous() {
        let (vel, cur, volt) = friction_log(1.2, 0.0);
        let fit = friction_fit(&vel, &cur, &volt, &[], &friction_params()).unwrap();
        assert_eq!(fit.levels.len(), 6);
        assert!((fit.i_static_a - 1.2).abs() < 1e-6, "{fit:?}");
        assert!((fit.viscous - 0.02).abs() < 1e-6, "{fit:?}");
        assert!(fit.r2 > 0.999);
        assert!(fit.asym_a < 1e-6);
        assert!(fit.ripple_a < 1e-9);
    }

    #[test]
    fn friction_ripple_shows_a_tight_spot() {
        let (vel, cur, volt) = friction_log(1.2, 0.5);
        let fit = friction_fit(&vel, &cur, &volt, &[], &friction_params()).unwrap();
        assert!(fit.ripple_a > 0.8 && fit.ripple_a <= 1.0, "{fit:?}");
        assert!((fit.i_static_a - 1.2).abs() < 0.1, "{fit:?}");
    }

    /// Real Driver Station logs from a Library Day, whole file as the window:
    /// `PQ_DS_DAY=<day folder> cargo test --release ds_errors_on_real_day -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn ds_errors_on_real_day() {
        let Ok(day) = std::env::var("PQ_DS_DAY") else {
            return;
        };
        let rs = ds_ruleset(&std::env::var("PQ_DS_RULE").unwrap_or_default());
        let mut names: Vec<_> = std::fs::read_dir(&day)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.to_string_lossy().contains("FIRST_DS_"))
            .collect();
        names.sort();
        for p in names {
            let errors = crate::ds_log::read(&p).unwrap().errors;
            let entries: Vec<_> = errors.into_iter().map(|e| (e.ts as f64 / 1e6, e)).collect();
            let r = eval_ds_errors(&rs.rules[0], &entries);
            println!(
                "{} {:?} {}",
                p.file_name().unwrap().to_string_lossy(),
                r.verdict,
                r.detail
            );
        }
    }

    /// Postmatch path on a real Day: each robot log treated as a Match, DS logs found by the
    /// timeline. `PQ_DS_DAY=<day folder> PQ_DS_DEPLOY=<deploy dir> cargo test --release
    /// ds_errors_postmatch_on_real_day -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn ds_errors_postmatch_on_real_day() {
        let (Ok(day), Ok(deploy)) = (std::env::var("PQ_DS_DAY"), std::env::var("PQ_DS_DEPLOY"))
        else {
            return;
        };
        let day = PathBuf::from(day);
        let (ruleset, names) = load_deploy(Path::new(&deploy)).unwrap();
        let timeline = Timeline::load(&day).unwrap();
        for f in timeline.files.iter().filter(|f| f.kind == "akit") {
            let path = day.join(&f.name);
            let Some((lo, hi)) = timeline::wpilog_bounds(&path) else {
                continue;
            };
            let found = FoundMatch {
                event: None,
                match_number: f.name.clone(),
                pieces: vec![(path, lo, hi)],
                play: 1,
                practice_mode: None,
            };
            let (report, start, end) =
                evaluate_match_pieces(&found, &timeline, &ruleset, &names).unwrap();
            for r in report.results.iter().filter(|r| r.rule_id == "ds_errors") {
                println!("{} [{start}..{end:?}] {:?} {}", f.name, r.verdict, r.detail);
            }
        }
    }

    #[test]
    fn photon_patch_mismatch_fails() {
        let session = crate::photon_log::PvSession {
            path: PathBuf::new(),
            version: Some("v2026.3.1".into()),
            uptime_s: None,
            start: 0,
            end: 1,
            matches: vec![],
            transitions: vec![],
            events: vec![],
        };
        let sessions = [Arc::new(session)];
        assert_eq!(
            photon_version_verdict(&sessions, Some(Ok("2026.3.2".into()))).0,
            Verdict::Fail
        );
        assert_eq!(
            photon_version_verdict(&sessions, Some(Ok("2026.3.1".into()))).0,
            Verdict::Pass
        );
    }

    fn can_rules() -> Ruleset {
        parse_ruleset(
            "name: test\nrules:\n  - id: can_ids\n    title: CAN IDs\n    check: can_ids\n",
        )
        .unwrap()
    }

    #[test]
    fn can_ids_houston_without_a_wiring_layout() {
        let names = parse_names("devices:\n  - {name: Follower, can: 55, bus: rio}\n  - {name: Roller, can: 59, bus: rio}\n").unwrap();
        let mut heard = crate::can_ids::Heard::default();
        let scan = wiring::HootScan {
            bus: "rio".into(),
            ..Default::default()
        };
        crate::can_ids::add_signals(
            &mut heard,
            &scan,
            "TalonFX-39/Position: 1\nTalonFX-59/Position: 2",
            None,
        )
        .unwrap();
        let rule = &can_rules().rules[0];
        let r = can_result(rule, &names, &heard, &[], false, vec![]);
        assert_eq!(r.verdict, Verdict::Fail);
        assert!(
            r.detail
                .contains("Tuner X, change TalonFX 39 on rio to ID 55"),
            "{}",
            r.detail
        );
        assert_eq!(
            eval_can_ids(rule, &names, &[], &[], false).verdict,
            Verdict::Fail
        );
        assert_eq!(
            can_result(rule, &Names::default(), &heard, &[], false, vec![]).verdict,
            Verdict::Fail
        );
        assert_eq!(
            can_result(rule, &Names::default(), &heard, &[], true, vec![]).verdict,
            Verdict::Pass
        );
    }

    #[test]
    fn can_ids_uses_phoenix_communication_errors_without_names() {
        let rule = &can_rules().rules[0];
        let mut heard = crate::can_ids::Heard::default();
        heard
            .add_bus("rio")
            .insert((wiring::DeviceType::Talonfx, 39));
        let run = |message| {
            can_result(
                rule,
                &Names::default(),
                &heard,
                &[ds_entry(1., true, 0, message, "talon fx 55 (\"rio\")")],
                true,
                vec![],
            )
        };
        assert_eq!(run("Firmware Too Old").verdict, Verdict::Pass);
        assert_eq!(run("Duplicate CAN ID").verdict, Verdict::Fail);
        let result = run("Could not transmit CAN Frame");
        assert_eq!(result.verdict, Verdict::Fail);
        assert!(result.detail.contains("Tuner X"));
    }

    /// PQ_CAN_SEASON=<season> [PQ_CAN_NAMES=<names.yaml>] cargo test --lib
    /// can_ids_on_real_days -- --ignored --nocapture. For field logs without
    /// Match spans, bound a recording by the next boot or 30 minutes.
    #[test]
    #[ignore]
    fn can_ids_on_real_days() {
        let root = PathBuf::from(std::env::var_os("PQ_CAN_SEASON").unwrap());
        let names = std::env::var_os("PQ_CAN_NAMES")
            .map(|p| parse_names(&fs::read_to_string(p).unwrap()).unwrap())
            .unwrap_or_default();
        let rule = &can_rules().rules[0];
        for day in fs::read_dir(root).unwrap() {
            let day = day.unwrap().path();
            if !day.is_dir()
                || !day
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("2026-")
            {
                continue;
            }
            let tl = Timeline::load(&day).unwrap_or_else(|| timeline::scan_dir_readonly(&day));
            let mut entries = Vec::new();
            let mut coverage = Vec::new();
            for f in tl.files.iter().filter(|f| f.kind == "ds") {
                let log = crate::ds_log::read(&day.join(&f.name)).unwrap();
                coverage.push((f.start, f.end.unwrap_or(f.start)));
                for e in log.errors {
                    let t = f.start as f64 + e.ts.saturating_sub(log.base_ts) as f64 / 1e6;
                    entries.push((t, e));
                }
            }
            let mut groups: BTreeMap<i64, Vec<HootFile>> = BTreeMap::new();
            let mut files = sibling_hoots(&day.join("day.wpilog"));
            files.sort_by_key(|f| tl.file_start(&f.path));
            for file in files {
                let start = tl
                    .file_start(&file.path)
                    .or_else(|| timeline::parse_stamp(&file.file_name))
                    .unwrap();
                let key = groups
                    .last_key_value()
                    .filter(|(t, fs)| start - **t <= 2 && fs.iter().all(|f| f.bus != file.bus))
                    .map_or(start, |(t, _)| *t);
                groups.entry(key).or_default().push(file);
            }
            if groups.is_empty() {
                groups.insert(0, vec![]);
            }
            let mut groups = groups.into_iter().peekable();
            while let Some((start, files)) = groups.next() {
                let end = groups
                    .peek()
                    .map_or(start + 1800, |(t, _)| (*t).min(start + 1800));
                let ds = coverage
                    .iter()
                    .any(|(a, b)| start == 0 || (*a < end && *b >= start));
                let errors: Vec<_> = entries
                    .iter()
                    .filter(|(t, _)| start == 0 || (*t >= start as f64 && *t < end as f64))
                    .cloned()
                    .collect();
                let r = eval_can_ids(rule, &names, &files, &errors, ds);
                println!(
                    "{} {} ds={ds} hoots={} {:?} {}",
                    day.display(),
                    files.first().map_or("none", |f| &f.file_name),
                    files.len(),
                    r.verdict,
                    r.detail.replace('\n', " | ")
                );
            }
        }
    }

    fn ds_ruleset(extra: &str) -> Ruleset {
        let yaml = format!(
            "name: t\nrules:\n  - id: ds\n    title: DS errors\n    check: ds_errors\n{extra}"
        );
        let mut rs: Ruleset = serde_yaml::from_str(&yaml).unwrap();
        rs.compile_rules().unwrap();
        rs
    }

    fn ds_entry(
        t: f64,
        is_error: bool,
        code: i32,
        details: &str,
        location: &str,
    ) -> (f64, crate::ds_log::DsError) {
        (
            t,
            crate::ds_log::DsError {
                ts: 0,
                is_error,
                crash: false,
                code,
                details: details.into(),
                location: location.into(),
                call_stack: String::new(),
                occurrences: 1,
                robot_ts: 0,
                seq: 0,
            },
        )
    }

    #[test]
    fn ds_errors_fail_on_errors_and_list_warnings() {
        let rs = ds_ruleset("    ignore_codes: [-10024]\n");
        let rule = &rs.rules[0];
        let frame = "CAN frame not received/too-stale. Check the CAN bus wiring.";
        let entries = vec![
            ds_entry(1.0, false, 1, "Watchdog not fed within 0.020000s", ""),
            ds_entry(
                2.0,
                true,
                -10024,
                "Using a Pro only feature on an unlicensed device.",
                "Talon FX 12",
            ),
            ds_entry(
                3.0,
                true,
                -1003,
                frame,
                "Talon FX 59 (\"can_s1\") Status Signal SupplyCurrent",
            ),
            ds_entry(
                3.5,
                true,
                -1003,
                frame,
                "Talon FX 59 (\"can_s1\") Status Signal StatorCurrent",
            ),
            ds_entry(
                9.0,
                true,
                -1003,
                frame,
                "Talon FX 54 (\"can_s0\") Status Signal Position",
            ),
        ];
        let r = eval_ds_errors(rule, &entries);
        assert_eq!(r.verdict, Verdict::Fail, "{}", r.detail);
        assert!(
            r.detail.starts_with(
                "3 errors: -1003 CAN frame not received/too-stale. Check the CAN bus wiring. ×3 (Talon FX 59 (\"can_s1\"), Talon FX 54 (\"can_s0\"))"
            ),
            "{}",
            r.detail
        );
        assert!(
            r.detail.contains("1 warning: Watchdog not fed"),
            "{}",
            r.detail
        );
        assert!(!r.detail.contains("unlicensed"), "{}", r.detail);
        assert!(r.measured.contains(&("errors".to_string(), 3.0)));
        assert!(r.measured.contains(&("warnings".to_string(), 1.0)));
        assert_eq!(r.when_unix, vec![(3.0, 3.5), (9.0, 9.0)]);

        // Warnings alone pass
        let r = eval_ds_errors(rule, &entries[..2]);
        assert_eq!(r.verdict, Verdict::Pass, "{}", r.detail);
    }

    #[test]
    fn ds_errors_cel_sees_codes() {
        let rs = ds_ruleset("    expr: \"!(-1003 in codes) && warnings < 5 && crashes == 0\"\n");
        let rule = &rs.rules[0];
        let other = vec![ds_entry(
            1.0,
            true,
            1,
            "[AdvantageKit] Failed to open output log file.",
            "",
        )];
        assert_eq!(eval_ds_errors(rule, &other).verdict, Verdict::Pass);
        let can = vec![ds_entry(1.0, true, -1003, "CAN frame not received", "")];
        assert_eq!(eval_ds_errors(rule, &can).verdict, Verdict::Fail);
    }

    #[test]
    fn ds_errors_read_from_a_driver_station_wpilog() {
        use crate::ds_log::tests::{ds_wpilog, error_payload};
        let log = ds_wpilog(&[
            (
                1_000_000,
                error_payload(true, -1003, "CAN frame not received", "Talon FX 59"),
            ),
            (
                2_000_000,
                error_payload(false, 0, "[phoenix] CAN bus Connected: can_s0", ""),
            ),
        ]);
        let errors = crate::ds_log::parse(&log).unwrap().errors;
        let entries: Vec<_> = errors.into_iter().map(|e| (e.ts as f64 / 1e6, e)).collect();
        let r = eval_ds_errors(&ds_ruleset("").rules[0], &entries);
        assert_eq!(r.verdict, Verdict::Fail, "{}", r.detail);
        // NumOccurrences (3 in the payload) counts every repeat
        assert!(
            r.measured.contains(&("errors".to_string(), 3.0)),
            "{:?}",
            r.measured
        );
    }

    #[test]
    fn ds_errors_skip_outside_postmatch() {
        let rs = ds_ruleset("");
        let log = LogData {
            leftover: 0,
            series: BTreeMap::new(),
        };
        let r = eval_rule(
            &rs.rules[0],
            &rs,
            &log,
            &[],
            None,
            &[],
            &Names::default(),
            Path::new("x.wpilog"),
            None,
            &BaselineStore::default(),
            &mut EvalCache::default(),
        );
        assert_eq!(r.verdict, Verdict::Skip);
    }

    #[test]
    fn friction_rule_fails_on_high_static_current() {
        let yaml = r#"
name: t
rules:
  - id: friction
    title: Mechanism friction
    check: friction
    motors:
      - name: Hopper indexer
        prefix: /Hopper/Indexer
    expr: "i_static_a < 1.5 && ripple_a < 0.5"
    on_missing: skip
"#;
        let mut rs: Ruleset = serde_yaml::from_str(yaml).unwrap();
        rs.compile_rules().unwrap();
        let rule = &rs.rules[0];
        assert_eq!(
            rule.motors[0].current.as_deref(),
            Some("/Hopper/IndexerStatorCurrent")
        );
        let log_for = |static_a: f64| {
            let (vel, cur, volt) = friction_log(static_a, 0.0);
            let mut series = BTreeMap::new();
            series.insert("/Hopper/IndexerVelocity".to_string(), Series::Number(vel));
            series.insert(
                "/Hopper/IndexerStatorCurrent".to_string(),
                Series::Number(cur),
            );
            series.insert(
                "/Hopper/IndexerAppliedVoltage".to_string(),
                Series::Number(volt),
            );
            LogData {
                leftover: 0,
                series,
            }
        };
        let empty_bl = BaselineStore::default();
        let good = eval_friction(rule, &log_for(1.0), &[], &empty_bl);
        assert_eq!(good.verdict, Verdict::Pass, "{}", good.detail);
        assert!(good
            .measured
            .iter()
            .any(|(n, v)| n == "Hopper indexer i_static_a" && (v - 1.0).abs() < 1e-6));
        let bad = eval_friction(rule, &log_for(2.0), &[], &empty_bl);
        assert_eq!(bad.verdict, Verdict::Fail, "{}", bad.detail);
        let none = eval_friction(
            rule,
            &LogData {
                leftover: 0,
                series: BTreeMap::new(),
            },
            &[],
            &empty_bl,
        );
        assert_eq!(none.verdict, Verdict::Skip);
    }

    #[test]
    fn path_resistance_from_steady_current() {
        let mut amps = Vec::new();
        let mut volts = Vec::new();
        let mut pdh = Vec::new();
        for i in 0..40 {
            let t = i * 10_000;
            amps.push((t, 40.0));
            volts.push((t, 11.2));
            pdh.push((t, 12.0));
        }
        let (r, n) =
            estimate_resistance(&amps, &volts, &pdh, 0, 200_000, 20.0, 0.2, 0.2).expect("windows");
        assert!(n > 0);
        assert!((r - 0.02).abs() < 1e-6, "r={r}");
    }

    #[test]
    fn failure_spans_from_samples() {
        let connected = Series::Bool(vec![
            (0, true),
            (2_000_000, false),
            (3_000_000, true),
            (9_000_000, false),
        ]);
        let windows = [(1_000_000, 10_000_000)];
        assert_eq!(
            held_spans(&connected, &windows, |v| v == Some(false)),
            vec![(2_000_000, 3_000_000), (9_000_000, 10_000_000)]
        );
        let volts = [(0, 12.0), (4_000_000, 6.5), (5_000_000, 11.0)];
        assert_eq!(
            numeric_spans(&volts, &windows, |v| v < 7.0),
            vec![(4_000_000, 5_000_000)]
        );
        let count = [
            (0, 0.0),
            (6_000_000, 1.0),
            (7_000_000, 1.0),
            (8_000_000, 2.0),
        ];
        assert_eq!(
            increases(&count, &windows),
            vec![(6_000_000, 6_000_000), (8_000_000, 8_000_000)]
        );
    }

    #[test]
    fn clock_starts_at_first_enable_and_splits_auto() {
        let report = Report {
            log_path: PathBuf::new(),
            log_paths: Vec::new(),
            ruleset_name: String::new(),
            using_builtin_rules: false,
            event: None,
            match_number: None,
            enabled_s: None,
            leftover: 0,
            hoots: Vec::new(),
            results: Vec::new(),
            enabled_unix: vec![(1000.0, 1020.0), (1021.0, 1160.0)],
            auto_unix: vec![(1000.0, 1020.0)],
            version_inventory: VersionInventory::default(),
            first_enable_log_s: Some(42.5),
            deploy: None,
        };
        let clock = report.clock().unwrap();
        assert_eq!(clock.length_s, 160.0);
        assert_eq!(clock.auto_s, Some(20.0));
        assert_eq!(clock.start_log_s, Some(42.5));
        assert_eq!(
            report.clock_spans(&[(1133.5, 1141.5), (990.0, 1001.0)]),
            vec![[0.0, 1.0], [133.5, 141.5]]
        );
    }

    #[test]
    fn intersect_keeps_overlap_only() {
        let a = vec![(0, 10), (20, 30)];
        let b = vec![(5, 25)];
        assert_eq!(intersect_intervals(&a, &b), vec![(5, 10), (20, 25)]);
    }

    #[test]
    fn match_spans_split_on_fms_and_number() {
        let mut log = LogData {
            leftover: 0,
            series: BTreeMap::new(),
        };
        log.series.insert(
            FMS_ATTACHED_FIELD.into(),
            Series::Bool(vec![
                (10, false),
                (20, true),
                (50, false),
                (80, true),
                (90, false),
            ]),
        );
        log.series.insert(
            "/DriverStation/MatchNumber".into(),
            Series::Text(vec![(20, "Q1".into()), (80, "Q2".into())]),
        );
        log.series.insert(
            "/DriverStation/EventName".into(),
            Series::Text(vec![(20, "cc".into())]),
        );
        let ruleset = Ruleset {
            name: "t".into(),
            dir: None,
            names: None,
            photon: vec![],
            header: HeaderFields {
                event: Some("/DriverStation/EventName".into()),
                match_number: Some("/DriverStation/MatchNumber".into()),
                match_alias: None,
                utility_mode: None,
                utility_modes: vec![],
                practice_match_mode: None,
                practice_match_modes: vec![],
            },
            practice_match_mode: None,
            practice_match_modes: vec![],
            enabled_field: None,
            only_when_enabled: true,
            live_defaults: None,
            rules: vec![],
            using_builtin: false,
        };
        let spans = match_spans(&log, &ruleset);
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].match_number, "Q1");
        assert_eq!(spans[0].event.as_deref(), Some("cc"));
        assert_eq!(spans[1].match_number, "Q2");
    }

    #[test]
    fn leftover_match_number_without_fms_is_not_a_match() {
        let mut log = LogData {
            leftover: 0,
            series: BTreeMap::new(),
        };
        log.series
            .insert(FMS_ATTACHED_FIELD.into(), Series::Bool(vec![(1, false)]));
        log.series.insert(
            "/DriverStation/MatchNumber".into(),
            Series::Text(vec![(1, "Q1".into())]),
        );
        log.series.insert(
            "/DriverStation/EventName".into(),
            Series::Text(vec![(1, "cc".into())]),
        );
        let ruleset = Ruleset {
            name: "t".into(),
            dir: None,
            names: None,
            photon: vec![],
            header: HeaderFields {
                event: Some("/DriverStation/EventName".into()),
                match_number: Some("/DriverStation/MatchNumber".into()),
                match_alias: None,
                utility_mode: None,
                utility_modes: vec![],
                practice_match_mode: None,
                practice_match_modes: vec![],
            },
            practice_match_mode: None,
            practice_match_modes: vec![],
            enabled_field: None,
            only_when_enabled: true,
            live_defaults: None,
            rules: vec![],
            using_builtin: false,
        };
        assert!(match_spans(&log, &ruleset).is_empty());
    }

    #[test]
    fn strips_powershell_escaped_trailing_quote() {
        let cleaned = clean_user_path(
            r#"G:\Shared drives\Popcorn Penguins\RobotLogs\2026-Rebuilt\ChezyChamps\cc_Q37""#,
        );
        assert_eq!(
            cleaned,
            PathBuf::from(
                r"G:\Shared drives\Popcorn Penguins\RobotLogs\2026-Rebuilt\ChezyChamps\cc_Q37"
            )
        );
    }

    #[test]
    fn cel_expr_on_numeric_and_bool_checks() {
        let yaml = r#"
name: test
enabled_field: /DriverStation/Enabled
only_when_enabled: true
rules:
  - id: batt_cel
    title: Battery CEL
    field: /SystemStats/BatteryVoltage
    check: min
    expr: "value >= 8.0 && delta > -4.0 && count >= 2"
  - id: batt_cel_fail
    title: Battery Strict CEL
    field: /SystemStats/BatteryVoltage
    check: min
    expr: "value >= 9.0"
  - id: cam_glitch_ok
    title: Camera Glitch Tolerated
    field: /Vision/Camera0/Connected
    check: always_true
    expr: "bad_s < 0.5"
  - id: cam_glitch_fail
    title: Camera Zero Drop
    field: /Vision/Camera0/Connected
    check: always_true
    expr: "bad_s == 0.0"
"#;
        let ruleset = parse_ruleset(yaml).unwrap();
        let mut log = LogData {
            leftover: 0,
            series: BTreeMap::new(),
        };
        log.series.insert(
            "/SystemStats/BatteryVoltage".into(),
            Series::Number(vec![(0, 11.5), (1_000_000, 8.2)]),
        );
        log.series.insert(
            "/Vision/Camera0/Connected".into(),
            Series::Bool(vec![
                (0, true),
                (1_000_000, false),
                (1_200_000, true),
                (2_000_000, true),
            ]),
        );
        let enabled = vec![(0, 2_000_000)];
        let names = Names::default();
        let mut cache = EvalCache::default();
        let dummy_path = Path::new("dummy.wpilog");

        let r0 = eval_rule(
            &ruleset.rules[0],
            &ruleset,
            &log,
            &enabled,
            None,
            &[],
            &names,
            dummy_path,
            None,
            &BaselineStore::default(),
            &mut cache,
        );
        assert_eq!(r0.verdict, Verdict::Pass, "detail={}", r0.detail);

        let r1 = eval_rule(
            &ruleset.rules[1],
            &ruleset,
            &log,
            &enabled,
            None,
            &[],
            &names,
            dummy_path,
            None,
            &BaselineStore::default(),
            &mut cache,
        );
        assert_eq!(r1.verdict, Verdict::Fail, "detail={}", r1.detail);
        assert!(r1.detail.contains("expr: value >= 9.0"));

        let r2 = eval_rule(
            &ruleset.rules[2],
            &ruleset,
            &log,
            &enabled,
            None,
            &[],
            &names,
            dummy_path,
            None,
            &BaselineStore::default(),
            &mut cache,
        );
        assert_eq!(r2.verdict, Verdict::Pass, "detail={}", r2.detail);

        let r3 = eval_rule(
            &ruleset.rules[3],
            &ruleset,
            &log,
            &enabled,
            None,
            &[],
            &names,
            dummy_path,
            None,
            &BaselineStore::default(),
            &mut cache,
        );
        assert_eq!(r3.verdict, Verdict::Fail, "detail={}", r3.detail);
        assert!(r3.detail.contains("down 0.20s"));

        // Cached measurements should have been populated once per (field, scoped).
        assert_eq!(cache.numeric.len(), 1);
        assert_eq!(cache.bools.len(), 1);
    }

    #[test]
    fn cel_rejects_invalid_syntax_and_both_expr_and_op() {
        let bad_syntax = r#"
name: test
rules:
  - id: broken
    title: Broken
    field: /A
    check: min
    expr: "value >=="
"#;
        assert!(parse_ruleset(bad_syntax).is_err());

        let both = r#"
name: test
rules:
  - id: conflict
    title: Conflict
    field: /A
    check: min
    op: gte
    value: 9.0
    expr: "value >= 9.0"
"#;
        assert!(parse_ruleset(both).is_err());
    }

    #[test]
    fn reboot_and_source_gap_rules_evaluate_from_timeline() {
        let yaml = r#"
name: test
rules:
  - id: reboot_during_match
    title: Reboot during Match
    check: reboot
    expr: "reboots == 0 && max_gap_s <= 5.0"
  - id: source_gaps
    title: Missing Log Sources
    sources: [rio, ds, photon]
    check: source_gap
    expr: "!missing"
"#;
        let ruleset = parse_ruleset(yaml).unwrap();
        let tl = Timeline {
            clock: 3,
            day: "2026-11-05".into(),
            files: vec![
                timeline::TimelineFile {
                    name: "akit_1.wpilog".into(),
                    kind: "akit".into(),
                    start: 1000,
                    end: Some(1040),
                    size: 10,
                    name_zone_s: None,
                    shifted_s: None,
                    deploy: None,
                },
                timeline::TimelineFile {
                    name: "akit_2.wpilog".into(),
                    kind: "akit".into(),
                    start: 1055,
                    end: Some(1150),
                    size: 10,
                    name_zone_s: None,
                    shifted_s: None,
                    deploy: None,
                },
                timeline::TimelineFile {
                    name: "FIRST_DS_1.wpilog".into(),
                    kind: "ds".into(),
                    start: 990,
                    end: Some(1160),
                    size: 10,
                    name_zone_s: None,
                    shifted_s: None,
                    deploy: None,
                },
            ],
            reports: vec![],
            deploys: vec![],
        };
        let tl_ctx = TimelineEvalCtx {
            timeline: &tl,
            start: 1000,
            end: 1150,
            match_pieces: 2,
            play_start: None,
        };
        let log = LogData {
            leftover: 0,
            series: BTreeMap::new(),
        };
        let names = Names::default();
        let mut cache = EvalCache::default();
        let dummy = Path::new("dummy.wpilog");

        let reboot = eval_rule(
            &ruleset.rules[0],
            &ruleset,
            &log,
            &[],
            None,
            &[],
            &names,
            dummy,
            Some(&tl_ctx),
            &BaselineStore::default(),
            &mut cache,
        );
        assert_eq!(reboot.verdict, Verdict::Fail, "detail={}", reboot.detail);
        assert!(reboot.detail.contains("1 reboot(s)"));

        let gap = eval_rule(
            &ruleset.rules[1],
            &ruleset,
            &log,
            &[],
            None,
            &[],
            &names,
            dummy,
            Some(&tl_ctx),
            &BaselineStore::default(),
            &mut cache,
        );
        assert_eq!(gap.verdict, Verdict::Fail, "detail={}", gap.detail);
        assert!(gap.detail.contains("photon missing"));
        assert!(!gap.detail.contains("rio missing"));
        assert!(!gap.detail.contains("ds missing"));
    }

    /// CANCMP Q17: down 1040→1055, robot first enabled at 1190 (Auto). Before Auto, so the
    /// play rule passes and says so; back only at 1170 (20 s before enable) it would count.
    #[test]
    fn reboot_before_auto_does_not_fail_play_rule() {
        let yaml = r#"
name: test
rules:
  - id: reboot_during_match
    title: Reboot during Match
    check: reboot
    expr: "play_reboots == 0 && play_max_gap_s <= 5.0"
"#;
        let ruleset = parse_ruleset(yaml).unwrap();
        let akit = |name: &str, start, end| timeline::TimelineFile {
            name: name.into(),
            kind: "akit".into(),
            start,
            end: Some(end),
            size: 10,
            name_zone_s: None,
            shifted_s: None,
            deploy: None,
        };
        let eval = |second_start: i64| {
            let tl = Timeline {
                clock: 3,
                day: "2026-04-10".into(),
                files: vec![akit("a", 1000, 1040), akit("b", second_start, 1400)],
                reports: vec![],
                deploys: vec![],
            };
            let ctx = TimelineEvalCtx {
                timeline: &tl,
                start: 1000,
                end: 1400,
                match_pieces: 2,
                play_start: Some(1190),
            };
            let log = LogData {
                leftover: 0,
                series: BTreeMap::new(),
            };
            eval_rule(
                &ruleset.rules[0],
                &ruleset,
                &log,
                &[],
                None,
                &[],
                &Names::default(),
                Path::new("dummy.wpilog"),
                Some(&ctx),
                &BaselineStore::default(),
                &mut EvalCache::default(),
            )
        };
        let early = eval(1055);
        assert_eq!(early.verdict, Verdict::Pass, "detail={}", early.detail);
        assert!(
            early.detail.contains("before Auto (15.0s down)"),
            "{}",
            early.detail
        );
        let late = eval(1170);
        assert_eq!(late.verdict, Verdict::Fail, "detail={}", late.detail);
    }

    #[test]
    fn names_resolves_can_id_with_bus() {
        let mut names = Names::default();
        names.devices.push(Device {
            name: "Canivore Motor".into(),
            can: Some(10),
            bus: Some("canivore".into()),
            fields: vec![],
            kind: None,
            pdh: None,
            group: None,
        });
        names.devices.push(Device {
            name: "Rio Motor".into(),
            can: Some(10),
            bus: Some("rio".into()),
            fields: vec![],
            kind: None,
            pdh: None,
            group: None,
        });
        assert_eq!(
            names.can_device(10, "canivore").unwrap().name,
            "Canivore Motor"
        );
        assert_eq!(names.can_device(10, "rio").unwrap().name, "Rio Motor");
        assert!(names.can_device(10, "other").is_none());
        // Ambiguous CAN ID 10 does not guess on "All networks", while unique CAN ID 39 resolves.
        assert!(names.can_device(10, "All networks").is_none());
        names.devices.push(Device {
            name: "Flywheel".into(),
            can: Some(39),
            bus: Some("can_s0".into()),
            fields: vec![],
            kind: None,
            pdh: None,
            group: None,
        });
        assert_eq!(
            names.can_device(39, "All networks").unwrap().name,
            "Flywheel"
        );
    }

    #[test]
    fn load_deploy_reads_rules_and_names_from_deploy_dir() {
        let root = std::env::temp_dir().join("pq-load-deploy");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        assert!(load_deploy(&root).is_err());

        fs::write(
            root.join("rules.yaml"),
            r#"
name: robot
names: names.yaml
rules:
  - id: reboot
    title: Reboot
    check: reboot
"#,
        )
        .unwrap();
        fs::write(
            root.join("names.yaml"),
            r#"
devices:
  - name: Flywheel
    can: 39
    bus: canivore
    fields: [/Shooter/FlywheelTalonConnected]
"#,
        )
        .unwrap();

        let (ruleset, names) = load_deploy(&root).unwrap();
        assert_eq!(ruleset.name, "robot");
        assert_eq!(names.field("/Shooter/FlywheelTalonConnected"), "Flywheel");
        assert_eq!(names.can_device(39, "canivore").unwrap().name, "Flywheel");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn template_default_yaml_parses_and_compiles() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("rules")
            .join("default.yaml");
        let ruleset = load_ruleset(&path).unwrap();
        assert!(ruleset.rules.iter().any(|r| r.id == "reboot_during_match"));
        assert!(ruleset.rules.iter().any(|r| r.id == "source_gaps"));
    }

    #[test]
    fn utility_mode_spans_and_sample_window() {
        let yaml = r#"
name: test
header:
  utility_mode: /DriverStation/OpMode
  utility_modes: [PrematchFull, PrematchQuick]
enabled_field: /DriverStation/Enabled
only_when_enabled: true
rules:
  - id: batt_util
    title: Battery during Utility Mode
    field: /SystemStats/BatteryVoltage
    check: min
    op: gte
    value: 10.0
    window: utility_mode
"#;
        let ruleset = parse_ruleset(yaml).unwrap();
        let mut log = LogData {
            leftover: 0,
            series: BTreeMap::new(),
        };
        log.series.insert(
            "/DriverStation/OpMode".into(),
            Series::Text(vec![
                (0, "DriveTeleop".into()),
                (100, "PrematchFull".into()),
                (200, "None".into()),
                (300, "PrematchQuick".into()),
                (400, "DriveTeleop".into()),
            ]),
        );
        let spans = prematch_spans(&log, &ruleset);
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].mode, "PrematchFull");
        assert_eq!((spans[0].start_us, spans[0].end_us), (100, 200));
        assert_eq!(spans[1].mode, "PrematchQuick");
        assert_eq!((spans[1].start_us, spans[1].end_us), (300, 400));

        // Dip to 7.0V occurs OUTSIDE Utility Mode (during DriveTeleop at ts=50),
        // while inside Utility Mode voltage stays >= 11.5V.
        log.series.insert(
            "/SystemStats/BatteryVoltage".into(),
            Series::Number(vec![(50, 7.0), (110, 11.8), (190, 11.5), (310, 11.9)]),
        );
        let enabled = vec![(0, 500)];
        let util_wins: Vec<(u64, u64)> = spans.iter().map(|s| (s.start_us, s.end_us)).collect();
        let mut cache = EvalCache::default();
        let res = eval_rule(
            &ruleset.rules[0],
            &ruleset,
            &log,
            &enabled,
            None,
            &util_wins,
            &Names::default(),
            Path::new("dummy.wpilog"),
            None,
            &BaselineStore::default(),
            &mut cache,
        );
        // Hold-last at ts=100 carries 7.0 into [100, 200], wait: check what happens if voltage recovers at ts=95!
        assert_eq!(res.verdict, Verdict::Fail);

        // If voltage was healthy at Utility Mode start (ts=95 -> 12.0V), DriveTeleop dip at ts=50 is ignored.
        log.series.insert(
            "/SystemStats/BatteryVoltage".into(),
            Series::Number(vec![(50, 7.0), (95, 12.0), (150, 11.5), (310, 11.9)]),
        );
        let mut cache2 = EvalCache::default();
        let res2 = eval_rule(
            &ruleset.rules[0],
            &ruleset,
            &log,
            &enabled,
            None,
            &util_wins,
            &Names::default(),
            Path::new("dummy.wpilog"),
            None,
            &BaselineStore::default(),
            &mut cache2,
        );
        assert_eq!(res2.verdict, Verdict::Pass, "detail={}", res2.detail);
        assert_eq!(res2.measured.len(), 1);
        assert!((res2.measured[0].1 - 11.5).abs() < 1e-9);
    }

    #[test]
    #[ignore]
    fn bench_1000_rules() {
        let cc_q67 = Path::new(
            r"G:\Shared drives\Popcorn Penguins\RobotLogs\2026-Rebuilt\ChezyChamps\cc_Q67\akit_26-09-20_18-01-20_cc_q67.wpilog",
        );

        let list_entries = |path: &Path| -> Vec<(String, String)> {
            let bytes = fs::read(path).unwrap();
            let extra_len = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
            let mut pos = 12 + extra_len;
            let mut out = Vec::new();
            while pos < bytes.len() {
                match read_record(&bytes, &mut pos) {
                    Ok(Some(rec))
                        if rec.entry_id == 0
                            && rec.payload.first() == Some(&0)
                            && rec.payload.len() >= 13 =>
                    {
                        let mut p = 5;
                        if let (Some(name), Some(ty)) = (
                            read_len_string(&rec.payload, &mut p),
                            read_len_string(&rec.payload, &mut p),
                        ) {
                            out.push((name, ty));
                        }
                    }
                    Ok(Some(_)) => {}
                    _ => break,
                }
            }
            out
        };

        if cc_q67.is_file() {
            let entries = list_entries(cc_q67);
            let num_fields: Vec<&str> = entries
                .iter()
                .filter(|(_, ty)| matches!(ty.as_str(), "double" | "float" | "int64"))
                .map(|(n, _)| n.as_str())
                .collect();
            let bool_fields: Vec<&str> = entries
                .iter()
                .filter(|(_, ty)| ty == "boolean")
                .map(|(n, _)| n.as_str())
                .collect();
            println!(
                "\n=== REAL LOG: cc_Q67 ({:.1} MB, {} numeric fields, {} bool fields) ===",
                fs::metadata(cc_q67).unwrap().len() as f64 / 1_048_576.0,
                num_fields.len(),
                bool_fields.len()
            );

            let mut yaml = String::from(
                "name: bench1000\nheader:\n  event: /DriverStation/EventName\n  match: /DriverStation/MatchNumber\nenabled_field: /DriverStation/Enabled\nonly_when_enabled: true\nrules:\n",
            );
            for i in 0..1000 {
                if i % 4 == 0 && !bool_fields.is_empty() {
                    let f = bool_fields[i % bool_fields.len()];
                    if i % 8 == 0 {
                        yaml.push_str(&format!(
                            "  - id: r{i}\n    title: R{i}\n    field: {f}\n    check: always_true\n    expr: \"bad_s <= 1.0\"\n"
                        ));
                    } else {
                        yaml.push_str(&format!(
                            "  - id: r{i}\n    title: R{i}\n    field: {f}\n    check: always_true\n"
                        ));
                    }
                } else {
                    let f = num_fields[i % num_fields.len()];
                    let check = match i % 4 {
                        1 => "min",
                        2 => "max",
                        3 => "last",
                        _ => "delta",
                    };
                    if i % 2 == 0 {
                        yaml.push_str(&format!(
                            "  - id: r{i}\n    title: R{i}\n    field: {f}\n    check: {check}\n    expr: \"value >= -1e9 && count > 0\"\n"
                        ));
                    } else {
                        yaml.push_str(&format!(
                            "  - id: r{i}\n    title: R{i}\n    field: {f}\n    check: {check}\n    op: gte\n    value: -1000000000\n"
                        ));
                    }
                }
            }

            let t0 = Instant::now();
            let ruleset = parse_ruleset(&yaml).unwrap();
            let parse_ms = t0.elapsed().as_secs_f64() * 1000.0;

            let names = Names::default();
            let t1 = Instant::now();
            let rep = evaluate_log(cc_q67, &ruleset, &names).unwrap();
            let eval_total_ms = t1.elapsed().as_secs_f64() * 1000.0;
            println!(
                "1000 rules (500 CEL + 500 op) on cc_Q67: parse+compile={parse_ms:.1}ms, evaluate_log={eval_total_ms:.1}ms (results={})",
                rep.results.len()
            );

            let mut wanted = HashSet::new();
            wanted.insert("/DriverStation/Enabled".into());
            for r in &ruleset.rules {
                for f in r.field_names() {
                    wanted.insert(f.to_string());
                }
            }
            let t_read = Instant::now();
            let log = read_wpilog(cc_q67, &wanted).unwrap();
            let read_ms = t_read.elapsed().as_secs_f64() * 1000.0;
            let enabled = true_intervals(log.series.get("/DriverStation/Enabled").unwrap());

            let t_eval = Instant::now();
            let mut cache = EvalCache::default();
            let empty_bl = BaselineStore::default();
            for r in &ruleset.rules {
                let _ = eval_rule(
                    r,
                    &ruleset,
                    &log,
                    &enabled,
                    None,
                    &[],
                    &names,
                    cc_q67,
                    None,
                    &empty_bl,
                    &mut cache,
                );
            }
            let rules_only_ms = t_eval.elapsed().as_secs_f64() * 1000.0;
            println!(
                "  breakdown: read_wpilog ({} wanted fields)={read_ms:.1}ms, 1000 rules eval={rules_only_ms:.1}ms (cached num={}, bool={})",
                wanted.len(),
                cache.numeric.len(),
                cache.bools.len()
            );

            let pr_yaml = r#"
name: pr
enabled_field: /DriverStation/Enabled
only_when_enabled: true
rules:
  - id: pr
    title: Motor power path
    check: path_resistance
    op: lte
    value: 0.05
"#;
            let pr_rules = parse_ruleset(pr_yaml).unwrap();
            let t_pr = Instant::now();
            let _ = evaluate_log(cc_q67, &pr_rules, &names).unwrap();
            let pr_ms = t_pr.elapsed().as_secs_f64() * 1000.0;
            println!("  path_resistance on cc_Q67 (converted hoot cached): {pr_ms:.1}ms");
        }

        // Synthetic worst-case: 1000 UNIQUE fields x 2000 samples (2M samples), ALL 1000 UNIQUE CEL exprs.
        let mut log = LogData {
            leftover: 0,
            series: BTreeMap::new(),
        };
        log.series.insert(
            "/DriverStation/Enabled".into(),
            Series::Bool(vec![(0, true), (150_000_000, false)]),
        );

        let mut yaml = String::from(
            "name: synth1000\nenabled_field: /DriverStation/Enabled\nonly_when_enabled: true\nrules:\n",
        );
        for i in 0..1000 {
            let field = format!("/Sub{}/Signal{i}", i / 50);
            let samples: Vec<(u64, f64)> = (0..2000)
                .map(|k| ((k as u64) * 75_000, 12.0 - (k as f64) * 0.001))
                .collect();
            log.series.insert(field.clone(), Series::Number(samples));
            // Unique threshold per rule so CEL compile dedup does not mask worst-case compile time.
            let thresh = 8.0 + (i as f64) * 0.001;
            yaml.push_str(&format!(
                "  - id: s{i}\n    title: S{i}\n    field: {field}\n    check: min\n    expr: \"value >= {thresh:.3} && delta > -5.0\"\n"
            ));
        }

        let t0 = Instant::now();
        let ruleset = parse_ruleset(&yaml).unwrap();
        let parse_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let enabled = vec![(0, 150_000_000)];
        let names = Names::default();
        let dummy = Path::new("dummy.wpilog");

        let empty_bl = BaselineStore::default();
        let t1 = Instant::now();
        let mut cache = EvalCache::default();
        for r in &ruleset.rules {
            let _ = eval_rule(
                r,
                &ruleset,
                &log,
                &enabled,
                None,
                &[],
                &names,
                dummy,
                None,
                &empty_bl,
                &mut cache,
            );
        }
        let eval_cold_ms = t1.elapsed().as_secs_f64() * 1000.0;

        let t2 = Instant::now();
        for r in &ruleset.rules {
            let _ = eval_rule(
                r,
                &ruleset,
                &log,
                &enabled,
                None,
                &[],
                &names,
                dummy,
                None,
                &empty_bl,
                &mut cache,
            );
        }
        let eval_warm_ms = t2.elapsed().as_secs_f64() * 1000.0;

        println!("\n=== SYNTHETIC: 1000 UNIQUE fields x 2000 samples (2M samples), ALL 1000 UNIQUE CEL ===");
        println!(
            "parse+compile={parse_ms:.1}ms, eval_cold={eval_cold_ms:.1}ms, eval_warm_1000_cel={eval_warm_ms:.1}ms"
        );
    }

    #[test]
    fn prematch_spans_skips_unclosed_span_when_log_is_open() {
        let ruleset = parse_ruleset(
            r#"
name: test
rules:
  - id: dummy
    title: Dummy
    field: /X
    check: last
    op: gte
    value: 0
"#,
        )
        .unwrap();
        let mut series = BTreeMap::new();
        series.insert(
            UTILITY_MODE_FIELD.to_string(),
            Series::Text(vec![
                (1_000_000, "SelfTestFeedforward".into()),
                (5_000_000, "".into()),
                (8_000_000, "SelfTestFriction".into()),
                (10_000_000, "SelfTestFriction".into()),
            ]),
        );
        let log = LogData {
            leftover: 0,
            series,
        };
        let open_spans = prematch_spans_opts(&log, &ruleset, false);
        assert_eq!(open_spans.len(), 1);
        assert_eq!(open_spans[0].mode, "SelfTestFeedforward");

        let closed_spans = prematch_spans_opts(&log, &ruleset, true);
        assert_eq!(closed_spans.len(), 2);
        assert_eq!(closed_spans[1].mode, "SelfTestFriction");
    }

    #[test]
    fn prematch_rule_utility_mode_filter_isolates_tests_in_same_log() {
        let ruleset = parse_ruleset(
            r#"
name: test
rules:
  - id: ff_err
    title: FF Error
    field: /FF/Err
    check: last
    op: lte
    value: 0.85
    when: prematch
    utility_mode: SelfTestFeedforward
  - id: fric_r2
    title: Friction R2
    field: /Friction/R2
    check: last
    op: gte
    value: 0.70
    when: prematch
    utility_mode: SelfTestFriction
"#,
        )
        .unwrap();
        assert!(ruleset.rules[0].matches_utility_mode(Some("SelfTestFeedforward"), &[]));
        assert!(!ruleset.rules[0].matches_utility_mode(Some("SelfTestFriction"), &[]));
        assert!(ruleset.rules[1].matches_utility_mode(Some("SelfTestFriction"), &[]));
        assert!(!ruleset.rules[1].matches_utility_mode(Some("SelfTestFeedforward"), &[]));
        assert!(ruleset.rules[1].matches_utility_mode(None, &["SelfTestFriction".into()]));
        assert!(!ruleset.rules[0].matches_utility_mode(None, &["SelfTestFriction".into()]));
    }

    #[test]
    fn builtin_and_default_rules_cover_prematch_postmatch_live_and_versions() {
        let builtin = builtin_ruleset();
        assert!(builtin.using_builtin);
        assert!(builtin.rules.iter().any(|r| r.applies.runs(ReportKind::Prematch)));
        assert!(builtin.rules.iter().any(|r| r.applies.runs(ReportKind::Postmatch)));
        assert!(builtin.has_live_rules());
        assert!(!builtin.uses_builtin_live_fallback());
        for id in [
            "os_image_version",
            "java_version",
            "photon_version",
            "phoenix_firmware",
            "live_never_answered",
            "live_device_dropout",
            "live_brownout",
            "live_can_bus_off",
            "live_comms_disable",
            "live_code_crash",
            "live_reboot",
        ] {
            assert!(
                builtin.rules.iter().any(|r| r.id == id),
                "missing builtin rule {id}"
            );
        }

        let default_yaml = include_str!("../rules/default.yaml");
        let parsed_default = parse_ruleset(default_yaml).expect("rules/default.yaml must parse");
        assert!(!parsed_default.using_builtin);
        assert!(parsed_default.has_live_rules());
    }

    #[test]
    fn unified_when_accepts_scalars_lists_and_live_defaults() {
        let rs = parse_ruleset(
            r#"
name: unified
rules:
  - id: r_pre
    title: Pre
    field: /A
    check: always_true
    when: prematch
  - id: r_live_implicit
    title: Implicit Live
    check: brownout
  - id: r_all
    title: All
    check: versions
    component: os_image
    expect:
      year_of: wpilib
    when: all
  - id: r_list
    title: List
    field: /B
    check: always_true
    when: [prematch, live]
"#,
        )
        .unwrap();
        assert_eq!(rs.rules[0].applies, RuleWhen::PREMATCH);
        assert_eq!(rs.rules[1].applies, RuleWhen::LIVE);
        assert_eq!(rs.rules[2].applies, RuleWhen::ALL);
        assert_eq!(
            rs.rules[3].applies,
            RuleWhen {
                prematch: true,
                postmatch: false,
                live: true
            }
        );
    }

    #[test]
    fn load_deploy_or_builtin_honors_robot_rules_and_falls_back_when_missing() {
        let root = std::env::temp_dir().join(format!(
            "pq-load-deploy-fallback-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let empty_deploy = root.join("empty_deploy");
        let custom_deploy = root.join("custom_deploy");
        fs::create_dir_all(&empty_deploy).unwrap();
        fs::create_dir_all(&custom_deploy).unwrap();
        fs::write(
            empty_deploy.join("names.yaml"),
            "devices:\n  - name: FL Drive\n    can: 11\n    bus: rio\n",
        )
        .unwrap();

        let (rs, names, src) = load_deploy_or_builtin(Some(&empty_deploy)).unwrap();
        assert_eq!(src, RulesSource::BuiltinDefault);
        assert!(rs.using_builtin);
        assert_eq!(names.named_devices().len(), 1);
        assert_eq!(names.named_devices()[0].name, "FL Drive");

        fs::write(
            custom_deploy.join("rules.yaml"),
            "name: Team Custom\nrules:\n  - id: batt\n    title: Batt\n    field: /Batt\n    check: min\n    op: gte\n    value: 10.0\n",
        )
        .unwrap();
        let (rs2, _, src2) = load_deploy_or_builtin(Some(&custom_deploy)).unwrap();
        assert_eq!(src2, RulesSource::Override);
        assert!(!rs2.using_builtin);
        assert_eq!(rs2.name(), "Team Custom");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn evaluate_log_versions_end_to_end_pass_and_fail_strictly() {
        let root = std::env::temp_dir().join(format!("pq-eval-versions-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let build_log = |os: &str, wpilib: &str, java: &str, java_target: &str, pv: &str, plib: &str, fw54: &str| {
            let mut buf = b"WPILOG".to_vec();
            buf.extend_from_slice(&0x0100u16.to_le_bytes());
            push_u32(&mut buf, 0);
            write_start(&mut buf, 1, "/DriverStation/Enabled", "boolean");
            write_start(&mut buf, 2, "/SystemStats/OS/Version", "string");
            write_start(&mut buf, 3, "/PenguinQuality/Versions/wpilib", "string");
            write_start(&mut buf, 4, "/PenguinQuality/Versions/java", "string");
            write_start(&mut buf, 5, "/PenguinQuality/Versions/java_target", "string");
            write_start(&mut buf, 6, "/photonvision/version", "string");
            write_start(&mut buf, 7, "/PenguinQuality/Versions/photonlib", "string");
            write_start(&mut buf, 8, "/PenguinQuality/Versions/phoenix6", "string");
            write_start(&mut buf, 9, "/PenguinQuality/Firmware/TalonFX-1", "string");
            write_start(&mut buf, 10, "/PenguinQuality/Firmware/TalonFX-2", "string");
            write_start(&mut buf, 11, "/PenguinQuality/Firmware/TalonFX-54", "string");
            write_record(&mut buf, 1, 0, &[1]);
            write_record(&mut buf, 2, 0, os.as_bytes());
            write_record(&mut buf, 3, 0, wpilib.as_bytes());
            write_record(&mut buf, 4, 0, java.as_bytes());
            write_record(&mut buf, 5, 0, java_target.as_bytes());
            write_record(&mut buf, 6, 0, pv.as_bytes());
            write_record(&mut buf, 7, 0, plib.as_bytes());
            write_record(&mut buf, 8, 0, b"26.70.0-alpha-2");
            write_record(&mut buf, 9, 0, b"26.70.0.0");
            write_record(&mut buf, 10, 0, b"26.70.0.0");
            write_record(&mut buf, 11, 0, fw54.as_bytes());
            write_record(&mut buf, 1, 2_000_000, &[0]);
            buf
        };

        let rs = builtin_ruleset();
        let names = Names::default();

        // Clean matching robot: all 4 version/firmware checks PASS.
        let good_path = root.join("akit_2026-12-28_12-00-00.wpilog");
        fs::write(
            &good_path,
            build_log(
                "limelightosr-2027.0.0-beta15",
                "2027.0.0-alpha-2",
                "21.0.5",
                "17",
                "v2027.0.0-alpha-2",
                "2027.0.0-alpha-2",
                "26.70.0.0",
            ),
        )
        .unwrap();
        let good = evaluate_log(&good_path, &rs, &names).unwrap();
        assert!(good.using_builtin_rules);
        for id in ["os_image_version", "java_version", "photon_version", "phoenix_firmware"] {
            let res = good.results.iter().find(|r| r.rule_id == id).unwrap();
            assert_eq!(res.verdict, Verdict::Pass, "{id}: {}", res.detail);
        }
        // Live-only rules must not run in offline evaluation.
        assert!(!good.results.iter().any(|r| r.rule_id == "live_brownout"));

        // Mismatched robot: OS year wrong, Java too old, PhotonVision mismatch, swapped spare motor!
        let bad_path = root.join("akit_2026-12-28_12-05-00.wpilog");
        fs::write(
            &bad_path,
            build_log(
                "limelightosr-2026.0.0",
                "2027.0.0-alpha-2",
                "17.0.12",
                "21",
                "v2026.3.1",
                "v2027.0.0-alpha-2",
                "26.3.0.0",
            ),
        )
        .unwrap();
        let bad = evaluate_log(&bad_path, &rs, &names).unwrap();
        assert!(bad.red());
        for id in ["os_image_version", "java_version", "photon_version", "phoenix_firmware"] {
            let res = bad.results.iter().find(|r| r.rule_id == id).unwrap();
            assert_eq!(res.verdict, Verdict::Fail, "{id}: {}", res.detail);
        }
        let fw = bad.results.iter().find(|r| r.rule_id == "phoenix_firmware").unwrap();
        assert!(fw.detail.contains("TalonFX-54"), "{}", fw.detail);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn maybe_write_day_reports_or_builtin_writes_report_without_rules_yaml_and_marks_builtin() {
        let root = std::env::temp_dir().join(format!("pq-day-builtin-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let day = root.join("2026-12-28");
        let empty_deploy = root.join("empty_deploy");
        fs::create_dir_all(&day).unwrap();
        fs::create_dir_all(&empty_deploy).unwrap();

        let mut buf = b"WPILOG".to_vec();
        buf.extend_from_slice(&0x0100u16.to_le_bytes());
        push_u32(&mut buf, 0);
        write_start(&mut buf, 1, "/DriverStation/Enabled", "boolean");
        write_start(&mut buf, 2, "/DriverStation/FMSAttached", "boolean");
        write_start(&mut buf, 3, "/DriverStation/EventName", "string");
        write_start(&mut buf, 4, "/DriverStation/MatchNumber", "string");
        write_record(&mut buf, 2, 0, &[1]);
        write_record(&mut buf, 3, 0, b"test");
        write_record(&mut buf, 4, 0, b"Q1");
        write_record(&mut buf, 1, 100_000, &[1]);
        write_record(&mut buf, 1, 2_000_000, &[0]);
        write_record(&mut buf, 2, 2_500_000, &[0]);
        fs::write(day.join("akit_26-12-28_12-00-00_test_q1.wpilog"), &buf).unwrap();

        let saved = maybe_write_day_reports_or_builtin(&day, Some(&empty_deploy))
            .unwrap()
            .expect("should write postmatch report using built-in defaults");
        assert!(saved.using_builtin_rules);
        assert_eq!(saved.verdict, "green");

        // Reload from disk and verify `using_builtin_rules` persisted in JSON.
        let reloaded = SavedReport::load(&day.join("postmatch-test-Q1.json")).unwrap();
        assert!(reloaded.using_builtin_rules);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn baseline_numeric_rule_missing_pass_then_drift_pass_and_fail() {
        let yaml = r#"
name: test
rules:
  - id: friction_elevator_ks
    title: Elevator Static Voltage
    field: /RealOutputs/SelfTest/Friction/Elevator/StaticVolts
    check: last
    unit: V
    baseline:
      max_pct_increase: 25
    when: prematch
    utility_mode: SelfTestFriction
"#;
        let ruleset = parse_ruleset(yaml).unwrap();
        let names = Names::default();
        let dummy = Path::new("dummy.wpilog");
        let make_log = |volts: f64| {
            let mut series = BTreeMap::new();
            series.insert(
                "/RealOutputs/SelfTest/Friction/Elevator/StaticVolts".into(),
                Series::Number(vec![(100, volts)]),
            );
            LogData {
                leftover: 0,
                series,
            }
        };

        // 1. No accepted baseline yet: records measurement, marks baseline_eligible, stays PASS.
        let empty = BaselineStore::default();
        let first = eval_rule(
            &ruleset.rules[0],
            &ruleset,
            &make_log(0.304),
            &[],
            None,
            &[],
            &names,
            dummy,
            None,
            &empty,
            &mut EvalCache::default(),
        );
        assert_eq!(first.verdict, Verdict::Pass, "detail={}", first.detail);
        assert!(first.detail.contains("no baseline yet"));
        let meta = first.measurement_meta.get("StaticVolts").unwrap();
        assert!(meta.baseline_eligible);
        assert!(meta.baseline.is_none());
        assert_eq!(meta.unit.as_deref(), Some("V"));

        // 2. Accept the first run as baseline (Jan 18 2026 PST, with hardware note).
        let rep = Report {
            log_path: dummy.to_path_buf(),
            log_paths: vec![],
            ruleset_name: "test".into(),
            using_builtin_rules: false,
            event: None,
            match_number: None,
            enabled_s: None,
            leftover: 0,
            hoots: vec![],
            results: vec![first],
            enabled_unix: vec![],
            auto_unix: vec![],
            version_inventory: VersionInventory::default(),
            first_enable_log_s: None,
            deploy: None,
        };
        let saved = SavedReport::from_eval(
            ReportKind::Prematch,
            &rep,
            Some("SelfTestFriction".into()),
        );
        let mut store = BaselineStore::default();
        let jan18 = 1_768_752_000;
        let accepted = store.accept_from_report(&saved, None, Some("new elevator belts"), jan18);
        assert_eq!(accepted, 1);

        // 3. Subsequent run within +25% (+15%) -> PASS with delta recorded.
        let ok_res = eval_rule(
            &ruleset.rules[0],
            &ruleset,
            &make_log(0.35),
            &[],
            None,
            &[],
            &names,
            dummy,
            None,
            &store,
            &mut EvalCache::default(),
        );
        assert_eq!(ok_res.verdict, Verdict::Pass, "detail={}", ok_res.detail);
        let ok_cmp = ok_res
            .measurement_meta
            .get("StaticVolts")
            .unwrap()
            .baseline
            .as_ref()
            .unwrap();
        assert!(ok_cmp.ok);

        // 4. Subsequent run at 0.42 V (+38% vs Jan 18 baseline) -> FAIL with delta in detail.
        let bad_res = eval_rule(
            &ruleset.rules[0],
            &ruleset,
            &make_log(0.42),
            &[],
            None,
            &[],
            &names,
            dummy,
            None,
            &store,
            &mut EvalCache::default(),
        );
        assert_eq!(bad_res.verdict, Verdict::Fail, "detail={}", bad_res.detail);
        assert!(
            bad_res.detail.contains("0.42 V (+38% vs Jan 18 baseline"),
            "unexpected detail: {}",
            bad_res.detail
        );
        let bad_cmp = bad_res
            .measurement_meta
            .get("StaticVolts")
            .unwrap()
            .baseline
            .as_ref()
            .unwrap();
        assert!(!bad_cmp.ok);
    }

    #[test]
    fn baseline_when_missing_fail_blocks_until_accepted() {
        let yaml = r#"
name: test
rules:
  - id: strict_bl
    title: Strict Friction
    field: /Friction/StaticVolts
    check: last
    unit: V
    baseline:
      max_abs_increase: 0.10
      when_missing: fail
"#;
        let ruleset = parse_ruleset(yaml).unwrap();
        let mut series = BTreeMap::new();
        series.insert(
            "/Friction/StaticVolts".into(),
            Series::Number(vec![(100, 0.30)]),
        );
        let log = LogData {
            leftover: 0,
            series,
        };
        let r = eval_rule(
            &ruleset.rules[0],
            &ruleset,
            &log,
            &[],
            None,
            &[],
            &Names::default(),
            Path::new("dummy.wpilog"),
            None,
            &BaselineStore::default(),
            &mut EvalCache::default(),
        );
        assert_eq!(r.verdict, Verdict::Fail);
        assert!(r.detail.contains("no accepted baseline yet"));
    }

    #[test]
    fn friction_rule_combines_absolute_guardrail_and_baseline_drift() {
        let yaml = r#"
name: t
rules:
  - id: friction_endeffector_pq
    title: EndEffector Friction Sweep
    check: friction
    motors:
      - name: EndEffector
        prefix: /EndEffector/
    expr: "i_static_a < 10.0 && ripple_a < 8.0"
    baseline:
      metrics: [i_static_a, ripple_a]
      max_pct_increase: 25
    when: prematch
    utility_mode: SelfTestFriction
    on_missing: skip
"#;
        let ruleset = parse_ruleset(yaml).unwrap();
        let rule = &ruleset.rules[0];
        let log_for = |static_a: f64, wobble: f64| {
            let (vel, cur, volt) = friction_log(static_a, wobble);
            let mut series = BTreeMap::new();
            series.insert("/EndEffector/Velocity".to_string(), Series::Number(vel));
            series.insert("/EndEffector/StatorCurrent".to_string(), Series::Number(cur));
            series.insert(
                "/EndEffector/AppliedVoltage".to_string(),
                Series::Number(volt),
            );
            LogData {
                leftover: 0,
                series,
            }
        };

        // Without baseline: healthy run PASSES, broken run (12A > 10A) still FAILS on guardrail.
        let empty = BaselineStore::default();
        let first = eval_friction(rule, &log_for(2.0, 0.2), &[], &empty);
        assert_eq!(first.verdict, Verdict::Pass, "{}", first.detail);
        let jammed = eval_friction(rule, &log_for(12.0, 0.2), &[], &empty);
        assert_eq!(jammed.verdict, Verdict::Fail, "{}", jammed.detail);

        // Accept first run as baseline.
        let rep = Report {
            log_path: PathBuf::from("dummy.wpilog"),
            log_paths: vec![],
            ruleset_name: "t".into(),
            using_builtin_rules: false,
            event: None,
            match_number: None,
            enabled_s: None,
            leftover: 0,
            hoots: vec![],
            results: vec![first],
            enabled_unix: vec![],
            auto_unix: vec![],
            version_inventory: VersionInventory::default(),
            first_enable_log_s: None,
            deploy: None,
        };
        let saved = SavedReport::from_eval(
            ReportKind::Prematch,
            &rep,
            Some("SelfTestFriction".into()),
        );
        let mut store = BaselineStore::default();
        store.accept_from_report(&saved, None, Some("fresh belts"), 1_768_752_000);

        // +15% static current (2.3 A vs 2.0 A) -> PASS.
        let ok = eval_friction(rule, &log_for(2.3, 0.2), &[], &store);
        assert_eq!(ok.verdict, Verdict::Pass, "{}", ok.detail);
        assert!(ok.detail.contains("vs Jan 18 baseline"));

        // +40% static current (2.8 A vs 2.0 A, still well under absolute 10A guardrail!) -> FAIL.
        let drifted = eval_friction(rule, &log_for(2.8, 0.2), &[], &store);
        assert_eq!(drifted.verdict, Verdict::Fail, "{}", drifted.detail);
        assert!(
            drifted.detail.contains("+40% vs Jan 18 baseline"),
            "detail={}",
            drifted.detail
        );
        assert!(drifted.detail.contains("limit +25%"));
    }

    #[test]
    fn feedforward_rules_work_completely_without_baselines() {
        let yaml = r#"
name: ChillOutRobot
rules:
  - id: ff_elevator_rms_v
    title: Elevator Feedforward RMS Voltage Error
    field: /RealOutputs/SelfTest/Feedforward/Elevator/RmsVoltageErrorV
    check: last
    op: lte
    value: 0.85
    when: prematch
    utility_mode: SelfTestFeedforward
    on_missing: skip
  - id: ff_elevator_vel_ratio
    title: Elevator Reversed-FF Velocity Match
    field: /RealOutputs/SelfTest/Feedforward/Elevator/VelocityMatchRatio
    check: last
    expr: "value >= 0.75 && value <= 1.25"
    when: prematch
    utility_mode: SelfTestFeedforward
    on_missing: skip
"#;
        let ruleset = parse_ruleset(yaml).unwrap();
        let mut series = BTreeMap::new();
        series.insert(
            "/RealOutputs/SelfTest/Feedforward/Elevator/RmsVoltageErrorV".into(),
            Series::Number(vec![(100, 0.35)]),
        );
        series.insert(
            "/RealOutputs/SelfTest/Feedforward/Elevator/VelocityMatchRatio".into(),
            Series::Number(vec![(100, 1.02)]),
        );
        let log = LogData {
            leftover: 0,
            series,
        };
        let names = Names::default();
        let dummy = Path::new("dummy.wpilog");
        let empty = BaselineStore::default();
        let mut results = Vec::new();
        for rule in &ruleset.rules {
            let r = eval_rule(
                rule,
                &ruleset,
                &log,
                &[],
                None,
                &[],
                &names,
                dummy,
                None,
                &empty,
                &mut EvalCache::default(),
            );
            assert_eq!(r.verdict, Verdict::Pass, "rule {} failed: {}", r.rule_id, r.detail);
            assert!(
                r.measurement_meta.values().all(|m| !m.baseline_eligible),
                "feedforward rule {} must not be baseline_eligible",
                r.rule_id
            );
            results.push(r);
        }

        let rep = Report {
            log_path: dummy.to_path_buf(),
            log_paths: vec![],
            ruleset_name: "ChillOutRobot".into(),
            using_builtin_rules: false,
            event: None,
            match_number: None,
            enabled_s: None,
            leftover: 0,
            hoots: vec![],
            results,
            enabled_unix: vec![],
            auto_unix: vec![],
            version_inventory: VersionInventory::default(),
            first_enable_log_s: None,
            deploy: None,
        };
        let saved = SavedReport::from_eval(
            ReportKind::Prematch,
            &rep,
            Some("SelfTestFeedforward".into()),
        );
        assert_eq!(saved.verdict, "green");
        assert!(saved.measurements.iter().all(|m| !m.baseline_eligible));
        let mut store = BaselineStore::default();
        assert_eq!(
            store.accept_from_report(&saved, None, Some("should ignore"), 1_768_752_000),
            0
        );
        assert!(store.is_empty());
    }

    #[test]
    fn baseline_cel_variables_and_invalid_spec_rejected() {
        let bad_yaml = r#"
name: test
rules:
  - id: neg
    title: Neg
    field: /A
    check: last
    baseline:
      max_pct_increase: -5
"#;
        assert!(parse_ruleset(bad_yaml).is_err());

        let cel_yaml = r#"
name: test
rules:
  - id: cel_bl
    title: CEL Baseline
    field: /Mech/StaticVolts
    check: last
    unit: V
    expr: "!has_baseline || (baseline_delta <= 0.05 || baseline_pct <= 20.0)"
    baseline: {}
"#;
        let ruleset = parse_ruleset(cel_yaml).unwrap();
        let mut series = BTreeMap::new();
        series.insert("/Mech/StaticVolts".into(), Series::Number(vec![(10, 0.30)]));
        let log = LogData {
            leftover: 0,
            series,
        };
        let r_no_bl = eval_rule(
            &ruleset.rules[0],
            &ruleset,
            &log,
            &[],
            None,
            &[],
            &Names::default(),
            Path::new("dummy.wpilog"),
            None,
            &BaselineStore::default(),
            &mut EvalCache::default(),
        );
        assert_eq!(r_no_bl.verdict, Verdict::Pass);

        let mut store = BaselineStore::default();
        let mut vals = BTreeMap::new();
        vals.insert("StaticVolts".into(), 0.20);
        store.accept_rule("cel_bl", None, None, vals, None, 1_768_752_000);
        // 0.30 vs 0.20 => delta=0.10 (>0.05) and pct=+50% (>20%) => FAIL
        let r_fail = eval_rule(
            &ruleset.rules[0],
            &ruleset,
            &log,
            &[],
            None,
            &[],
            &Names::default(),
            Path::new("dummy.wpilog"),
            None,
            &store,
            &mut EvalCache::default(),
        );
        assert_eq!(r_fail.verdict, Verdict::Fail);
    }

    #[test]
    fn report_attaches_deploy_metadata_and_archived_diff_without_affecting_verdict() {
        let root = std::env::temp_dir().join("pq-report-deploy-enrich");
        let _ = fs::remove_dir_all(&root);
        let day = root.join("2026-04-10");
        let deploy_dir = root.join("deploy");
        fs::create_dir_all(&day).unwrap();
        fs::create_dir_all(&deploy_dir).unwrap();

        fs::write(
            deploy_dir.join("rules.yaml"),
            r#"
name: test
enabled_field: /DriverStation/Enabled
rules:
  - id: batt
    title: Battery Voltage
    field: /SystemStats/BatteryVoltage
    check: min
    op: gte
    value: 9.0
    when: prematch
"#,
        )
        .unwrap();

        let deployed_unix = timeline::parse_stamp("akit_2026-04-10_14-30-00.wpilog").unwrap();
        fs::write(
            deploy_dir.join(crate::deploy::DEPLOY_META_FILE),
            serde_json::json!({
                "schema": 1,
                "deploy_id": "2026-04-10-a1b2c3d-dirty",
                "git_sha": "a1b2c3d4e5f67890",
                "git_branch": "feat/shooter",
                "git_dirty": true,
                "deployed_at_unix": deployed_unix,
                "commit_subject": "Tune shooter"
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            deploy_dir.join(crate::deploy::DEPLOY_DIFF_FILE),
            "diff --git a/Shooter.java b/Shooter.java\n-1\n+2\n",
        )
        .unwrap();
        crate::deploy::archive_from_deploy_dir(&deploy_dir, &root).unwrap();

        // Build a tiny passing prematch wpilog with /RealMetadata/*
        let mut bytes = b"WPILOG".to_vec();
        bytes.extend_from_slice(&0x0100u16.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        let enc = |id: u32, ts: u64, payload: &[u8]| {
            let mut r = vec![0x3F];
            r.extend_from_slice(&id.to_le_bytes());
            r.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            r.extend_from_slice(&(ts as u32).to_le_bytes());
            r.extend_from_slice(payload);
            r
        };
        let start = |id: u32, name: &str, ty: &str| {
            let mut p = vec![0u8];
            p.extend_from_slice(&id.to_le_bytes());
            for s in [name, ty, ""] {
                p.extend_from_slice(&(s.len() as u32).to_le_bytes());
                p.extend_from_slice(s.as_bytes());
            }
            enc(0, 0, &p)
        };
        bytes.extend(start(1, "/DriverStation/Enabled", "boolean"));
        bytes.extend(start(2, UTILITY_MODE_FIELD, "string"));
        bytes.extend(start(3, "/SystemStats/BatteryVoltage", "double"));
        bytes.extend(start(4, GIT_SHA_FIELD, "string"));
        bytes.extend(start(5, GIT_BRANCH_FIELD, "string"));
        bytes.extend(start(6, GIT_DIRTY_FIELD, "string"));

        bytes.extend(enc(4, 100_000, b"a1b2c3d4e5f67890"));
        bytes.extend(enc(5, 100_000, b"feat/shooter"));
        bytes.extend(enc(6, 100_000, b"Uncommitted changes"));
        bytes.extend(enc(2, 1_000_000, b"SelfTest"));
        bytes.extend(enc(1, 1_000_000, &[1]));
        bytes.extend(enc(3, 1_500_000, &12.4f64.to_le_bytes()));
        bytes.extend(enc(1, 3_000_000, &[0]));
        bytes.extend(enc(2, 3_000_000, b""));

        fs::write(day.join("akit_2026-04-10_14-35-00.wpilog"), &bytes).unwrap();

        let saved = maybe_write_day_reports(&day, &deploy_dir)
            .unwrap()
            .expect("prematch report written");
        // Dirty working tree MUST NOT affect PASS/FAIL verdict.
        assert_eq!(saved.verdict, "green");
        let info = saved.deploy.as_ref().expect("deploy attached to report");
        assert_eq!(info.deploy_id.as_deref(), Some("2026-04-10-a1b2c3d-dirty"));
        assert_eq!(info.git_dirty, Some(true));
        assert!(info.diff_file.is_some());
        assert!(day.join(info.diff_file.as_ref().unwrap()).is_file());

        let entries = scan_day(&day);
        assert_eq!(entries.len(), 1);
        assert_eq!(
            crate::deploy::session_deploy_info(&entries[0])
                .and_then(|d| d.commit_subject.as_deref()),
            Some("Tune shooter")
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn practice_match_default_and_custom_mode_configuration() {
        let default_rs = parse_ruleset(
            r#"
name: test
rules:
  - id: ok
    title: Ok
    field: /X
    check: always_true
"#,
        )
        .unwrap();
        assert!(default_rs.is_practice_match_mode("PracticeMatch"));
        assert!(default_rs.is_practice_match_mode("practicematch"));
        assert!(!default_rs.is_practice_match_mode("PitCheck"));
        assert!(!default_rs.is_practice_match_mode(""));
        assert!(!default_rs.is_practice_match_mode("none"));

        let custom_rs = parse_ruleset(
            r#"
name: test
header:
  utility_modes: [PrematchFull]
  practice_match_mode: ShopMatch
rules:
  - id: ok
    title: Ok
    field: /X
    check: always_true
"#,
        )
        .unwrap();
        assert!(custom_rs.is_practice_match_mode("ShopMatch"));
        assert!(custom_rs.is_practice_match_mode("shopmatch"));
        assert!(!custom_rs.is_practice_match_mode("PracticeMatch"));
        assert!(!custom_rs.is_practice_match_mode("PrematchFull"));

        let multi_rs = parse_ruleset(
            r#"
name: test
header:
  practice_match_modes: [ShopMatch, Scrimmage]
rules:
  - id: ok
    title: Ok
    field: /X
    check: always_true
"#,
        )
        .unwrap();
        assert!(multi_rs.is_practice_match_mode("ShopMatch"));
        assert!(multi_rs.is_practice_match_mode("Scrimmage"));
        assert!(!multi_rs.is_practice_match_mode("PracticeMatch"));

        let disabled_rs = parse_ruleset(
            r#"
name: test
header:
  practice_match_mode: none
rules:
  - id: ok
    title: Ok
    field: /X
    check: always_true
"#,
        )
        .unwrap();
        assert!(!disabled_rs.is_practice_match_mode("PracticeMatch"));
        assert!(disabled_rs.practice_match_modes().is_empty());
    }

    #[test]
    fn practice_match_runs_postmatch_rules_not_prematch_and_does_not_double_write() {
        let root = std::env::temp_dir().join(format!(
            "pq-practice-match-day-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let deploy = root.join("deploy");
        let day = root.join("2026-12-28");
        fs::create_dir_all(&deploy).unwrap();
        fs::create_dir_all(&day).unwrap();
        fs::write(
            deploy.join("rules.yaml"),
            r#"
name: 6238
version: 1
header:
  event: /DriverStation/EventName
  match: /DriverStation/MatchNumber
enabled_field: /DriverStation/Enabled
only_when_enabled: true
rules:
  - id: reboot_during_match
    title: Reboot during Match
    check: reboot
    expr: "play_reboots == 0 && play_max_gap_s <= 5.0"
    when: postmatch
  - id: comms_disable
    title: Communication Disabled
    field: /SystemStats/CommsDisableCount
    check: last
    op: eq
    value: 0
    when: postmatch
  - id: cameras
    title: Cameras Connected
    fields: [/Vision/Camera0/Connected]
    check: always_true
  - id: prematch_only_fail
    title: Prematch Only Rule
    field: /Prematch/OnlySignal
    check: always_true
    when: prematch
"#,
        )
        .unwrap();
        let rs = load_ruleset(&deploy.join("rules.yaml")).unwrap();

        // First healthy Practice Match (note: /Prematch/OnlySignal is absent, so if Prematch
        // rules mistakenly ran it would fail or write a prematch JSON).
        crate::matchsim::synth::write_practice_match_log(
            &day,
            &rs,
            "PracticeMatch",
            1_798_480_800,
            3,
            5,
            true,
        )
        .unwrap();

        let saved = maybe_write_day_reports(&day, &deploy)
            .unwrap()
            .expect("Postmatch report written for PracticeMatch");
        assert_eq!(saved.kind, "postmatch");
        assert_eq!(saved.verdict, "green", "failures={:?}", saved.failures);
        assert!(saved.is_practice_match());
        assert_eq!(saved.utility_mode.as_deref(), Some("PracticeMatch"));
        assert_eq!(saved.event, None);
        let label = saved.match_number.as_deref().expect("Practice Match label");
        assert!(
            label.starts_with("Practice Match #1"),
            "unexpected label: {label}"
        );
        assert_ne!(label, "0");
        assert_ne!(label, "Q0");
        assert!(day.join("postmatch-PracticeMatch.json").is_file());
        // Must NOT double-write a Prematch report for the Practice Match span.
        let report_files: Vec<String> = fs::read_dir(&day)
            .unwrap()
            .flatten()
            .filter_map(|e| e.file_name().to_str().map(str::to_string))
            .filter(|n| n.ends_with(".json") && n != timeline::TIMELINE_FILE)
            .collect();
        assert_eq!(report_files, vec!["postmatch-PracticeMatch.json"]);

        // Second failing Practice Match in the same Day gets sequence #2 and verdict "red".
        crate::matchsim::synth::write_practice_match_log(
            &day,
            &rs,
            "PracticeMatch",
            1_798_481_200,
            3,
            5,
            false,
        )
        .unwrap();
        let saved2 = maybe_write_day_reports(&day, &deploy)
            .unwrap()
            .expect("Second PracticeMatch Postmatch report");
        assert_eq!(saved2.kind, "postmatch");
        assert_eq!(saved2.verdict, "red");
        assert!(saved2
            .match_number
            .as_deref()
            .is_some_and(|s| s.starts_with("Practice Match #2")));
        assert!(day.join("postmatch-PracticeMatch-2.json").is_file());

        // scan_day returns both as Postmatch entries (newest first) and zero Prematch entries.
        let entries = scan_day(&day);
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|e| e.postmatch.is_some() && e.prematch.is_none()));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn practice_match_custom_mode_and_prematch_stay_isolated_and_honor_open_wpilog() {
        let root = std::env::temp_dir().join(format!(
            "pq-practice-custom-open-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let deploy = root.join("deploy");
        let day = root.join("2026-12-28");
        fs::create_dir_all(&deploy).unwrap();
        fs::create_dir_all(&day).unwrap();
        fs::write(
            deploy.join("rules.yaml"),
            r#"
name: 6238
version: 1
header:
  event: /DriverStation/EventName
  match: /DriverStation/MatchNumber
  practice_match_mode: ShopPractice
enabled_field: /DriverStation/Enabled
only_when_enabled: true
rules:
  - id: cameras
    title: Cameras Connected
    fields: [/Vision/Camera0/Connected]
    check: always_true
  - id: comms_disable
    title: Comms
    field: /SystemStats/CommsDisableCount
    check: last
    op: eq
    value: 0
    when: postmatch
"#,
        )
        .unwrap();
        let rs = load_ruleset(&deploy.join("rules.yaml")).unwrap();

        // Write a Prematch PitCheck log and a custom ShopPractice log in the same Day.
        crate::matchsim::synth::write_prematch_log(&day, &rs, "PitCheck", 1_798_480_000, 4, true)
            .unwrap();
        let practice_path = crate::matchsim::synth::write_practice_match_log(
            &day,
            &rs,
            "ShopPractice",
            1_798_480_400,
            2,
            4,
            true,
        )
        .unwrap();

        // Check open_wpilogs guard on unclosed Practice Match spans at the span helper level.
        let mut series = BTreeMap::new();
        series.insert(
            UTILITY_MODE_FIELD.to_string(),
            Series::Text(vec![
                (1_000_000, "PitCheck".into()),
                (3_000_000, "".into()),
                (5_000_000, "ShopPractice".into()),
                (9_000_000, "ShopPractice".into()),
            ]),
        );
        let log = LogData {
            leftover: 0,
            series,
        };
        assert_eq!(prematch_spans_opts(&log, &rs, false).len(), 1);
        assert_eq!(prematch_spans_opts(&log, &rs, false)[0].mode, "PitCheck");
        assert!(practice_match_spans_opts(&log, &rs, false).is_empty());
        assert_eq!(practice_match_spans_opts(&log, &rs, true).len(), 1);
        assert_eq!(
            practice_match_spans_opts(&log, &rs, true)[0].mode,
            "ShopPractice"
        );

        // Full Day evaluation writes exactly one Prematch (PitCheck) and one Postmatch (ShopPractice).
        let _ = maybe_write_day_reports(&day, &deploy).unwrap();
        assert!(day.join("prematch-PitCheck.json").is_file());
        assert!(day.join("postmatch-ShopPractice.json").is_file());
        assert!(!day.join("prematch-ShopPractice.json").exists());
        assert!(!day.join("postmatch-PitCheck.json").exists());

        // log_spans marks ShopPractice as practice_match = true.
        let spans = log_spans(&practice_path, &rs).unwrap();
        assert_eq!(spans.len(), 1);
        assert!(spans[0].practice_match);
        assert_eq!(spans[0].utility_mode.as_deref(), Some("ShopPractice"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn practice_match_runs_wiring_and_can_ids_checks() {
        let root = std::env::temp_dir().join(format!(
            "pq-practice-wiring-can-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let deploy = root.join("deploy");
        let day = root.join("2026-12-28");
        fs::create_dir_all(&deploy).unwrap();
        fs::create_dir_all(&day).unwrap();
        fs::write(
            deploy.join("rules.yaml"),
            r#"
name: 6238
version: 1
header:
  event: /DriverStation/EventName
  match: /DriverStation/MatchNumber
enabled_field: /DriverStation/Enabled
only_when_enabled: true
rules:
  - id: wiring
    title: CAN wiring
    check: wiring
  - id: can_ids
    title: CAN device IDs and buses
    check: can_ids
    when: postmatch
"#,
        )
        .unwrap();
        fs::write(
            deploy.join("names.yaml"),
            r#"
devices:
  - name: FL Drive
    can: 1
    bus: canivore
buses:
  - name: canivore
    kind: canivore
    chain:
      - FL Drive
"#,
        )
        .unwrap();
        let rs = load_ruleset(&deploy.join("rules.yaml")).unwrap();
        crate::matchsim::synth::write_practice_match_log(
            &day,
            &rs,
            "PracticeMatch",
            1_798_482_000,
            2,
            4,
            true,
        )
        .unwrap();

        let saved = maybe_write_day_reports(&day, &deploy)
            .unwrap()
            .expect("PracticeMatch report written");
        assert_eq!(saved.kind, "postmatch");
        // Without a .hoot file, both wiring and can_ids ran and reported the missing hoot log
        // (proving both Postmatch CAN & Wiring checks execute on Practice Match spans).
        let ids: Vec<&str> = saved
            .failures
            .iter()
            .filter_map(|f| f.rule_id.as_deref())
            .collect();
        assert!(ids.contains(&"wiring"), "failures={:?}", saved.failures);
        assert!(ids.contains(&"can_ids"), "failures={:?}", saved.failures);

        let _ = fs::remove_dir_all(&root);
    }

    /// Regression for CANCMP Q17: a pre-Auto reboot leaves an earlier FMS-attached log where
    /// `/DriverStation/Enabled` stayed false the entire time. That disabled piece must not drag
    /// match clock 0:00 back before Auto or fabricate a fake `auto_s`, and `comms_disable` must
    /// still fire with accurate match-relative timing even when `Enabled` drops before the counter
    /// increments.
    #[test]
    fn pre_auto_disabled_piece_does_not_skew_match_clock_or_hide_comms_disable() {
        let root = std::env::temp_dir().join(format!(
            "pq-q17-clock-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let day = root.join("2026-04-10");
        fs::create_dir_all(&day).unwrap();

        let write_log = |name: &str,
                         epoch_s: i64,
                         recs: Vec<(&str, &str, u64, Vec<u8>)>| {
            let mut b = Vec::new();
            b.extend_from_slice(b"WPILOG");
            b.extend_from_slice(&0x0100u16.to_le_bytes());
            b.extend_from_slice(&0u32.to_le_bytes());
            let mut ids: std::collections::HashMap<&str, u32> = Default::default();
            let mut next_id = 1u32;
            let push_rec = |buf: &mut Vec<u8>, id: u32, ts: u64, data: &[u8]| {
                buf.push(0x03 | (0x03 << 2) | (0x07 << 4));
                buf.extend_from_slice(&id.to_le_bytes());
                buf.extend_from_slice(&(data.len() as u32).to_le_bytes());
                buf.extend_from_slice(&ts.to_le_bytes());
                buf.extend_from_slice(data);
            };
            let ensure = |buf: &mut Vec<u8>,
                          ids: &mut std::collections::HashMap<&'static str, u32>,
                          next_id: &mut u32,
                          field: &'static str,
                          typ: &str|
             -> u32 {
                if let Some(&id) = ids.get(field) {
                    return id;
                }
                let id = *next_id;
                *next_id += 1;
                let mut payload = vec![0u8];
                payload.extend_from_slice(&id.to_le_bytes());
                payload.extend_from_slice(&(field.len() as u32).to_le_bytes());
                payload.extend_from_slice(field.as_bytes());
                payload.extend_from_slice(&(typ.len() as u32).to_le_bytes());
                payload.extend_from_slice(typ.as_bytes());
                payload.extend_from_slice(&0u32.to_le_bytes());
                push_rec(buf, 0, 0, &payload);
                ids.insert(field, id);
                id
            };
            let valid_id = ensure(&mut b, &mut ids, &mut next_id, "/SystemStats/SystemTimeValid", "boolean");
            let epoch_id = ensure(&mut b, &mut ids, &mut next_id, "/SystemStats/EpochTimeMicros", "int64");
            push_rec(&mut b, valid_id, 1_000_000, &[1]);
            // Startup sample (skipped by wpilog_times), then real anchor at 2s.
            push_rec(&mut b, epoch_id, 1_000_000, &((epoch_s + 1) * 1_000_000).to_le_bytes());
            push_rec(&mut b, epoch_id, 2_000_000, &((epoch_s + 2) * 1_000_000).to_le_bytes());
            for (field, typ, ts, payload) in recs {
                let id = if let Some(&id) = ids.get(field) {
                    id
                } else {
                    let id = next_id;
                    next_id += 1;
                    let mut ctrl = vec![0u8];
                    ctrl.extend_from_slice(&id.to_le_bytes());
                    ctrl.extend_from_slice(&(field.len() as u32).to_le_bytes());
                    ctrl.extend_from_slice(field.as_bytes());
                    ctrl.extend_from_slice(&(typ.len() as u32).to_le_bytes());
                    ctrl.extend_from_slice(typ.as_bytes());
                    ctrl.extend_from_slice(&0u32.to_le_bytes());
                    push_rec(&mut b, 0, 0, &ctrl);
                    ids.insert(Box::leak(field.to_string().into_boxed_str()), id);
                    id
                };
                push_rec(&mut b, id, ts, &payload);
            }
            fs::write(day.join(name), b).unwrap();
        };

        // Piece 1: FMS attached for Q17, Autonomous=true while DISABLED, then reboots before Auto.
        let t0 = 1_775_858_216i64;
        write_log(
            "akit_26-04-10_21-58-05_cancmp_q17.wpilog",
            t0,
            vec![
                ("/DriverStation/EventName", "string", 66_000_000, b"CANCMP".to_vec()),
                ("/DriverStation/MatchNumber", "int64", 66_000_000, 17i64.to_le_bytes().to_vec()),
                ("/DriverStation/FMSAttached", "boolean", 65_000_000, vec![1]),
                ("/DriverStation/Autonomous", "boolean", 65_000_000, vec![1]),
                ("/DriverStation/Enabled", "boolean", 65_000_000, vec![0]),
                ("/SystemStats/CommsDisableCount", "int64", 65_000_000, 0i64.to_le_bytes().to_vec()),
                ("/DriverStation/FMSAttached", "boolean", 81_000_000, vec![0]),
                ("/DriverStation/Autonomous", "boolean", 81_000_000, vec![0]),
                ("/DriverStation/FMSAttached", "boolean", 91_000_000, vec![1]),
                ("/DriverStation/Autonomous", "boolean", 91_000_000, vec![1]),
                ("/DriverStation/Enabled", "boolean", 206_000_000, vec![0]),
            ],
        );

        // Piece 2: reboots 6s later; Auto enables at 126s (drops at 132s), Teleop 151s..291s,
        // and CommsDisableCount rises 0 -> 1 at 178s (52s after Auto start).
        let t1 = t0 + 210;
        write_log(
            "akit_26-04-10_22-00-43_cancmp_q17.wpilog",
            t1,
            vec![
                ("/DriverStation/EventName", "string", 2_000_000, b"CANCMP".to_vec()),
                ("/DriverStation/MatchNumber", "int64", 2_000_000, 17i64.to_le_bytes().to_vec()),
                ("/DriverStation/FMSAttached", "boolean", 2_000_000, vec![1]),
                ("/DriverStation/Autonomous", "boolean", 2_000_000, vec![1]),
                ("/DriverStation/Enabled", "boolean", 2_000_000, vec![0]),
                ("/SystemStats/CommsDisableCount", "int64", 2_000_000, 0i64.to_le_bytes().to_vec()),
                ("/DriverStation/Enabled", "boolean", 126_000_000, vec![1]),
                ("/DriverStation/Enabled", "boolean", 132_000_000, vec![0]),
                ("/DriverStation/Autonomous", "boolean", 151_000_000, vec![0]),
                ("/DriverStation/Enabled", "boolean", 151_000_000, vec![1]),
                ("/SystemStats/CommsDisableCount", "int64", 178_000_000, 1i64.to_le_bytes().to_vec()),
                ("/DriverStation/Enabled", "boolean", 291_000_000, vec![0]),
                ("/DriverStation/FMSAttached", "boolean", 297_000_000, vec![0]),
            ],
        );

        let empty_deploy = root.join("empty-deploy");
        fs::create_dir_all(&empty_deploy).unwrap();
        let saved = maybe_write_day_reports_or_builtin(&day, Some(&empty_deploy))
            .unwrap()
            .expect("Q17 report written");
        assert_eq!(saved.verdict, "red");
        let clock = saved.clock.expect("match clock present");
        assert!(
            (clock.length_s - 165.0).abs() < 2.0,
            "expected ~165s real match clock, got {:.1}s",
            clock.length_s
        );
        assert!(
            clock.auto_s.is_some_and(|a| (a - 25.0).abs() < 2.0),
            "expected ~25s auto-to-teleop boundary, got {:?}",
            clock.auto_s
        );
        assert!(
            clock.start_log_s.is_some_and(|s| (s - 126.0).abs() < 1.0),
            "expected start_log_s from piece 2 (~126s), got {:?}",
            clock.start_log_s
        );
        assert_eq!(
            saved.log_files.first().map(String::as_str),
            Some("akit_26-04-10_22-00-43_cancmp_q17.wpilog"),
            "primary log_file should be piece 2 where Auto/Teleop ran"
        );
        let comms = saved
            .failures
            .iter()
            .find(|f| f.rule_id.as_deref() == Some("comms_disable"))
            .expect("comms_disable must fail");
        assert!(
            comms.when.iter().any(|w| (w[0] - 52.0).abs() < 2.0),
            "comms_disable should sit at ~52s (not 323s!), got {:?}",
            comms.when
        );
        assert!(
            !saved
                .failures
                .iter()
                .any(|f| f.rule_id.as_deref() == Some("reboot_during_match")),
            "pre-Auto reboot 2 min before Auto must still pass"
        );

        let _ = fs::remove_dir_all(&root);
    }
}
