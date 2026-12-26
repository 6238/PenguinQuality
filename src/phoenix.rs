//! Phoenix import: fill the Names File from the names the team set in Phoenix Tuner X.
//!
//! The robot program runs CTRE's Phoenix Diagnostic Server (the one Tuner X talks to) on
//! port 1250. `GET /?action=getdevices` lists every CTRE device with its model, CAN ID,
//! bus, and Tuner name. [`plan`] compares that list with the Names File and [`apply`]
//! edits the file's text in place, so comments, `fields:`, and `buses:` are kept.
//!
//! Phoenix can't know wire order or wpilog fields: `buses:` chains and `fields:` stay
//! hand-written.

use std::collections::HashSet;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use serde::Deserialize;

use crate::report::{self, NamedDevice, Result};
use crate::settings::{self, DeploySource};
use crate::sync;
use crate::wiring::DeviceType;

/// Port of the Phoenix Diagnostic Server.
pub const DIAG_PORT: u16 = 1250;
const TIMEOUT: Duration = Duration::from_secs(4);

// ---------------------------------------------------------------------------
// The diagnostic server's device list
// ---------------------------------------------------------------------------

/// A CTRE device as the diagnostic server reports it.
#[derive(Debug, Clone, PartialEq)]
pub struct PhoenixDevice {
    pub id: u32,
    pub kind: DeviceType,
    /// The model string, such as `Talon FX vers. C`.
    pub model: String,
    /// The name set in Tuner X, or None while it is still the default `Model (Device ID n)`.
    pub name: Option<String>,
    /// The CAN bus, when the server says which.
    pub bus: Option<String>,
    /// Firmware, such as `26.3.0.0` (the server's `CurrentVers` without ` (Phoenix 6)`).
    pub firmware: Option<String>,
}

impl PhoenixDevice {
    /// `TalonFX-11`, the device's key in hoot logs and on the Wiring Map.
    pub fn key(&self) -> String {
        format!("{}-{}", self.kind.key_name(), self.id)
    }
}

#[derive(Deserialize)]
struct DevicesResponse {
    #[serde(rename = "DeviceArray", default)]
    devices: Vec<RawDevice>,
    #[serde(rename = "GeneralReturn")]
    general: Option<GeneralReturn>,
}

#[derive(Deserialize)]
struct RawDevice {
    #[serde(rename = "ID")]
    id: u32,
    #[serde(rename = "Model", default)]
    model: String,
    #[serde(rename = "Name", default)]
    name: String,
    #[serde(rename = "CANbus", default)]
    bus: String,
    #[serde(rename = "CurrentVers", default)]
    current_vers: Option<String>,
}

#[derive(Deserialize)]
struct GeneralReturn {
    #[serde(rename = "Error", default)]
    error: i32,
    #[serde(rename = "ErrorMessage", default)]
    message: String,
}

/// Parse a `getdevices` response.
pub fn parse_devices(json: &str) -> Result<Vec<PhoenixDevice>> {
    let response: DevicesResponse = serde_json::from_str(json)
        .map_err(|e| format!("Phoenix Diagnostic Server sent something unexpected: {e}"))?;
    if let Some(g) = &response.general {
        if g.error != 0 {
            return Err(format!("Phoenix Diagnostic Server: {} ({})", g.message, g.error).into());
        }
    }
    Ok(response
        .devices
        .into_iter()
        .map(|d| {
            let name = d.name.trim();
            let default = name.is_empty() || name.ends_with(&format!("(Device ID {})", d.id));
            PhoenixDevice {
                id: d.id,
                kind: device_type(&d.model),
                name: (!default).then(|| name.to_string()),
                bus: Some(d.bus.trim().to_string()).filter(|b| !b.is_empty()),
                firmware: d.current_vers.as_deref().and_then(firmware_version),
                model: d.model,
            }
        })
        .collect())
}

/// `26.70.0.0 (Phoenix 6)` → `26.70.0.0`.
fn firmware_version(current_vers: &str) -> Option<String> {
    let version = current_vers.split_whitespace().next()?;
    (version.contains('.')
        && version.split('.').all(|n| n.parse::<u32>().is_ok())
        && version.bytes().any(|b| matches!(b, b'1'..=b'9')))
    .then(|| version.to_owned())
}

/// One `getdevices` from a diagnostic server at `host:port`, as Live Watch polls it.
pub fn fetch_at(host: &str, port: u16) -> Result<Vec<PhoenixDevice>> {
    parse_devices(&http_get(host, port, "/?action=getdevices")?)
}

