//! Barebones Sync: pull Log Files off SystemCore and the Driver Station,
//! group them into Session folders named by deploy start, nested by day.

use std::collections::HashMap;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt, StreamExt};
use russh::client::{self, Handle};
use russh_sftp::client::SftpSession;
use tokio::io::AsyncWriteExt;
use tokio_tungstenite::tungstenite::Message;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const ROBOT_USER: &str = "systemcore";
const ROBOT_PASS: &str = "systemcore";
const ROBOT_LOGS: &str = "/home/systemcore/logs";
const CLUSTER_SECS: i64 = 15;
const DS_ATTACH_SECS: i64 = 15 * 60;
const FMS_ATTACHED_BIT: i64 = 1 << 4;
const POLL_SECS: u64 = 4;
const IDLE_SECS: u64 = 12;
const DEFAULT_CLOUD: &str = r"G:\Shared drives\Popcorn Penguins\RobotLogs\2026-Offseason";

pub fn run(args: &[String]) -> Result<ExitCode> {
    let cfg = parse_args(args)?;
    if cfg.help {
        print_usage();
        return Ok(ExitCode::SUCCESS);
    }
    let rt = tokio::runtime::Runtime::new()?;
    if cfg.once || cfg.from.is_some() {
        rt.block_on(sync_once(&cfg))?;
    } else {
        rt.block_on(watch(&cfg))?;
    }
    Ok(ExitCode::SUCCESS)
}

#[derive(Clone)]
struct SyncConfig {
    robot: String,
    robot_logs: String,
    from: Option<PathBuf>,
    ds: PathBuf,
    out: PathBuf,
    cloud: Option<PathBuf>,
    dry_run: bool,
    once: bool,
    help: bool,
}

fn parse_args(args: &[String]) -> Result<SyncConfig> {
    let mut cfg = SyncConfig {
        robot: env_or("PENGUIN_QUALITY_ROBOT", "robot.local"),
        robot_logs: ROBOT_LOGS.to_string(),
        from: None,
        ds: default_ds_dir(),
        out: default_out_dir(),
        cloud: Some(default_cloud_dir()),
        dry_run: false,
        once: false,
        help: false,
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => cfg.help = true,
            "--dry-run" => cfg.dry_run = true,
            "--once" => cfg.once = true,
            "--robot" => {
                i += 1;
                cfg.robot = args.get(i).ok_or("--robot needs a host")?.clone();
            }
            "--robot-logs" => {
                i += 1;
                cfg.robot_logs = args.get(i).ok_or("--robot-logs needs a path")?.clone();
            }
            "--from" => {
                i += 1;
                cfg.from = Some(PathBuf::from(args.get(i).ok_or("--from needs a path")?));
            }
            "--ds" => {
                i += 1;
                cfg.ds = PathBuf::from(args.get(i).ok_or("--ds needs a path")?);
            }
            "--out" => {
                i += 1;
                cfg.out = PathBuf::from(args.get(i).ok_or("--out needs a path")?);
            }
            "--cloud" => {
                i += 1;
                cfg.cloud = Some(PathBuf::from(args.get(i).ok_or("--cloud needs a path")?));
            }
            "--no-cloud" => cfg.cloud = None,
            flag if flag.starts_with('-') => {
                return Err(format!("unknown flag {flag}").into());
            }
            other => return Err(format!("unexpected argument {other}").into()),
        }
        i += 1;
    }
    if cfg.robot.chars().all(|c| c.is_ascii_digit()) {
        cfg.robot = "robot.local".into();
    }
    Ok(cfg)
}

fn print_usage() {
    eprintln!(
        "Penguin Quality — Sync\n\n\
         usage: penguin-quality sync [--robot HOST] [--from DIR] [--ds DIR] [--out DIR] [--cloud DIR] [--no-cloud] [--once] [--dry-run]\n\n\
         Waits for the robot, then pulls missing .wpilog and .hoot files plus Driver Station logs.\n\
         Does not sync while FMS is attached (USB tether can still reach SFTP on the field).\n\
         When internet and the Drive folder are up, mirrors Sessions to --cloud.\n\
         --once runs a single pass and exits. --from reads a local robot dump instead of SFTP."
    );
}

fn default_out_dir() -> PathBuf {
    if let Some(base) = std::env::var_os("LOCALAPPDATA") {
        return PathBuf::from(base).join("PenguinQuality").join("sessions");
    }
    std::env::temp_dir().join("PenguinQuality").join("sessions")
}

fn default_cloud_dir() -> PathBuf {
    PathBuf::from(env_or("PENGUIN_QUALITY_CLOUD", DEFAULT_CLOUD))
}

fn default_ds_dir() -> PathBuf {
    if let Some(p) = std::env::var_os("PENGUIN_QUALITY_DS") {
        return PathBuf::from(p);
    }
    #[cfg(windows)]
    {
        PathBuf::from(r"C:\Users\Public\Documents\FIRSTDriverStation\Logs")
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .map(|h| PathBuf::from(h).join(".firstds"))
            .unwrap_or_else(|| PathBuf::from(".firstds"))
    }
}

