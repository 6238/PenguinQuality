//! A small test wpilog for a simulated Utility Mode, so Prematch can be tested end to end.
//! The season logs have no Utility Mode in them, so there is nothing real to replay.
//!
//! The log holds the Utility Mode field (set for the run, cleared after), the enabled field,
//! FMS not attached, and a passing value for every field a Prematch Rule reads. "Broken" flips
//! one of those so the Report comes out Red. Rules that need hoots or the Timeline (wiring,
//! path resistance) still judge on their own — a test log can't fake those.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{TimeZone, Utc};

use crate::report::{self, Ruleset, SampleValue};

const START_US: u64 = 500_000;

struct Writer {
    buf: Vec<u8>,
    next_id: u32,
}

impl Writer {
    fn new() -> Self {
        let mut buf = Vec::new();
        buf.extend_from_slice(b"WPILOG");
        buf.extend_from_slice(&0x0100u16.to_le_bytes());
        let extra = b"PQ Match Simulator";
        buf.extend_from_slice(&(extra.len() as u32).to_le_bytes());
        buf.extend_from_slice(extra);
        Self { buf, next_id: 1 }
    }

    /// Record header: 4-byte entry id, 4-byte payload size, 8-byte timestamp.
    fn record(&mut self, entry: u32, ts: u64, payload: &[u8]) {
        self.buf.push(0b0111_1111);
        self.buf.extend_from_slice(&entry.to_le_bytes());
        self.buf
            .extend_from_slice(&(payload.len() as u32).to_le_bytes());
        self.buf.extend_from_slice(&ts.to_le_bytes());
        self.buf.extend_from_slice(payload);
    }

    fn start(&mut self, name: &str, ty: &str) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        let mut p = vec![0u8];
        p.extend_from_slice(&id.to_le_bytes());
        for s in [name, ty, ""] {
            p.extend_from_slice(&(s.len() as u32).to_le_bytes());
            p.extend_from_slice(s.as_bytes());
        }
        self.record(0, START_US, &p);
        id
    }

    fn string(&mut self, id: u32, ts: u64, v: &str) {
        self.record(id, ts, v.as_bytes());
    }

    fn boolean(&mut self, id: u32, ts: u64, v: bool) {
        self.record(id, ts, &[v as u8]);
    }

    fn double(&mut self, id: u32, ts: u64, v: f64) {
        self.record(id, ts, &v.to_le_bytes());
    }

    fn sample(&mut self, id: u32, ts: u64, v: &SampleValue) {
        match v {
            SampleValue::Bool(b) => self.boolean(id, ts, *b),
            SampleValue::Double(d) => self.double(id, ts, *d),
        }
    }
}

/// What a test Prematch log will hold, for the simulator to show.
pub struct Plan {
    pub fields: usize,
    /// The field flipped when "broken".
    pub broken_field: Option<String>,
}

pub fn plan(ruleset: &Ruleset) -> Plan {
    let samples = report::healthy_prematch_samples(ruleset);
    Plan {
        fields: samples.len(),
        broken_field: samples.first().map(|s| s.0.clone()),
    }
}

pub fn postmatch_plan(ruleset: &Ruleset) -> Plan {
    let samples = report::healthy_postmatch_samples(ruleset);
    Plan {
        fields: samples.len(),
        broken_field: samples.first().map(|s| s.0.clone()),
    }
}