/// The Names File `type:` for a Phoenix model string.
pub fn device_type(model: &str) -> DeviceType {
    let m: String = model
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    if m.starts_with("talonfxs") {
        DeviceType::Talonfxs
    } else if m.starts_with("talonfx") {
        DeviceType::Talonfx
    } else if m.starts_with("cancoder") {
        DeviceType::Cancoder
    } else if m.starts_with("pigeon2") {
        DeviceType::Pigeon2
    } else if m.starts_with("candle") {
        DeviceType::Candle
    } else if m.starts_with("canrange") {
        DeviceType::Canrange
    } else if m.starts_with("candi") {
        DeviceType::Candi
    } else {
        DeviceType::Other
    }
}

/// Read every CTRE device from the robot's diagnostic server.
///
/// When the server leaves `CANbus` empty and the Names File knows more than one bus, each
/// bus is asked for separately; a device found on only one of them is placed there.
pub fn fetch(host: &str, known_buses: &[String]) -> Result<Vec<PhoenixDevice>> {
    let mut devices = fetch_at(host, DIAG_PORT)?;
    if known_buses.len() < 2 || devices.iter().any(|d| d.bus.is_some()) {
        return Ok(devices);
    }
    let mut per_bus = Vec::new();
    for bus in known_buses {
        let path = format!("/?action=getdevices&canbus={}", url_encode(bus));
        let keys: HashSet<String> = parse_devices(&http_get(host, DIAG_PORT, &path)?)?
            .iter()
            .map(PhoenixDevice::key)
            .collect();
        per_bus.push((bus, keys));
    }
    attribute_buses(&mut devices, &per_bus);
    Ok(devices)
}

/// Place each device on the one bus whose list holds it. A server that ignores the bus
/// filter returns the same list for every bus, and then nothing is placed.
fn attribute_buses(devices: &mut [PhoenixDevice], per_bus: &[(&String, HashSet<String>)]) {
    if per_bus.windows(2).all(|w| w[0].1 == w[1].1) {
        return;
    }
    for d in devices.iter_mut() {
        let key = d.key();
        let mut on = per_bus.iter().filter(|(_, keys)| keys.contains(&key));
        if let (Some((bus, _)), None) = (on.next(), on.next()) {
            d.bus = Some((*bus).clone());
        }
    }
}

fn url_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// A plain HTTP/1.1 GET; the diagnostic server is the only thing this talks to.
fn http_get(host: &str, port: u16, path: &str) -> Result<String> {
    let addr = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("can't find {host}: {e}"))?
        .next()
        .ok_or_else(|| format!("can't find {host}"))?;
    let mut stream = TcpStream::connect_timeout(&addr, TIMEOUT).map_err(|e| {
        format!(
            "no Phoenix Diagnostic Server at {host}:{port} ({e}). Is the robot on, and is \
             robot code running with at least one CTRE device?"
        )
    })?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    // Send the whole request in a single write: `write!(stream, ...)` fragments the
    // request line across separate TCP segments, which crashes Phoenix's diagnostic server
    // on SystemCore (and takes the robot program down with it).
    let req = format!("GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes())?;
    // The server keeps the connection open even when asked to close it, so stop reading
    // once the whole body is in rather than waiting for the other end to hang up.
    let mut raw = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = stream.read(&mut buf)?;
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..n]);
        if reply_complete(&raw) {
            break;
        }
    }
    parse_http(&raw)
}

/// True once `raw` holds a whole reply: headers plus `Content-Length` bytes, or a chunked
/// body up to its last chunk.
fn reply_complete(raw: &[u8]) -> bool {
    let Some(split) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return false;
    };
    let head = String::from_utf8_lossy(&raw[..split]).to_ascii_lowercase();
    let body = &raw[split + 4..];
    if let Some(len) = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse::<usize>().ok())
    {
        return body.len() >= len;
    }
    if head.contains("transfer-encoding: chunked") {
        return body.ends_with(b"0\r\n\r\n");
    }
    false
}

fn parse_http(raw: &[u8]) -> Result<String> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("Phoenix Diagnostic Server sent an incomplete reply")?;
    let head = String::from_utf8_lossy(&raw[..split]);
    let body = &raw[split + 4..];
    let status = head.lines().next().unwrap_or("");
    if status.split_whitespace().nth(1) != Some("200") {
        return Err(format!("Phoenix Diagnostic Server answered '{status}'").into());
    }
    let header = |name: &str| {
        head.lines().skip(1).find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case(name)
                .then(|| v.trim().to_string())
        })
    };
    let body = if header("transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked")) {
        dechunk(body)?
    } else if let Some(len) = header("content-length").and_then(|v| v.parse::<usize>().ok()) {
        body.get(..len)
            .ok_or("Phoenix Diagnostic Server reply was cut short")?
            .to_vec()
    } else {
        body.to_vec()
    };
    Ok(String::from_utf8(body)?)
}