fn env_or(key: &str, fallback: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| fallback.to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileKind {
    RobotWpilog,
    Hoot,
    DriverStation,
}

#[derive(Debug, Clone)]
struct IncomingFile {
    name: String,
    kind: FileKind,
    start: i64,
    stamped: bool,
    size: u64,
    source: FileSource,
}

#[derive(Debug, Clone)]
enum FileSource {
    Remote(String),
    Local(PathBuf),
}

#[derive(Debug, Clone)]
struct SessionPlan {
    start: i64,
    stamped: bool,
    files: Vec<IncomingFile>,
}

async fn watch(cfg: &SyncConfig) -> Result<()> {
    println!("Penguin Quality Sync");
    if let Some(cloud) = &cfg.cloud {
        println!("cloud → {}", cloud.display());
    }
    if let Err(err) = rehome_store(&cfg.out) {
        println!("rehome skipped: {err}");
    }
    println!("waiting for robot at {} …", cfg.robot);
    let mut seen = false;
    let mut blocked = false;
    let mut cloud_offline = false;
    let mut last_cloud = tokio::time::Instant::now() - Duration::from_secs(IDLE_SECS);
    loop {
        if last_cloud.elapsed() >= Duration::from_secs(IDLE_SECS) {
            report_cloud(push_cloud(cfg).await, &mut cloud_offline);
            last_cloud = tokio::time::Instant::now();
        }
        if !robot_reachable(&cfg.robot).await {
            if seen {
                println!("robot disconnected, waiting …");
                seen = false;
                blocked = false;
            }
            tokio::time::sleep(Duration::from_secs(POLL_SECS)).await;
            continue;
        }
        if !seen {
            println!("robot connected");
            seen = true;
        }

        match fms_state(&cfg.robot).await {
            FmsState::Attached => {
                if !blocked {
                    println!("FMS attached — not syncing until the Match ends");
                    blocked = true;
                }
                tokio::time::sleep(Duration::from_secs(POLL_SECS)).await;
                continue;
            }
            FmsState::Clear => blocked = false,
            FmsState::Unknown => {
                if blocked {
                    println!("FMS state unknown, waiting");
                    tokio::time::sleep(Duration::from_secs(POLL_SECS)).await;
                    continue;
                }
            }
        }

        match sync_once(cfg).await {
            Ok(copied) if copied > 0 => {
                println!("idle — watching for new Log Files");
            }
            Ok(_) => {}
            Err(err) => println!("sync failed: {err}"),
        }
        report_cloud(push_cloud(cfg).await, &mut cloud_offline);
        last_cloud = tokio::time::Instant::now();
        tokio::time::sleep(Duration::from_secs(IDLE_SECS)).await;
    }
}

async fn robot_reachable(host: &str) -> bool {
    tokio::time::timeout(
        Duration::from_secs(8),
        tokio::net::TcpStream::connect((host, 22u16)),
    )
    .await
    .ok()
    .and_then(|r| r.ok())
    .is_some()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FmsState {
    Attached,
    Clear,
    Unknown,
}

fn fms_from_control_word(word: i64) -> bool {
    word & FMS_ATTACHED_BIT != 0
}

async fn fms_state(host: &str) -> FmsState {
    match tokio::time::timeout(Duration::from_secs(2), read_fms_control_word(host)).await {
        Ok(Ok(Some(word))) => {
            if fms_from_control_word(word) {
                FmsState::Attached
            } else {
                FmsState::Clear
            }
        }
        Ok(Ok(None)) => FmsState::Unknown,
        Ok(Err(_)) | Err(_) => FmsState::Unknown,
    }
}

async fn read_fms_control_word(host: &str) -> Result<Option<i64>> {
    let url = format!("ws://{host}:5810/nt/PenguinQuality");
    let (mut ws, _) = tokio_tungstenite::connect_async(&url)
        .await
        .map_err(|e| format!("networktables {url}: {e}"))?;
    let sub = serde_json::json!([{
        "method": "subscribe",
        "params": {
            "topics": ["/FMSInfo/FMSControlData", "/DriverStation/FMSAttached"],
            "subuid": 1,
            "options": { "periodic": 0.05 }
        }
    }]);
    ws.send(Message::Text(sub.to_string()))
        .await
        .map_err(|e| format!("networktables subscribe: {e}"))?;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let next = tokio::time::timeout(remaining, ws.next())
            .await
            .ok()
            .and_then(|m| m);
        let Some(Ok(msg)) = next else {
            break;
        };
        match msg {
            Message::Binary(data) => {
                if let Some(word) = nt_control_word(&data) {
                    return Ok(Some(word));
                }
                if let Some(attached) = nt_bool(&data) {
                    return Ok(Some(if attached { FMS_ATTACHED_BIT } else { 0 }));
                }
            }
            Message::Text(_) | Message::Ping(_) | Message::Pong(_) => {}
            Message::Close(_) => break,
            Message::Frame(_) => {}
        }
    }
    Ok(None)
}

fn nt_control_word(bytes: &[u8]) -> Option<i64> {
    let value = rmpv::decode::read_value(&mut &bytes[..]).ok()?;
    let arr = value.as_array()?;
    if arr.len() < 4 {
        return None;
    }
    let ty = arr[2].as_i64().or_else(|| arr[2].as_u64().map(|n| n as i64))?;
    if ty != 2 {
        return None;
    }
    arr[3].as_i64().or_else(|| arr[3].as_u64().map(|n| n as i64))
}

fn nt_bool(bytes: &[u8]) -> Option<bool> {
    let value = rmpv::decode::read_value(&mut &bytes[..]).ok()?;
    let arr = value.as_array()?;
    if arr.len() < 4 {
        return None;
    }
    let ty = arr[2].as_i64().or_else(|| arr[2].as_u64().map(|n| n as i64))?;
    if ty != 0 {
        return None;
    }
    arr[3].as_bool()
}

async fn sync_once(cfg: &SyncConfig) -> Result<usize> {
    if let Err(err) = rehome_store(&cfg.out) {
        println!("rehome skipped: {err}");
    }
    let mut incoming = Vec::new();

    if let Some(from) = &cfg.from {
        println!("reading robot Log Files from {}", from.display());
        incoming.extend(collect_local(from, false)?);
    } else {
        println!("connecting to {} …", cfg.robot);
        incoming.extend(collect_remote(&cfg.robot, &cfg.robot_logs).await?);
    }

    if cfg.ds.is_dir() {
        incoming.extend(collect_local(&cfg.ds, true)?);
    }

    if incoming.is_empty() {
        println!("no Log Files found");
        return Ok(0);
    }

    let stamped = apply_mtimes(&cfg.out, &incoming)?;
    if stamped > 0 {
        println!("restored robot clock on {stamped} Log File(s)");
        if let Err(err) = rehome_store(&cfg.out) {
            println!("rehome skipped: {err}");
        }
    }

    let (sessions, _orphans) = group_sessions(&incoming);
    let mut copied = 0usize;

    for session in &sessions {
        let dest = session_dir(&cfg.out, session);
        if !cfg.dry_run {
            fs::create_dir_all(&dest)?;
        }
        for file in &session.files {
            match &file.source {
                FileSource::Local(src) => {
                    if dest_for(&dest, &file.name, file.size).is_some() {
                        if cfg.dry_run {
                            println!("    {}", file.name);
                        } else {
                            copy_local(src, &dest, &file.name, file.size)?;
                        }
                        copied += 1;
                    }
                }
                FileSource::Remote(_) => {
                    if dest_for(&dest, &file.name, file.size).is_some() {
                        if cfg.dry_run {
                            println!("    {}", file.name);
                            copied += 1;
                        }
                    }
                }
            }
        }
    }

    if !cfg.dry_run && cfg.from.is_none() {
        copied += pull_remote_files(&cfg.robot, &cfg.out, &sessions).await?;
    }

    if copied == 0 {
        println!("up to date ({} Log File(s) already stored)", incoming.len());
    } else {
        println!(
            "synced {copied} Log File(s) into {} Session(s) → {}",
            sessions.len(),
            cfg.out.display()
        );
    }
    if cfg.once {
        match push_cloud(cfg).await {
            Ok(CloudPush::Copied(n)) => {
                if let Some(cloud) = &cfg.cloud {
                    println!("cloud synced {n} Log File(s) → {}", cloud.display());
                }
            }
            Ok(CloudPush::Unavailable) => {
                println!("cloud skipped — no internet or Drive path missing");
            }
            Ok(_) => {}
            Err(err) => println!("cloud sync failed: {err}"),
        }
    }
    Ok(copied)
}

/// Group robot files that start within CLUSTER_SECS into one Session.
/// Driver Station logs attach to the nearest Session within DS_ATTACH_SECS;
/// leftovers are dropped — a FIRST_DS file is not a Session by itself.
fn group_sessions(files: &[IncomingFile]) -> (Vec<SessionPlan>, Vec<IncomingFile>) {
    let mut robot: Vec<&IncomingFile> = files
        .iter()
        .filter(|f| f.kind != FileKind::DriverStation)
        .collect();
    robot.sort_by_key(|f| f.start);

    let mut sessions: Vec<SessionPlan> = Vec::new();
    for file in robot {
        if file.stamped {
            if let Some(existing) = sessions
                .iter_mut()
                .find(|s| s.stamped && (file.start - s.start).abs() <= CLUSTER_SECS)
            {
                existing.files.push(file.clone());
                if file.start < existing.start {
                    existing.start = file.start;
                }
                continue;
            }
        }
        sessions.push(SessionPlan {
            start: file.start,
            stamped: file.stamped,
            files: vec![file.clone()],
        });
    }

    let mut ds: Vec<&IncomingFile> = files
        .iter()
        .filter(|f| f.kind == FileKind::DriverStation)
        .collect();
    ds.sort_by_key(|f| f.start);

    let mut orphans = Vec::new();
    for file in ds {
        if let Some(existing) = sessions
            .iter_mut()
            .filter(|s| s.stamped && (file.start - s.start).abs() <= DS_ATTACH_SECS)
            .min_by_key(|s| (file.start - s.start).abs())
        {
            existing.files.push(file.clone());
        } else {
            orphans.push(file.clone());
        }
    }

    sessions.sort_by_key(|s| s.start);
    (sessions, orphans)
}

fn collect_local(root: &Path, force_ds: bool) -> Result<Vec<IncomingFile>> {
    let mut out = Vec::new();
    visit_local(root, root, force_ds, &mut out)?;
    Ok(out)
}

fn visit_local(
    root: &Path,
    dir: &Path,
    force_ds: bool,
    out: &mut Vec<IncomingFile>,
) -> Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(err) => return Err(format!("reading {}: {err}", dir.display()).into()),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            visit_local(root, &path, force_ds, out)?;
            continue;
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        let Some(kind) = classify_name(&name, force_ds) else {
            continue;
        };
        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
        if size == 0 {
            continue;
        }
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let (start, stamped) = start_from_path(&path, root, mtime);
        out.push(IncomingFile {
            name,
            kind,
            start,
            stamped,
            size,
            source: FileSource::Local(path),
        });
    }
    Ok(())
}

