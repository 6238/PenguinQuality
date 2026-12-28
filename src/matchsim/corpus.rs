//! Past Log Files the Match Simulator can replay, and "dropping" them into the fake robot as
//! if a Match just ended.
//!
//! A replayed file is a copy with a new name: its time stamp is moved so the Match ends right
//! now, which is what makes Penguin Quality's 15-minute Postmatch auto-load fire. Contents are
//! never changed (ADR 0005); only the sandbox copy is renamed.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{TimeZone, Utc};
use serde::{Deserialize, Serialize};

use crate::report::{self, Ruleset};
use crate::timeline;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Hoot/DS/PhotonVision files that start this long before a robot wpilog (or any time before
/// it ends) belong to the same replay. A Day folder holds back-to-back Matches, so nothing that
/// starts after the robot log ended counts.
const COMPANION_LEAD_S: i64 = 60;
const MAX_DEPTH: usize = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EntryKind {
    /// Has at least one FMS Match.
    Match,
    /// Utility Mode Practice Match (Postmatch without FMS).
    PracticeMatch,
    /// Only Prematch Utility Mode windows.
    Prematch,
    /// Neither; Penguin Quality will sync it but write no Report.
    Log,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileRole {
    Robot,
    Hoot,
    DriverStation,
    Photon,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Span {
    pub event: Option<String>,
    pub match_number: Option<String>,
    pub utility_mode: Option<String>,
    #[serde(default)]
    pub practice_match: bool,
    /// Seconds from the start of the wpilog.
    pub start_s: i64,
    pub end_s: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    /// The first robot wpilog; identifies the entry.
    pub wpilog: PathBuf,
    /// Every robot wpilog of this Match with its unix start (more than one when the robot
    /// rebooted mid-Match).
    pub robot_logs: Vec<(PathBuf, i64)>,
    pub companions: Vec<PathBuf>,
    pub folder: String,
    pub label: String,
    pub kind: EntryKind,
    /// Matches and Utility Modes, in seconds from `start_unix`.
    pub spans: Vec<Span>,
    /// Unix start of the first wpilog (from its name, else its modified time minus its length).
    pub start_unix: i64,
    /// Seconds from `start_unix` to the end of the last wpilog.
    pub duration_s: i64,
}

impl Entry {
    /// Seconds into the wpilog that should land on "now": the end of the last Match (or
    /// Utility Mode), else the end of the log.
    pub fn anchor_s(&self) -> i64 {
        self.spans
            .iter()
            .filter(|s| self.kind != EntryKind::Match || s.match_number.is_some())
            .map(|s| s.end_s)
            .max()
            .unwrap_or(self.duration_s)
    }

    /// The last Utility Mode name, for a Prematch replay.
    pub fn utility_mode(&self) -> Option<&str> {
        self.spans
            .iter()
            .rev()
            .find_map(|s| s.utility_mode.as_deref())
    }

    pub fn match_labels(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for s in &self.spans {
            let Some(n) = s.match_number.as_deref() else {
                continue;
            };
            let label = match &s.event {
                Some(e) if !e.is_empty() => format!("{e} {n}"),
                _ => n.to_string(),
            };
            if !out.contains(&label) {
                out.push(label);
            }
        }
        out
    }

    /// (event, match number) pairs, for clearing old Reports on a replay.
    pub fn matches(&self) -> Vec<(Option<String>, String)> {
        self.spans
            .iter()
            .filter_map(|s| Some((s.event.clone(), s.match_number.clone()?)))
            .collect()
    }
}

pub fn role(name: &str) -> Option<FileRole> {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".hoot") {
        return Some(FileRole::Hoot);
    }
    if lower.ends_with(".log") && lower.contains("photon") {
        return Some(FileRole::Photon);
    }
    if !lower.ends_with(".wpilog") {
        return None;
    }
    if lower.contains("first_ds") {
        Some(FileRole::DriverStation)
    } else if lower.contains("photon") {
        Some(FileRole::Photon)
    } else {
        Some(FileRole::Robot)
    }
}

#[derive(Default, Serialize, Deserialize)]
struct ScanCache {
    /// path -> (size, mtime, spans)
    spans: HashMap<String, (u64, i64, Vec<Span>)>,
}

/// Scan `root` for robot wpilogs and the hoot/DS/PhotonVision files recorded alongside them.
/// `progress` counts wpilogs read. Span results are cached in `cache_file`.
pub fn scan(
    root: &Path,
    ruleset: Option<&Ruleset>,
    cache_file: &Path,
    progress: &AtomicUsize,
) -> Vec<Entry> {
    let mut cache: ScanCache = fs::read_to_string(cache_file)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    let mut dirs = Vec::new();
    collect_dirs(root, 0, &mut dirs);
    let mut out = Vec::new();
    for dir in dirs {
        let Ok(read) = fs::read_dir(&dir) else {
            continue;
        };
        let mut files: Vec<(PathBuf, FileRole, i64)> = Vec::new();
        for e in read.flatten() {
            let p = e.path();
            if !p.is_file() {
                continue;
            }
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(r) = role(&name) else { continue };
            let size = e.metadata().map(|m| m.len()).unwrap_or(0);
            if size == 0 {
                continue;
            }
            files.push((p.clone(), r, file_start(&p)));
        }
        let folder = dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        // Every robot wpilog with its start, length, and Matches (offsets from its own start).
        let mut logs: Vec<(PathBuf, i64, i64, Vec<Span>)> = Vec::new();
        for (wpilog, r, start) in &files {
            if *r != FileRole::Robot {
                continue;
            }
            let duration_s = timeline::wpilog_bounds(wpilog)
                .map(|(a, b)| relative_secs(a, b))
                .unwrap_or(0);
            let start_unix = if timeline_name_stamp(wpilog).is_some() {
                *start
            } else {
                start - duration_s
            };
            let spans = ruleset
                .map(|rs| cached_spans(&mut cache, wpilog, rs))
                .unwrap_or_default();
            progress.fetch_add(1, Ordering::Relaxed);
            logs.push((wpilog.clone(), start_unix, duration_s, spans));
        }
        logs.sort_by_key(|l| l.1);
        for group in group_logs(logs) {
            out.push(build_entry(group, &files, &folder));
        }
    }
    if let Ok(text) = serde_json::to_string(&cache) {
        let _ = fs::write(cache_file, text);
    }
    out.sort_by_key(|e| (e.start_unix, e.wpilog.clone()));
    out
}

type RobotLog = (PathBuf, i64, i64, Vec<Span>);

/// Put logs of the same Match together: a robot that reboots mid-Match writes a second wpilog
/// that carries on the same event and match number shortly after the first ends.
fn group_logs(logs: Vec<RobotLog>) -> Vec<Vec<RobotLog>> {
    const SAME_MATCH_GAP_S: i64 = 10 * 60;
    let keys = |spans: &[Span]| -> Vec<(Option<String>, String)> {
        spans
            .iter()
            .filter_map(|s| Some((s.event.clone(), s.match_number.clone()?)))
            .collect()
    };
    let mut groups: Vec<Vec<RobotLog>> = Vec::new();
    for log in logs {
        let joins = groups.last().is_some_and(|g| {
            let end = g.iter().map(|l| l.1 + l.2).max().unwrap_or(0);
            let prev: Vec<_> = g.iter().flat_map(|l| keys(&l.3)).collect();
            log.1 <= end + SAME_MATCH_GAP_S && keys(&log.3).iter().any(|k| prev.contains(k))
        });
        if joins {
            groups.last_mut().unwrap().push(log);
        } else {
            groups.push(vec![log]);
        }
    }
    groups
}

fn build_entry(group: Vec<RobotLog>, files: &[(PathBuf, FileRole, i64)], folder: &str) -> Entry {
    let start_unix = group.iter().map(|l| l.1).min().unwrap_or(0);
    let end_unix = group.iter().map(|l| l.1 + l.2).max().unwrap_or(start_unix);
    let mut spans: Vec<Span> = group
        .iter()
        .flat_map(|(_, start, _, spans)| {
            let shift = start - start_unix;
            spans.iter().map(move |s| Span {
                start_s: s.start_s + shift,
                end_s: s.end_s + shift,
                ..s.clone()
            })
        })
        .collect();
    spans.sort_by_key(|s| s.start_s);
    let companions: Vec<PathBuf> = files
        .iter()
        .filter(|(_, role, s)| {
            *role != FileRole::Robot && *s >= start_unix - COMPANION_LEAD_S && *s <= end_unix
        })
        .map(|(p, _, _)| p.clone())
        .collect();
    let kind = if spans.iter().any(|s| s.match_number.is_some()) {
        EntryKind::Match
    } else if spans.iter().any(|s| s.practice_match) {
        EntryKind::PracticeMatch
    } else if spans.iter().any(|s| s.utility_mode.is_some()) {
        EntryKind::Prematch
    } else {
        EntryKind::Log
    };
    let first = group[0].0.clone();
    let mut entry = Entry {
        wpilog: first.clone(),
        robot_logs: group.iter().map(|l| (l.0.clone(), l.1)).collect(),
        companions,
        folder: folder.to_string(),
        label: String::new(),
        kind,
        spans,
        start_unix,
        duration_s: end_unix - start_unix,
    };
    entry.label = match kind {
        EntryKind::Match => entry.match_labels().join(", "),
        EntryKind::PracticeMatch => format!(
            "Practice Match · {}",
            entry
                .utility_mode()
                .unwrap_or(report::DEFAULT_PRACTICE_MATCH_MODE)
        ),
        EntryKind::Prematch => format!(
            "Prematch · {}",
            entry.utility_mode().unwrap_or("Utility Mode")
        ),
        EntryKind::Log => first
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("log")
            .to_string(),
    };
    if group.len() > 1 {
        entry
            .label
            .push_str(&format!(" · {} robot logs (rebooted)", group.len()));
    }
    entry
}

fn collect_dirs(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > MAX_DEPTH {
        return;
    }
    out.push(dir.to_path_buf());
    let Ok(read) = fs::read_dir(dir) else { return };
    let mut subs: Vec<PathBuf> = read
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    subs.sort();
    for sub in subs {
        collect_dirs(&sub, depth + 1, out);
    }
}

fn cached_spans(cache: &mut ScanCache, wpilog: &Path, ruleset: &Ruleset) -> Vec<Span> {
    let key = wpilog.display().to_string();
    let meta = fs::metadata(wpilog).ok();
    let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
    let mtime = meta
        .and_then(|m| m.modified().ok())
        .map(unix_of)
        .unwrap_or(0);
    if let Some((s, m, spans)) = cache.spans.get(&key) {
        if *s == size && *m == mtime {
            return spans.clone();
        }
    }
    let min_ts = timeline::wpilog_bounds(wpilog).map(|(a, _)| a).unwrap_or(0);
    let spans: Vec<Span> = report::log_spans(wpilog, ruleset)
        .map(|list| {
            list.into_iter()
                .map(|s| Span {
                    event: s.event,
                    match_number: s.match_number,
                    utility_mode: s.utility_mode,
                    practice_match: s.practice_match,
                    start_s: relative_secs(min_ts, s.start_us),
                    end_s: relative_secs(min_ts, s.end_us),
                })
                .collect()
        })
        .unwrap_or_default();
    cache.spans.insert(key, (size, mtime, spans.clone()));
    spans
}

fn relative_secs(from_us: u64, to_us: u64) -> i64 {
    (to_us.saturating_sub(from_us) / 1_000_000) as i64
}

fn timeline_name_stamp(path: &Path) -> Option<i64> {
    path.file_name()
        .and_then(|n| n.to_str())
        .and_then(timeline::parse_stamp)
}

/// When a file started: the stamp in its name, else its modified time.
fn file_start(path: &Path) -> i64 {
    timeline_name_stamp(path).unwrap_or_else(|| {
        fs::metadata(path)
            .and_then(|m| m.modified())
            .map(unix_of)
            .unwrap_or(0)
    })
}

fn unix_of(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Byte range of the time stamp in `name` (the widest digit-to-digit window that parses to the
/// same time as the whole name).
fn stamp_span(name: &str) -> Option<(usize, usize)> {
    let target = timeline::parse_stamp(name)?;
    let bytes = name.as_bytes();
    for len in (14..=19).rev() {
        if len > bytes.len() {
            continue;
        }
        for i in 0..=bytes.len() - len {
            let j = i + len;
            if !bytes[i].is_ascii_digit() || !bytes[j - 1].is_ascii_digit() {
                continue;
            }
            if !name.is_char_boundary(i) || !name.is_char_boundary(j) {
                continue;
            }
            if timeline::parse_stamp(&name[i..j]) == Some(target) {
                return Some((i, j));
            }
        }
    }
    None
}

/// `name` with its time stamp replaced by `unix` (as a UTC `YYYYMMDD_HHMMSS`, which Penguin
/// Quality reads first). A name without a stamp gets one before its extension.
pub fn restamp(name: &str, unix: i64) -> String {
    let stamp = Utc
        .timestamp_opt(unix, 0)
        .single()
        .map(|t| t.format("%Y%m%d_%H%M%S").to_string())
        .unwrap_or_else(|| "19700101_000000".into());
    if let Some((i, j)) = stamp_span(name) {
        return format!("{}{}{}", &name[..i], stamp, &name[j..]);
    }
    match name.rfind('.') {
        Some(dot) => format!("{}_{}{}", &name[..dot], stamp, &name[dot..]),
        None => format!("{name}_{stamp}"),
    }
}

/// When the last robot log in `dir` ends (unix), so the next replay can start after it.
pub fn robot_logs_end(dir: &Path) -> i64 {
    let Ok(read) = fs::read_dir(dir) else {
        return 0;
    };
    read.flatten()
        .filter_map(|e| {
            let p = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            if role(&name) != Some(FileRole::Robot) {
                return None;
            }
            let start = timeline::parse_stamp(&name)?;
            let len = timeline::wpilog_bounds(&p)
                .map(|(a, b)| relative_secs(a, b))
                .unwrap_or(0);
            Some(start + len)
        })
        .max()
        .unwrap_or(0)
}

/// Pick where a replay lands: the Match ends at `now`, unless that would overlap the previous
/// robot log (a real robot never records two logs at once). Then it starts just after it.
/// Returns (new wpilog start, unix the anchor lands on).
pub fn place(entry: &Entry, now: i64, robot_clock_end: i64) -> (i64, i64) {
    const GAP_S: i64 = 10;
    let start = (now - entry.anchor_s()).max(robot_clock_end + GAP_S);
    (start, start + entry.anchor_s())
}

/// Where the sandbox keeps each source.
pub struct DropDirs<'a> {
    pub robot_logs: &'a Path,
    pub ds: &'a Path,
    pub photon: &'a Path,
}

/// Copy `entry`'s files into the fake robot / DS / PhotonVision folders so the anchor (end of
/// the last Match) lands at `anchor_unix`. Returns the new file names written.
pub fn drop_entry(entry: &Entry, dirs: &DropDirs, anchor_unix: i64) -> Result<Vec<String>> {
    let now = anchor_unix;
    let delta = anchor_unix - (entry.start_unix + entry.anchor_s());
    let mut written = Vec::new();
    let mut all: Vec<PathBuf> = entry.robot_logs.iter().map(|(p, _)| p.clone()).collect();
    all.extend(entry.companions.iter().cloned());
    for src in all {
        let name = src
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or("file has no name")?
            .to_string();
        let role = role(&name).ok_or("not a log file")?;
        let orig_start = entry
            .robot_logs
            .iter()
            .find(|(p, _)| *p == src)
            .map(|(_, t)| *t)
            .unwrap_or_else(|| file_start(&src));
        let new_start = orig_start + delta;
        let new_name = restamp(&name, new_start);
        let dir = match role {
            FileRole::Robot | FileRole::Hoot => dirs.robot_logs,
            FileRole::DriverStation => dirs.ds,
            FileRole::Photon => dirs.photon,
        };
        fs::create_dir_all(dir)?;
        let dest = dir.join(&new_name);
        let tmp = dir.join(format!(".{new_name}.part"));
        fs::copy(&src, &tmp).map_err(|e| format!("copying {}: {e}", src.display()))?;
        let mtime = UNIX_EPOCH + Duration::from_secs(now.max(0) as u64);
        if let Ok(f) = fs::OpenOptions::new().write(true).open(&tmp) {
            let _ = f.set_modified(mtime);
        }
        fs::rename(&tmp, &dest)?;
        written.push(new_name);
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restamp_keeps_name_and_moves_time() {
        for name in [
            "akit_26-03-14_12-30-00_cc_q67.wpilog",
            "rio_2026-03-14_12-30-00.hoot",
            "FRC_20260314_193000_first_ds.wpilog",
            "photonvision-2026-3-4_15-23-01.log",
        ] {
            let new = restamp(name, 1_800_000_000);
            assert_eq!(
                timeline::parse_stamp(&new),
                Some(1_800_000_000),
                "{name} -> {new}"
            );
            let ext = name.rsplit('.').next().unwrap();
            assert!(new.ends_with(ext));
        }
        assert_eq!(
            restamp("akit_26-03-14_12-30-00_cc_q67.wpilog", 1_800_000_000),
            "akit_20270115_080000_cc_q67.wpilog"
        );
    }

    #[test]
    fn restamp_adds_a_stamp_when_missing() {
        let new = restamp("Log_unnamed.wpilog", 1_800_000_000);
        assert_eq!(new, "Log_unnamed_20270115_080000.wpilog");
        assert_eq!(timeline::parse_stamp(&new), Some(1_800_000_000));
    }

    #[test]
    fn place_avoids_overlapping_the_previous_log() {
        let e = Entry {
            wpilog: PathBuf::from("a.wpilog"),
            robot_logs: vec![(PathBuf::from("a.wpilog"), 0)],
            companions: Vec::new(),
            folder: String::new(),
            label: String::new(),
            kind: EntryKind::Match,
            spans: vec![Span {
                event: None,
                match_number: Some("Q1".into()),
                utility_mode: None,
                practice_match: false,
                start_s: 200,
                end_s: 400,
            }],
            start_unix: 0,
            duration_s: 500,
        };
        // Free robot clock: the Match ends now.
        assert_eq!(place(&e, 10_000, 0), (9_600, 10_000));
        // Previous log still "recording" until 9_800: start after it instead.
        assert_eq!(place(&e, 10_000, 9_800), (9_810, 10_210));
    }

    fn span(n: &str, a: i64, b: i64) -> Span {
        Span {
            event: Some("CANCMP".into()),
            match_number: Some(n.into()),
            utility_mode: None,
            practice_match: false,
            start_s: a,
            end_s: b,
        }
    }

    #[test]
    fn reboot_logs_of_one_match_become_one_entry() {
        let logs = vec![
            (
                PathBuf::from("a.wpilog"),
                1_000,
                90,
                vec![span("17", 63, 88)],
            ),
            (
                PathBuf::from("b.wpilog"),
                1_158,
                300,
                vec![span("17", 0, 295)],
            ),
            (
                PathBuf::from("c.wpilog"),
                3_000,
                400,
                vec![span("23", 50, 380)],
            ),
        ];
        let groups = group_logs(logs);
        assert_eq!(groups.len(), 2);
        let e = build_entry(groups[0].clone(), &[], "CANCMP_Q17");
        assert_eq!(e.robot_logs.len(), 2);
        assert_eq!(e.match_labels(), vec!["CANCMP 17"]);
        assert_eq!(e.duration_s, 458);
        // Anchor = end of the Match in the second log, measured from the first log's start.
        assert_eq!(e.anchor_s(), 158 + 295);
    }

    #[test]
    fn roles_match_sync() {
        assert_eq!(role("a.hoot"), Some(FileRole::Hoot));
        assert_eq!(role("x_first_ds.wpilog"), Some(FileRole::DriverStation));
        assert_eq!(role("photonvision-1.log"), Some(FileRole::Photon));
        assert_eq!(role("akit.wpilog"), Some(FileRole::Robot));
        assert_eq!(role("timeline.json"), None);
    }
}