/// Write `akit_<UTC stamp>_practice_<mode>.wpilog` into `dir` for a shop Practice Match
/// Utility Mode (no FMS) that ran Auto (`auto_s`) + Teleop (`teleop_s`) starting at `start_unix`.
pub fn write_practice_match_log(
    dir: &Path,
    ruleset: &Ruleset,
    mode: &str,
    start_unix: i64,
    auto_s: u32,
    teleop_s: u32,
    healthy: bool,
) -> std::io::Result<PathBuf> {
    let mut w = Writer::new();
    let utility = w.start(report::ruleset_utility_mode_field(ruleset), "string");
    let enabled = w.start(report::ruleset_enabled_field(ruleset), "boolean");
    let fms = w.start(report::FMS_ATTACHED_FIELD, "boolean");
    let auto = w.start(report::AUTONOMOUS_FIELD, "boolean");
    let event = w.start("/DriverStation/EventName", "string");
    let match_num = w.start("/DriverStation/MatchNumber", "int64");
    let samples = report::healthy_postmatch_samples(ruleset);
    let ids: Vec<u32> = samples
        .iter()
        .map(|(name, v, _)| {
            w.start(
                name,
                match v {
                    SampleValue::Bool(_) => "boolean",
                    SampleValue::Double(_) => "double",
                },
            )
        })
        .collect();

    let mode_on = START_US + 1_000_000;
    let auto_dur_us = auto_s as u64 * 1_000_000;
    let teleop_start = mode_on + auto_dur_us;
    let total_run_s = (auto_s + teleop_s).max(1) as u64;
    let mode_off = mode_on + total_run_s * 1_000_000;
    let end = mode_off + 1_000_000;

    w.string(utility, START_US, "");
    w.boolean(fms, START_US, false);
    w.boolean(enabled, START_US, false);
    w.boolean(auto, START_US, false);
    w.string(event, START_US, "");
    w.record(match_num, START_US, &0i64.to_le_bytes());

    w.string(utility, mode_on, mode);
    w.boolean(enabled, mode_on, true);
    w.boolean(auto, mode_on, auto_s > 0);
    let mut ts = mode_on;
    let mut first = true;
    let mut switched_teleop = auto_s == 0;
    while ts <= mode_off {
        if !switched_teleop && ts >= teleop_start {
            w.boolean(auto, ts, false);
            switched_teleop = true;
        }
        for (i, (_, a, b)) in samples.iter().enumerate() {
            let mut v = if first { a.clone() } else { b.clone() };
            if !healthy && i == 0 {
                v = match v {
                    SampleValue::Bool(x) => SampleValue::Bool(!x),
                    SampleValue::Double(x) => SampleValue::Double(x + 1e6),
                };
            }
            w.sample(ids[i], ts, &v);
        }
        first = false;
        ts += 500_000;
    }
    w.boolean(auto, mode_off, false);
    w.boolean(enabled, mode_off, false);
    w.string(utility, mode_off, "");
    w.boolean(fms, end, false);

    let stamp = Utc
        .timestamp_opt(start_unix, 0)
        .single()
        .map(|t| t.format("%Y%m%d_%H%M%S").to_string())
        .unwrap_or_default();
    let clean: String = mode
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    fs::create_dir_all(dir)?;
    let path = dir.join(format!("akit_{stamp}_practice_{clean}.wpilog"));
    let tmp = dir.join(format!(".akit_{stamp}.part"));
    fs::File::create(&tmp)?.write_all(&w.buf)?;
    fs::rename(&tmp, &path)?;
    Ok(path)
}

/// Seconds a written Practice Match log covers (for the simulator's robot clock).
pub fn practice_log_len_s(auto_s: u32, teleop_s: u32) -> i64 {
    (auto_s + teleop_s).max(1) as i64 + 2
}

/// Write `akit_<UTC stamp>_prematch_<mode>.wpilog` into `dir` for a Utility Mode that ran for
/// `run_s` seconds starting at `start_unix`. Returns its path.
pub fn write_prematch_log(
    dir: &Path,
    ruleset: &Ruleset,
    mode: &str,
    start_unix: i64,
    run_s: u32,
    healthy: bool,
) -> std::io::Result<PathBuf> {
    let mut w = Writer::new();
    let utility = w.start(report::ruleset_utility_mode_field(ruleset), "string");
    let enabled = w.start(report::ruleset_enabled_field(ruleset), "boolean");
    let fms = w.start(report::FMS_ATTACHED_FIELD, "boolean");
    let samples = report::healthy_prematch_samples(ruleset);
    let ids: Vec<u32> = samples
        .iter()
        .map(|(name, v, _)| {
            w.start(
                name,
                match v {
                    SampleValue::Bool(_) => "boolean",
                    SampleValue::Double(_) => "double",
                },
            )
        })
        .collect();

    let mode_on = START_US + 1_000_000;
    let mode_off = mode_on + run_s.max(1) as u64 * 1_000_000;
    let end = mode_off + 1_000_000;

    w.string(utility, START_US, "");
    w.boolean(fms, START_US, false);
    w.boolean(enabled, START_US, false);
    w.string(utility, mode_on, mode);
    w.boolean(enabled, mode_on, true);
    // Samples every half second across the run so window-based checks see steady data.
    let mut ts = mode_on;
    let mut first = true;
    while ts <= mode_off {
        for (i, (_, a, b)) in samples.iter().enumerate() {
            let mut v = if first { a.clone() } else { b.clone() };
            if !healthy && i == 0 {
                v = match v {
                    SampleValue::Bool(x) => SampleValue::Bool(!x),
                    SampleValue::Double(x) => SampleValue::Double(x + 1e6),
                };
            }
            w.sample(ids[i], ts, &v);
        }
        first = false;
        ts += 500_000;
    }
    w.boolean(enabled, mode_off, false);
    w.string(utility, mode_off, "");
    w.boolean(fms, end, false);

    let stamp = Utc
        .timestamp_opt(start_unix, 0)
        .single()
        .map(|t| t.format("%Y%m%d_%H%M%S").to_string())
        .unwrap_or_default();
    let clean: String = mode
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    fs::create_dir_all(dir)?;
    let path = dir.join(format!("akit_{stamp}_prematch_{clean}.wpilog"));
    let tmp = dir.join(format!(".akit_{stamp}.part"));
    fs::File::create(&tmp)?.write_all(&w.buf)?;
    fs::rename(&tmp, &path)?;
    Ok(path)
}