fn classify_name(name: &str, force_ds: bool) -> Option<FileKind> {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".hoot") {
        return Some(FileKind::Hoot);
    }
    if !lower.ends_with(".wpilog") {
        return None;
    }
    if force_ds || lower.contains("first_ds") {
        Some(FileKind::DriverStation)
    } else {
        Some(FileKind::RobotWpilog)
    }
}

fn start_from_path(path: &Path, root: &Path, mtime: SystemTime) -> (i64, bool) {
    if let Some(stamp) = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(parse_stamp)
    {
        return (stamp, true);
    }
    if let Ok(rel) = path.strip_prefix(root) {
        for part in rel.iter() {
            if let Some(stamp) = part.to_str().and_then(parse_stamp) {
                return (stamp, true);
            }
        }
    }
    let start = mtime
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    (start, false)
}

fn parse_stamp(name: &str) -> Option<i64> {
    compact_stamp(name)
        .or_else(|| dashed_stamp(name))
        .or_else(|| short_dashed_stamp(name))
        .or_else(|| dotted_stamp(name))
}

/// WPILIB_20261105_232301 or …_20261105_232301_event_Q15
fn compact_stamp(name: &str) -> Option<i64> {
    let bytes = name.as_bytes();
    if bytes.len() < 15 {
        return None;
    }
    for i in 0..=bytes.len() - 15 {
        if !is_ymd(&bytes[i..i + 8]) {
            continue;
        }
        if bytes[i + 8] != b'_' {
            continue;
        }
        if !is_hms(&bytes[i + 9..i + 15]) {
            continue;
        }
        return ymd_hms_to_unix(
            atoi(&bytes[i..i + 4])?,
            atoi(&bytes[i + 4..i + 6])?,
            atoi(&bytes[i + 6..i + 8])?,
            atoi(&bytes[i + 9..i + 11])?,
            atoi(&bytes[i + 11..i + 13])?,
            atoi(&bytes[i + 13..i + 15])?,
            true,
        );
    }
    None
}

