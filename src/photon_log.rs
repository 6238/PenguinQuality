//! PhotonVision coprocessor Log Files, read for what the robot log can't see.
//!
//! The robot only learns that a camera went away. The coprocessor's own log says why: the
//! log stops and a fresh boot follows (lost power), PhotonVision restarts on a machine that
//! stayed up (crash), or PhotonVision keeps running but loses SystemCore (network).
//!
//! Coprocessors without a clock battery log in the wrong year, so a log is tied to a Match by
//! the field data PhotonVision records (`Event: cc, Match: Q67`) and lined up with the robot's
//! clock by matching its enable/disable changes to the robot's.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use crate::timeline;

/// Logs stamped before this were written by a coprocessor with no real time.
const SANE_UNIX: i64 = 1_735_689_600; // 2025-01-01
/// A boot whose first log line comes this soon after power-up is a fresh power-up.
const FRESH_BOOT_S: i64 = 120;
/// How close (seconds) a coprocessor event must be to a dropout to explain it. PhotonVision
/// stamps whole seconds and sees robot state changes a little late.
const NEAR_S: f64 = 5.0;
/// How much of a log's end can vanish when the power is cut before it's flushed to disk.
const LOST_TAIL_S: f64 = 90.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mode {
    pub enabled: bool,
    pub auto: bool,
    pub fms: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PvEvent {
    NtLost,
    NtConnected,
    EthernetDown,
    Error(String),
    CameraConnecting(String),
    BadFrame(String),
}

#[derive(Debug, Clone)]
pub struct PvSession {
    pub path: PathBuf,
    pub version: Option<String>,
    /// How long the coprocessor had been up when PhotonVision started.
    pub uptime_s: Option<i64>,
    /// First and last line, on the coprocessor's clock (unix seconds, read as Pacific).
    pub start: i64,
    pub end: i64,
    /// (event, match) as PhotonVision heard them from the field, e.g. ("cc", "Q67").
    pub matches: Vec<(String, String)>,
    pub transitions: Vec<(i64, Mode)>,
    pub events: Vec<(i64, PvEvent)>,
}

impl PvSession {
    pub fn clock_ok(&self) -> bool {
        self.start >= SANE_UNIX
    }

    pub fn fresh_boot(&self) -> Option<bool> {
        self.uptime_s.map(|u| u < FRESH_BOOT_S)
    }

    fn file_name(&self) -> &str {
        self.path.file_name().and_then(|n| n.to_str()).unwrap_or("")
    }
}

pub fn is_photon_log(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".log") && lower.contains("photon")
}

pub fn parse(path: &Path) -> Option<PvSession> {
    let bytes = fs::read(path).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    parse_text(path, &text)
}

fn parse_text(path: &Path, text: &str) -> Option<PvSession> {
    let mut s = PvSession {
        path: path.to_path_buf(),
        version: None,
        uptime_s: None,
        start: 0,
        end: 0,
        matches: Vec::new(),
        transitions: Vec::new(),
        events: Vec::new(),
    };
    let mut first = None;
    let mut last = None;
    for raw in text.lines() {
        let line = raw.trim_matches('\0');
        if s.uptime_s.is_none() {
            if let Some(rest) = line.trim().strip_prefix("System Uptime:") {
                s.uptime_s = parse_uptime(rest);
                continue;
            }
        }
        let Some(t) = timeline::parse_photon_log_line_stamp(line) else {
            continue;
        };
        first.get_or_insert(t);
        last = Some(t);
        if s.version.is_none() {
            if let Some(v) = after(line, "Starting PhotonVision version ") {
                s.version = v.split_whitespace().next().map(str::to_string);
                continue;
            }
        }
        if line.contains("ROBOT TRANSITIONED MODES!") {
            if let Some(mode) = line.rsplit_once(" to ").and_then(|(_, to)| parse_mode(to)) {
                s.transitions.push((t, mode));
            }
        } else if let Some(rest) = after(line, "Event: ") {
            if let Some(tag) = parse_match_tag(rest) {
                if !s.matches.contains(&tag) {
                    s.matches.push(tag);
                }
            }
        } else if line.contains("NT lost connection") {
            s.events.push((t, PvEvent::NtLost));
        } else if line.contains("CONNECTED NT4 to") && !line.contains("DISCONNECTED") {
            s.events.push((t, PvEvent::NtConnected));
        } else if line.contains("is disconnected, check Ethernet") {
            s.events.push((t, PvEvent::EthernetDown));
        } else if line.contains("invalid JPEG image received from camera") {
            s.events.push((t, PvEvent::BadFrame(camera_name(line))));
        } else if line.contains("Attempting to connect to USB camera") {
            s.events
                .push((t, PvEvent::CameraConnecting(camera_name(line))));
        } else if line.contains("[ERROR]")
            && (line.contains("Exception") || line.contains("Uncaught"))
            && !line.contains("[WebServer")
        {
            let msg = line.split("[ERROR]").nth(1).unwrap_or("").trim();
            s.events
                .push((t, PvEvent::Error(msg.chars().take(160).collect())));
        }
    }
    s.start = first?;
    s.end = last?;
    Some(s)
}

