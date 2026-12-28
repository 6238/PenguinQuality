//! Accepted Prematch baselines: pit-crew reference measurements for wear/friction self-tests.
//!
//! Baselines are opt-in per Rule (via `baseline:` in `rules.yaml`), so self-tests that already
//! check against robot constants (such as reversed-feedforward tests) never need or interact with
//! baselines.
//!
//! Stored in `<Library>/baselines.json` (which defaults to `<app data>/sessions/baselines.json`),
//! so baselines survive restarts and are mirrored to Cloud backup alongside the Library.

use chrono::{Datelike, TimeZone};
use chrono_tz::America::Los_Angeles;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::report::SavedReport;

pub const BASELINES_FILE: &str = "baselines.json";
const SCHEMA_VERSION: u32 = 1;
const EPS: f64 = 1e-9;

fn schema_version() -> u32 {
    SCHEMA_VERSION
}

/// What a baseline-enabled Rule does when no accepted baseline exists yet.
/// Verdicts stay strictly PASS or FAIL (no warning tiers).
#[derive(Debug, Clone, Copy, Deserialize, Serialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BaselineMissing {
    /// Record measurements and let non-baseline guardrails decide PASS/FAIL; prompt the pit crew
    /// to accept the first good run as baseline.
    #[default]
    Pass,
    /// Fail the Rule until a baseline is accepted.
    Fail,
}

/// Opt-in baseline configuration on a Rule in `rules.yaml`.
#[derive(Debug, Clone, Deserialize, Serialize, Default, PartialEq)]
pub struct BaselineSpec {
    /// Maximum allowed % increase above baseline (e.g. `25` means FAIL if > +25%).
    #[serde(default)]
    pub max_pct_increase: Option<f64>,
    /// Maximum allowed % decrease below baseline (e.g. `25` means FAIL if < -25%).
    #[serde(default)]
    pub max_pct_decrease: Option<f64>,
    /// Maximum allowed symmetric % drift (e.g. `25` means FAIL if outside ±25%).
    #[serde(default)]
    pub max_pct_drift: Option<f64>,
    /// Maximum allowed absolute increase above baseline (`measured - baseline <= limit`).
    #[serde(default)]
    pub max_abs_increase: Option<f64>,
    /// Maximum allowed absolute decrease below baseline (`baseline - measured <= limit`).
    #[serde(default)]
    pub max_abs_decrease: Option<f64>,
    /// Maximum allowed symmetric absolute drift (`|measured - baseline| <= limit`).
    #[serde(default)]
    pub max_abs_drift: Option<f64>,
    /// For multi-metric checks like `friction`, which sub-metrics to compare against baseline
    /// (e.g. `["i_static_a", "ripple_a"]`). Defaults to `["i_static_a"]` for `friction`.
    #[serde(default)]
    pub metrics: Vec<String>,
    /// Behavior when no accepted baseline exists yet (`pass` by default, or `fail`).
    #[serde(default)]
    pub when_missing: BaselineMissing,
}

impl BaselineSpec {
    pub fn has_thresholds(&self) -> bool {
        self.max_pct_increase.is_some()
            || self.max_pct_decrease.is_some()
            || self.max_pct_drift.is_some()
            || self.max_abs_increase.is_some()
            || self.max_abs_decrease.is_some()
            || self.max_abs_drift.is_some()
    }

    pub fn validate(&self, rule_id: &str) -> std::result::Result<(), String> {
        let fields = [
            ("max_pct_increase", self.max_pct_increase),
            ("max_pct_decrease", self.max_pct_decrease),
            ("max_pct_drift", self.max_pct_drift),
            ("max_abs_increase", self.max_abs_increase),
            ("max_abs_decrease", self.max_abs_decrease),
            ("max_abs_drift", self.max_abs_drift),
        ];
        for (name, val) in fields {
            if let Some(v) = val {
                if !v.is_finite() || v < 0.0 {
                    return Err(format!(
                        "rule '{rule_id}': baseline.{name} must be a non-negative finite number"
                    ));
                }
            }
        }
        Ok(())
    }