fn dechunk(mut body: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line_end = body
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or("bad chunked reply")?;
        let size_text = String::from_utf8_lossy(&body[..line_end]);
        let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16)?;
        body = &body[line_end + 2..];
        if size == 0 {
            return Ok(out);
        }
        out.extend_from_slice(body.get(..size).ok_or("bad chunked reply")?);
        body = body.get(size + 2..).unwrap_or(&[]);
    }
}

// ---------------------------------------------------------------------------
// Plan: what the import would change
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct NewDevice {
    pub name: String,
    pub can: u32,
    pub bus: Option<String>,
    pub kind: DeviceType,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Rename {
    pub old: String,
    pub new: String,
    pub key: String,
}

#[derive(Debug, Default, PartialEq)]
pub struct Plan {
    /// Named in Tuner, not in the Names File yet.
    pub add: Vec<NewDevice>,
    /// In the Names File under another name than Tuner's.
    pub rename: Vec<Rename>,
    /// On the robot but still carrying Tuner's default name, and not in the Names File.
    pub unnamed: Vec<PhoenixDevice>,
    /// CTRE devices in the Names File the robot didn't report (unplugged, or a stale entry).
    pub missing: Vec<NamedDevice>,
    /// Tuner names that clash with another device's name in the file.
    pub conflicts: Vec<String>,
}

impl Plan {
    pub fn is_empty(&self) -> bool {
        self.add.is_empty() && self.rename.is_empty()
    }
}

fn same_bus(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        _ => true,
    }
}