fn after<'a>(line: &'a str, marker: &str) -> Option<&'a str> {
    line.find(marker).map(|i| &line[i + marker.len()..])
}

/// "0 days, 00:00:13" → 13.
fn parse_uptime(rest: &str) -> Option<i64> {
    let rest = rest.trim();
    let (days, hms) = match rest.split_once("days,") {
        Some((d, hms)) => (d.trim().parse::<i64>().ok()?, hms.trim()),
        None => (0, rest),
    };
    let mut parts = hms.split(':').map(|p| p.trim().parse::<i64>().ok());
    let (h, m, sec) = (parts.next()??, parts.next()??, parts.next()??);
    Some(days * 86_400 + h * 3600 + m * 60 + sec)
}

/// `NtControlWord[m_enabled=true, m_autonomous=false, ..., m_fmsAttached=true, ...]`.
fn parse_mode(word: &str) -> Option<Mode> {
    let flag = |name: &str| -> Option<bool> {
        let v = after(word, &format!("{name}="))?;
        Some(v.starts_with("true"))
    };
    Some(Mode {
        enabled: flag("m_enabled")?,
        auto: flag("m_autonomous")?,
        fms: flag("m_fmsAttached")?,
    })
}

/// "cc, Match: Q67, Replay: 1, Station: RED2" → ("cc", "Q67"). Match 0 means none.
fn parse_match_tag(rest: &str) -> Option<(String, String)> {
    let (event, more) = rest.split_once(',')?;
    let m = after(more, "Match: ")?.split(',').next()?.trim();
    if match_digits(m).is_none_or(|n| n == 0) {
        return None;
    }
    Some((event.trim().to_string(), m.to_string()))
}

fn match_digits(m: &str) -> Option<u32> {
    m.trim_start_matches(|c: char| !c.is_ascii_digit())
        .parse()
        .ok()
}

/// "... CS: WARNING 30: SIDE: invalid JPEG ..." or "... [INFO] FRONT: Attempting ..." → camera.
fn camera_name(line: &str) -> String {
    let body = line.rsplit("] ").next().unwrap_or(line);
    let body = match body.strip_prefix("CS: ") {
        Some(b) => b.split_once(": ").map(|(_, b)| b).unwrap_or(b),
        None => body,
    };
    body.split(':').next().unwrap_or("").trim().to_string()
}

// --- finding the logs ------------------------------------------------------------------------

type Cached = (SystemTime, Option<Arc<PvSession>>);
static CACHE: Mutex<Option<HashMap<PathBuf, Cached>>> = Mutex::new(None);

fn parse_cached(path: &Path) -> Option<Arc<PvSession>> {
    let mtime = fs::metadata(path).and_then(|m| m.modified()).ok()?;
    let mut guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    if let Some((t, s)) = map.get(path) {
        if *t == mtime {
            return s.clone();
        }
    }
    let parsed = parse(path).map(Arc::new);
    map.insert(path.to_path_buf(), (mtime, parsed.clone()));
    parsed
}