    /// Compare `measured` against `baseline_value` and check all configured drift limits.
    /// Returns the comparison record and, on failure, a short limit description (e.g. `limit +25%`).
    pub fn evaluate(
        &self,
        measured: f64,
        baseline_value: f64,
        accepted_unix: i64,
        note: Option<&str>,
        unit: Option<&str>,
    ) -> (BaselineComparison, Option<String>) {
        let delta = measured - baseline_value;
        let pct_delta = compute_pct_delta(measured, baseline_value);

        let mut reasons: Vec<String> = Vec::new();
        if let Some(limit) = self.max_pct_increase {
            if delta > EPS && pct_delta.is_none_or(|p| p > limit + EPS) {
                reasons.push(format!("limit +{}%", format_limit(limit)));
            }
        }
        if let Some(limit) = self.max_pct_decrease {
            if delta < -EPS && pct_delta.is_none_or(|p| -p > limit + EPS) {
                reasons.push(format!("limit -{}%", format_limit(limit)));
            }
        }
        if let Some(limit) = self.max_pct_drift {
            if delta.abs() > EPS && pct_delta.is_none_or(|p| p.abs() > limit + EPS) {
                reasons.push(format!("limit ±{}%", format_limit(limit)));
            }
        }
        if let Some(limit) = self.max_abs_increase {
            if delta > limit + EPS {
                reasons.push(format!("limit +{}", format_value(limit, unit)));
            }
        }
        if let Some(limit) = self.max_abs_decrease {
            if -delta > limit + EPS {
                reasons.push(format!("limit -{}", format_value(limit, unit)));
            }
        }
        if let Some(limit) = self.max_abs_drift {
            if delta.abs() > limit + EPS {
                reasons.push(format!("limit ±{}", format_value(limit, unit)));
            }
        }

        let ok = reasons.is_empty();
        let cmp = BaselineComparison {
            baseline_value,
            delta,
            pct_delta,
            accepted_unix,
            note: note.map(str::to_string),
            ok,
        };
        let reason = (!reasons.is_empty()).then(|| reasons.join(", "));
        (cmp, reason)
    }
}

/// Signed percent change from `baseline` to `measured`: `(measured - baseline) / |baseline| * 100`.
/// Returns `Some(0.0)` when both are zero, and `None` when `baseline == 0` and `measured != 0`.
pub fn compute_pct_delta(measured: f64, baseline: f64) -> Option<f64> {
    let delta = measured - baseline;
    if baseline.abs() > EPS {
        Some((delta / baseline.abs()) * 100.0)
    } else if delta.abs() <= EPS {
        Some(0.0)
    } else {
        None
    }
}

/// Snapshot of a measurement compared against the accepted baseline active when a Report was built.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BaselineComparison {
    pub baseline_value: f64,
    /// Signed difference (`measured - baseline_value`).
    pub delta: f64,
    /// Signed percent change, or `None` when `baseline_value == 0` and `measured != 0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pct_delta: Option<f64>,
    pub accepted_unix: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// True if the measurement stayed within the Rule's baseline drift thresholds.
    pub ok: bool,
}

/// Accepted baseline values for one Rule (and all its mechanisms / sub-metrics).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RuleBaseline {
    pub rule_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub utility_mode: Option<String>,
    pub accepted_unix: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(default)]
    pub values: BTreeMap<String, f64>,
}

/// Persistent collection of accepted baselines, keyed by `rule_id`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BaselineStore {
    #[serde(default = "schema_version")]
    pub version: u32,
    #[serde(default)]
    pub rules: BTreeMap<String, RuleBaseline>,
}

impl Default for BaselineStore {
    fn default() -> Self {
        Self {
            version: SCHEMA_VERSION,
            rules: BTreeMap::new(),
        }
    }
}

impl BaselineStore {
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    pub fn get(&self, rule_id: &str) -> Option<&RuleBaseline> {
        self.rules.get(rule_id)
    }

    /// Look up one measurement's baseline value and metadata for `rule_id`.
    pub fn value(&self, rule_id: &str, measurement_name: &str) -> Option<(f64, &RuleBaseline)> {
        let entry = self.rules.get(rule_id)?;
        let val = *entry.values.get(measurement_name)?;
        val.is_finite().then_some((val, entry))
    }

