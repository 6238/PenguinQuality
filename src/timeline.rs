//! Day folders and the Timeline index. Log Files are never edited.

use chrono::TimeZone;
use chrono_tz::America::Los_Angeles;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

pub const TIMELINE_FILE: &str = "timeline.json";

/// Bumped when file start/end math changes, so `rebuild` re-reads every Log File.
/// 1: wpilog times come from the robot clock (`SystemStats/EpochTimeMicros`), not the filename,
///    and robot filenames (hoot, unanchored akit) are shifted by the zone the akit logs reveal.
/// 2: `SystemStats/EpochTimeValid` also gates the clock; a clock 14 h+ off its filename is ignored.
/// 3: akit files also record deploy metadata (`/RealMetadata/GitSHA`, `GitBranch`, `GitDirty`,
///    `BuildDate`, `ProjectName`).
const CLOCK_VERSION: u32 = 3;

/// Filename zone offsets are whole quarter hours.
const ZONE_STEP_S: i64 = 15 * 60;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Timeline {
    pub day: String,
    #[serde(default)]
    pub files: Vec<TimelineFile>,
    #[serde(default)]
    pub reports: Vec<TimelineReport>,
    /// Archived deploy snapshots (`deploy-*.json`) present in this Day folder.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deploys: Vec<crate::deploy::DeployInfo>,
    /// `CLOCK_VERSION` the file times were computed with.
    #[serde(default)]
    pub clock: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimelineFile {
    pub name: String,
    pub kind: String,
    pub start: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<i64>,
    pub size: u64,
    /// akit with a robot clock: how far its filename (read as Pacific) is from the real time.
    /// The robot names files in its own zone (SystemCore: UTC).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name_zone_s: Option<i64>,
    /// Robot-named file without a clock: the zone shift already subtracted from start/end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shifted_s: Option<i64>,
    /// Code/deploy metadata extracted from AdvantageKit `/RealMetadata/*` in this log, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deploy: Option<crate::deploy::DeployInfo>,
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

    /// Robot-down stretches between consecutive akit logs inside `[start, end]`:
    /// (one log's end, the next log's start). Overlapping logs give a zero-length gap.
    pub fn akit_gaps(&self, start: i64, end: i64) -> Vec<(i64, i64)> {
        let mut logs: Vec<(i64, i64)> = self
            .files
            .iter()
            .filter(|f| f.kind == "akit")
            .filter_map(|f| Some((f.start, f.end?)))
            .filter(|&(a, b)| b >= start && a <= end)
            .collect();
        logs.sort_unstable();
        logs.windows(2)
            .map(|w| (w[0].1, w[1].0.max(w[0].1)))
            .collect()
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

    /// Best-known deploy metadata for a run spanning `[unix_start, unix_end]`.
    pub fn deploy_at(&self, unix_start: i64, unix_end: Option<i64>) -> Option<crate::deploy::DeployInfo> {
        let end = unix_end.unwrap_or(unix_start).max(unix_start);
        if unix_start > 0 {
            if let Some(f) = self.files.iter().find(|f| {
                f.kind == "akit"
                    && f.deploy.is_some()
                    && f.end.unwrap_or(f.start) >= unix_start - 5
                    && f.start <= end + 5
            }) {
                return f.deploy.clone();
            }
            if let Some(d) = self
                .deploys
                .iter()
                .filter(|d| d.deployed_at_unix.is_some_and(|t| t <= unix_start + 60))
                .max_by_key(|d| d.deployed_at_unix.unwrap_or(0))
            {
                return Some(d.clone());
            }
        }
        None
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
        deploys: crate::deploy::scan_day_deploys(dir)
            .into_iter()
            .map(|a| a.info)
            .collect(),
        clock: CLOCK_VERSION,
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
        // Also moves robot logs into the Day their robot clock says.
        settle_day(&path)?;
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
        ..Default::default()
    });
    timeline.day = day;
    // Times from an older clock version are recomputed, not reused.
    let prev: std::collections::HashMap<(String, u64), TimelineFile> =
        if timeline.clock < CLOCK_VERSION {
            Default::default()
        } else {
            timeline
                .files
                .iter()
                .cloned()
                .map(|f| ((f.name.clone(), f.size), f))
                .collect()
        };
    timeline.clock = CLOCK_VERSION;
    timeline.files = scan_log_files(day_dir, &prev);
    timeline.deploys = crate::deploy::scan_day_deploys(day_dir)
        .into_iter()
        .map(|a| a.info)
        .collect();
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

/// Move robot logs (akit, hoot) whose robot-clock time falls on another Pacific Day into that
/// Day, then rebuild every Timeline involved. Filenames can't pick the Day: the robot may name
/// files in UTC, so an evening Match carries tomorrow's date. Returns the other Days touched.
pub fn settle_day(day_dir: &Path) -> Result<Vec<PathBuf>> {
    let tl = rebuild(day_dir)?;
    let (Some(parent), Some(name)) = (
        day_dir.parent(),
        day_dir.file_name().and_then(|n| n.to_str()),
    ) else {
        return Ok(Vec::new());
    };
    let mut touched: Vec<PathBuf> = Vec::new();
    for f in &tl.files {
        if !matches!(f.kind.as_str(), "akit" | "hoot") {
            continue;
        }
        let want = pacific_day(f.start);
        if want == name || !is_day_name(&want) {
            continue;
        }
        let src = day_dir.join(&f.name);
        // Only a time from the name or the robot clock says where a file belongs, never a
        // copy's modified time.
        if parse_stamp(&f.name).is_none() && wpilog_clock_start(&src).is_none() {
            continue;
        }
        let dest_dir = parent.join(&want);
        let dest = dest_dir.join(&f.name);
        if dest.exists() {
            continue;
        }
        fs::create_dir_all(&dest_dir)?;
        fs::rename(&src, &dest).map_err(|e| format!("moving {} to {want}: {e}", f.name))?;
        println!("  {} → {want} (robot clock)", f.name);
        if !touched.contains(&dest_dir) {
            touched.push(dest_dir);
        }
    }
    if !touched.is_empty() {
        rebuild(day_dir)?;
        for d in &touched {
            rebuild(d)?;
        }
    }
    Ok(touched)
}

/// The Day folders either side of `day_dir` (a robot clock can move a file one Day at most).
pub fn neighbor_days(day_dir: &Path) -> Vec<PathBuf> {
    let (Some(parent), Some(noon)) = (
        day_dir.parent(),
        day_dir
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(day_noon),
    ) else {
        return Vec::new();
    };
    [-86_400, 86_400]
        .iter()
        .map(|d| parent.join(pacific_day(noon + d)))
        .collect()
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
        let cov = file_coverage(&path, &name, fallback_start, stamped.is_some());
        let robot_named = stamped.is_some() && matches!(kind, "akit" | "hoot");
        files.push(TimelineFile {
            name,
            kind: kind.into(),
            start: cov.start,
            end: cov.end,
            size,
            name_zone_s: cov.name_zone_s,
            // Unshifted for now; `apply_name_zone` sets it.
            shifted_s: (robot_named && cov.name_zone_s.is_none() && !cov.anchored).then_some(0),
            deploy: cov.deploy,
        });
    }
    apply_name_zone(&mut files);
    files.sort_by_key(|f| (f.start, f.name.clone()));
    files
}

/// Shift robot-named files without a clock by the filename zone the Day's akit logs show
/// (the most common one), so hoot files line up with clock-anchored akit logs.
fn apply_name_zone(files: &mut [TimelineFile]) {
    let mut counts: std::collections::HashMap<i64, usize> = Default::default();
    for z in files.iter().filter_map(|f| f.name_zone_s) {
        *counts.entry(z).or_default() += 1;
    }
    let zone = counts
        .into_iter()
        .max_by_key(|&(z, n)| (n, -z.abs()))
        .map(|(z, _)| z)
        .unwrap_or(0);
    for f in files.iter_mut() {
        let Some(done) = f.shifted_s else {
            continue;
        };
        let delta = zone - done;
        if delta != 0 {
            f.start -= delta;
            f.end = f.end.map(|e| e - delta);
            f.shifted_s = Some(zone);
        }
    }
}

struct Coverage {
    start: i64,
    end: Option<i64>,
    /// Times came from a clock inside the file, not the filename.
    anchored: bool,
    name_zone_s: Option<i64>,
    deploy: Option<crate::deploy::DeployInfo>,
}

fn file_coverage(path: &Path, name: &str, fallback_start: i64, stamped: bool) -> Coverage {
    let plain = |start, end| Coverage {
        start,
        end,
        anchored: false,
        name_zone_s: None,
        deploy: None,
    };
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".log") && lower.contains("photon") {
        if let Some((first, last)) = photon_log_times(path) {
            let start = if stamped { fallback_start } else { first };
            let end = if stamped {
                start.saturating_add((last - first).max(0))
            } else {
                last
            };
            return plain(start, Some(end));
        }
        return plain(fallback_start, None);
    }
    let wpilog = if lower.ends_with(".wpilog") {
        path.to_path_buf()
    } else if lower.ends_with(".hoot") {
        match hoot_cache_wpilog(path) {
            Some(p) => p,
            None => return plain(fallback_start, None),
        }
    } else {
        return plain(fallback_start, None);
    };
    let Some(times) = wpilog_times(&wpilog) else {
        return plain(fallback_start, None);
    };
    let deploy = times.deploy.clone();
    // The robot clock beats the filename: AdvantageKit names the file when the clock is
    // first set (often a minute after boot), not when logging starts.
    match (times.unix_at(times.min_ts), times.anchor) {
        (Some(start), Some((_, anchor_us))) => {
            // The file is named at about the anchor moment; the gap is the filename's zone.
            let zone = (stamped && lower.contains("akit")).then(|| {
                let diff = fallback_start - anchor_us.div_euclid(1_000_000);
                (diff as f64 / ZONE_STEP_S as f64).round() as i64 * ZONE_STEP_S
            });
            // No time zone is more than 14 h off: a clock that far from its own filename
            // was never really set, so the filename wins.
            if zone.is_some_and(|z| z.abs() > 14 * 3600) {
                return Coverage {
                    start: fallback_start,
                    end: Some(end_from_timestamps(
                        fallback_start,
                        times.min_ts,
                        times.max_ts,
                    )),
                    anchored: false,
                    name_zone_s: None,
                    deploy,
                };
            }
            Coverage {
                start,
                end: times.unix_at(times.max_ts),
                anchored: true,
                name_zone_s: zone,
                deploy,
            }
        }
        _ => Coverage {
            start: fallback_start,
            end: Some(end_from_timestamps(
                fallback_start,
                times.min_ts,
                times.max_ts,
            )),
            anchored: false,
            name_zone_s: None,
            deploy,
        },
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

pub(crate) fn parse_photon_log_line_stamp(line: &str) -> Option<i64> {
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
    let cache = crate::settings::app_data_dir()
        .join("hoot-cache")
        .join(format!("{stem}-{stamp}.wpilog"));
    cache.is_file().then_some(cache)
}

struct WpilogTimes {
    min_ts: u64,
    max_ts: u64,
    /// First trusted robot-clock sample: (log timestamp µs, unix µs).
    anchor: Option<(u64, i64)>,
    /// Code/deploy metadata from `/RealMetadata/*`, if present in the log.
    deploy: Option<crate::deploy::DeployInfo>,
}

impl WpilogTimes {
    /// Unix seconds at log timestamp `ts`, from the robot clock anchor.
    fn unix_at(&self, ts: u64) -> Option<i64> {
        let (at, unix_us) = self.anchor?;
        let us = unix_us + (ts as i64 - at as i64);
        Some(us.div_euclid(1_000_000))
    }
}

/// Start time (unix seconds) of a wpilog's first record from the robot clock, if it logged one.
pub fn wpilog_clock_start(path: &Path) -> Option<i64> {
    let t = wpilog_times(path)?;
    t.unix_at(t.min_ts)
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
    // Robot clock: `EpochTime` (double) or AdvantageKit's `EpochTimeMicros` (int64). Samples
    // before `SystemTimeValid` turns true are a stale clock (e.g. last year's date) and skipped.
    let mut epoch_ids: std::collections::HashMap<u32, bool> = Default::default();
    let mut valid_ids = std::collections::HashSet::new();
    let mut meta_ids: std::collections::HashMap<u32, u8> = Default::default();
    let mut meta_vals: [Option<String>; 5] = Default::default();
    let mut time_valid: Option<bool> = None;
    // First sample after `SystemTimeValid` said true, and first plausible sample at all
    // (used only when the log has no validity flag).
    let mut anchor_valid = None;
    let mut anchor_any = None;
    // AdvantageKit's startup sample is stamped at logger start but read after robotInit
    // (~11-14 s later on CANCMP Q17), so it never anchors.
    let mut startup_sample = true;
    while pos < bytes.len() {
        let Some((entry_id, ts, payload, next)) = read_record(&bytes, pos) else {
            break;
        };
        pos = next;
        if entry_id == 0 {
            if let Some((id, name)) = control_start_name(payload) {
                if name.ends_with("/SystemStats/EpochTime") {
                    epoch_ids.insert(id, false);
                } else if name.ends_with("/SystemStats/EpochTimeMicros") {
                    epoch_ids.insert(id, true);
                } else if name.ends_with("/SystemStats/SystemTimeValid")
                    || name.ends_with("/SystemStats/EpochTimeValid")
                {
                    valid_ids.insert(id);
                } else if name == "/RealMetadata/GitSHA" {
                    meta_ids.insert(id, 0);
                } else if name == "/RealMetadata/GitBranch" {
                    meta_ids.insert(id, 1);
                } else if name == "/RealMetadata/GitDirty" {
                    meta_ids.insert(id, 2);
                } else if name == "/RealMetadata/BuildDate" {
                    meta_ids.insert(id, 3);
                } else if name == "/RealMetadata/ProjectName" {
                    meta_ids.insert(id, 4);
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
        if let Some(&slot) = meta_ids.get(&entry_id) {
            let text = String::from_utf8_lossy(payload).into_owned();
            if !text.trim().is_empty() {
                meta_vals[slot as usize] = Some(text);
            }
            continue;
        }
        if valid_ids.contains(&entry_id) {
            time_valid = payload.first().map(|&b| b != 0);
        } else if anchor_valid.is_none() {
            if let Some(&micros) = epoch_ids.get(&entry_id) {
                if std::mem::take(&mut startup_sample) {
                    continue;
                }
                let unix_us = if micros {
                    payload
                        .get(0..8)
                        .map(|b| i64::from_le_bytes(b.try_into().unwrap()))
                } else {
                    epoch_unix_us(payload)
                };
                // Before 2020 is an unset clock even when nothing says so.
                if let Some(us) = unix_us.filter(|&us| us >= 1_577_836_800_000_000) {
                    if time_valid == Some(true) {
                        anchor_valid = Some((ts, us));
                    } else if anchor_any.is_none() && time_valid.is_none() {
                        anchor_any = Some((ts, us));
                    }
                }
            }
        }
    }
    // A logged validity flag (even one declared after the first clock sample) means only
    // samples it vouched for count.
    let anchor = if valid_ids.is_empty() {
        anchor_any
    } else {
        anchor_valid
    };
    let deploy = crate::deploy::DeployInfo::from_akit_metadata(
        meta_vals[0].as_deref(),
        meta_vals[1].as_deref(),
        meta_vals[2].as_deref(),
        meta_vals[3].as_deref(),
        meta_vals[4].as_deref(),
    );
    any.then_some(WpilogTimes {
        min_ts,
        max_ts,
        anchor,
        deploy,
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

/// A double `EpochTime` sample (seconds or microseconds) as unix microseconds.
fn epoch_unix_us(payload: &[u8]) -> Option<i64> {
    let v = f64::from_le_bytes(payload.get(0..8)?.try_into().ok()?);
    unix_from_epoch_double(v)?;
    Some(if v > 1e14 { v as i64 } else { (v * 1e6) as i64 })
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

pub fn is_crash_dump_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("crash_")
        || lower.starts_with("hs_err_pid")
        || lower.starts_with("replay_pid")
        || lower == "core"
        || lower.starts_with("core.")
        || lower.ends_with(".mdmp")
        || lower.ends_with(".dmp")
}

pub fn log_kind(name: &str) -> Option<&'static str> {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".hoot") {
        return Some("hoot");
    }
    if lower.starts_with("systemcore-os_") && lower.ends_with(".log") {
        return Some("os");
    }
    if is_crash_dump_name(&lower) {
        return Some("crash");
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

/// Pacific-Time clock time (`HH:MM`) for labeling shop Practice Matches.
pub fn pacific_hm(unix: i64) -> Option<String> {
    (unix > 0)
        .then(|| Los_Angeles.timestamp_opt(unix, 0).single())
        .flatten()
        .map(|t| t.format("%H:%M").to_string())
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

    fn start_record(id: u32, name: &str, ty: &str) -> Vec<u8> {
        let mut p = vec![0u8];
        p.extend_from_slice(&id.to_le_bytes());
        for s in [name, ty, ""] {
            p.extend_from_slice(&(s.len() as u32).to_le_bytes());
            p.extend_from_slice(s.as_bytes());
        }
        encode_record(0, 0, &p)
    }

    /// CANCMP Q17 shape: the log starts on a stale clock, the DS sets it a minute in, and the
    /// filename is stamped then. Start/end must come from the robot clock, not the filename.
    #[test]
    fn robot_clock_anchors_wpilog_and_skips_stale_samples() {
        let real: i64 = 1_775_858_279_046_000; // 2026-04-10 14:57:59.046 PDT
        let stale: i64 = 1_734_534_528_187_000; // 2024-12-18, clock not set yet
        let mut b = wpilog_header();
        b.extend(start_record(2, "/SystemStats/EpochTimeMicros", "int64"));
        b.extend(start_record(3, "/SystemStats/SystemTimeValid", "boolean"));
        // The clock sample comes before the validity flag in the same loop.
        b.extend(encode_record(2, 2_550_000, &stale.to_le_bytes()));
        b.extend(encode_record(3, 2_550_000, &[0]));
        b.extend(encode_record(3, 65_450_000, &[1]));
        b.extend(encode_record(2, 65_450_000, &real.to_le_bytes()));
        b.extend(encode_record(1, 206_740_000, &[]));
        let dir = std::env::temp_dir().join("pq-timeline-clock");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let name = "akit_26-04-10_21-58-05_cancmp_q17.wpilog";
        fs::write(dir.join(name), &b).unwrap();
        let stamped = parse_stamp(name).unwrap();
        let cov = file_coverage(&dir.join(name), name, stamped, true);
        // 62.9 s of log before the anchor; 141.29 s after it.
        assert_eq!(cov.start, (real - 62_900_000).div_euclid(1_000_000));
        assert_eq!(cov.end, Some((real + 141_290_000).div_euclid(1_000_000)));
        // The filename is UTC but read as Pacific: 7 h off.
        assert_eq!(cov.name_zone_s, Some(7 * 3600));
        let _ = fs::remove_dir_all(&dir);
    }

    /// CANCMP Q17 log 2: the clock is valid from the start, but the startup sample (1.47 s)
    /// was read ~11 s after its stamp. The steady sample after robotInit anchors.
    #[test]
    fn startup_clock_sample_does_not_anchor() {
        let at_13s: i64 = 1_775_858_438_429_531; // 15:00:38.43 PDT at 13.02 s
        let mut b = wpilog_header();
        b.extend(start_record(2, "/SystemStats/EpochTimeMicros", "int64"));
        b.extend(start_record(3, "/SystemStats/SystemTimeValid", "boolean"));
        b.extend(encode_record(3, 1_469_231, &[1]));
        b.extend(encode_record(
            2,
            1_469_231,
            &(at_13s - 690_881).to_le_bytes(),
        ));
        b.extend(encode_record(2, 13_023_488, &at_13s.to_le_bytes()));
        let dir = std::env::temp_dir().join("pq-timeline-startup");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("akit_26-04-10_22-00-43_cancmp_q17.wpilog");
        fs::write(&path, &b).unwrap();
        // Program start = 13.02 s sample minus 11.55 s: 15:00:26.
        assert_eq!(
            wpilog_clock_start(&path),
            Some((at_13s - (13_023_488 - 1_469_231)).div_euclid(1_000_000))
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn settle_moves_evening_utc_named_logs_to_their_pacific_day() {
        let root = std::env::temp_dir().join("pq-timeline-settle");
        let _ = fs::remove_dir_all(&root);
        let wrong = root.join("2026-04-11");
        fs::create_dir_all(&wrong).unwrap();
        // 00:14 UTC on Apr 11 = 17:14 Pacific on Apr 10; read as Pacific it says Apr 11.
        let hoot = "CANCMP_Q32_rio_2026-04-11_00-14-55.hoot";
        fs::write(wrong.join(hoot), b"x").unwrap();
        // A same-Day akit with a robot clock teaches the 7 h filename zone.
        let real: i64 = 1_775_866_500_000_000; // 2026-04-11 00:15:00 UTC
        let mut b = wpilog_header();
        b.extend(start_record(2, "/SystemStats/EpochTimeMicros", "int64"));
        b.extend(encode_record(2, 1_000_000, &real.to_le_bytes()));
        b.extend(encode_record(
            2,
            2_000_000,
            &(real + 1_000_000).to_le_bytes(),
        ));
        let akit = "akit_26-04-11_00-15-09_cancmp_q32.wpilog";
        fs::write(wrong.join(akit), &b).unwrap();
        let moved = settle_day(&wrong).unwrap();
        let right = root.join("2026-04-10");
        assert_eq!(moved, vec![right.clone()]);
        assert!(right.join(akit).is_file() && right.join(hoot).is_file());
        assert!(Timeline::load(&wrong).unwrap().files.is_empty());
        assert_eq!(Timeline::load(&right).unwrap().files.len(), 2);
        assert!(neighbor_days(&wrong).contains(&right));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn hoot_files_shift_by_the_akit_filename_zone() {
        let file = |name: &str, kind: &str, start, zone, shifted| TimelineFile {
            name: name.into(),
            kind: kind.into(),
            start,
            end: Some(start + 100),
            size: 1,
            name_zone_s: zone,
            shifted_s: shifted,
            deploy: None,
        };
        let mut files = vec![
            file("akit_a.wpilog", "akit", 1_000, Some(25_200), None),
            file("rio.hoot", "hoot", 26_200, None, Some(0)),
            file("ds.wpilog", "ds", 900, None, None),
        ];
        apply_name_zone(&mut files);
        assert_eq!((files[1].start, files[1].shifted_s), (1_000, Some(25_200)));
        assert_eq!(files[2].start, 900, "DS names are already UTC");
        // A rebuild with the same zone leaves the shifted hoot alone.
        apply_name_zone(&mut files);
        assert_eq!(files[1].start, 1_000);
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
            clock: CLOCK_VERSION,
            day: "2026-11-05".into(),
            files: vec![
                TimelineFile {
                    name: "akit_1.wpilog".into(),
                    kind: "akit".into(),
                    start: 1000,
                    end: Some(1050),
                    size: 10,
                    name_zone_s: None,
                    shifted_s: None,
                    deploy: None,
                },
                TimelineFile {
                    name: "akit_2.wpilog".into(),
                    kind: "akit".into(),
                    start: 1065,
                    end: Some(1150),
                    size: 10,
                    name_zone_s: None,
                    shifted_s: None,
                    deploy: None,
                },
                TimelineFile {
                    name: "FIRST_DS_1.wpilog".into(),
                    kind: "ds".into(),
                    start: 995,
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

    #[test]
    fn rebuild_extracts_akit_deploy_metadata_and_indexes_archived_deploys() {
        let root = std::env::temp_dir().join("pq-timeline-deploy-meta");
        let day = root.join("2026-04-10");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&day).unwrap();

        let mut b = wpilog_header();
        b.extend(start_record(10, "/RealMetadata/GitSHA", "string"));
        b.extend(start_record(11, "/RealMetadata/GitBranch", "string"));
        b.extend(start_record(12, "/RealMetadata/GitDirty", "string"));
        b.extend(start_record(13, "/RealMetadata/BuildDate", "string"));
        b.extend(encode_record(10, 1_000_000, b"a1b2c3d4e5f6"));
        b.extend(encode_record(11, 1_000_000, b"feat/intake"));
        b.extend(encode_record(12, 1_000_000, b"Uncomitted changes"));
        b.extend(encode_record(13, 1_000_000, b"2026-04-10 14:30:00 PDT"));
        b.extend(encode_record(1, 5_000_000, &[]));

        let akit_name = "akit_2026-04-10_14-35-00.wpilog";
        fs::write(day.join(akit_name), &b).unwrap();

        let tl = rebuild(&day).unwrap();
        assert_eq!(tl.files.len(), 1);
        let d = tl.files[0].deploy.as_ref().expect("deploy metadata parsed");
        assert_eq!(d.short_sha(), Some("a1b2c3d"));
        assert_eq!(d.git_branch.as_deref(), Some("feat/intake"));
        assert_eq!(d.git_dirty, Some(true));
        assert!(d.deployed_at_unix.is_some());

        let start = tl.files[0].start;
        let resolved = tl.deploy_at(start, tl.files[0].end).unwrap();
        assert_eq!(resolved.short_sha(), Some("a1b2c3d"));

        let _ = fs::remove_dir_all(&root);
    }
}
