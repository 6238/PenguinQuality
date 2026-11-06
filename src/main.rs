//! Penguin Quality — post-match report card (console prototype).
//!
//! Single-file executable: load a YAML ruleset, scan an AdvantageKit WPILOG,
//! print actionable pass/fail/warn lines. GUI comes later; keep the ruleset
//! and evaluation engine independent of how results are shown.

use serde::Deserialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::error::Error;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::SystemTime;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

fn main() -> ExitCode {
    enable_ansi();
    match run() {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::from(2)
        }
    }
}

mod sync;

fn run() -> Result<ExitCode> {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("sync") {
        return sync::run(&args[1..]);
    }
    let (path, rules_path) = parse_args(&args)?;
    let ruleset = load_ruleset(&rules_path)?;
    let names = load_names(&rules_path, &ruleset)?;
    let logs = discover_wpilogs(&path)?;
    if logs.is_empty() {
        return Err(format!("no .wpilog files under {}", path.display()).into());
    }

    let mut any_fail = false;
    for (i, log) in logs.iter().enumerate() {
        if i > 0 {
            println!();
        }
        let report = evaluate_log(log, &ruleset, &names)?;
        print_report(&report);
        if report.results.iter().any(|r| r.verdict == Verdict::Fail) {
            any_fail = true;
        }
    }
    Ok(if any_fail {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    })
}

fn parse_args(args: &[String]) -> Result<(PathBuf, PathBuf)> {
    let mut path: Option<PathBuf> = None;
    let mut rules = default_rules_path();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "report" => {}
            "--rules" => {
                i += 1;
                rules = PathBuf::from(args.get(i).ok_or("--rules needs a path")?);
            }
            "-h" | "--help" => {
                print_usage();
                std::process::exit(0);
            }
            flag if flag.starts_with('-') => {
                return Err(format!("unknown flag {flag}").into());
            }
            other => {
                if path.is_some() {
                    return Err("expected a single match path".into());
                }
                path = Some(clean_user_path(other));
            }
        }
        i += 1;
    }
    let path = path.ok_or_else(|| {
        print_usage();
        "missing path to a .wpilog or match folder"
    })?;
    Ok((path, rules))
}

/// PowerShell turns `"C:\foo\"` into `C:\foo"` (the `\"` escapes the quote).
fn clean_user_path(raw: &str) -> PathBuf {
    let mut s = raw.trim().to_string();
    while s.ends_with('"') {
        s.pop();
    }
    while s.ends_with('\\') || s.ends_with('/') {
        s.pop();
    }
    PathBuf::from(s)
}

fn print_usage() {
    eprintln!(
        "Penguin Quality\n\n\
         usage:\n\
         penguin-quality sync [--robot HOST] [--from DIR] [--ds DIR] [--out DIR] [--cloud DIR] [--no-cloud] [--once] [--dry-run]\n\
         penguin-quality [report] <wpilog-or-folder> [--rules rules/default.yaml]\n\n\
         sync pulls Log Files into Session folders. report evaluates a Session or .wpilog."
    );
}

fn default_rules_path() -> PathBuf {
    let exe_side = env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("rules").join("default.yaml")));
    if let Some(p) = exe_side {
        if p.exists() {
            return p;
        }
    }
    PathBuf::from("rules/default.yaml")
}