    /// Insert or replace the accepted baseline for one Rule.
    pub fn accept_rule(
        &mut self,
        rule_id: &str,
        title: Option<String>,
        utility_mode: Option<String>,
        values: BTreeMap<String, f64>,
        note: Option<&str>,
        accepted_unix: i64,
    ) {
        let clean_note = note
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let finite: BTreeMap<String, f64> = values
            .into_iter()
            .filter(|(_, v)| v.is_finite())
            .collect();
        if finite.is_empty() {
            return;
        }
        self.rules.insert(
            rule_id.to_string(),
            RuleBaseline {
                rule_id: rule_id.to_string(),
                title,
                utility_mode,
                accepted_unix,
                note: clean_note,
                values: finite,
            },
        );
    }

    /// Accept measurements from a Prematch Report for all baseline-eligible Rules (or a single
    /// `only_rule_id`). Rules that are not baseline-eligible (such as feedforward tests) are never
    /// recorded. Returns the number of Rules updated.
    pub fn accept_from_report(
        &mut self,
        report: &SavedReport,
        only_rule_id: Option<&str>,
        note: Option<&str>,
        accepted_unix: i64,
    ) -> usize {
        let eligible_rules: BTreeSet<&str> = report
            .measurements
            .iter()
            .filter(|m| m.baseline_eligible)
            .filter(|m| only_rule_id.is_none_or(|id| m.rule_id == id))
            .map(|m| m.rule_id.as_str())
            .collect();

        let mut updated = 0usize;
        for rule_id in eligible_rules {
            let mut values = BTreeMap::new();
            let mut title: Option<String> = None;
            for m in report
                .measurements
                .iter()
                .filter(|m| m.rule_id == rule_id && m.value.is_finite())
            {
                if title.is_none() {
                    title = m.rule_title.clone();
                }
                values.insert(m.name.clone(), m.value);
            }
            if !values.is_empty() {
                self.accept_rule(
                    rule_id,
                    title,
                    report.utility_mode.clone(),
                    values,
                    note,
                    accepted_unix,
                );
                updated += 1;
            }
        }
        updated
    }

    /// Clear the accepted baseline for `rule_id`. Returns `true` if one existed.
    pub fn remove_rule(&mut self, rule_id: &str) -> bool {
        self.rules.remove(rule_id).is_some()
    }
}

/// Where accepted baselines live: `<Library>/baselines.json` (defaults to `<app data>/sessions/baselines.json`).
pub fn path() -> PathBuf {
    crate::sync::library_dir().join(BASELINES_FILE)
}

pub fn load() -> BaselineStore {
    load_from(&path())
}

pub fn load_from(path: &Path) -> BaselineStore {
    fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

pub fn save(store: &BaselineStore) -> std::io::Result<()> {
    save_to(&path(), store)
}

pub fn save_to(path: &Path, store: &BaselineStore) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string_pretty(store).map_err(std::io::Error::other)?;
    let tmp = path.with_file_name(format!("{BASELINES_FILE}.tmp"));
    if fs::write(&tmp, &text).is_ok() && fs::rename(&tmp, path).is_ok() {
        return Ok(());
    }
    let _ = fs::remove_file(&tmp);
    fs::write(path, text)
}

pub fn accept_from_report(
    report: &SavedReport,
    only_rule_id: Option<&str>,
    note: Option<&str>,
) -> std::io::Result<usize> {
    let p = path();
    let mut store = load_from(&p);
    let count = store.accept_from_report(report, only_rule_id, note, now_unix());
    if count > 0 {
        save_to(&p, &store)?;
    }
    Ok(count)
}

pub fn remove_rule(rule_id: &str) -> std::io::Result<bool> {
    let p = path();
    let mut store = load_from(&p);
    let removed = store.remove_rule(rule_id);
    if removed {
        save_to(&p, &store)?;
    }
    Ok(removed)
}

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Short Pacific-Time date such as `"Jan 18"` (cross-platform; avoids OS-specific `%-d`).
pub fn short_date(unix: i64) -> String {
    match Los_Angeles.timestamp_opt(unix, 0).single() {
        Some(dt) => format!("{} {}", dt.format("%b"), dt.day()),
        None => "baseline".into(),
    }
}

/// Format a measurement value with an optional unit (e.g. `0.42 V`, `1.85 A`, `0.032 Ω`, `0.97`).
pub fn format_value(value: f64, unit: Option<&str>) -> String {
    let num = format_number_clean(value);
    match unit.map(str::trim).filter(|u| !u.is_empty()) {
        Some(u) => format!("{num} {u}"),
        None => num,
    }
}

