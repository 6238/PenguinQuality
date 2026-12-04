//! Day folders and the Timeline index. Log Files are never edited.

use chrono::TimeZone;
use chrono_tz::America::Los_Angeles;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

pub const TIMELINE_FILE: &str = "timeline.json";

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Timeline {
    pub day: String,
    #[serde(default)]
    pub files: Vec<TimelineFile>,
    #[serde(default)]
    pub reports: Vec<TimelineReport>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimelineFile {
    pub name: String,
    pub kind: String,
    pub start: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<i64>,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimelineReport {
    pub file: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub match_number: Option<String>,
    pub start: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<i64>,
}

impl Timeline {
    pub fn path(day_dir: &Path) -> PathBuf {
        day_dir.join(TIMELINE_FILE)
    }

    pub fn load(day_dir: &Path) -> Option<Self> {
        let text = fs::read_to_string(Self::path(day_dir)).ok()?;
        serde_json::from_str(&text).ok()
    }

    pub fn save(&self, day_dir: &Path) -> Result<()> {
        fs::create_dir_all(day_dir)?;
        let text = serde_json::to_string_pretty(self)?;
        fs::write(Self::path(day_dir), text)
            .map_err(|e| format!("writing {}: {e}", Self::path(day_dir).display()).into())
    }

    pub fn upsert_report(&mut self, report: TimelineReport) {
        if let Some(existing) = self.reports.iter_mut().find(|r| r.file == report.file) {
            *existing = report;
            return;
        }
        self.reports.push(report);
        self.reports.sort_by_key(|r| r.start);
    }

    pub fn file_start(&self, path: &Path) -> Option<i64> {
        let name = path.file_name()?.to_str()?;
        self.files.iter().find(|f| f.name == name).map(|f| f.start)
    }

    pub fn file_span(&self, path: &Path) -> Option<(i64, i64)> {
        let name = path.file_name()?.to_str()?;
        let f = self.files.iter().find(|f| f.name == name)?;
        Some((f.start, f.end.unwrap_or(f.start)))
    }

    /// Measure coverage and Gaps for one source kind across `[start, end]` (unix seconds).
    pub fn source_coverage(&self, source: &str, start: i64, end: i64) -> SourceCoverage {
        let kind = normalize_source(source);
        let (win_start, win_end) = if end >= start {
            (start, end)
        } else {
            (end, start)
        };
        let window_s = (win_end - win_start) as f64;
        let mut intervals: Vec<(i64, i64)> = Vec::new();
        let mut files = 0usize;

        for f in &self.files {
            if f.kind != kind {
                continue;
            }
            let (fs, fe) = match f.end {
                Some(e) => (f.start, e.max(f.start)),
                None => {
                    // Files without a parsed end (e.g. unconverted .hoot) count if their start
                    // is within or shortly before the window.
                    if f.start >= win_start - 30 * 60 && f.start <= win_end {
                        (f.start.max(win_start), win_end)
                    } else {
                        continue;
                    }
                }
            };
            if fe < win_start || fs > win_end {
                continue;
            }
            files += 1;
            let cs = fs.max(win_start);
            let ce = fe.min(win_end);
            if ce >= cs {
                intervals.push((cs, ce));
            }
        }

        intervals.sort_unstable();
        let mut merged: Vec<(i64, i64)> = Vec::new();
        for (s, e) in intervals {
            if let Some(last) = merged.last_mut() {
                if s <= last.1 {
                    last.1 = last.1.max(e);
                    continue;
                }
            }
            merged.push((s, e));
        }

        let covered_i64: i64 = merged.iter().map(|(s, e)| (e - s).max(0)).sum();
        let mut gaps: Vec<(i64, i64)> = Vec::new();
        let mut cursor = win_start;
        for (s, e) in &merged {
            if *s > cursor {
                gaps.push((cursor, *s));
            }
            cursor = cursor.max(*e);
        }
        if cursor < win_end {
            gaps.push((cursor, win_end));
        }

        let gap_i64: i64 = gaps.iter().map(|(s, e)| (e - s).max(0)).sum();
        let max_gap_i64: i64 = gaps.iter().map(|(s, e)| (e - s).max(0)).max().unwrap_or(0);
        let gap_count = if files == 0 && gaps.is_empty() {
            1
        } else {
            gaps.len()
        };

        SourceCoverage {
            source: kind,
            window_s,
            covered_s: covered_i64 as f64,
            gap_s: gap_i64 as f64,
            max_gap_s: max_gap_i64 as f64,
            gap_count,
            files,
            missing: files == 0,
        }
    }

    /// Measure robot sessions, reboots, and akit Gaps across `[start, end]` (unix seconds).
    pub fn reboot_stats(&self, match_pieces: usize, start: i64, end: i64) -> RebootStats {
        let cov = self.source_coverage("akit", start, end);
        let sessions = cov.files.max(match_pieces);
        let reboots = sessions.saturating_sub(1);
        RebootStats {
            sessions,
            reboots,
            gap_s: cov.gap_s,
            max_gap_s: cov.max_gap_s,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SourceCoverage {
    pub source: String,
    pub window_s: f64,
    pub covered_s: f64,
    pub gap_s: f64,
    pub max_gap_s: f64,
    pub gap_count: usize,
    pub files: usize,
    pub missing: bool,
}

#[derive(Debug, Clone, Default)]
pub struct RebootStats {
    pub sessions: usize,
    pub reboots: usize,
    pub gap_s: f64,
    pub max_gap_s: f64,
}

pub fn normalize_source(source: &str) -> String {
    match source.trim().to_ascii_lowercase().as_str() {
        "rio" | "robot" | "akit" | "systemcore" => "akit".into(),
        "ds" | "driver_station" | "driverstation" => "ds".into(),
        "photon" | "photonvision" => "photon".into(),
        "hoot" | "phoenix" => "hoot".into(),
        other => other.into(),
    }
}

/// Build an in-memory Timeline for a directory without writing `timeline.json`.
pub fn scan_dir_readonly(dir: &Path) -> Timeline {
    if let Some(tl) = Timeline::load(dir) {
        return tl;
    }
    let day = dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("1970-01-01")
        .to_string();
    let prev = std::collections::HashMap::new();
    Timeline {
        day,
        files: scan_log_files(dir, &prev),
        reports: Vec::new(),
    }
}

pub fn pacific_day(unix: i64) -> String {
    stamp_label(unix)
        .split_once('_')
        .map(|(d, _)| d.to_string())
        .unwrap_or_else(|| "1970-01-01".into())
}

#[allow(dead_code)]
pub fn day_dir(library: &Path, unix: i64) -> PathBuf {
    library.join(pacific_day(unix))
}

pub fn is_day_name(name: &str) -> bool {
    let b = name.as_bytes();
    b.len() == 10 && is_ymd_dashed(b)
}

pub fn day_noon(name: &str) -> Option<i64> {
    if !is_day_name(name) {
        return None;
    }
    let b = name.as_bytes();
    ymd_hms_to_unix(
        atoi(&b[0..4])?,
        atoi(&b[5..7])?,
        atoi(&b[8..10])?,
        12,
        0,
        0,
        false,
    )
}

pub fn rebuild_library(library: &Path) -> Result<Vec<String>> {
    let mut days = Vec::new();
    let Ok(entries) = fs::read_dir(library) else {
        return Ok(days);
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !is_day_name(name) {
            continue;
        }
        rebuild(&path)?;
        days.push(name.to_string());
    }
    days.sort();
    Ok(days)
}

/// Rebuild the file list from the Day folder. Existing Reports stay.
pub fn rebuild(day_dir: &Path) -> Result<Timeline> {
    let day = day_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("1970-01-01")
        .to_string();
    let mut timeline = Timeline::load(day_dir).unwrap_or(Timeline {
        day: day.clone(),
        files: Vec::new(),
        reports: Vec::new(),
    });
    timeline.day = day;
    let prev: std::collections::HashMap<(String, u64), TimelineFile> = timeline
        .files
        .iter()
        .cloned()
        .map(|f| ((f.name.clone(), f.size), f))
        .collect();
    timeline.files = scan_log_files(day_dir, &prev);
    let on_disk: std::collections::HashSet<String> = fs::read_dir(day_dir)
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|e| e.file_name().to_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    timeline.reports.retain(|r| on_disk.contains(&r.file));
    timeline.save(day_dir)?;
    Ok(timeline)
}

fn scan_log_files(
    day_dir: &Path,
    prev: &std::collections::HashMap<(String, u64), TimelineFile>,
) -> Vec<TimelineFile> {
    let Ok(entries) = fs::read_dir(day_dir) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(kind) = log_kind(&name) else {
            continue;
        };
        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
        if size == 0 {
            continue;
        }
        let stamped = parse_stamp(&name);
        if stamped.is_some() {
            if let Some(old) = prev.get(&(name.clone(), size)) {
                if old.end.is_some() {
                    files.push(old.clone());
                    continue;
                }
            }
        }
        let fallback_start = stamped.unwrap_or_else(|| {
            entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0)
        });
        let (start, end) = file_coverage(&path, &name, fallback_start, stamped.is_some());
        files.push(TimelineFile {
            name,
            kind: kind.into(),
            start,
            end,
            size,
        });
    }
    files.sort_by_key(|f| (f.start, f.name.clone()));
    files
}

fn file_coverage(
    path: &Path,
    name: &str,
    fallback_start: i64,
    stamped: bool,
) -> (i64, Option<i64>) {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".log") && lower.contains("photon") {
        if let Some((first, last)) = photon_log_times(path) {
            let start = if stamped { fallback_start } else { first };
            let end = if stamped {
                start.saturating_add((last - first).max(0))
            } else {
                last
            };
            return (start, Some(end));
        }
        return (fallback_start, None);
    }
    let wpilog = if lower.ends_with(".wpilog") {
        path.to_path_buf()
    } else if lower.ends_with(".hoot") {
        match hoot_cache_wpilog(path) {
            Some(p) => p,
            None => return (fallback_start, None),
        }
    } else {
        return (fallback_start, None);
    };
    match wpilog_times(&wpilog) {
        Some(times) => {
            let start = if stamped {
                fallback_start
            } else {
                times.epoch_start.unwrap_or(fallback_start)
            };
            let end = if stamped {
                Some(end_from_timestamps(start, times.min_ts, times.max_ts))
            } else {
                times
                    .epoch_end
                    .or_else(|| Some(end_from_timestamps(start, times.min_ts, times.max_ts)))
            };
            (start, end)
        }
        None => (fallback_start, None),
    }
}

/// Extract first and last `[YYYY-MM-DD HH:MM:SS]` line timestamps from a PhotonVision `.log`.
fn photon_log_times(path: &Path) -> Option<(i64, i64)> {
    let text = fs::read_to_string(path).ok()?;
    let mut first = None;
    let mut last = None;
    for line in text.lines() {
        if let Some(ts) = parse_photon_log_line_stamp(line) {
            if first.is_none() {
                first = Some(ts);
            }
            last = Some(ts);
        }
    }
    Some((first?, last?))
}

fn parse_photon_log_line_stamp(line: &str) -> Option<i64> {
    let rest = line.strip_prefix('[')?;
    if rest.len() < 19 {
        return None;
    }
    let b = rest.as_bytes();
    if !is_ymd_dashed(&b[0..10]) || b[10] != b' ' || !is_hms_sep(&b[11..19], b':') {
        return None;
    }
    ymd_hms_to_unix(
        atoi(&b[0..4])?,
        atoi(&b[5..7])?,
        atoi(&b[8..10])?,
        atoi(&b[11..13])?,
        atoi(&b[14..16])?,
        atoi(&b[17..19])?,
        false,
    )
}

/// Map a log-clock range onto unix seconds using the file's first sample as `file_start`.
pub fn map_range(path: &Path, file_start: i64, t0: u64, t1: u64) -> Option<(i64, i64)> {
    let times = wpilog_times(path)?;
    let min_ts = times.min_ts;
    Some((
        map_ts(file_start, min_ts, t0),
        map_ts(file_start, min_ts, t1),
    ))
}

/// First and last record timestamps (microseconds) in a wpilog.
pub fn wpilog_bounds(path: &Path) -> Option<(u64, u64)> {
    wpilog_times(path).map(|t| (t.min_ts, t.max_ts))
}

pub fn end_from_timestamps(file_start: i64, min_ts: u64, max_ts: u64) -> i64 {
    const UNIX_MICROS: u64 = 1_000_000_000_000_000;
    if min_ts >= UNIX_MICROS {
        (max_ts / 1_000_000) as i64
    } else {
        file_start.saturating_add(max_ts.saturating_sub(min_ts) as i64 / 1_000_000)
    }
}

fn map_ts(file_start: i64, min_ts: u64, ts: u64) -> i64 {
    const UNIX_MICROS: u64 = 1_000_000_000_000_000;
    if min_ts >= UNIX_MICROS {
        (ts / 1_000_000) as i64
    } else {
        file_start.saturating_add(ts.saturating_sub(min_ts) as i64 / 1_000_000)
    }
}

fn hoot_cache_wpilog(hoot: &Path) -> Option<PathBuf> {
    let stamp = hoot
        .metadata()
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())?;
    let stem = hoot.file_stem()?.to_str()?;
    let cache = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("PenguinQuality")
        .join("hoot-cache")
        .join(format!("{stem}-{stamp}.wpilog"));
    cache.is_file().then_some(cache)
}

struct WpilogTimes {
    min_ts: u64,
    max_ts: u64,
    epoch_start: Option<i64>,
    epoch_end: Option<i64>,
}

fn wpilog_times(path: &Path) -> Option<WpilogTimes> {
    let bytes = fs::read(path).ok()?;
    if bytes.len() < 12 || &bytes[0..6] != b"WPILOG" {
        return None;
    }
    let version = u16::from_le_bytes([bytes[6], bytes[7]]);
    if version >> 8 != 1 {
        return None;
    }
    let extra_len = u32::from_le_bytes(bytes[8..12].try_into().ok()?) as usize;
    let mut pos = 12usize.checked_add(extra_len)?;
    if pos > bytes.len() {
        return None;
    }
    let mut min_ts = u64::MAX;
    let mut max_ts = 0u64;
    let mut any = false;
    let mut epoch_ids = std::collections::HashSet::new();
    let mut epoch_start = None;
    let mut epoch_end = None;
    while pos < bytes.len() {
        let Some((entry_id, ts, payload, next)) = read_record(&bytes, pos) else {
            break;
        };
        pos = next;
        if entry_id == 0 {
            if let Some((id, name)) = control_start_name(payload) {
                if name == "/SystemStats/EpochTime" || name.ends_with("/SystemStats/EpochTime") {
                    epoch_ids.insert(id);
                }
            }
            continue;
        }
        // A corrupt record (seen on a log cut by a mid-Match reboot) can carry a timestamp
        // centuries out. No robot log runs a day, so ignore jumps past that.
        const MAX_SPAN_US: u64 = 24 * 3600 * 1_000_000;
        if any && ts > min_ts.saturating_add(MAX_SPAN_US) {
            continue;
        }
        any = true;
        min_ts = min_ts.min(ts);
        max_ts = max_ts.max(ts);
        if epoch_ids.contains(&entry_id) {
            if let Some(unix) = epoch_unix(payload) {
                if epoch_start.is_none() {
                    epoch_start = Some(unix);
                }
                epoch_end = Some(unix);
            }
        }
    }
    any.then_some(WpilogTimes {
        min_ts,
        max_ts,
        epoch_start,
        epoch_end,
    })
}

fn control_start_name(payload: &[u8]) -> Option<(u32, String)> {
    if payload.first() != Some(&0) || payload.len() < 13 {
        return None;
    }
    let id = u32::from_le_bytes(payload[1..5].try_into().ok()?);
    let mut p = 5usize;
    let nlen = u32::from_le_bytes(payload[p..p + 4].try_into().ok()?) as usize;
    p += 4;
    if p + nlen > payload.len() {
        return None;
    }
    let name = String::from_utf8_lossy(&payload[p..p + nlen]).into_owned();
    Some((id, name))
}

fn epoch_unix(payload: &[u8]) -> Option<i64> {
    if payload.len() < 8 {
        return None;
    }
    let v = f64::from_le_bytes(payload[0..8].try_into().ok()?);
    unix_from_epoch_double(v)
}

fn unix_from_epoch_double(v: f64) -> Option<i64> {
    if !v.is_finite() || v <= 0.0 {
        return None;
    }
    let secs = if v > 1e14 { v / 1_000_000.0 } else { v };
    if secs < 1_000_000_000.0 {
        return None;
    }
    Some(secs as i64)
}

fn read_record(bytes: &[u8], mut pos: usize) -> Option<(u32, u64, &[u8], usize)> {
    if pos >= bytes.len() {
        return None;
    }
    let header = bytes[pos];
    pos += 1;
    let entry_len = (header & 0x3) as usize + 1;
    let size_len = ((header >> 2) & 0x3) as usize + 1;
    let ts_len = ((header >> 4) & 0x7) as usize + 1;
    let need = entry_len + size_len + ts_len;
    if pos + need > bytes.len() {
        return None;
    }
    let entry_id = read_uint(&bytes[pos..pos + entry_len]) as u32;
    pos += entry_len;
    let payload_len = read_uint(&bytes[pos..pos + size_len]) as usize;
    pos += size_len;
    let timestamp = read_uint(&bytes[pos..pos + ts_len]);
    pos += ts_len;
    if pos.checked_add(payload_len)? > bytes.len() {
        return None;
    }
    let payload = &bytes[pos..pos + payload_len];
    pos += payload_len;
    Some((entry_id, timestamp, payload, pos))
}

fn read_uint(bytes: &[u8]) -> u64 {
    let mut n = 0u64;
    for (i, b) in bytes.iter().enumerate() {
        n |= (*b as u64) << (8 * i);
    }
    n
}

pub fn log_kind(name: &str) -> Option<&'static str> {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".hoot") {
        return Some("hoot");
    }
    if lower.ends_with(".log") && lower.contains("photon") {
        return Some("photon");
    }
    if !lower.ends_with(".wpilog") {
        return None;
    }
    if lower.contains("first_ds") {
        Some("ds")
    } else if lower.contains("photon") {
        Some("photon")
    } else {
        Some("akit")
    }
}