/// akit_2026-11-05_15-23-01
fn dashed_stamp(name: &str) -> Option<i64> {
    let bytes = name.as_bytes();
    if bytes.len() < 19 {
        return None;
    }
    for i in 0..=bytes.len() - 19 {
        if !is_ymd_dashed(&bytes[i..i + 10]) {
            continue;
        }
        if bytes[i + 10] != b'_' {
            continue;
        }
        if !is_hms_sep(&bytes[i + 11..i + 19], b'-') {
            continue;
        }
        return ymd_hms_to_unix(
            atoi(&bytes[i..i + 4])?,
            atoi(&bytes[i + 5..i + 7])?,
            atoi(&bytes[i + 8..i + 10])?,
            atoi(&bytes[i + 11..i + 13])?,
            atoi(&bytes[i + 14..i + 16])?,
            atoi(&bytes[i + 17..i + 19])?,
            false,
        );
    }
    None
}

/// akit_26-10-25_13-22-37 (AdvantageKit short year)
fn short_dashed_stamp(name: &str) -> Option<i64> {
    let bytes = name.as_bytes();
    if bytes.len() < 17 {
        return None;
    }
    for i in 0..=bytes.len() - 17 {
        if !bytes[i..i + 2].iter().all(|c| c.is_ascii_digit())
            || bytes[i + 2] != b'-'
            || !bytes[i + 3..i + 5].iter().all(|c| c.is_ascii_digit())
            || bytes[i + 5] != b'-'
            || !bytes[i + 6..i + 8].iter().all(|c| c.is_ascii_digit())
            || bytes[i + 8] != b'_'
            || !is_hms_sep(&bytes[i + 9..i + 17], b'-')
        {
            continue;
        }
        let year = 2000 + atoi(&bytes[i..i + 2])?;
        return ymd_hms_to_unix(
            year,
            atoi(&bytes[i + 3..i + 5])?,
            atoi(&bytes[i + 6..i + 8])?,
            atoi(&bytes[i + 9..i + 11])?,
            atoi(&bytes[i + 12..i + 14])?,
            atoi(&bytes[i + 15..i + 17])?,
            false,
        );
    }
    None
}

/// Phoenix folder 2026-11-05_15.23.01
fn dotted_stamp(name: &str) -> Option<i64> {
    let bytes = name.as_bytes();
    if bytes.len() < 19 {
        return None;
    }
    for i in 0..=bytes.len() - 19 {
        if !is_ymd_dashed(&bytes[i..i + 10]) {
            continue;
        }
        if bytes[i + 10] != b'_' {
            continue;
        }
        if !is_hms_sep(&bytes[i + 11..i + 19], b'.') {
            continue;
        }
        return ymd_hms_to_unix(
            atoi(&bytes[i..i + 4])?,
            atoi(&bytes[i + 5..i + 7])?,
            atoi(&bytes[i + 8..i + 10])?,
            atoi(&bytes[i + 11..i + 13])?,
            atoi(&bytes[i + 14..i + 16])?,
            atoi(&bytes[i + 17..i + 19])?,
            false,
        );
    }
    None
}

fn is_ymd(b: &[u8]) -> bool {
    b.len() >= 8 && b[..8].iter().all(|c| c.is_ascii_digit())
}

fn is_hms(b: &[u8]) -> bool {
    b.len() >= 6 && b[..6].iter().all(|c| c.is_ascii_digit())
}

fn is_ymd_dashed(b: &[u8]) -> bool {
    b.len() >= 10
        && b[0..4].iter().all(|c| c.is_ascii_digit())
        && b[4] == b'-'
        && b[5..7].iter().all(|c| c.is_ascii_digit())
        && b[7] == b'-'
        && b[8..10].iter().all(|c| c.is_ascii_digit())
}

fn is_hms_sep(b: &[u8], sep: u8) -> bool {
    b.len() >= 8
        && b[0..2].iter().all(|c| c.is_ascii_digit())
        && b[2] == sep
        && b[3..5].iter().all(|c| c.is_ascii_digit())
        && b[5] == sep
        && b[6..8].iter().all(|c| c.is_ascii_digit())
}

fn atoi(b: &[u8]) -> Option<i32> {
    let s = std::str::from_utf8(b).ok()?;
    s.parse().ok()
}

fn ymd_hms_to_unix(y: i32, mo: i32, d: i32, h: i32, mi: i32, s: i32, utc: bool) -> Option<i64> {
    use chrono::TimeZone;
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return None;
    }
    if !(0..=23).contains(&h) || !(0..=59).contains(&mi) || !(0..=60).contains(&s) {
        return None;
    }
    let date = chrono::NaiveDate::from_ymd_opt(y, mo as u32, d as u32)?;
    let time = chrono::NaiveTime::from_hms_opt(h as u32, mi as u32, s as u32)?;
    let naive = date.and_time(time);
    if utc {
        Some(naive.and_utc().timestamp())
    } else {
        chrono::Local
            .from_local_datetime(&naive)
            .single()
            .map(|t| t.timestamp())
    }
}