fn format_number_clean(value: f64) -> String {
    if !value.is_finite() {
        return value.to_string();
    }
    let abs = value.abs();
    if abs > 0.0 && abs < 0.05 {
        format!("{value:.3}")
    } else if abs >= 100.0 && (value - value.round()).abs() < 1e-6 {
        format!("{value:.0}")
    } else {
        format!("{value:.2}")
    }
}

fn format_limit(limit: f64) -> String {
    if (limit - limit.round()).abs() < 1e-6 {
        format!("{limit:.0}")
    } else {
        format!("{limit:.1}")
    }
}

/// Format the drift delta against an accepted baseline, e.g. `+38% vs Jan 18 baseline`.
pub fn format_delta_summary(cmp: &BaselineComparison, unit: Option<&str>) -> String {
    let date = short_date(cmp.accepted_unix);
    match cmp.pct_delta {
        Some(pct) => {
            let rounded = pct.round();
            let pct_str = if rounded.abs() < 0.5 {
                "0%".to_string()
            } else if rounded > 0.0 {
                format!("+{rounded:.0}%")
            } else {
                format!("{rounded:.0}%")
            };
            format!("{pct_str} vs {date} baseline")
        }
        None => {
            let sign = if cmp.delta >= 0.0 { "+" } else { "-" };
            format!(
                "{sign}{} vs {date} baseline",
                format_value(cmp.delta.abs(), unit)
            )
        }
    }
}