/// Seconds the written log covers (for the simulator's robot clock).
pub fn log_len_s(run_s: u32) -> i64 {
    run_s.max(1) as i64 + 2
}

#[cfg(test)]
mod tests {
    use super::*;

    const RULES: &str = r#"
name: test
version: 1
header:
  event: /DriverStation/EventName
  match: /DriverStation/MatchNumber
enabled_field: /DriverStation/Enabled
only_when_enabled: true
rules:
  - id: cameras
    title: Cameras Disconnected
    fields: [/Vision/Camera0/Connected]
    check: always_true
  - id: battery
    title: Battery low
    field: /SystemStats/BatteryVoltage
    check: min
    op: gte
    value: 12.0
  - id: comms
    title: Comms
    field: /SystemStats/CommsDisableCount
    check: last
    op: eq
    value: 0
    when: postmatch
"#;

    fn day(name: &str, healthy: bool) -> (PathBuf, Option<crate::report::SavedReport>) {
        let root = std::env::temp_dir().join(format!("pq-synth-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let deploy = root.join("deploy");
        fs::create_dir_all(&deploy).unwrap();
        fs::write(deploy.join("rules.yaml"), RULES).unwrap();
        let rs = report::load_ruleset(&deploy.join("rules.yaml")).unwrap();
        let day = root.join("2026-12-03");
        write_prematch_log(&day, &rs, "PitCheck", 1_796_340_000, 6, healthy).unwrap();
        let saved = report::maybe_write_day_reports(&day, &deploy).unwrap();
        (day, saved)
    }

    #[test]
    fn healthy_log_makes_a_green_prematch() {
        let (_, saved) = day("green", true);
        let r = saved.expect("a Prematch Report");
        assert_eq!(r.kind, "prematch");
        assert_eq!(r.utility_mode.as_deref(), Some("PitCheck"));
        assert_eq!(r.verdict, "green", "{:?}", r.failures);
    }

    #[test]
    fn broken_log_makes_a_red_prematch() {
        let (_, saved) = day("red", false);
        let r = saved.expect("a Prematch Report");
        assert_eq!(r.verdict, "red");
        assert_eq!(r.failures.len(), 1);
        assert_eq!(r.failures[0].rule_id.as_deref(), Some("cameras"));
    }

    #[test]
    fn healthy_and_broken_practice_match_logs_produce_postmatch_verdicts() {
        for (name, healthy, want_verdict) in [
            ("practice-green", true, "green"),
            ("practice-red", false, "red"),
        ] {
            let root = std::env::temp_dir()
                .join(format!("pq-synth-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            let deploy = root.join("deploy");
            fs::create_dir_all(&deploy).unwrap();
            fs::write(deploy.join("rules.yaml"), RULES).unwrap();
            let rs = report::load_ruleset(&deploy.join("rules.yaml")).unwrap();
            let day = root.join("2026-12-03");
            let log_path = write_practice_match_log(
                &day,
                &rs,
                "PracticeMatch",
                1_796_340_000,
                3,
                5,
                healthy,
            )
            .unwrap();
            let spans = report::log_spans(&log_path, &rs).unwrap();
            assert_eq!(spans.len(), 1);
            assert!(spans[0].practice_match);
            let r = report::maybe_write_day_reports(&day, &deploy)
                .unwrap()
                .expect("a Practice Match Postmatch Report");
            assert_eq!(r.kind, "postmatch");
            assert!(r.is_practice_match());
            assert_eq!(r.utility_mode.as_deref(), Some("PracticeMatch"));
            assert_eq!(r.verdict, want_verdict, "{:?}", r.failures);
            assert!(r.clock.and_then(|c| c.auto_s).is_some());
            assert!(!day.join("prematch-PracticeMatch.json").exists());
            let _ = fs::remove_dir_all(&root);
        }
    }
}