/// PhotonVision logs that could belong to a Match filed in `day`: the Day's own, plus every
/// log filed under a pre-2025 Day (a coprocessor with no clock) in this Library, the local
/// Library, and sibling season folders. Same file in two places counts once.
pub fn sessions_near(day: &Path) -> Vec<Arc<PvSession>> {
    let mut dirs = vec![day.to_path_buf()];
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(lib) = day.parent() {
        roots.push(lib.to_path_buf());
        if let Some(seasons) = lib.parent() {
            if let Ok(entries) = fs::read_dir(seasons) {
                roots.extend(entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()));
            }
        }
    }
    roots.push(crate::sync::library_dir());
    for root in roots {
        let Ok(entries) = fs::read_dir(&root) else {
            continue;
        };
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let unclocked = timeline::is_day_name(&name)
                && timeline::day_noon(&name).is_some_and(|t| t < SANE_UNIX);
            if unclocked && !dirs.contains(&e.path()) {
                dirs.push(e.path());
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for dir in dirs {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(is_photon_log)
            })
            .collect();
        paths.sort();
        for p in paths {
            let key = p.file_name().map(|n| n.to_os_string());
            if !seen.insert(key) {
                continue;
            }
            if let Some(s) = parse_cached(&p) {
                out.push(s);
            }
        }
    }
    out
}

/// The coprocessor logs of one Match: tagged with its event and number, or (with a real
/// clock) overlapping it. In boot order.
pub fn for_match(
    sessions: &[Arc<PvSession>],
    event: Option<&str>,
    match_number: &str,
    window: (i64, i64),
) -> Vec<Arc<PvSession>> {
    let want = match_digits(match_number);
    let mut out: Vec<Arc<PvSession>> = sessions
        .iter()
        .filter(|s| {
            let tagged = want.is_some()
                && s.matches.iter().any(|(ev, m)| {
                    match_digits(m) == want
                        && event.is_none_or(|e| e.trim().eq_ignore_ascii_case(ev))
                });
            let overlaps = s.clock_ok() && s.start <= window.1 + 60 && s.end >= window.0 - 60;
            tagged || overlaps
        })
        .cloned()
        .collect();
    out.sort_by(|a, b| a.file_name().cmp(b.file_name()));
    out
}

/// The coprocessor logs overlapping a non-Match time window (such as Prematch), requiring a
/// valid coprocessor clock so unclocked logs from other sessions are not falsely matched.
pub fn for_window(sessions: &[Arc<PvSession>], window: (i64, i64)) -> Vec<Arc<PvSession>> {
    if window.0 <= 0 && window.1 <= 0 {
        return Vec::new();
    }
    let mut out: Vec<Arc<PvSession>> = sessions
        .iter()
        .filter(|s| s.clock_ok() && s.start <= window.1 + 60 && s.end >= window.0 - 60)
        .cloned()
        .collect();
    out.sort_by(|a, b| a.file_name().cmp(b.file_name()));
    out
}

// --- lining up clocks ------------------------------------------------------------------------

/// Seconds to add to a coprocessor time to get robot (unix) time. Chosen so the most of the
/// coprocessor's enable/disable changes land on the robot's. `robot_enabled` is the robot's
/// enabled stretches in unix seconds.
pub fn offset(s: &PvSession, robot_enabled: &[(f64, f64)]) -> Option<f64> {
    let robot: Vec<(f64, bool)> = robot_enabled
        .iter()
        .flat_map(|&(a, b)| [(a, true), (b, false)])
        .collect();
    // Before PhotonVision reaches SystemCore it logs a default (disabled) mode, so the first
    // real mode after connecting isn't an edge.
    let connected = s
        .events
        .iter()
        .find(|(_, e)| *e == PvEvent::NtConnected)
        .map(|(t, _)| *t);
    let mut pv: Vec<(f64, bool)> = Vec::new();
    let mut prev: Option<(i64, bool)> = None;
    for &(t, m) in &s.transitions {
        if let Some((pt, pe)) = prev {
            if pe != m.enabled && connected.is_some_and(|c| pt >= c) {
                pv.push((t as f64, m.enabled));
            }
        }
        prev = Some((t, m.enabled));
    }
    let score = |off: f64| -> (usize, f64) {
        let mut hits = 0;
        let mut err = 0.0;
        for &(t, dir) in &pv {
            let best = robot
                .iter()
                .filter(|r| r.1 == dir)
                .map(|r| (t + off - r.0).abs())
                .fold(f64::INFINITY, f64::min);
            if best <= 2.0 {
                hits += 1;
                err += best;
            }
        }
        (hits, err)
    };
    let mut candidates: Vec<f64> = Vec::new();
    for &(t, dir) in &pv {
        for r in robot.iter().filter(|r| r.1 == dir) {
            candidates.push(r.0 - t);
        }
    }
    if s.clock_ok() {
        candidates.push(0.0);
    }
    let mut best: Option<(usize, f64, f64)> = None;
    for off in candidates {
        let (hits, err) = score(off);
        if hits == 0 {
            continue;
        }
        if best.is_none_or(|(h, e, _)| hits > h || (hits == h && err < e)) {
            best = Some((hits, err, off));
        }
    }
    match best {
        Some((_, _, off)) => Some(off),
        // Never enabled while logging, but its clock is real.
        None if s.clock_ok() => Some(0.0),
        None => None,
    }
}