/// Format a measurement with its baseline comparison delta, e.g. `0.42 V (+38% vs Jan 18 baseline)`.
pub fn format_with_baseline(
    value: f64,
    unit: Option<&str>,
    cmp: &BaselineComparison,
) -> String {
    format!(
        "{} ({})",
        format_value(value, unit),
        format_delta_summary(cmp, unit)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::SavedMeasurement;

    fn tmp_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pq-baseline-{name}-{}-{}",
            std::process::id(),
            now_unix()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.join(BASELINES_FILE)
    }

    #[test]
    fn persistence_roundtrip_and_replace_clear() {
        let p = tmp_path("roundtrip");
        let mut store = BaselineStore::default();
        let mut vals = BTreeMap::new();
        vals.insert("StaticVolts".into(), 0.304);
        store.accept_rule(
            "friction_elevator_ks",
            Some("Elevator Static Friction".into()),
            Some("SelfTestFriction".into()),
            vals,
            Some("  new elevator belts  "),
            1_768_752_000, // 2026-01-18 Pacific
        );
        save_to(&p, &store).unwrap();

        let loaded = load_from(&p);
        assert_eq!(loaded, store);
        let entry = loaded.get("friction_elevator_ks").unwrap();
        assert_eq!(entry.note.as_deref(), Some("new elevator belts"));
        assert_eq!(entry.values.get("StaticVolts"), Some(&0.304));
        assert_eq!(short_date(entry.accepted_unix), "Jan 18");

        // Replace with updated value and blank note (clears note).
        let mut store2 = loaded;
        let mut vals2 = BTreeMap::new();
        vals2.insert("StaticVolts".into(), 0.28);
        store2.accept_rule(
            "friction_elevator_ks",
            Some("Elevator Static Friction".into()),
            Some("SelfTestFriction".into()),
            vals2,
            Some("   "),
            1_769_000_000,
        );
        save_to(&p, &store2).unwrap();
        let reloaded = load_from(&p);
        assert_eq!(reloaded.get("friction_elevator_ks").unwrap().note, None);
        assert_eq!(
            reloaded
                .get("friction_elevator_ks")
                .unwrap()
                .values
                .get("StaticVolts"),
            Some(&0.28)
        );

        // Clear removes the rule.
        let mut store3 = reloaded;
        assert!(store3.remove_rule("friction_elevator_ks"));
        assert!(!store3.remove_rule("friction_elevator_ks"));
        save_to(&p, &store3).unwrap();
        assert!(load_from(&p).is_empty());

        let _ = fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn drift_pct_and_abs_thresholds() {
        let jan18 = 1_768_752_000; // 2026-01-18 08:00 PST
        let spec = BaselineSpec {
            max_pct_increase: Some(25.0),
            ..Default::default()
        };
        // +38.16% -> FAIL
        let (cmp, reason) = spec.evaluate(0.42, 0.304, jan18, Some("new belts"), Some("V"));
        assert!(!cmp.ok);
        assert_eq!(reason.as_deref(), Some("limit +25%"));
        assert_eq!(
            format_with_baseline(0.42, Some("V"), &cmp),
            "0.42 V (+38% vs Jan 18 baseline)"
        );

        // +20% -> PASS
        let (cmp_ok, reason_ok) = spec.evaluate(0.36, 0.30, jan18, None, Some("V"));
        assert!(cmp_ok.ok);
        assert!(reason_ok.is_none());
        assert_eq!(
            format_with_baseline(0.36, Some("V"), &cmp_ok),
            "0.36 V (+20% vs Jan 18 baseline)"
        );

        // Decrease does not trigger max_pct_increase -> PASS
        let (cmp_down, _) = spec.evaluate(0.15, 0.30, jan18, None, Some("V"));
        assert!(cmp_down.ok);
        assert_eq!(
            format_with_baseline(0.15, Some("V"), &cmp_down),
            "0.15 V (-50% vs Jan 18 baseline)"
        );

        // Symmetric absolute drift
        let abs_spec = BaselineSpec {
            max_abs_drift: Some(0.10),
            ..Default::default()
        };
        let (ok_abs, _) = abs_spec.evaluate(0.39, 0.30, jan18, None, Some("V"));
        assert!(ok_abs.ok);
        let (bad_abs, reason_abs) = abs_spec.evaluate(0.18, 0.30, jan18, None, Some("V"));
        assert!(!bad_abs.ok);
        assert_eq!(reason_abs.as_deref(), Some("limit ±0.10 V"));

        // Zero baseline edge case: 0 vs 0 passes, non-zero fails pct check cleanly.
        let (zero_ok, _) = spec.evaluate(0.0, 0.0, jan18, None, Some("A"));
        assert!(zero_ok.ok);
        assert_eq!(zero_ok.pct_delta, Some(0.0));
        let (zero_fail, _) = spec.evaluate(0.5, 0.0, jan18, None, Some("A"));
        assert!(!zero_fail.ok);
        assert_eq!(zero_fail.pct_delta, None);
        assert_eq!(
            format_with_baseline(0.5, Some("A"), &zero_fail),
            "0.50 A (+0.50 A vs Jan 18 baseline)"
        );
    }

    #[test]
    fn accept_from_report_only_captures_baseline_eligible_rules() {
        let rep = SavedReport {
            kind: "prematch".into(),
            verdict: "green".into(),
            event: None,
            match_number: None,
            utility_mode: Some("SelfTestFriction".into()),
            failures: vec![],
            silenced: vec![],
            eval_ms: None,
            wiring: None,
            clock: None,
            using_builtin_rules: false,
            log_files: vec![],
            deploy: None,
            measurements: vec![
                SavedMeasurement {
                    rule_id: "ff_elevator_rms_v".into(),
                    name: "RmsVoltageErrorV".into(),
                    value: 0.22,
                    unit: Some("V".into()),
                    rule_title: Some("Elevator FF RMS".into()),
                    baseline_eligible: false,
                    baseline: None,
                },
                SavedMeasurement {
                    rule_id: "friction_endeffector_pq".into(),
                    name: "EndEffector i_static_a".into(),
                    value: 1.80,
                    unit: Some("A".into()),
                    rule_title: Some("EndEffector Friction Sweep".into()),
                    baseline_eligible: true,
                    baseline: None,
                },
                SavedMeasurement {
                    rule_id: "friction_endeffector_pq".into(),
                    name: "EndEffector ripple_a".into(),
                    value: 0.65,
                    unit: Some("A".into()),
                    rule_title: Some("EndEffector Friction Sweep".into()),
                    baseline_eligible: false,
                    baseline: None,
                },
            ],
        };
        let mut store = BaselineStore::default();
        let n = store.accept_from_report(&rep, None, Some("fresh rollers"), 1_768_752_000);
        assert_eq!(n, 1);
        assert!(store.get("ff_elevator_rms_v").is_none());
        let ee = store.get("friction_endeffector_pq").unwrap();
        assert_eq!(ee.values.get("EndEffector i_static_a"), Some(&1.80));
        assert_eq!(ee.values.get("EndEffector ripple_a"), Some(&0.65));
        assert_eq!(ee.note.as_deref(), Some("fresh rollers"));
    }
}