pub fn parse_stamp(name: &str) -> Option<i64> {
    compact_stamp(name)
        .or_else(|| dashed_stamp(name))
        .or_else(|| flex_dashed_stamp(name))
        .or_else(|| short_dashed_stamp(name))
        .or_else(|| dotted_stamp(name))
}

pub fn stamp_label(unix: i64) -> String {
    Los_Angeles
        .timestamp_opt(unix, 0)
        .single()
        .map(|t| t.format("%Y-%m-%d_%H-%M-%S").to_string())
        .unwrap_or_else(|| "1970-01-01_00-00-00".into())
}

/// WPILIB_20261105_232301 — Driver Station names are UTC.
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

/// akit_2026-11-05_15-23-01 — Pacific wall clock.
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

/// photonvision-2026-4-5_15-23-01.log — 1 or 2 digit month/day, Pacific wall clock.
fn flex_dashed_stamp(name: &str) -> Option<i64> {
    let bytes = name.as_bytes();
    for i in 0..bytes.len() {
        if i + 17 > bytes.len() {
            break;
        }
        if !bytes[i..i + 4].iter().all(|c| c.is_ascii_digit()) || bytes[i + 4] != b'-' {
            continue;
        }
        let mut p = i + 5;
        let mo_start = p;
        while p < bytes.len() && bytes[p].is_ascii_digit() && p - mo_start < 2 {
            p += 1;
        }
        if p == mo_start || p >= bytes.len() || bytes[p] != b'-' {
            continue;
        }
        let mo = atoi(&bytes[mo_start..p])?;
        p += 1;
        let d_start = p;
        while p < bytes.len() && bytes[p].is_ascii_digit() && p - d_start < 2 {
            p += 1;
        }
        if p == d_start || p >= bytes.len() || bytes[p] != b'_' {
            continue;
        }
        let d = atoi(&bytes[d_start..p])?;
        p += 1;
        if p + 8 > bytes.len() || !is_hms_sep(&bytes[p..p + 8], b'-') {
            continue;
        }
        return ymd_hms_to_unix(
            atoi(&bytes[i..i + 4])?,
            mo,
            d,
            atoi(&bytes[p..p + 2])?,
            atoi(&bytes[p + 3..p + 5])?,
            atoi(&bytes[p + 6..p + 8])?,
            false,
        );
    }
    None
}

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

