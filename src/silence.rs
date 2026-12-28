//! Silenced Rules: a pit-crew choice to stop a known Failure from turning the Verdict Red
//! for the next N Matches (e.g. a camera that's unplugged on purpose until the next event).
//!
//! Silences live on this laptop (`<app data>/silences.json`), not in the Rules File: they are a
//! short-lived pit decision, not part of the robot's test definition. A Silence is applied when a
//! Report is first written, so it never rewrites an existing Report. Every Postmatch Report that
//! ends after the Silence was made uses up one Match, whether or not the Rule failed. Prematch
//! Reports honor active Silences but don't use any up.

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::report::{SavedReport, SilencedFailure};
use crate::settings;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Silence {
    pub rule_id: String,
    pub title: String,
    /// How many Matches the Silence covers in total.
    pub matches: u32,
    pub created_unix: i64,
    /// Matches already covered (`day|event|match`).
    #[serde(default)]
    pub used: Vec<String>,
}

impl Silence {
    pub fn remaining(&self) -> u32 {
        self.matches.saturating_sub(self.used.len() as u32)
    }

    pub fn active(&self) -> bool {
        self.remaining() > 0
    }

    /// Does this Silence cover a Report that ended at `end_unix`?
    fn covers(&self, end_unix: Option<i64>) -> bool {
        self.active() && end_unix.is_none_or(|end| end >= self.created_unix)
    }
}

pub fn path() -> PathBuf {
    settings::app_data_dir().join("silences.json")
}

pub fn load() -> Vec<Silence> {
    load_from(&path())
}