fn stamp_label(unix: i64) -> String {
    use chrono::TimeZone;
    chrono::Local
        .timestamp_opt(unix, 0)
        .single()
        .map(|t| t.format("%Y-%m-%d_%H-%M-%S").to_string())
        .unwrap_or_else(|| "1970-01-01_00-00-00".into())
}

fn dest_for(dir: &Path, name: &str, size: u64) -> Option<PathBuf> {
    let dest = dir.join(name);
    if dest.is_file() && dest.metadata().map(|m| m.len() == size).unwrap_or(false) {
        return None;
    }
    Some(dest)
}

#[derive(Debug, PartialEq, Eq)]
enum CloudPush {
    Disabled,
    Unavailable,
    UpToDate,
    Copied(usize),
}

async fn internet_up() -> bool {
    for host in ["1.1.1.1", "8.8.8.8"] {
        let ok = tokio::time::timeout(
            Duration::from_secs(2),
            tokio::net::TcpStream::connect((host, 443u16)),
        )
        .await
        .ok()
        .and_then(|r| r.ok())
        .is_some();
        if ok {
            return true;
        }
    }
    false
}

fn cloud_root_ready(cloud: &Path) -> bool {
    if cloud.is_dir() {
        return true;
    }
    cloud
        .parent()
        .is_some_and(|parent| parent.is_dir() && fs::create_dir_all(cloud).is_ok())
}

async fn push_cloud(cfg: &SyncConfig) -> Result<CloudPush> {
    let Some(cloud) = &cfg.cloud else {
        return Ok(CloudPush::Disabled);
    };
    if !cloud_root_ready(cloud) {
        return Ok(CloudPush::Unavailable);
    }
    let dropped = drop_ds_only(cloud)?;
    if dropped > 0 {
        println!("dropped {dropped} Driver Station Log File(s) with no robot Session from cloud");
        remove_empty_dirs(cloud)?;
    }
    if !internet_up().await {
        return Ok(CloudPush::Unavailable);
    }
    let copied = mirror_store(&cfg.out, cloud, cfg.dry_run)?;
    if copied == 0 {
        Ok(CloudPush::UpToDate)
    } else {
        Ok(CloudPush::Copied(copied))
    }
}

fn report_cloud(result: Result<CloudPush>, offline: &mut bool) {
    match result {
        Ok(CloudPush::Copied(n)) => {
            *offline = false;
            println!("cloud synced {n} Log File(s)");
        }
        Ok(CloudPush::Unavailable) => {
            if !*offline {
                println!("cloud skipped — no internet or Drive path missing");
                *offline = true;
            }
        }
        Ok(_) => *offline = false,
        Err(err) => println!("cloud sync failed: {err}"),
    }
}

fn mirror_store(from: &Path, to: &Path, dry_run: bool) -> Result<usize> {
    if !from.is_dir() {
        return Ok(0);
    }
    mirror_walk(from, from, to, dry_run)
}

fn mirror_walk(root: &Path, dir: &Path, to: &Path, dry_run: bool) -> Result<usize> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return Ok(0),
    };
    let mut copied = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            copied += mirror_walk(root, &path, to, dry_run)?;
            continue;
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        if classify_name(&name, false).is_none() {
            continue;
        }
        let size = path.metadata().map(|m| m.len()).unwrap_or(0);
        if size == 0 {
            continue;
        }
        let rel = path.strip_prefix(root).unwrap_or(&path);
        let dest_dir = match rel.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => to.join(parent),
            _ => to.to_path_buf(),
        };
        let Some(_) = dest_for(&dest_dir, &name, size) else {
            continue;
        };
        let dest = dest_dir.join(&name);
        let rel_s = rel.display();
        if dest.exists() {
            println!("    cloud replace {rel_s}");
        } else {
            println!("    cloud {rel_s}");
        }
        if !dry_run {
            fs::create_dir_all(&dest_dir)
                .map_err(|e| format!("creating {}: {e}", dest_dir.display()))?;
            if dest.exists() {
                fs::remove_file(&dest)
                    .map_err(|e| format!("replacing {}: {e}", dest.display()))?;
            }
            fs::copy(&path, &dest)
                .map_err(|e| format!("cloud copy {} → {}: {e}", path.display(), dest.display()))?;
            if let Ok(mtime) = path.metadata().and_then(|m| m.modified()) {
                let _ = fs::File::open(&dest).and_then(|f| f.set_modified(mtime));
            }
        }
        copied += 1;
    }
    Ok(copied)
}

fn session_dir(out: &Path, session: &SessionPlan) -> PathBuf {
    let (day, time) = stamp_parts(session.start);
    out.join(day).join(time)
}

fn stamp_parts(unix: i64) -> (String, String) {
    let label = stamp_label(unix);
    let (day, time) = label.split_once('_').unwrap_or((label.as_str(), "00-00-00"));
    (day.to_string(), time.to_string())
}

fn copy_local(src: &Path, dest_dir: &Path, name: &str, size: u64) -> Result<()> {
    let Some(dest) = dest_for(dest_dir, name, size) else {
        return Ok(());
    };
    if dest.exists() {
        println!("    replace {name}");
    } else {
        println!("    {name}");
    }
    fs::copy(src, &dest)
        .map_err(|e| format!("copying {} → {}: {e}", src.display(), dest.display()))?;
    if let Ok(meta) = src.metadata() {
        if let Ok(mtime) = meta.modified() {
            let _ = fs::File::open(&dest).and_then(|f| f.set_modified(mtime));
        }
    }
    Ok(())
}