// --- explaining a dropout --------------------------------------------------------------------

/// Why vision went away during `span` (unix seconds), from the Match's coprocessor logs.
pub fn explain(
    sessions: &[Arc<PvSession>],
    robot_enabled: &[(f64, f64)],
    span: (f64, f64),
) -> String {
    if sessions.is_empty() {
        return "No PhotonVision log for this Match, so the cause is unknown.".into();
    }
    let offsets: Vec<Option<f64>> = sessions.iter().map(|s| offset(s, robot_enabled)).collect();
    let (a, b) = span;

    // The coprocessor went down. The end of its log is often lost with the power (written but
    // never flushed), so where its log stops is only a lower bound; the next boot's power-up
    // time, when it lines up, is the real marker.
    for (i, s) in sessions.iter().enumerate() {
        let next_boot = sessions
            .get(i + 1)
            .zip(offsets.get(i + 1).copied().flatten())
            .map(|(n, off)| n.start as f64 + off - n.uptime_s.unwrap_or(0) as f64);
        let end = offsets[i].map(|off| s.end as f64 + off);
        let went_down = match (next_boot, end) {
            (Some(boot), _) => boot >= a - NEAR_S && boot <= b + NEAR_S,
            (None, Some(end)) => end >= a - LOST_TAIL_S && end <= b + NEAR_S,
            (None, None) => false,
        };
        if !went_down {
            continue;
        }
        let crash =
            s.events.iter().rev().find(|(t, e)| {
                matches!(e, PvEvent::Error(_)) && (*t as f64) >= s.end as f64 - 10.0
            });
        return match sessions.get(i + 1) {
            Some(next) => match (next.fresh_boot(), crash) {
                (_, Some((_, PvEvent::Error(msg)))) => {
                    format!("PhotonVision crashed and restarted. Last error: {msg}")
                }
                (Some(true), _) => match next_boot {
                    Some(boot) => format!(
                        "The coprocessor lost power and rebooted: it powered back up {:.0} s \
                         after vision dropped. Check its power connector, fuse and regulator.",
                        (boot - a).max(0.0)
                    ),
                    None => "The coprocessor lost power and rebooted (its next PhotonVision log \
                             starts from a fresh power-up). Check its power connector, fuse and \
                             regulator."
                        .into(),
                },
                (Some(false), _) => "PhotonVision restarted while the coprocessor stayed on \
                                     (a software crash, not power)."
                    .into(),
                (None, _) => "The coprocessor's PhotonVision log stops here and a new one \
                              starts: it rebooted."
                    .into(),
            },
            None => "The coprocessor's PhotonVision log stops here and never resumes in this \
                     Match: it lost power or crashed."
                .into(),
        };
    }

    // Still running: look at what it logged around the start of the dropout.
    for (i, s) in sessions.iter().enumerate() {
        let Some(off) = offsets[i] else { continue };
        if (s.start as f64 + off) > a + NEAR_S || (s.end as f64 + off) < a {
            continue;
        }
        let near: Vec<&PvEvent> = s
            .events
            .iter()
            .filter(|(t, _)| {
                let t = *t as f64 + off;
                t >= a - NEAR_S && t <= a + NEAR_S
            })
            .map(|(_, e)| e)
            .collect();
        if near.contains(&&PvEvent::EthernetDown) {
            return "The coprocessor's Ethernet link went down while PhotonVision kept running. \
                    Check its Ethernet cable and the switch port."
                .into();
        }
        if near.contains(&&PvEvent::NtLost) {
            return "PhotonVision kept running but lost its network connection to SystemCore. \
                    Check the Ethernet cable, switch and radio."
                .into();
        }
        if let Some(PvEvent::Error(msg)) = near.iter().find(|e| matches!(e, PvEvent::Error(_))) {
            return format!("PhotonVision logged an error: {msg}");
        }
        let cams: Vec<String> = near
            .iter()
            .filter_map(|e| match e {
                PvEvent::CameraConnecting(c) | PvEvent::BadFrame(c) => Some(c.clone()),
                _ => None,
            })
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        if !cams.is_empty() {
            return format!(
                "PhotonVision kept running but the {} USB camera had trouble (reconnecting or \
                 corrupted frames). Check the camera's USB cable.",
                cams.join(" and ")
            );
        }
        return "PhotonVision kept running and its log shows nothing wrong at this time, so \
                the coprocessor itself was fine."
            .into();
    }

    if offsets.iter().all(Option::is_none) {
        // Couldn't line up the clocks, but a mid-Match reboot still shows as two boots.
        if sessions.len() > 1 {
            return "The coprocessor booted more than once during this Match (its PhotonVision \
                    log restarts), so it most likely lost power."
                .into();
        }
        return "PhotonVision's log for this Match couldn't be lined up with the robot's clock."
            .into();
    }
    "No PhotonVision log covers this time: the coprocessor was off or not logging.".into()
}