pub fn load_from(path: &Path) -> Vec<Silence> {
    fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

pub fn save_to(path: &Path, silences: &[Silence]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string_pretty(silences).map_err(std::io::Error::other)?;
    fs::write(path, text)
}

/// Active Silences, soonest to expire first.
pub fn active() -> Vec<Silence> {
    let mut list: Vec<Silence> = load().into_iter().filter(Silence::active).collect();
    list.sort_by_key(|s| (s.remaining(), s.rule_id.clone()));
    list
}

/// Silence `rule_id` for the next `matches` Matches. Replaces any Silence already on that Rule.
pub fn add(rule_id: &str, title: &str, matches: u32) -> std::io::Result<()> {
    add_at(&path(), rule_id, title, matches, now_unix())
}

fn add_at(path: &Path, rule_id: &str, title: &str, matches: u32, now: i64) -> std::io::Result<()> {
    let mut list = load_from(path);
    list.retain(|s| s.rule_id != rule_id && s.active());
    if matches > 0 {
        list.push(Silence {
            rule_id: rule_id.to_string(),
            title: title.to_string(),
            matches,
            created_unix: now,
            used: Vec::new(),
        });
    }
    save_to(path, &list)
}

/// Lift a Silence early.
pub fn remove(rule_id: &str) -> std::io::Result<()> {
    let p = path();
    let mut list = load_from(&p);
    list.retain(|s| s.rule_id != rule_id && s.active());
    save_to(&p, &list)
}

/// Apply Silences to a freshly evaluated Report before it is written.
///
/// `match_key` is `Some` for a Postmatch Report and uses up one Match on every covering Silence.
/// `end_unix` is when the Report's window ended; Silences made after that don't apply.
pub fn apply(saved: &mut SavedReport, match_key: Option<&str>, end_unix: Option<i64>) {
    apply_at(&path(), saved, match_key, end_unix);
}

fn apply_at(path: &Path, saved: &mut SavedReport, match_key: Option<&str>, end_unix: Option<i64>) {
    let mut list = load_from(path);
    if list.is_empty() {
        return;
    }
    let mut changed = false;
    // Use up a Match first so `matches_left` on the Report reads "after this Match".
    if let Some(key) = match_key {
        for s in list.iter_mut().filter(|s| s.covers(end_unix)) {
            if !s.used.iter().any(|u| u == key) {
                s.used.push(key.to_string());
                changed = true;
            }
        }
    }
    let covering: Vec<&Silence> = list
        .iter()
        .filter(|s| {
            // A Silence that just used its last Match still covers this one.
            let used_here = match_key.is_some_and(|k| s.used.iter().any(|u| u == k));
            (s.active() || used_here) && end_unix.is_none_or(|e| e >= s.created_unix)
        })
        .collect();
    let mut kept = Vec::new();
    for f in saved.failures.drain(..) {
        let silence = f
            .rule_id
            .as_deref()
            .and_then(|id| covering.iter().find(|s| s.rule_id == id));
        match silence {
            Some(s) => saved.silenced.push(SilencedFailure {
                rule_id: s.rule_id.clone(),
                title: f.title,
                detail: f.detail,
                matches_left: s.remaining(),
                failed: true,
            }),
            None => kept.push(f),
        }
    }
    saved.failures = kept;
    // Silenced Rules that passed anyway, so the pit can see it is safe to Unsilence.
    for s in &covering {
        if !saved.silenced.iter().any(|f| f.rule_id == s.rule_id) {
            saved.silenced.push(SilencedFailure {
                rule_id: s.rule_id.clone(),
                title: s.title.clone(),
                detail: String::new(),
                matches_left: s.remaining(),
                failed: false,
            });
        }
    }
    saved.verdict = if saved.failures.is_empty() {
        "green".into()
    } else {
        "red".into()
    };
    if changed {
        list.retain(Silence::active);
        let _ = save_to(path, &list);
    }
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::SavedFailure;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pq-silence-{name}-{}-{}",
            std::process::id(),
            now_unix()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.join("silences.json")
    }

    fn red(rule_ids: &[&str]) -> SavedReport {
        SavedReport {
            kind: "postmatch".into(),
            verdict: "red".into(),
            event: Some("CC".into()),
            match_number: Some("Q1".into()),
            utility_mode: None,
            failures: rule_ids
                .iter()
                .map(|id| SavedFailure {
                    rule_id: Some(id.to_string()),
                    title: id.to_string(),
                    detail: "bad".into(),
                    note: None,
                    cause: None,
                    wiring: false,
                    when: Vec::new(),
                    lanes: Vec::new(),
                    fields: Vec::new(),
                })
                .collect(),
            silenced: Vec::new(),
            eval_ms: None,
            wiring: None,
            clock: None,
            measurements: Vec::new(),
            using_builtin_rules: false,
            log_files: Vec::new(),
            deploy: None,
        }
    }

    #[test]
    fn silenced_rule_that_passed_is_listed_as_passed() {
        let p = tmp("passed");
        add_at(&p, "cameras", "Cameras", 2, 100).unwrap();
        let mut r = red(&["motors"]);
        apply_at(&p, &mut r, Some("d|CC|Q1"), Some(200));
        assert_eq!(r.verdict, "red");
        assert_eq!(r.silenced.len(), 1);
        assert!(!r.silenced[0].failed);
        assert_eq!(r.silenced[0].matches_left, 1);
    }

    #[test]
    fn silence_turns_green_and_counts_down_then_expires() {
        let p = tmp("countdown");
        add_at(&p, "cameras", "Cameras", 2, 100).unwrap();

        let mut r = red(&["cameras"]);
        apply_at(&p, &mut r, Some("d|CC|Q1"), Some(200));
        assert_eq!(r.verdict, "green");
        assert_eq!(r.silenced.len(), 1);
        assert_eq!(r.silenced[0].matches_left, 1);

        // Same Match again (re-evaluated) does not use up another.
        let mut again = red(&["cameras"]);
        apply_at(&p, &mut again, Some("d|CC|Q1"), Some(200));
        assert_eq!(load_from(&p)[0].remaining(), 1);

        let mut r2 = red(&["cameras"]);
        apply_at(&p, &mut r2, Some("d|CC|Q2"), Some(300));
        assert_eq!(r2.verdict, "green");
        assert_eq!(r2.silenced[0].matches_left, 0);
        assert!(load_from(&p).is_empty(), "expired Silence is pruned");

        let mut r3 = red(&["cameras"]);
        apply_at(&p, &mut r3, Some("d|CC|Q3"), Some(400));
        assert_eq!(r3.verdict, "red");
    }

    #[test]
    fn other_failures_stay_red_and_old_matches_are_not_covered() {
        let p = tmp("partial");
        add_at(&p, "cameras", "Cameras", 3, 1_000).unwrap();

        let mut r = red(&["cameras", "motors"]);
        apply_at(&p, &mut r, Some("d|CC|Q5"), Some(2_000));
        assert_eq!(r.verdict, "red");
        assert_eq!(r.failures.len(), 1);
        assert_eq!(r.failures[0].title, "motors");

        // A Match that ended before the Silence was made is untouched and uses nothing.
        let mut old = red(&["cameras"]);
        apply_at(&p, &mut old, Some("d|CC|Q1"), Some(500));
        assert_eq!(old.verdict, "red");
        assert_eq!(load_from(&p)[0].remaining(), 2);
    }

    #[test]
    fn prematch_honors_but_does_not_use_up() {
        let p = tmp("prematch");
        add_at(&p, "cameras", "Cameras", 1, 100).unwrap();
        let mut r = red(&["cameras"]);
        r.kind = "prematch".into();
        apply_at(&p, &mut r, None, Some(200));
        assert_eq!(r.verdict, "green");
        assert_eq!(load_from(&p)[0].remaining(), 1);
    }
}