fn rehome_store(out: &Path) -> Result<usize> {
    if !out.is_dir() {
        return Ok(0);
    }
    drop_empty_logs(out)?;
    let dropped = drop_ds_only(out)?;
    if dropped > 0 {
        println!("dropped {dropped} Driver Station Log File(s) with no robot Session");
    }
    let files = collect_local(out, false)?;
    let mut moved = 0usize;
    if !files.is_empty() {
        let (sessions, _) = group_sessions(&files);
        for session in &sessions {
            let dest = session_dir(out, session);
            fs::create_dir_all(&dest)?;
            for file in &session.files {
                if let FileSource::Local(src) = &file.source {
                    moved += relocate(src, &dest, &file.name)?;
                }
            }
        }
    }
    remove_empty_dirs(out)?;
    if moved > 0 {
        println!("rehomed {moved} Log File(s) under day folders");
    }
    Ok(moved)
}

fn drop_ds_only(root: &Path) -> Result<usize> {
    drop_ds_only_dir(root)
}

fn drop_ds_only_dir(dir: &Path) -> Result<usize> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return Ok(0),
    };
    let mut files = Vec::new();
    let mut dirs = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            dirs.push(path);
        } else {
            files.push(path);
        }
    }
    let mut dropped = 0usize;
    for child in &dirs {
        dropped += drop_ds_only_dir(child)?;
    }
    let mut has_robot = false;
    let mut ds = Vec::new();
    for path in files {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        match classify_name(name, false) {
            Some(FileKind::DriverStation) => ds.push(path),
            Some(_) => has_robot = true,
            None => {}
        }
    }
    if !has_robot {
        for path in ds {
            fs::remove_file(&path)
                .map_err(|e| format!("deleting {}: {e}", path.display()))?;
            dropped += 1;
        }
    }
    Ok(dropped)
}

fn relocate(src: &Path, dest_dir: &Path, name: &str) -> Result<usize> {
    let dest = dest_dir.join(name);
    if src == dest {
        return Ok(0);
    }
    if dest.exists() {
        fs::remove_file(&dest).map_err(|e| format!("replacing {}: {e}", dest.display()))?;
    }
    fs::rename(src, &dest).map_err(|e| format!("moving {} → {}: {e}", src.display(), dest.display()))?;
    Ok(1)
}

fn drop_empty_logs(root: &Path) -> Result<()> {
    let entries = match fs::read_dir(root) {
        Ok(e) => e,
        Err(_) => return Ok(()),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            drop_empty_logs(&path)?;
            continue;
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let empty = path.metadata().map(|m| m.len() == 0).unwrap_or(false);
        if empty && classify_name(name, false).is_some() {
            let _ = fs::remove_file(&path);
        }
    }
    Ok(())
}

fn remove_empty_dirs(root: &Path) -> Result<()> {
    let entries = match fs::read_dir(root) {
        Ok(e) => e,
        Err(_) => return Ok(()),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            remove_empty_dirs(&path)?;
            if fs::read_dir(&path).map(|i| i.count()).unwrap_or(1) == 0 {
                let _ = fs::remove_dir(&path);
            }
        }
    }
    Ok(())
}

struct AcceptAll;

impl client::Handler for AcceptAll {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        _key: &russh::keys::ssh_key::PublicKey,
    ) -> std::result::Result<bool, Self::Error> {
        Ok(true)
    }
}

async fn connect(host: &str) -> Result<(Handle<AcceptAll>, SftpSession)> {
    let config = client::Config::default();
    let addr = (host, 22u16);
    let stream = tokio::time::timeout(Duration::from_secs(8), tokio::net::TcpStream::connect(addr))
        .await
        .map_err(|_| format!("timed out connecting to {host}:22"))?
        .map_err(|e| format!("connecting to {host}:22: {e}"))?;
    let mut handle = client::connect_stream(std::sync::Arc::new(config), stream, AcceptAll)
        .await
        .map_err(|e| format!("ssh to {host}: {e}"))?;
    let user = env_or("PENGUIN_QUALITY_ROBOT_USER", ROBOT_USER);
    let pass = env_or("PENGUIN_QUALITY_ROBOT_PASSWORD", ROBOT_PASS);
    let ok = handle
        .authenticate_password(&user, &pass)
        .await
        .map_err(|e| format!("auth: {e}"))?;
    if !ok.success() {
        return Err(format!("password auth failed for {user}@{host}").into());
    }
    let channel = handle
        .channel_open_session()
        .await
        .map_err(|e| format!("ssh channel: {e}"))?;
    channel
        .request_subsystem(true, "sftp")
        .await
        .map_err(|e| format!("sftp subsystem: {e}"))?;
    let sftp = SftpSession::new(channel.into_stream())
        .await
        .map_err(|e| format!("sftp session: {e}"))?;
    Ok((handle, sftp))
}

async fn collect_remote(host: &str, remote_dir: &str) -> Result<Vec<IncomingFile>> {
    let (_handle, sftp) = connect(host).await?;
    let mut out = Vec::new();
    list_remote(&sftp, remote_dir, remote_dir, &mut out).await?;
    println!("found {} robot Log Files on {host}", out.len());
    Ok(out)
}

async fn list_remote(
    sftp: &SftpSession,
    root: &str,
    dir: &str,
    out: &mut Vec<IncomingFile>,
) -> Result<()> {
    let entries = sftp
        .read_dir(dir)
        .await
        .map_err(|e| format!("listing {dir}: {e}"))?;
    for entry in entries {
        let name = entry.file_name();
        if name == "." || name == ".." {
            continue;
        }
        let path = if dir.ends_with('/') {
            format!("{dir}{name}")
        } else {
            format!("{dir}/{name}")
        };
        if entry.file_type().is_dir() {
            Box::pin(list_remote(sftp, root, &path, out)).await?;
            continue;
        }
        let Some(kind) = classify_name(&name, false) else {
            continue;
        };
        let attrs = entry.metadata();
        let size = attrs.size.unwrap_or(0);
        if size == 0 {
            continue;
        }
        let mtime = attrs.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let (start, stamped) = start_from_remote(&path, root, &name, mtime);
        out.push(IncomingFile {
            name,
            kind,
            start,
            stamped,
            size,
            source: FileSource::Remote(path),
        });
    }
    Ok(())
}