fn load_ruleset(path: &Path) -> Result<Ruleset> {
    let text = fs::read_to_string(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    let ruleset: Ruleset =
        serde_yaml::from_str(&text).map_err(|e| format!("parsing {}: {e}", path.display()))?;
    if ruleset.rules.is_empty() {
        return Err("ruleset has no rules".into());
    }
    Ok(ruleset)
}

#[derive(Debug, Default)]
struct Names {
    by_field: HashMap<String, String>,
    devices: Vec<Device>,
}

impl Names {
    fn field(&self, key: &str) -> String {
        self.by_field
            .get(key)
            .cloned()
            .unwrap_or_else(|| fallback_name(key))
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
}

#[derive(Debug, Clone, Deserialize)]
struct Device {
    name: String,
    can: Option<u32>,
    #[allow(dead_code)]
    bus: Option<String>,
    #[serde(default)]
    fields: Vec<String>,
}

fn load_names(rules_path: &Path, ruleset: &Ruleset) -> Result<Names> {
    let Some(rel) = &ruleset.names else {
        return Ok(Names::default());
    };
    let path = rules_path
        .parent()
        .unwrap_or(Path::new("."))
        .join(rel);
    let text = fs::read_to_string(&path)
        .map_err(|e| format!("reading {}: {e}", path.display()))?;
    let file: NamesFile =
        serde_yaml::from_str(&text).map_err(|e| format!("parsing {}: {e}", path.display()))?;
    let mut names = Names::default();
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

fn discover_wpilogs(path: &Path) -> Result<Vec<PathBuf>> {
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

#[derive(Debug, Deserialize)]
struct Ruleset {
    name: String,
    #[serde(default)]
    names: Option<String>,
    #[serde(default)]
    header: HeaderFields,
    enabled_field: Option<String>,
    #[serde(default)]
    only_when_enabled: bool,
    rules: Vec<Rule>,
}

#[derive(Debug, Default, Deserialize)]
struct HeaderFields {
    event: Option<String>,
    match_number: Option<String>,
    #[serde(rename = "match")]
    match_alias: Option<String>,
}

impl HeaderFields {
    fn match_field(&self) -> Option<&str> {
        self.match_number.as_deref().or(self.match_alias.as_deref())
    }
}

#[derive(Debug, Deserialize)]
struct Rule {
    id: String,
    title: String,
    severity: Severity,
    field: Option<String>,
    #[serde(default)]
    fields: Vec<String>,
    check: CheckKind,
    op: Option<Op>,
    value: Option<f64>,
    when_enabled: Option<bool>,
    #[serde(default)]
    on_missing: OnMissing,
    note: Option<String>,
    min_amps: Option<f64>,
    min_drop_volts: Option<f64>,
    max_current_cv: Option<f64>,
    window_ms: Option<u64>,
}

impl Rule {
    fn field_names(&self) -> Vec<&str> {
        let mut names = Vec::new();
        if let Some(f) = self.field.as_deref() {
            names.push(f);
        }
        for f in &self.fields {
            names.push(f.as_str());
        }
        names
    }

    fn scoped(&self, ruleset: &Ruleset) -> bool {
        self.when_enabled.unwrap_or(ruleset.only_when_enabled)
    }
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Severity {
    Fail,
    Warn,
    Info,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum CheckKind {
    Min,
    Max,
    Last,
    Delta,
    NeverTrue,
    AlwaysTrue,
    PathResistance,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Op {
    Gte,
    Lte,
    Gt,
    Lt,
    Eq,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
enum OnMissing {
    #[default]
    Skip,
    Fail,
}

// --- wpilog ----------------------------------------------------------------

#[derive(Debug, Clone)]
struct Sample {
    ts: u64,
    value: Value,
}

#[derive(Debug, Clone, PartialEq)]
enum Value {
    Bool(bool),
    Number(f64),
    Text(String),
}

impl Value {
    fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            Value::Number(n) => Some(*n != 0.0),
            Value::Text(s) => match s.to_ascii_lowercase().as_str() {
                "true" | "1" => Some(true),
                "false" | "0" => Some(false),
                _ => None,
            },
        }
    }

    fn as_number(&self) -> Option<f64> {
        match self {
            Value::Number(n) => Some(*n),
            Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
            Value::Text(s) => s.parse().ok(),
        }
    }

    fn as_text(&self) -> String {
        match self {
            Value::Text(s) => s.clone(),
            Value::Number(n) => format_number(*n),
            Value::Bool(b) => b.to_string(),
        }
    }
}

struct LogData {
    leftover: usize,
    series: BTreeMap<String, Vec<Sample>>,
}

fn read_wpilog(path: &Path, wanted: &HashSet<String>) -> Result<LogData> {
    let mut file = fs::File::open(path).map_err(|e| format!("opening {}: {e}", path.display()))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    parse_wpilog(&bytes, wanted)
}

fn parse_wpilog(bytes: &[u8], wanted: &HashSet<String>) -> Result<LogData> {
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

    let mut names: HashMap<u32, String> = HashMap::new();
    let mut types: HashMap<u32, String> = HashMap::new();
    let mut keep: HashSet<u32> = HashSet::new();
    let mut series: BTreeMap<String, Vec<Sample>> = BTreeMap::new();

    while pos < bytes.len() {
        match read_record(bytes, &mut pos) {
            Ok(None) => break,
            Ok(Some(rec)) => {
                if rec.entry_id == 0 {
                    apply_control(&rec.payload, &mut names, &mut types, &mut keep, wanted);
                    continue;
                }
                if !keep.contains(&rec.entry_id) {
                    continue;
                }
                let Some(name) = names.get(&rec.entry_id) else {
                    continue;
                };
                let ty = types.get(&rec.entry_id).map(String::as_str).unwrap_or("");
                if let Some(value) = decode_value(ty, &rec.payload) {
                    series.entry(name.clone()).or_default().push(Sample {
                        ts: rec.timestamp,
                        value,
                    });
                }
            }
            Err(RecordError::Truncated) => break,
        }
    }

    Ok(LogData {
        leftover: bytes.len().saturating_sub(pos),
        series,
    })
}

struct Record {
    entry_id: u32,
    timestamp: u64,
    payload: Vec<u8>,
}

enum RecordError {
    Truncated,
}

fn read_record(bytes: &[u8], pos: &mut usize) -> std::result::Result<Option<Record>, RecordError> {
    if *pos >= bytes.len() {
        return Ok(None);
    }
    if *pos + 1 > bytes.len() {
        return Err(RecordError::Truncated);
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
    let payload = bytes[*pos..*pos + payload_len].to_vec();
    *pos += payload_len;
    Ok(Some(Record {
        entry_id,
        timestamp,
        payload,
    }))
}

fn read_uint(bytes: &[u8]) -> u64 {
    let mut n = 0u64;
    for (i, b) in bytes.iter().enumerate() {
        n |= (*b as u64) << (8 * i);
    }
    n
}

fn apply_control(
    payload: &[u8],
    names: &mut HashMap<u32, String>,
    types: &mut HashMap<u32, String>,
    keep: &mut HashSet<u32>,
    wanted: &HashSet<String>,
) {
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
            let Some(ty) = read_len_string(payload, &mut p) else {
                return;
            };
            names.insert(id, name.clone());
            types.insert(id, ty);
            if wanted.contains(&name) {
                keep.insert(id);
            }
        }
        1 => {
            if payload.len() >= 5 {
                let id = u32::from_le_bytes(payload[1..5].try_into().unwrap());
                keep.remove(&id);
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

fn decode_value(ty: &str, payload: &[u8]) -> Option<Value> {
    match ty {
        "boolean" => payload.first().map(|b| Value::Bool(*b != 0)),
        "int64" if payload.len() >= 8 => Some(Value::Number(i64::from_le_bytes(
            payload[0..8].try_into().ok()?,
        ) as f64)),
        "float" if payload.len() >= 4 => Some(Value::Number(f32::from_le_bytes(
            payload[0..4].try_into().ok()?,
        ) as f64)),
        "double" if payload.len() >= 8 => Some(Value::Number(f64::from_le_bytes(
            payload[0..8].try_into().ok()?,
        ))),
        "string" => Some(Value::Text(String::from_utf8_lossy(payload).into_owned())),
        _ => None,
    }
}

// --- evaluation ------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Pass,
    Fail,
    Skip,
}

#[derive(Debug, Clone)]
struct FieldOutcome {
    field: String,
    ok: bool,
    status: FieldStatus,
}

#[derive(Debug, Clone)]
enum FieldStatus {
    Missing,
    NoSamples,
    Bool { bad_s: f64, dropped: bool },
    Numeric {
        stat: &'static str,
        measured: f64,
        op: Op,
        threshold: f64,
    },
}

#[derive(Debug)]
struct RuleResult {
    rule_id: String,
    title: String,
    severity: Severity,
    verdict: Verdict,
    detail: String,
    note: Option<String>,
}

#[derive(Debug)]
struct Report {
    log_path: PathBuf,
    ruleset_name: String,
    event: Option<String>,
    match_number: Option<String>,
    enabled_s: Option<f64>,
    leftover: usize,
    hoots: Vec<HootFile>,
    results: Vec<RuleResult>,
}

fn evaluate_log(path: &Path, ruleset: &Ruleset, names: &Names) -> Result<Report> {
    let mut wanted = HashSet::new();
    if let Some(f) = &ruleset.enabled_field {
        wanted.insert(f.clone());
    }
    if let Some(f) = &ruleset.header.event {
        wanted.insert(f.clone());
    }
    if let Some(f) = ruleset.header.match_field() {
        wanted.insert(f.to_string());
    }
    for rule in &ruleset.rules {
        for f in rule.field_names() {
            wanted.insert(f.to_string());
        }
        if rule.check == CheckKind::PathResistance {
            wanted.insert("/PowerDistribution/Voltage".into());
        }
    }

    let log = read_wpilog(path, &wanted)?;
    let enabled = ruleset
        .enabled_field
        .as_ref()
        .and_then(|f| log.series.get(f))
        .map(|s| true_intervals(s))
        .unwrap_or_default();
    let enabled_s = if enabled.is_empty() {
        None
    } else {
        Some(
            enabled
                .iter()
                .map(|(a, b)| us_to_s(b.saturating_sub(*a)))
                .sum(),
        )
    };

    let event = last_text(&log, ruleset.header.event.as_deref());
    let match_number = last_text(&log, ruleset.header.match_field());

    let mut results = Vec::new();
    for rule in &ruleset.rules {
        results.push(eval_rule(rule, ruleset, &log, &enabled, names, path));
    }

    Ok(Report {
        log_path: path.to_path_buf(),
        ruleset_name: ruleset.name.clone(),
        event,
        match_number,
        enabled_s,
        leftover: log.leftover,
        hoots: sibling_hoots(path),
        results,
    })
}

fn eval_path_resistance(
    rule: &Rule,
    names: &Names,
    akit: &LogData,
    enabled: &[(u64, u64)],
    wpilog: &Path,
) -> RuleResult {
    let Some(owlet) = find_owlet() else {
        return finish_rule(
            rule,
            Verdict::Skip,
            "owlet not found (PATH or %LOCALAPPDATA%\\PenguinQuality\\owlet.exe)".into(),
        );
    };
    let hoots = sibling_hoots(wpilog);
    if hoots.is_empty() {
        return finish_rule(rule, Verdict::Skip, "no .hoot files in match folder".into());
    }

    let mut hoot_series: BTreeMap<String, Vec<Sample>> = BTreeMap::new();
    for hoot in &hoots {
        match convert_hoot(&owlet, &hoot.path) {
            Ok(converted) => {
                let wanted = hoot_wanted_keys(names);
                match read_wpilog(&converted, &wanted) {
                    Ok(log) => {
                        for (k, v) in log.series {
                            hoot_series.entry(k).or_default().extend(v);
                        }
                    }
                    Err(err) => {
                        return finish_rule(
                            rule,
                            Verdict::Skip,
                            format!("reading converted {}: {err}", hoot.file_name),
                        );
                    }
                }
            }
            Err(err) => {
                return finish_rule(
                    rule,
                    Verdict::Skip,
                    format!("converting {}: {err}", hoot.file_name),
                );
            }
        }
    }

    let hoot_enabled = hoot_series
        .get("RobotEnable")
        .or_else(|| hoot_series.get("/RobotEnable"))
        .map(|s| true_intervals(s))
        .unwrap_or_default();
    let offset = enable_offset(enabled, &hoot_enabled);

    let pdh = akit
        .series
        .get("/PowerDistribution/Voltage")
        .map(|s| numeric_series(s))
        .unwrap_or_default();
    if pdh.is_empty() {
        return finish_rule(
            rule,
            Verdict::Skip,
            "missing /PowerDistribution/Voltage in akit log".into(),
        );
    }

    let min_amps = rule.min_amps.unwrap_or(20.0);
    let min_drop = rule.min_drop_volts.unwrap_or(0.2);
    let max_cv = rule.max_current_cv.unwrap_or(0.2);
    let window_us = rule.window_ms.unwrap_or(200).saturating_mul(1000);
    let threshold = rule.value.unwrap_or(0.05);
    let op = rule.op.unwrap_or(Op::Lte);

    let mut measured: Vec<(String, f64, usize)> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    for device in names.devices.iter().filter(|d| d.can.is_some()) {
        let id = device.can.unwrap();
        let v_key = format!("Phoenix6/TalonFX-{id}/SupplyVoltage");
        let i_key = format!("Phoenix6/TalonFX-{id}/SupplyCurrent");
        let volts = match hoot_series.get(&v_key) {
            Some(s) => numeric_series(s),
            None => {
                skipped.push(device.name.clone());
                continue;
            }
        };
        let amps = match hoot_series.get(&i_key) {
            Some(s) => numeric_series(s),
            None => {
                skipped.push(device.name.clone());
                continue;
            }
        };
        match estimate_resistance(&amps, &volts, &pdh, offset, window_us, min_amps, min_drop, max_cv)
        {
            Some((r, n)) => measured.push((device.name.clone(), r, n)),
            None => skipped.push(format!("{} no steady current", device.name)),
        }
    }

    if measured.is_empty() {
        let extra = if skipped.is_empty() {
            String::new()
        } else {
            format!(" ({})", skipped.join(", "))
        };
        return finish_rule(
            rule,
            Verdict::Skip,
            format!("no resistance windows{extra}"),
        );
    }

    measured.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    let failed = measured
        .iter()
        .any(|(_, r, _)| !compare(*r, op, threshold));
    let detail = measured
        .iter()
        .map(|(n, r, k)| format!("{n} {:.0} mΩ (n={k})", r * 1000.0))
        .collect::<Vec<_>>()
        .join(", ");
    if failed {
        finish_rule(
            rule,
            Verdict::Fail,
            format!("{detail} (need {} {:.0} mΩ)", op_label(op), threshold * 1000.0),
        )
    } else {
        finish_rule(rule, Verdict::Pass, detail)
    }
}

fn hoot_wanted_keys(names: &Names) -> HashSet<String> {
    let mut wanted = HashSet::from(["RobotEnable".into(), "/RobotEnable".into()]);
    for device in &names.devices {
        if let Some(id) = device.can {
            wanted.insert(format!("Phoenix6/TalonFX-{id}/SupplyVoltage"));
            wanted.insert(format!("Phoenix6/TalonFX-{id}/SupplyCurrent"));
        }
    }
    wanted
}

fn numeric_series(samples: &[Sample]) -> Vec<(u64, f64)> {
    samples
        .iter()
        .filter_map(|s| s.value.as_number().map(|n| (s.ts, n)))
        .collect()
}

fn enable_offset(akit: &[(u64, u64)], hoot: &[(u64, u64)]) -> i64 {
    match (akit.first(), hoot.first()) {
        (Some((a, _)), Some((h, _))) => *a as i64 - *h as i64,
        _ => 0,
    }
}

fn hold_at(series: &[(u64, f64)], t: u64) -> Option<f64> {
    let mut last = None;
    for (ts, v) in series {
        if *ts > t {
            break;
        }
        last = Some(*v);
    }
    last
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
    for (ts, i) in amps {
        if *i < min_amps {
            continue;
        }
        let Some(vs) = hold_at(volts, *ts) else {
            continue;
        };
        let akit_t = ts.saturating_add_signed(offset);
        let Some(vp) = hold_at(pdh, akit_t) else {
            continue;
        };
        if vp < 8.0 {
            continue;
        }
        aligned.push((*ts, *i, vs, vp));
    }
    if aligned.len() < 4 {
        return None;
    }

    let mut rs = Vec::new();
    let mut i0 = 0;
    for i1 in 0..aligned.len() {
        while aligned[i1].0.saturating_sub(aligned[i0].0) > window_us {
            i0 += 1;
        }
        let n = i1 - i0 + 1;
        if n < 4 {
            continue;
        }
        let slice = &aligned[i0..=i1];
        let nf = n as f64;
        let mean_i = slice.iter().map(|s| s.1).sum::<f64>() / nf;
        if mean_i < min_amps {
            continue;
        }
        let var = slice
            .iter()
            .map(|s| {
                let d = s.1 - mean_i;
                d * d
            })
            .sum::<f64>()
            / nf;
        if var.sqrt() / mean_i > max_cv {
            continue;
        }
        let mean_drop = slice.iter().map(|s| s.3 - s.2).sum::<f64>() / nf;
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

fn find_owlet() -> Option<PathBuf> {
    if let Ok(p) = env::var("PENGUIN_QUALITY_OWLET") {
        let path = PathBuf::from(p);
        if path.is_file() {
            return Some(path);
        }
    }
    if let Ok(path) = env::var("PATH") {
        for dir in env::split_paths(&path) {
            let candidate = dir.join("owlet.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
            let candidate = dir.join("owlet");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    if let Some(base) = env::var_os("LOCALAPPDATA") {
        let candidate = PathBuf::from(base)
            .join("PenguinQuality")
            .join("owlet.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    let local = PathBuf::from("owlet.exe");
    if local.is_file() {
        return Some(local);
    }
    None
}

fn convert_hoot(owlet: &Path, hoot: &Path) -> Result<PathBuf> {
    let cache = env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(env::temp_dir)
        .join("PenguinQuality")
        .join("hoot-cache");
    fs::create_dir_all(&cache)?;
    let stamp = hoot
        .metadata()
        .and_then(|m| m.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH)
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let stem = hoot
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("hoot");
    let out = cache.join(format!("{stem}-{stamp}.wpilog"));
    if out.is_file() {
        return Ok(out);
    }
    eprintln!("converting {}...", hoot.file_name().unwrap_or_default().to_string_lossy());
    let status = Command::new(owlet)
        .arg(hoot)
        .arg(&out)
        .args(["-f", "wpilog", "--unlicensed", "--enable-only", "2"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("running owlet: {e}"))?;
    if !status.success() && !out.is_file() {
        return Err(format!("owlet failed on {}", hoot.display()).into());
    }
    if !out.is_file() {
        return Err(format!("owlet produced no output for {}", hoot.display()).into());
    }
    Ok(out)
}

fn eval_rule(
    rule: &Rule,
    ruleset: &Ruleset,
    log: &LogData,
    enabled: &[(u64, u64)],
    names: &Names,
    wpilog: &Path,
) -> RuleResult {
    if rule.check == CheckKind::PathResistance {
        return eval_path_resistance(rule, names, log, enabled, wpilog);
    }
    let fields = rule.field_names();
    if fields.is_empty() {
        return finish_rule(rule, Verdict::Skip, "rule has no field".into());
    }

    let scoped = rule.scoped(ruleset);
    let mut outcomes = Vec::new();
    let mut missing = Vec::new();
    for field in fields {
        match log.series.get(field) {
            None => missing.push(FieldOutcome {
                field: field.to_string(),
                ok: false,
                status: FieldStatus::Missing,
            }),
            Some(samples) => {
                let scoped_samples = if scoped && !enabled.is_empty() {
                    samples_in_scope(samples, enabled)
                } else {
                    samples.clone()
                };
                match check_samples(rule, field, &scoped_samples) {
                    Ok(o) => outcomes.push(o),
                    Err(detail) => {
                        return finish_rule(rule, Verdict::Skip, detail.to_string());
                    }
                }
            }
        }
    }

    if !missing.is_empty() && outcomes.is_empty() {
        let detail = format_outcomes(names, &missing);
        let verdict = match rule.on_missing {
            OnMissing::Skip => Verdict::Skip,
            OnMissing::Fail => Verdict::Fail,
        };
        return finish_rule(rule, verdict, detail);
    }

    let failed: Vec<_> = outcomes.iter().filter(|o| !o.ok).cloned().collect();
    if failed.is_empty() {
        finish_rule(rule, Verdict::Pass, format_outcomes(names, &outcomes))
    } else {
        let mut shown = failed;
        shown.extend(missing);
        finish_rule(rule, Verdict::Fail, format_outcomes(names, &shown))
    }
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
    match &outcome.status {
        FieldStatus::Missing => format!("{name} missing"),
        FieldStatus::NoSamples => format!("{name} no samples"),
        FieldStatus::Bool { bad_s, dropped } => {
            if outcome.ok {
                name
            } else if *dropped {
                format!("{name} down {bad_s:.2}s")
            } else {
                format!("{name} true {bad_s:.2}s")
            }
        }
        FieldStatus::Numeric {
            stat,
            measured,
            op,
            threshold,
        } => format!(
            "{name} {stat}={} (need {} {})",
            format_number(*measured),
            op_label(*op),
            format_number(*threshold)
        ),
    }
}

fn finish_rule(rule: &Rule, verdict: Verdict, detail: String) -> RuleResult {
    RuleResult {
        rule_id: rule.id.clone(),
        title: rule.title.clone(),
        severity: rule.severity,
        verdict,
        detail,
        note: rule.note.clone(),
    }
}

fn check_samples(rule: &Rule, field: &str, samples: &[Sample]) -> Result<FieldOutcome> {
    if samples.is_empty() {
        return Ok(FieldOutcome {
            field: field.into(),
            ok: false,
            status: FieldStatus::NoSamples,
        });
    }
    match rule.check {
        CheckKind::NeverTrue => {
            let dur = true_duration_s(samples);
            Ok(FieldOutcome {
                field: field.into(),
                ok: dur == 0.0,
                status: FieldStatus::Bool {
                    bad_s: dur,
                    dropped: false,
                },
            })
        }
        CheckKind::AlwaysTrue => {
            let dur = false_duration_s(samples);
            Ok(FieldOutcome {
                field: field.into(),
                ok: dur == 0.0,
                status: FieldStatus::Bool {
                    bad_s: dur,
                    dropped: true,
                },
            })
        }
        CheckKind::PathResistance => unreachable!("path resistance is not a per-field check"),
        CheckKind::Min | CheckKind::Max | CheckKind::Last | CheckKind::Delta => {
            let numbers: Vec<(u64, f64)> = samples
                .iter()
                .filter_map(|s| s.value.as_number().map(|n| (s.ts, n)))
                .collect();
            if numbers.is_empty() {
                return Err(format!("{field}: not numeric").into());
            }
            let measured = match rule.check {
                CheckKind::Min => numbers
                    .iter()
                    .map(|(_, n)| *n)
                    .fold(f64::INFINITY, f64::min),
                CheckKind::Max => numbers
                    .iter()
                    .map(|(_, n)| *n)
                    .fold(f64::NEG_INFINITY, f64::max),
                CheckKind::Last => numbers.last().map(|(_, n)| *n).unwrap(),
                CheckKind::Delta => numbers.last().unwrap().1 - numbers.first().unwrap().1,
                _ => unreachable!(),
            };
            let threshold = rule.value.ok_or("numeric check needs value:")?;
            let op = rule.op.ok_or("numeric check needs op:")?;
            let ok = compare(measured, op, threshold);
            Ok(FieldOutcome {
                field: field.into(),
                ok,
                status: FieldStatus::Numeric {
                    stat: check_label(rule.check),
                    measured,
                    op,
                    threshold,
                },
            })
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
        CheckKind::NeverTrue | CheckKind::AlwaysTrue | CheckKind::PathResistance => "",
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
    log.series.get(field)?.last().map(|s| s.value.as_text())
}

/// Hold-last-value into each enabled window. Sparse fields (Connected,
/// fault counts) often log only on change, before the match starts.
fn samples_in_scope(samples: &[Sample], intervals: &[(u64, u64)]) -> Vec<Sample> {
    let mut out = Vec::new();
    for &(start, end) in intervals {
        let mut last = samples
            .iter()
            .rev()
            .find(|s| s.ts <= start)
            .map(|s| s.value.clone());
        if let Some(v) = &last {
            out.push(Sample {
                ts: start,
                value: v.clone(),
            });
        }
        for sample in samples {
            if sample.ts > start && sample.ts < end {
                out.push(sample.clone());
                last = Some(sample.value.clone());
            }
        }
        if let Some(v) = last {
            if out.last().map(|s| s.ts) != Some(end) {
                out.push(Sample { ts: end, value: v });
            }
        }
    }
    out
}

fn true_intervals(samples: &[Sample]) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    let mut start: Option<u64> = None;
    for sample in samples {
        let Some(v) = sample.value.as_bool() else {
            continue;
        };
        match (start, v) {
            (None, true) => start = Some(sample.ts),
            (Some(s), false) => {
                out.push((s, sample.ts));
                start = None;
            }
            _ => {}
        }
    }
    if let Some(s) = start {
        if let Some(last) = samples.last() {
            out.push((s, last.ts));
        }
    }
    out
}

fn true_duration_s(samples: &[Sample]) -> f64 {
    bool_duration_s(samples, true)
}

fn false_duration_s(samples: &[Sample]) -> f64 {
    bool_duration_s(samples, false)
}

fn bool_duration_s(samples: &[Sample], want: bool) -> f64 {
    if samples.len() < 2 {
        return samples
            .first()
            .and_then(|s| s.value.as_bool())
            .map(|v| if v == want { 0.0 } else { 0.0 })
            .unwrap_or(0.0);
    }
    let mut total = 0u64;
    for pair in samples.windows(2) {
        if pair[0].value.as_bool() == Some(want) {
            total += pair[1].ts.saturating_sub(pair[0].ts);
        }
    }
    us_to_s(total)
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

fn print_report(report: &Report) {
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

    let overall_fail = report.results.iter().any(|r| {
        r.verdict == Verdict::Fail && r.severity == Severity::Fail
    });
    let overall = if overall_fail { "FAIL" } else { "PASS" };

    println!("Penguin Quality — Post Match Report");
    println!("{}", color_line(overall, &format!("Result:   {overall}")));
    println!("Ruleset:  {}", report.ruleset_name);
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
    let mut warns = 0;
    let mut passes = 0;
    let mut skips = 0;
    for result in &report.results {
        let tag = match (result.verdict, result.severity) {
            (Verdict::Fail, Severity::Fail) => {
                fails += 1;
                "FAIL"
            }
            (Verdict::Fail, Severity::Warn) => {
                warns += 1;
                "WARN"
            }
            (Verdict::Fail, Severity::Info) => {
                warns += 1;
                "INFO"
            }
            (Verdict::Pass, _) => {
                passes += 1;
                "PASS"
            }
            (Verdict::Skip, _) => {
                skips += 1;
                "SKIP"
            }
        };
        let line = format!("[{tag}] {} ({})", result.title, result.rule_id);
        println!("{}", color_line(tag, &line));
        println!("      {}", result.detail);
        if result.verdict == Verdict::Fail {
            if let Some(note) = &result.note {
                println!("      {note}");
            }
        }
    }
    println!();
    println!(
        "Score: {} fail, {warns} warn, {} pass, {skips} skip",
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
        "FAIL" => paint(RED, line),
        "PASS" => paint(GREEN, line),
        _ => line.to_string(),
    }
}

fn enable_ansi() {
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
        assert!((volts[1].value.as_number().unwrap() - 8.2).abs() < 1e-9);
        let enabled = true_intervals(log.series.get("/DriverStation/Enabled").unwrap());
        assert_eq!(enabled, vec![(0, 2_000_000)]);
    }

    #[test]
    fn hold_last_carries_connected_into_enabled_window() {
        let samples = vec![Sample {
            ts: 1_000,
            value: Value::Bool(true),
        }];
        let scoped = samples_in_scope(&samples, &[(100_000, 200_000)]);
        assert_eq!(scoped.len(), 2);
        assert_eq!(scoped[0].ts, 100_000);
        assert_eq!(scoped[0].value, Value::Bool(true));
        assert_eq!(scoped[1].ts, 200_000);
        let rule = Rule {
            id: "gyro".into(),
            title: "Gyro".into(),
            severity: Severity::Fail,
            field: Some("/Drive/Gyro/Connected".into()),
            fields: vec![],
            check: CheckKind::AlwaysTrue,
            op: None,
            value: None,
            when_enabled: Some(true),
            on_missing: OnMissing::Skip,
            note: None,
            min_amps: None,
            min_drop_volts: None,
            max_current_cv: None,
            window_ms: None,
        };
        let out = check_samples(&rule, "/Drive/Gyro/Connected", &scoped).unwrap();
        assert!(out.ok);
    }

    #[test]
    fn min_check_fails_below_threshold() {
        let rule = Rule {
            id: "batt".into(),
            title: "Battery".into(),
            severity: Severity::Fail,
            field: Some("/SystemStats/BatteryVoltage".into()),
            fields: vec![],
            check: CheckKind::Min,
            op: Some(Op::Gte),
            value: Some(9.0),
            when_enabled: Some(true),
            on_missing: OnMissing::Skip,
            note: None,
            min_amps: None,
            min_drop_volts: None,
            max_current_cv: None,
            window_ms: None,
        };
        let samples = vec![
            Sample {
                ts: 0,
                value: Value::Number(11.0),
            },
            Sample {
                ts: 10,
                value: Value::Number(8.0),
            },
        ];
        let out = check_samples(&rule, "/SystemStats/BatteryVoltage", &samples).unwrap();
        assert!(!out.ok);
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
        let (r, n) = estimate_resistance(&amps, &volts, &pdh, 0, 200_000, 20.0, 0.2, 0.2)
            .expect("windows");
        assert!(n > 0);
        assert!((r - 0.02).abs() < 1e-6, "r={r}");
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
}