/// Compare the robot's devices with the Names File. Nothing in the file is ever removed.
pub fn plan(existing: &[NamedDevice], known_buses: &[String], found: &[PhoenixDevice]) -> Plan {
    let mut out = Plan::default();
    let mut matched = vec![false; existing.len()];
    // Names in use once the plan is applied, lowercased.
    let mut taken: HashSet<String> = existing.iter().map(|d| d.name.to_lowercase()).collect();
    let only_bus = (known_buses.len() == 1).then(|| known_buses[0].clone());

    for dev in found {
        let hit = existing.iter().enumerate().position(|(i, e)| {
            !matched[i]
                && e.can == Some(dev.id)
                && same_bus(e.bus.as_deref(), dev.bus.as_deref())
                && (e.kind.unwrap_or_default() == dev.kind
                    || dev
                        .name
                        .as_deref()
                        .is_some_and(|n| n.eq_ignore_ascii_case(&e.name)))
        });
        match (hit, &dev.name) {
            (Some(i), Some(name)) => {
                matched[i] = true;
                let old = &existing[i].name;
                if old == name {
                    continue;
                }
                let renaming_case_only = old.eq_ignore_ascii_case(name);
                if !renaming_case_only && taken.contains(&name.to_lowercase()) {
                    out.conflicts.push(format!(
                        "{} is '{old}' in the Names File; Tuner calls it '{name}', which another \
                         device already uses",
                        dev.key()
                    ));
                    continue;
                }
                taken.remove(&old.to_lowercase());
                taken.insert(name.to_lowercase());
                out.rename.push(Rename {
                    old: old.clone(),
                    new: name.clone(),
                    key: dev.key(),
                });
            }
            (Some(i), None) => matched[i] = true,
            (None, None) => out.unnamed.push(dev.clone()),
            (None, Some(name)) => {
                if !taken.insert(name.to_lowercase()) {
                    out.conflicts.push(format!(
                        "{} is called '{name}' in Tuner, which another device already uses",
                        dev.key()
                    ));
                    continue;
                }
                let bus = dev
                    .bus
                    .as_ref()
                    .map(|b| {
                        known_buses
                            .iter()
                            .find(|k| k.eq_ignore_ascii_case(b))
                            .cloned()
                            .unwrap_or_else(|| b.clone())
                    })
                    .or_else(|| only_bus.clone());
                out.add.push(NewDevice {
                    name: name.clone(),
                    can: dev.id,
                    bus,
                    kind: dev.kind,
                });
            }
        }
    }
    for (i, e) in existing.iter().enumerate() {
        if !matched[i] && e.can.is_some() && e.kind.unwrap_or_default().is_phoenix() {
            out.missing.push(e.clone());
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Apply: edit the Names File text
// ---------------------------------------------------------------------------

fn is_top_level_key(line: &str) -> bool {
    let Some(first) = line.chars().next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_') && line.contains(':')
}

fn top_key(line: &str) -> Option<&str> {
    is_top_level_key(line).then(|| line.split(':').next().unwrap_or("").trim())
}

/// Line range `[start, end)` of a top-level block's body (after its `key:` line).
fn block(lines: &[String], key: &str) -> Option<(usize, usize)> {
    let at = lines.iter().position(|l| top_key(l) == Some(key))?;
    let end = (at + 1..lines.len())
        .find(|&i| is_top_level_key(&lines[i]))
        .unwrap_or(lines.len());
    Some((at, end))
}

/// A YAML scalar: plain when that reads back the same, else double-quoted.
fn yaml_scalar(s: &str) -> String {
    let plain = !s.is_empty()
        && s.trim() == s
        && s.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || " _-./()+".contains(c))
        && !matches!(
            s.to_ascii_lowercase().as_str(),
            "true" | "false" | "yes" | "no" | "on" | "off" | "null" | "~"
        )
        && s.parse::<f64>().is_err();
    if plain {
        s.to_string()
    } else {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

/// The value of a one-line scalar, unquoted, with any trailing comment dropped.
fn read_scalar(raw: &str) -> String {
    let raw = raw.trim();
    if let Some(rest) = raw.strip_prefix('"') {
        if let Some(end) = rest.find('"') {
            return rest[..end].replace("\\\"", "\"");
        }
    }
    if let Some(rest) = raw.strip_prefix('\'') {
        if let Some(end) = rest.find('\'') {
            return rest[..end].to_string();
        }
    }
    match raw.find(" #") {
        Some(i) => raw[..i].trim().to_string(),
        None => raw.to_string(),
    }
}

/// Rename a device's `name:` in `devices:` and its spot in any `buses:` chain.
fn rename_in(lines: &mut [String], old: &str, new: &str) {
    if let Some((start, end)) = block(lines, "devices") {
        for line in &mut lines[start + 1..end] {
            let body = line.trim_start();
            let indent = &line[..line.len() - body.len()];
            let (dash, rest) = match body.strip_prefix("- ") {
                Some(r) => ("- ", r.trim_start()),
                None => ("", body),
            };
            if let Some(value) = rest.strip_prefix("name:") {
                if read_scalar(value) == old {
                    *line = format!("{indent}{dash}name: {}", yaml_scalar(new));
                }
            }
        }
    }
    let Some((start, end)) = block(lines, "buses") else {
        return;
    };
    let mut chain_indent: Option<usize> = None;
    for line in &mut lines[start + 1..end] {
        let body = line.trim_start();
        let indent = line.len() - body.len();
        if body.is_empty() || body.starts_with('#') {
            continue;
        }
        if let Some(ci) = chain_indent {
            match body.strip_prefix("- ") {
                Some(item) if indent >= ci && !item.contains(": ") => {
                    if read_scalar(item) == old {
                        *line = format!("{}- {}", " ".repeat(indent), yaml_scalar(new));
                    }
                    continue;
                }
                _ => chain_indent = None,
            }
        }
        let key_body = body.strip_prefix("- ").unwrap_or(body);
        let Some(value) = key_body.strip_prefix("chain:") else {
            continue;
        };
        let value = value.trim();
        if value.is_empty() {
            chain_indent = Some(indent);
        } else if let (Some(open), Some(close)) = (line.find('['), line.rfind(']')) {
            if open < close {
                let items: Vec<String> = line[open + 1..close]
                    .split(',')
                    .map(|item| {
                        if read_scalar(item) == old {
                            yaml_scalar(new)
                        } else {
                            item.trim().to_string()
                        }
                    })
                    .collect();
                *line = format!(
                    "{}[{}]{}",
                    &line[..open],
                    items.join(", "),
                    &line[close + 1..]
                );
            }
        }
    }
}

fn device_lines(d: &NewDevice, item_indent: &str) -> Vec<String> {
    let field = format!("{item_indent}  ");
    let mut out = vec![
        format!("{item_indent}- name: {}", yaml_scalar(&d.name)),
        format!("{field}can: {}", d.can),
    ];
    if let Some(bus) = &d.bus {
        out.push(format!("{field}bus: {}", yaml_scalar(bus)));
    }
    let kind = serde_yaml::to_string(&d.kind).unwrap_or_default();
    out.push(format!("{field}type: {}", kind.trim()));
    out
}

/// The Names File text with the plan applied. `today` labels the added block.
pub fn apply(text: &str, plan: &Plan, today: &str) -> String {
    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    for r in &plan.rename {
        rename_in(&mut lines, &r.old, &r.new);
    }
    if !plan.add.is_empty() {
        let (at, end) = match block(&lines, "devices") {
            Some(b) => b,
            None => {
                if lines.last().is_some_and(|l| !l.trim().is_empty()) {
                    lines.push(String::new());
                }
                lines.push("devices:".into());
                (lines.len() - 1, lines.len())
            }
        };
        // `devices: []` becomes a block list.
        if lines[at]
            .split_once(':')
            .is_some_and(|(_, v)| read_scalar(v) == "[]")
        {
            lines[at] = "devices:".into();
        }
        let item_indent = lines[at + 1..end]
            .iter()
            .find_map(|l| {
                let body = l.trim_start();
                body.starts_with("- ")
                    .then(|| l[..l.len() - body.len()].to_string())
            })
            .unwrap_or_else(|| "  ".into());
        let insert_at = (at + 1..end)
            .rev()
            .find(|&i| {
                let l = &lines[i];
                !l.trim().is_empty() && !l.starts_with('#')
            })
            .map_or(at + 1, |i| i + 1);
        let mut block = Vec::new();
        if insert_at > at + 1 {
            block.push(String::new());
        }
        block.push(format!("{item_indent}# From Phoenix Tuner names, {today}"));
        for d in &plan.add {
            block.extend(device_lines(d, &item_indent));
        }
        lines.splice(insert_at..insert_at, block);
    }
    let mut out = lines.join(newline);
    out.push_str(newline);
    out
}

// ---------------------------------------------------------------------------
// CLI: `penguin-quality names import`
// ---------------------------------------------------------------------------

const USAGE: &str = "usage: penguin-quality names import [--robot HOST] [--deploy DIR] [--apply]\n\
\n\
Reads every CTRE device's Tuner X name, CAN ID, and bus from the robot's Phoenix\n\
Diagnostic Server (port 1250) and adds or renames devices in the Names File.\n\
Dry run unless --apply. Never removes a device; `fields:` and `buses:` chains\n\
stay as you wrote them.\n\
\n\
  --robot HOST   robot address (default: Settings robot address)\n\
  --deploy DIR   Deploy Directory to edit, e.g. <robot repo>/src/main/deploy\n\
  --apply        write the Names File\n";

pub fn run_cli(args: &[String]) -> Result<ExitCode> {
    match args.first().map(String::as_str) {
        Some("import") => {}
        Some("-h") | Some("--help") | None => {
            print!("{USAGE}");
            return Ok(ExitCode::SUCCESS);
        }
        Some(other) => return Err(format!("unknown names command '{other}'\n\n{USAGE}").into()),
    }
    let mut robot: Option<String> = None;
    let mut deploy: Option<PathBuf> = None;
    let mut write = false;
    let mut it = args[1..].iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--robot" => robot = Some(it.next().ok_or("--robot needs a host")?.clone()),
            "--deploy" => deploy = Some(it.next().ok_or("--deploy needs a folder")?.into()),
            "--apply" => write = true,
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(ExitCode::SUCCESS);
            }
            other => return Err(format!("unknown option '{other}'\n\n{USAGE}").into()),
        }
    }
    let host = robot.unwrap_or_else(sync::default_robot_host);
    let (deploy, source) = settings::resolve_deploy_with_source(deploy.as_deref())
        .ok_or("no Deploy Directory: pass --deploy <robot repo>/src/main/deploy")?;
    let names_path = names_file(&deploy)?;
    let text = std::fs::read_to_string(&names_path).unwrap_or_default();
    let names =
        report::parse_names(&text).map_err(|e| format!("parsing {}: {e}", names_path.display()))?;
    let existing = names.named_devices();
    let known_buses = names.known_buses();

    let found = fetch(&host, &known_buses)?;
    let named = found.iter().filter(|d| d.name.is_some()).count();
    println!(
        "Phoenix devices on {host}: {} ({named} named in Tuner)",
        found.len()
    );
    println!("Names File: {}", names_path.display());
    let plan = plan(&existing, &known_buses, &found);
    print_plan(&plan);

    if plan.is_empty() {
        println!("\nNames File already matches Tuner.");
        return Ok(ExitCode::SUCCESS);
    }
    if !write {
        println!("\nDry run. Run again with --apply to write the Names File.");
        return Ok(ExitCode::SUCCESS);
    }
    if source == DeploySource::RobotCache {
        return Err(format!(
            "{} is the robot cache, which Sync overwrites. Pass --deploy <robot repo>/src/main/deploy \
             and deploy robot code after.",
            deploy.display()
        )
        .into());
    }
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let edited = apply(&text, &plan, &today);
    check_edit(&edited, &plan)?;
    std::fs::write(&names_path, edited)
        .map_err(|e| format!("writing {}: {e}", names_path.display()))?;
    println!(
        "\nWrote {}. Deploy robot code so Sync picks it up.",
        names_path.display()
    );
    Ok(ExitCode::SUCCESS)
}

fn names_file(deploy: &Path) -> Result<PathBuf> {
    match report::rules_path_in_deploy(deploy) {
        Some(rules) => Ok(report::names_path(&rules, &report::load_ruleset(&rules)?)),
        None => Ok(deploy.join("names.yaml")),
    }
}

/// The edited text must still load, with every added and renamed device in it.
fn check_edit(edited: &str, plan: &Plan) -> Result<()> {
    let names = report::parse_names(edited)
        .map_err(|e| format!("the edit would break the Names File ({e}); nothing written"))?;
    let have: HashSet<String> = names.named_devices().into_iter().map(|d| d.name).collect();
    let want = plan
        .add
        .iter()
        .map(|d| &d.name)
        .chain(plan.rename.iter().map(|r| &r.new));
    for name in want {
        if !have.contains(name) {
            return Err(
                format!("couldn't place '{name}' in the Names File; nothing written").into(),
            );
        }
    }
    Ok(())
}

fn print_plan(plan: &Plan) {
    let bus = |b: &Option<String>| b.clone().unwrap_or_else(|| "(bus unknown)".into());
    if !plan.add.is_empty() {
        println!("\nAdd ({}):", plan.add.len());
        for d in &plan.add {
            println!(
                "  + {:<28} {}-{:<4} {}",
                d.name,
                d.kind.key_name(),
                d.can,
                bus(&d.bus)
            );
        }
    }
    if !plan.rename.is_empty() {
        println!("\nRename ({}):", plan.rename.len());
        for r in &plan.rename {
            println!("  ~ {} -> {}   {}", r.old, r.new, r.key);
        }
    }
    if !plan.conflicts.is_empty() {
        println!("\nSkipped, name already used ({}):", plan.conflicts.len());
        for c in &plan.conflicts {
            println!("  ! {c}");
        }
    }
    if !plan.unnamed.is_empty() {
        let keys: Vec<String> = plan.unnamed.iter().map(PhoenixDevice::key).collect();
        println!(
            "\nStill unnamed in Tuner ({}): {}\n  Name them in Tuner X and run this again.",
            keys.len(),
            keys.join(", ")
        );
    }
    let no_bus: Vec<&str> = plan
        .add
        .iter()
        .filter(|d| d.bus.is_none())
        .map(|d| d.name.as_str())
        .collect();
    if !no_bus.is_empty() {
        println!(
            "\nThe robot didn't say which bus these are on; add bus: by hand: {}",
            no_bus.join(", ")
        );
    }
    if !plan.missing.is_empty() {
        println!(
            "\nIn the Names File but not seen on the robot ({}):",
            plan.missing.len()
        );
        for d in &plan.missing {
            println!(
                "  ? {} ({}-{})",
                d.name,
                d.kind.unwrap_or_default().key_name(),
                d.can.unwrap_or(0)
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIM: &str = include_str!("../tests/fixtures/phoenix_getdevices_sim.json");

    fn named(name: &str, can: u32, bus: Option<&str>, kind: Option<DeviceType>) -> NamedDevice {
        NamedDevice {
            name: name.into(),
            can: Some(can),
            bus: bus.map(str::to_string),
            kind,
        }
    }

    fn found(id: u32, kind: DeviceType, name: Option<&str>, bus: Option<&str>) -> PhoenixDevice {
        PhoenixDevice {
            firmware: None,
            id,
            kind,
            model: String::new(),
            name: name.map(str::to_string),
            bus: bus.map(str::to_string),
        }
    }

    #[test]
    fn parses_simulator_device_list() {
        let devices = parse_devices(SIM).unwrap();
        let keys: Vec<String> = devices.iter().map(PhoenixDevice::key).collect();
        assert_eq!(
            keys,
            [
                "TalonFX-11",
                "TalonFX-51",
                "CANcoder-13",
                "CANrange-52",
                "Pigeon2-40"
            ]
        );
        // Simulated devices keep Tuner's default names and report no bus.
        assert!(devices.iter().all(|d| d.name.is_none() && d.bus.is_none()));
        assert_eq!(devices[0].firmware.as_deref(), Some("26.70.0.0"));
    }

    #[test]
    fn keeps_tuner_names_and_bus() {
        let json = r#"{"DeviceArray":[
            {"ID":5,"Model":"Talon FXS","Name":"Hood","CANbus":"can_s1"},
            {"ID":6,"Model":"CANdi","Name":"CANdi (Device ID 6)","CANbus":""}],
            "GeneralReturn":{"Error":0,"ErrorMessage":"No Error"}}"#;
        let d = parse_devices(json).unwrap();
        assert_eq!(d[0].kind, DeviceType::Talonfxs);
        assert_eq!(d[0].name.as_deref(), Some("Hood"));
        assert_eq!(d[0].bus.as_deref(), Some("can_s1"));
        assert_eq!(d[1].kind, DeviceType::Candi);
        assert_eq!(d[1].name, None);
    }

    #[test]
    fn server_error_is_an_error() {
        let json =
            r#"{"GeneralReturn":{"Error":-120,"ErrorMessage":"Specified device was not found."}}"#;
        assert!(parse_devices(json).is_err());
    }

    #[test]
    fn model_strings_map_to_types() {
        assert_eq!(device_type("Talon FX vers. C"), DeviceType::Talonfx);
        assert_eq!(device_type("Talon FXS"), DeviceType::Talonfxs);
        assert_eq!(device_type("CANCoder vers. H"), DeviceType::Cancoder);
        assert_eq!(device_type("Pigeon 2"), DeviceType::Pigeon2);
        assert_eq!(device_type("CANrange"), DeviceType::Canrange);
        assert_eq!(device_type("CANdle"), DeviceType::Candle);
        assert_eq!(device_type("Victor SPX"), DeviceType::Other);
    }

    #[test]
    fn http_reply_with_length_or_chunks() {
        let plain = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}junk";
        assert_eq!(parse_http(plain).unwrap(), "{}");
        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\n{\"a\r\n4\r\n\":1}\r\n0\r\n\r\n";
        assert_eq!(parse_http(chunked).unwrap(), "{\"a\":1}");
        assert!(parse_http(b"HTTP/1.1 404 Not Found\r\n\r\n").is_err());
        assert!(reply_complete(plain));
        assert!(!reply_complete(
            b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n{}"
        ));
        assert!(reply_complete(chunked));
        assert!(!reply_complete(b"HTTP/1.1 200 OK\r\nContent-Len"));
    }

    #[test]
    fn bus_filter_ignored_places_nothing() {
        let mut d = vec![found(1, DeviceType::Talonfx, None, None)];
        let (a, b) = ("can_s0".to_string(), "can_s1".to_string());
        let same: HashSet<String> = ["TalonFX-1".to_string()].into();
        attribute_buses(&mut d, &[(&a, same.clone()), (&b, same)]);
        assert_eq!(d[0].bus, None);
        attribute_buses(
            &mut d,
            &[(&a, HashSet::new()), (&b, ["TalonFX-1".to_string()].into())],
        );
        assert_eq!(d[0].bus.as_deref(), Some("can_s1"));
    }

    #[test]
    fn plan_adds_renames_and_reports() {
        let existing = vec![
            named("FL drive", 11, Some("can_s0"), None),
            named("FL encoder", 13, Some("can_s0"), Some(DeviceType::Cancoder)),
            named("Climber", 70, Some("can_s0"), None),
        ];
        let buses = vec!["can_s0".to_string(), "can_s1".to_string()];
        let robot = vec![
            found(11, DeviceType::Talonfx, Some("FL drive"), None),
            found(
                13,
                DeviceType::Cancoder,
                Some("FL steer encoder"),
                Some("CAN_S0"),
            ),
            found(
                41,
                DeviceType::Talonfx,
                Some("Shooter left"),
                Some("can_s1"),
            ),
            found(42, DeviceType::Talonfx, Some("FL drive"), Some("can_s1")),
            found(60, DeviceType::Talonfx, None, None),
        ];
        let p = plan(&existing, &buses, &robot);
        assert_eq!(
            p.add,
            [NewDevice {
                name: "Shooter left".into(),
                can: 41,
                bus: Some("can_s1".into()),
                kind: DeviceType::Talonfx
            }]
        );
        assert_eq!(p.rename.len(), 1);
        assert_eq!(p.rename[0].new, "FL steer encoder");
        assert_eq!(p.conflicts.len(), 1);
        assert_eq!(p.unnamed.len(), 1);
        assert_eq!(p.missing.len(), 1);
        assert_eq!(p.missing[0].name, "Climber");
    }

    #[test]
    fn single_bus_fills_in_bus() {
        let p = plan(
            &[],
            &["can_s0".to_string()],
            &[found(3, DeviceType::Pigeon2, Some("Gyro"), None)],
        );
        assert_eq!(p.add[0].bus.as_deref(), Some("can_s0"));
    }

    const FILE: &str = r#"# Names for the robot
devices:
  - name: FL drive
    can: 11
    bus: can_s0
    fields: [/Drive/Module0/DriveConnected]
  - name: "FL encoder" # the CANcoder
    can: 13
    bus: can_s1
    type: cancoder

# Wire order
buses:
  - name: can_s0
    kind: systemcore
    chain: [FL drive]
  - name: can_s1
    kind: systemcore
    chain:
      - FL encoder
"#;

    #[test]
    fn apply_keeps_comments_and_renames_everywhere() {
        let plan = Plan {
            add: vec![NewDevice {
                name: "Shooter: left".into(),
                can: 41,
                bus: Some("can_s1".into()),
                kind: DeviceType::Talonfx,
            }],
            rename: vec![
                Rename {
                    old: "FL encoder".into(),
                    new: "FL steer encoder".into(),
                    key: "CANcoder-13".into(),
                },
                Rename {
                    old: "FL drive".into(),
                    new: "FL drive motor".into(),
                    key: "TalonFX-11".into(),
                },
            ],
            ..Plan::default()
        };
        let out = apply(FILE, &plan, "2026-12-11");
        assert!(out.starts_with("# Names for the robot\n"));
        assert!(out.contains("  - name: FL steer encoder\n"));
        assert!(out.contains("chain: [FL drive motor]"));
        assert!(out.contains("      - FL steer encoder\n"));
        assert!(out.contains(
            "  # From Phoenix Tuner names, 2026-12-11\n  - name: \"Shooter: left\"\n    can: 41\n    bus: can_s1\n    type: talonfx\n"
        ));
        // Added before the comment that opens the next section.
        assert!(out.find("Shooter").unwrap() < out.find("# Wire order").unwrap());
        assert!(out.contains("fields: [/Drive/Module0/DriveConnected]"));
        let names = report::parse_names(&out).unwrap();
        let all: Vec<String> = names.named_devices().into_iter().map(|d| d.name).collect();
        assert_eq!(all, ["FL drive motor", "FL steer encoder", "Shooter: left"]);
        assert!(check_edit(&out, &plan).is_ok());
    }

    #[test]
    fn apply_to_empty_and_missing_devices() {
        let plan = Plan {
            add: vec![NewDevice {
                name: "Gyro".into(),
                can: 40,
                bus: None,
                kind: DeviceType::Pigeon2,
            }],
            ..Plan::default()
        };
        for text in ["devices: []\n", "", "# nothing yet\n"] {
            let out = apply(text, &plan, "2026-12-11");
            let names = report::parse_names(&out).unwrap();
            assert_eq!(names.named_devices()[0].name, "Gyro", "from {text:?}");
            assert_eq!(names.named_devices()[0].kind, Some(DeviceType::Pigeon2));
        }
    }

    #[test]
    fn apply_keeps_crlf() {
        let text = "devices:\r\n  - name: A\r\n    can: 1\r\n";
        let plan = Plan {
            rename: vec![Rename {
                old: "A".into(),
                new: "B".into(),
                key: "TalonFX-1".into(),
            }],
            ..Plan::default()
        };
        assert_eq!(
            apply(text, &plan, "x"),
            "devices:\r\n  - name: B\r\n    can: 1\r\n"
        );
    }

    #[test]
    fn tricky_names_are_quoted() {
        assert_eq!(yaml_scalar("Intake roller"), "Intake roller");
        assert_eq!(yaml_scalar("yes"), "\"yes\"");
        assert_eq!(yaml_scalar("12"), "\"12\"");
        assert_eq!(yaml_scalar("#1 motor"), "\"#1 motor\"");
        assert_eq!(yaml_scalar("say \"hi\""), "\"say \\\"hi\\\"\"");
    }
}