fn start_from_remote(path: &str, root: &str, name: &str, mtime: SystemTime) -> (i64, bool) {
    if let Some(stamp) = parse_stamp(name) {
        return (stamp, true);
    }
    let rel = path.strip_prefix(root).unwrap_or(path);
    for part in rel.split('/') {
        if let Some(stamp) = parse_stamp(part) {
            return (stamp, true);
        }
    }
    let start = mtime
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    (start, false)
}

async fn pull_remote_files(host: &str, out: &Path, sessions: &[SessionPlan]) -> Result<usize> {
    let needed: Vec<(String, PathBuf, u64, i64)> = sessions
        .iter()
        .flat_map(|s| {
            s.files.iter().filter_map(|f| match &f.source {
                FileSource::Remote(remote) => dest_for(&session_dir(out, s), &f.name, f.size)
                    .map(|dest| (remote.clone(), dest, f.size, f.start)),
                FileSource::Local(_) => None,
            })
        })
        .collect();
    if needed.is_empty() {
        return Ok(0);
    }
    println!("downloading {} file(s) from {host} …", needed.len());
    let (_handle, sftp) = connect(host).await?;
    let mut copied = 0usize;
    for (remote, dest, _size, start) in needed {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        if dest.exists() {
            println!("    replace {} ← {remote}", dest.file_name().unwrap().to_string_lossy());
        } else {
            println!("    {} ← {remote}", dest.file_name().unwrap().to_string_lossy());
        }
        download_file(&sftp, &remote, &dest, start).await?;
        copied += 1;
    }
    Ok(copied)
}

async fn download_file(sftp: &SftpSession, remote: &str, dest: &Path, mtime: i64) -> Result<()> {
    let mut src = sftp
        .open(remote)
        .await
        .map_err(|e| format!("opening {remote}: {e}"))?;
    let tmp = dest.with_extension("part");
    let mut file = tokio::fs::File::create(&tmp)
        .await
        .map_err(|e| format!("creating {}: {e}", tmp.display()))?;
    tokio::io::copy(&mut src, &mut file)
        .await
        .map_err(|e| format!("downloading {remote}: {e}"))?;
    file.flush().await?;
    drop(file);
    if dest.exists() {
        fs::remove_file(dest).map_err(|e| format!("replacing {}: {e}", dest.display()))?;
    }
    fs::rename(&tmp, dest).map_err(|e| format!("renaming {}: {e}", tmp.display()))?;
    set_mtime(dest, mtime);
    Ok(())
}

fn set_mtime(path: &Path, unix: i64) {
    if unix <= 0 {
        return;
    }
    let time = UNIX_EPOCH + Duration::from_secs(unix as u64);
    let _ = fs::OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|f| f.set_modified(time));
}

fn apply_mtimes(out: &Path, files: &[IncomingFile]) -> Result<usize> {
    if !out.is_dir() {
        return Ok(0);
    }
    let mut by_name = HashMap::new();
    for file in files {
        by_name.insert(file.name.clone(), file.start);
    }
    Ok(apply_mtimes_walk(out, &by_name))
}