pub fn ymd_hms_to_unix(y: i32, mo: i32, d: i32, h: i32, mi: i32, s: i32, utc: bool) -> Option<i64> {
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
        Los_Angeles
            .from_local_datetime(&naive)
            .single()
            .map(|t| t.timestamp())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn ds_utc_name_matches_pacific_hoot_day() {
        let hoot = parse_stamp("2026-11-05_16-08-09.hoot").unwrap();
        let ds = parse_stamp("FIRST_DS_20261106_000809.wpilog").unwrap();
        assert_eq!(pacific_day(hoot), "2026-11-05");
        assert_eq!(pacific_day(ds), pacific_day(hoot));
        assert_eq!(stamp_label(hoot), stamp_label(ds));
    }

    fn tiny_wpilog(ts: &[u64]) -> Vec<u8> {
        let mut bytes = wpilog_header();
        for t in ts {
            bytes.extend(encode_record(1, *t, &[]));
        }
        bytes
    }

    fn wpilog_header() -> Vec<u8> {
        let mut bytes = b"WPILOG".to_vec();
        bytes.extend_from_slice(&0x0100u16.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes
    }

    fn encode_record(entry_id: u32, ts: u64, payload: &[u8]) -> Vec<u8> {
        let mut rec = vec![0x3F];
        rec.extend_from_slice(&entry_id.to_le_bytes());
        rec.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        rec.extend_from_slice(&(ts as u32).to_le_bytes());
        rec.extend_from_slice(payload);
        rec
    }

    #[test]
    fn epoch_double_accepts_unix_seconds_or_micros() {
        assert_eq!(unix_from_epoch_double(1_791_312_127.0), Some(1_791_312_127));
        assert_eq!(
            unix_from_epoch_double(1_791_312_127_849_488.0),
            Some(1_791_312_127)
        );
        assert_eq!(unix_from_epoch_double(42.0), None);
    }

    #[test]
    fn relative_timestamps_add_duration_to_filename_start() {
        assert_eq!(end_from_timestamps(1_000, 2_000_000, 5_000_000), 1_003);
    }

    #[test]
    fn unix_micro_timestamps_use_absolute_end() {
        let min = 1_793_923_689_000_000;
        let max = min + 5_000_000;
        assert_eq!(end_from_timestamps(0, min, max), 1_793_923_694);
    }

    #[test]
    fn rebuild_fills_end_from_wpilog_span() {
        let root = std::env::temp_dir().join("pq-timeline-end");
        let day = root.join("2026-11-05");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&day).unwrap();
        let start = parse_stamp("akit_2026-11-05_15-23-01.wpilog").unwrap();
        fs::write(
            day.join("akit_2026-11-05_15-23-01.wpilog"),
            tiny_wpilog(&[2_000_000, 5_000_000]),
        )
        .unwrap();
        let tl = rebuild(&day).unwrap();
        assert_eq!(tl.files.len(), 1);
        assert_eq!(tl.files[0].end, Some(start + 3));
        let again = rebuild(&day).unwrap();
        assert_eq!(again.files[0].end, Some(start + 3));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rebuild_indexes_log_files_and_keeps_reports() {
        let root = std::env::temp_dir().join("pq-timeline-rebuild");
        let day = root.join("2026-11-05");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&day).unwrap();
        fs::write(day.join("akit_2026-11-05_15-23-01.wpilog"), b"robot").unwrap();
        fs::write(day.join("postmatch-cc-Q67.json"), b"{}").unwrap();
        let mut tl = rebuild(&day).unwrap();
        assert_eq!(tl.files.len(), 1);
        assert_eq!(tl.files[0].kind, "akit");
        tl.upsert_report(TimelineReport {
            file: "postmatch-cc-Q67.json".into(),
            kind: "postmatch".into(),
            event: Some("cc".into()),
            match_number: Some("Q67".into()),
            start: 1,
            end: None,
        });
        tl.save(&day).unwrap();
        let loaded = rebuild(&day).unwrap();
        assert_eq!(loaded.reports.len(), 1);
        assert_eq!(loaded.reports[0].match_number.as_deref(), Some("Q67"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn photon_log_kind_stamp_and_line_coverage() {
        assert_eq!(
            log_kind("photonvision-2026-4-5_15-23-01.log"),
            Some("photon")
        );
        assert_eq!(
            log_kind("photon_2026-11-05_15-23-01.wpilog"),
            Some("photon")
        );
        let t = parse_stamp("photonvision-2026-4-5_15-23-01.log").unwrap();
        assert_eq!(stamp_label(t), "2026-04-05_15-23-01");

        let root = std::env::temp_dir().join("pq-timeline-photon");
        let day = root.join("2026-04-05");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&day).unwrap();
        fs::write(
            day.join("photonvision-2026-4-5_15-23-01.log"),
            "[2026-04-05 15:23:01] [General] [INFO] start\n\
             [2026-04-05 15:25:31] [General] [INFO] end\n",
        )
        .unwrap();
        let tl = rebuild(&day).unwrap();
        assert_eq!(tl.files.len(), 1);
        assert_eq!(tl.files[0].kind, "photon");
        assert_eq!(tl.files[0].start, t);
        assert_eq!(tl.files[0].end, Some(t + 150));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn source_coverage_measures_gaps_and_reboots() {
        let tl = Timeline {
            day: "2026-11-05".into(),
            files: vec![
                TimelineFile {
                    name: "akit_1.wpilog".into(),
                    kind: "akit".into(),
                    start: 1000,
                    end: Some(1050),
                    size: 10,
                },
                TimelineFile {
                    name: "akit_2.wpilog".into(),
                    kind: "akit".into(),
                    start: 1065,
                    end: Some(1150),
                    size: 10,
                },
                TimelineFile {
                    name: "FIRST_DS_1.wpilog".into(),
                    kind: "ds".into(),
                    start: 995,
                    end: Some(1160),
                    size: 10,
                },
            ],
            reports: vec![],
        };

        let ds = tl.source_coverage("ds", 1000, 1150);
        assert!(!ds.missing);
        assert_eq!(ds.gap_s, 0.0);
        assert_eq!(ds.files, 1);

        let photon = tl.source_coverage("photon", 1000, 1150);
        assert!(photon.missing);
        assert_eq!(photon.gap_s, 150.0);
        assert_eq!(photon.max_gap_s, 150.0);
        assert_eq!(photon.gap_count, 1);

        let rio = tl.source_coverage("rio", 1000, 1150);
        assert!(!rio.missing);
        assert_eq!(rio.files, 2);
        assert_eq!(rio.gap_s, 15.0);
        assert_eq!(rio.max_gap_s, 15.0);
        assert_eq!(rio.gap_count, 1);

        let reboot = tl.reboot_stats(2, 1000, 1150);
        assert_eq!(reboot.sessions, 2);
        assert_eq!(reboot.reboots, 1);
        assert_eq!(reboot.gap_s, 15.0);
        assert_eq!(reboot.max_gap_s, 15.0);
    }
}