// --- versions --------------------------------------------------------------------------------

/// "dev-v2027.0.0-alpha-2" → "2027.0.0-alpha-2".
pub fn normalize_version(v: &str) -> String {
    let v = v.trim();
    let v = v.strip_prefix("dev-").unwrap_or(v);
    v.strip_prefix('v').unwrap_or(v).to_string()
}

/// The season year a version belongs to.
pub fn version_year(v: &str) -> Option<u32> {
    normalize_version(v).split('.').next()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOG: &str = "\
[2024-10-30 11:21:42] [General - Main] [INFO] Starting PhotonVision version v2026.3.1 on platform Linux
CPU Info: Orange Pi 5 Pro
  System Uptime: 0 days, 00:00:13
[2024-10-30 11:21:50] [CSCore - PvCSCoreLogger] [INFO] FRONT: Attempting to connect to USB camera on /dev/v4l/x
[2024-10-30 11:22:10] [NetworkTables - NetworkTablesManager] [INFO] NT: INFO 20: CONNECTED NT4 to 10.62.38.2 port 5810 (NetworkClient.cpp:413)
[2024-10-30 11:22:12] [NetworkTables - NTDriverStation] [INFO] ROBOT TRANSITIONED MODES! From NtControlWord[m_enabled=false, m_autonomous=false, m_test=false, m_emergencyStop=false, m_fmsAttached=false, m_dsAttached=true] to NtControlWord[m_enabled=false, m_autonomous=true, m_test=false, m_emergencyStop=false, m_fmsAttached=true, m_dsAttached=true]
[2024-10-30 11:22:12] [NetworkTables - NTDriverStation] [INFO] Event: cc, Match: Q67, Replay: 1, Station: RED2
[2024-10-30 11:23:00] [NetworkTables - NTDriverStation] [INFO] ROBOT TRANSITIONED MODES! From NtControlWord[m_enabled=false, m_autonomous=true, m_test=false, m_emergencyStop=false, m_fmsAttached=true, m_dsAttached=true] to NtControlWord[m_enabled=true, m_autonomous=true, m_test=false, m_emergencyStop=false, m_fmsAttached=true, m_dsAttached=true]
[2024-10-30 11:23:20] [NetworkTables - NTDriverStation] [INFO] ROBOT TRANSITIONED MODES! From NtControlWord[m_enabled=true, m_autonomous=true, m_test=false, m_emergencyStop=false, m_fmsAttached=true, m_dsAttached=true] to NtControlWord[m_enabled=false, m_autonomous=false, m_test=false, m_emergencyStop=false, m_fmsAttached=true, m_dsAttached=true]
[2024-10-30 11:23:23] [NetworkTables - NTDriverStation] [INFO] ROBOT TRANSITIONED MODES! From NtControlWord[m_enabled=false, m_autonomous=false, m_test=false, m_emergencyStop=false, m_fmsAttached=true, m_dsAttached=true] to NtControlWord[m_enabled=true, m_autonomous=false, m_test=false, m_emergencyStop=false, m_fmsAttached=true, m_dsAttached=true]
[2024-10-30 11:23:50] [CSCore - PvCSCoreLogger] [WARN] CS: WARNING 30: SIDE: invalid JPEG image received from camera (UsbCameraImpl.cpp:1)
[2024-10-30 11:24:00] [CSCore - PvCSCoreLogger] [DEBUG] CS: DEBUG 10: serve: Headers s\0\0\0\0";

    fn session(name: &str, text: &str) -> PvSession {
        parse_text(Path::new(name), text).unwrap()
    }

    #[test]
    fn reads_version_boot_match_modes_and_events() {
        let s = session("photonvision-2024-10-30_11-21-42.log", LOG);
        assert_eq!(s.version.as_deref(), Some("v2026.3.1"));
        assert_eq!(s.uptime_s, Some(13));
        assert_eq!(s.fresh_boot(), Some(true));
        assert!(!s.clock_ok());
        assert_eq!(s.matches, vec![("cc".to_string(), "Q67".to_string())]);
        assert_eq!(s.transitions.len(), 4);
        assert!(s.transitions[3].1.enabled && !s.transitions[3].1.auto);
        assert!(s
            .events
            .contains(&(s.start + 8, PvEvent::CameraConnecting("FRONT".into()))));
        assert!(s.events.iter().any(|(_, e)| *e == PvEvent::NtConnected));
        assert!(s
            .events
            .iter()
            .any(|(_, e)| *e == PvEvent::BadFrame("SIDE".into())));
        assert_eq!(s.end - s.start, 138);
    }

    #[test]
    fn lines_up_clock_and_blames_power_for_a_mid_match_reboot() {
        let a = Arc::new(session("photonvision-2024-10-30_11-21-42.log", LOG));
        let b = Arc::new(session(
            "photonvision-2024-10-30_11-23-56.log",
            "[2024-10-30 11:23:56] [General - Main] [INFO] Starting PhotonVision version v2026.3.1 on x\n  System Uptime: 0 days, 00:00:12\n[2024-10-30 11:24:40] [x] [INFO] Event: cc, Match: Q67, Replay: 1, Station: RED2\n",
        ));
        // Robot: auto enabled 5000..5020, teleop from 5023; vision lost at 5060.
        let robot = [(5000.0, 5020.0), (5023.4, 5114.0)];
        let off = offset(&a, &robot).unwrap();
        assert!((a.transitions[1].0 as f64 + off - 5000.0).abs() < 1.0);
        let both = for_match(&[a.clone(), b.clone()], Some("cc"), "67", (0, 0));
        assert_eq!(both.len(), 2);
        let why = explain(
            &both,
            &robot,
            (a.end as f64 + off - 1.0, a.end as f64 + off + 35.0),
        );
        assert!(why.contains("lost power"), "{why}");
        assert!(for_match(&[a, b], Some("cc"), "7", (0, 0)).is_empty());
    }

    #[test]
    fn network_drop_while_photonvision_keeps_running() {
        let text = format!(
            "{LOG}\n[2024-10-30 11:23:40] [NetworkTables - NetworkTablesManager] [ERROR] NT lost connection to 10.62.38.2:5810! (NT version 1025). Will retry in background.\n[2024-10-30 11:25:00] [x] [INFO] still here\n"
        );
        let s = Arc::new(session("photonvision-2024-10-30_11-21-42.log", &text));
        let robot = [(5000.0, 5020.0), (5023.4, 5114.0)];
        let off = offset(&s, &robot).unwrap();
        let lost = (s.start + 118) as f64 + off;
        let why = explain(&[s], &robot, (lost, lost + 4.0));
        assert!(why.contains("network connection"), "{why}");
    }

    #[test]
    fn versions_compare_by_season() {
        assert_eq!(normalize_version("v2026.3.1"), "2026.3.1");
        assert_eq!(
            normalize_version("dev-v2027.0.0-alpha-2"),
            "2027.0.0-alpha-2"
        );
        assert_eq!(version_year("dev-v2027.0.0-alpha-2"), Some(2027));
        assert_eq!(
            camera_name("[t] [CSCore - PvCSCoreLogger] [INFO] SIDE: set FPS to 30"),
            "SIDE"
        );
    }
}