fn apply_mtimes_walk(dir: &Path, by_name: &HashMap<String, i64>) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut n = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            n += apply_mtimes_walk(&path, by_name);
            continue;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let Some(&unix) = by_name.get(name) else {
            continue;
        };
        let current = path
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64);
        if current != Some(unix) {
            set_mtime(&path, unix);
            n += 1;
        }
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str, kind: FileKind, start: i64) -> IncomingFile {
        IncomingFile {
            name: name.into(),
            kind,
            start,
            stamped: true,
            size: 1,
            source: FileSource::Local(PathBuf::from(name)),
        }
    }

    fn unstamped(name: &str, kind: FileKind, start: i64) -> IncomingFile {
        IncomingFile {
            name: name.into(),
            kind,
            start,
            stamped: false,
            size: 1,
            source: FileSource::Local(PathBuf::from(name)),
        }
    }

    #[test]
    fn parses_wpilib_compact_stamp() {
        let t = parse_stamp("WPILIB_20261105_152301.wpilog").unwrap();
        assert_eq!(t, ymd_hms_to_unix(2026, 11, 5, 15, 23, 1, true).unwrap());
    }

    #[test]
    fn parses_akit_dashed_stamp() {
        let t = parse_stamp("akit_2026-11-05_15-23-01.wpilog").unwrap();
        assert_eq!(stamp_label(t), "2026-11-05_15-23-01");
    }

    #[test]
    fn parses_phoenix_folder_stamp() {
        let t = parse_stamp("2026-11-05_15.23.01").unwrap();
        assert_eq!(stamp_label(t), "2026-11-05_15-23-01");
    }

    #[test]
    fn parses_akit_short_year() {
        let t = parse_stamp("akit_26-10-25_13-22-37.wpilog").unwrap();
        assert_eq!(stamp_label(t), "2026-10-25_13-22-37");
    }

    #[test]
    fn ds_utc_name_matches_local_hoot_day() {
        let hoot = parse_stamp("2026-11-05_16-08-09.hoot").unwrap();
        let ds = parse_stamp("FIRST_DS_20261106_000809.wpilog").unwrap();
        let (hoot_day, hoot_time) = stamp_parts(hoot);
        let (ds_day, ds_time) = stamp_parts(ds);
        assert_eq!(hoot_day, "2026-11-05");
        assert_eq!(hoot_time, "16-08-09");
        assert_eq!(ds_day, hoot_day);
        assert_eq!(ds_time, hoot_time);
    }

    #[test]
    fn same_deploy_clusters() {
        let files = vec![
            file("akit_2026-11-05_15-23-01.wpilog", FileKind::RobotWpilog, 1_000),
            file("rio.hoot", FileKind::Hoot, 1_010),
            file("canivore.hoot", FileKind::Hoot, 1_012),
        ];
        let (sessions, orphans) = group_sessions(&files);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].files.len(), 3);
        assert!(orphans.is_empty());
    }

    #[test]
    fn later_deploy_is_its_own_session() {
        let files = vec![
            file("akit_a.wpilog", FileKind::RobotWpilog, 1_000),
            file("a.hoot", FileKind::Hoot, 1_005),
            file("akit_b.wpilog", FileKind::RobotWpilog, 1_000 + 29),
            file("b.hoot", FileKind::Hoot, 1_000 + 34),
        ];
        let (sessions, _) = group_sessions(&files);
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].files.len(), 2);
        assert_eq!(sessions[1].files.len(), 2);
    }

    #[test]
    fn ds_attaches_to_nearby_session() {
        let files = vec![
            file("akit.wpilog", FileKind::RobotWpilog, 1_000),
            file("FIRST_DS_20261105_152301.wpilog", FileKind::DriverStation, 1_020),
        ];
        let (sessions, orphans) = group_sessions(&files);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].files.len(), 2);
        assert!(orphans.is_empty());
    }

    #[test]
    fn ds_far_away_is_orphan() {
        let files = vec![
            file("akit.wpilog", FileKind::RobotWpilog, 1_000),
            file("FIRST_DS.wpilog", FileKind::DriverStation, 1_000 + 20 * 60),
        ];
        let (sessions, orphans) = group_sessions(&files);
        assert_eq!(sessions.len(), 1);
        assert_eq!(orphans.len(), 1);
    }

    #[test]
    fn drop_ds_only_keeps_sessions_with_robot_logs() {
        let root = std::env::temp_dir().join("pq-drop-ds");
        let _ = fs::remove_dir_all(&root);
        let session = root.join("2026-11-05").join("16-08-09");
        let orphan = root.join("2026-08-08").join("driverstation");
        fs::create_dir_all(&session).unwrap();
        fs::create_dir_all(&orphan).unwrap();
        fs::write(session.join("akit.wpilog"), b"robot").unwrap();
        fs::write(session.join("FIRST_DS_20261105_160809.wpilog"), b"keep").unwrap();
        fs::write(orphan.join("FIRST_DS_20260808_152226.wpilog"), b"gone").unwrap();
        assert_eq!(drop_ds_only(&root).unwrap(), 1);
        remove_empty_dirs(&root).unwrap();
        assert!(session.join("akit.wpilog").is_file());
        assert!(session.join("FIRST_DS_20261105_160809.wpilog").is_file());
        assert!(!orphan.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unstamped_akit_files_are_each_a_session() {
        let files = vec![
            unstamped("akit_238a0c424e5b0193.wpilog", FileKind::RobotWpilog, 1_000),
            unstamped("akit_655e9d5753584540.wpilog", FileKind::RobotWpilog, 1_002),
            unstamped("akit_b72d7a588ed44175.wpilog", FileKind::RobotWpilog, 1_004),
        ];
        let (sessions, _) = group_sessions(&files);
        assert_eq!(sessions.len(), 3);
        assert!(sessions.iter().all(|s| s.files.len() == 1 && !s.stamped));
    }

    #[test]
    fn dest_for_replaces_when_size_changes() {
        let dir = std::env::temp_dir().join("pq-dest-for");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("log.wpilog");
        fs::write(&path, b"abc").unwrap();
        let dest = dest_for(&dir, "log.wpilog", 10).unwrap();
        assert_eq!(dest, path);
        assert!(dest_for(&dir, "log.wpilog", 3).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mirror_store_copies_missing_and_replaces_grown() {
        let root = std::env::temp_dir().join("pq-mirror");
        let from = root.join("from");
        let to = root.join("to");
        let _ = fs::remove_dir_all(&root);
        let session = from.join("2026-11-05").join("16-08-09");
        fs::create_dir_all(&session).unwrap();
        fs::write(session.join("akit.wpilog"), b"abc").unwrap();
        fs::write(session.join("notes.txt"), b"skip").unwrap();
        assert_eq!(mirror_store(&from, &to, false).unwrap(), 1);
        let dest = to.join("2026-11-05").join("16-08-09").join("akit.wpilog");
        assert_eq!(fs::read(&dest).unwrap(), b"abc");
        assert!(!to.join("2026-11-05").join("16-08-09").join("notes.txt").exists());
        assert_eq!(mirror_store(&from, &to, false).unwrap(), 0);
        fs::write(session.join("akit.wpilog"), b"abcdef").unwrap();
        assert_eq!(mirror_store(&from, &to, false).unwrap(), 1);
        assert_eq!(fs::read(&dest).unwrap(), b"abcdef");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn classify_first_ds() {
        assert_eq!(
            classify_name("FIRST_DS_20261105_152301.wpilog", false),
            Some(FileKind::DriverStation)
        );
        assert_eq!(
            classify_name("akit_2026-11-05_15-23-01.wpilog", false),
            Some(FileKind::RobotWpilog)
        );
        assert_eq!(classify_name("canivore.hoot", false), Some(FileKind::Hoot));
    }

    #[test]
    fn fms_bit_is_fourth() {
        assert!(!fms_from_control_word(0));
        assert!(!fms_from_control_word(0b001011)); // enabled + auto + ds
        assert!(fms_from_control_word(FMS_ATTACHED_BIT));
        assert!(fms_from_control_word(0b110000)); // fms + ds
    }
}
