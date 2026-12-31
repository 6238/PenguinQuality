//! Deploy identity, git-diff archiving, "Since Last Deploy" grouping, and cross-deploy comparison.
//!
//! Build-season history is organized around deploys (git SHA, branch, dirty state, deploy time,
//! and optional archived unified diff patch). Deploy metadata is strictly informational context
//! and never alters PASS / FAIL verdicts.

use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime, TimeZone};
use chrono_tz::America::Los_Angeles;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::report::{SavedReport, SessionEntry};
use crate::timeline;

/// Metadata JSON optionally placed in the robot's deploy directory at Gradle deploy time.
pub const DEPLOY_META_FILE: &str = "pq-git-meta.json";
/// Unified git diff patch optionally placed in the robot's deploy directory at Gradle deploy time.
pub const DEPLOY_DIFF_FILE: &str = "pq-git-diff.patch";

/// Maximum diff size loaded into the in-app viewer (larger patches can still be opened externally).
pub const MAX_INLINE_DIFF_BYTES: usize = 512 * 1024;

/// Code identity for a robot deploy or logged run.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DeployInfo {
    /// Stable identifier linking logs, reports, and archived deploy snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deploy_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_dirty: Option<bool>,
    /// Raw build/deploy timestamp text (e.g. AdvantageKit `/RealMetadata/BuildDate`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_date: Option<String>,
    /// Deploy/build timestamp in unix seconds (UTC).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployed_at_unix: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_subject: Option<String>,
    /// SHA-256 hex digest of the archived diff patch (if dirty and captured).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_sha256: Option<String>,
    /// Filename of the archived `.patch` inside the Day folder (if any).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_file: Option<String>,
    /// Filename of the archived `.json` snapshot inside the Day folder (if any).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta_file: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub untracked_files: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub diff_truncated: bool,
}

impl DeployInfo {
    pub fn is_empty(&self) -> bool {
        self.deploy_id.is_none()
            && self.git_sha.is_none()
            && self.git_branch.is_none()
            && self.git_dirty.is_none()
            && self.build_date.is_none()
            && self.deployed_at_unix.is_none()
            && self.diff_file.is_none()
    }

    pub fn short_sha(&self) -> Option<&str> {
        let sha = self.git_sha.as_deref()?.trim();
        if sha.is_empty() {
            return None;
        }
        Some(&sha[..sha.len().min(7)])
    }

    /// Compact human-readable label like `a1b2c3d · main` or `a1b2c3d`.
    pub fn display_label(&self) -> String {
        match (self.short_sha(), self.git_branch.as_deref()) {
            (Some(sha), Some(branch)) => format!("{sha} · {branch}"),
            (Some(sha), None) => sha.to_string(),
            (None, Some(branch)) => branch.to_string(),
            (None, None) => {
                if let Some(id) = &self.deploy_id {
                    id.clone()
                } else if let Some(d) = &self.build_date {
                    d.clone()
                } else {
                    "Unknown deploy".into()
                }
            }
        }
    }

    /// Deterministic grouping key shared by all runs from the same deploy.
    pub fn group_key(&self) -> String {
        if let Some(id) = self.deploy_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return id.to_string();
        }
        if self.is_empty() {
            return "unknown".into();
        }
        let sha = self.short_sha().unwrap_or("nogit");
        let branch = self
            .git_branch
            .as_deref()
            .map(sanitize_key_part)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "detached".into());
        let dirty = match self.git_dirty {
            Some(true) => "dirty",
            Some(false) => "clean",
            None => "unknown",
        };
        if let Some(diff_hash) = self.diff_sha256.as_deref().filter(|s| !s.is_empty()) {
            let short_h = &diff_hash[..diff_hash.len().min(8)];
            return format!("{sha}-{branch}-{dirty}-{short_h}");
        }
        if let Some(ts) = self.deployed_at_unix {
            return format!("{sha}-{branch}-{dirty}-{ts}");
        }
        if let Some(bd) = self
            .build_date
            .as_deref()
            .map(sanitize_key_part)
            .filter(|s| !s.is_empty())
        {
            return format!("{sha}-{branch}-{dirty}-{bd}");
        }
        format!("{sha}-{branch}-{dirty}")
    }

    /// Whether two `DeployInfo` values appear to describe the same git commit (full or prefix SHA).
    pub fn same_commit(&self, other: &DeployInfo) -> bool {
        let (Some(a), Some(b)) = (
            self.git_sha.as_deref().map(str::trim).filter(|s| !s.is_empty()),
            other.git_sha.as_deref().map(str::trim).filter(|s| !s.is_empty()),
        ) else {
            return false;
        };
        let a = a.to_ascii_lowercase();
        let b = b.to_ascii_lowercase();
        a == b || a.starts_with(&b) || b.starts_with(&a)
    }

    /// Merge missing fields from `fallback` (e.g., an archived `pq-git-meta.json`) into `self`.
    pub fn merge_from(&mut self, fallback: &DeployInfo) {
        if self.deploy_id.is_none() {
            self.deploy_id = fallback.deploy_id.clone();
        }
        if self.git_sha.is_none() {
            self.git_sha = fallback.git_sha.clone();
        } else if let (Some(cur), Some(fb)) = (&self.git_sha, &fallback.git_sha) {
            // Prefer the full SHA if one is a prefix of the other.
            if fb.len() > cur.len() && fb.to_ascii_lowercase().starts_with(&cur.to_ascii_lowercase())
            {
                self.git_sha = Some(fb.clone());
            }
        }
        if self.git_branch.is_none() {
            self.git_branch = fallback.git_branch.clone();
        }
        if self.git_dirty.is_none() {
            self.git_dirty = fallback.git_dirty;
        }
        if self.build_date.is_none() {
            self.build_date = fallback.build_date.clone();
        }
        if self.deployed_at_unix.is_none() {
            self.deployed_at_unix = fallback.deployed_at_unix;
        }
        if self.project.is_none() {
            self.project = fallback.project.clone();
        }
        if self.commit_subject.is_none() {
            self.commit_subject = fallback.commit_subject.clone();
        }
        if self.diff_sha256.is_none() {
            self.diff_sha256 = fallback.diff_sha256.clone();
        }
        if self.diff_file.is_none() {
            self.diff_file = fallback.diff_file.clone();
        }
        if self.meta_file.is_none() {
            self.meta_file = fallback.meta_file.clone();
        }
        if self.changed_files.is_empty() && !fallback.changed_files.is_empty() {
            self.changed_files = fallback.changed_files.clone();
        }
        if self.untracked_files.is_empty() && !fallback.untracked_files.is_empty() {
            self.untracked_files = fallback.untracked_files.clone();
        }
        if fallback.diff_truncated {
            self.diff_truncated = true;
        }
    }

    /// Build `DeployInfo` from AdvantageKit `/RealMetadata/*` string fields.
    pub fn from_akit_metadata(
        git_sha: Option<&str>,
        git_branch: Option<&str>,
        git_dirty: Option<&str>,
        build_date: Option<&str>,
        project: Option<&str>,
    ) -> Option<Self> {
        let sha = clean_meta_str(git_sha);
        let branch = clean_meta_str(git_branch);
        let dirty = git_dirty.and_then(parse_dirty_str);
        let build_date_clean = clean_meta_str(build_date);
        let deployed_at_unix = build_date_clean.as_deref().and_then(parse_timestamp_unix);
        let project = clean_meta_str(project);
        let info = Self {
            deploy_id: None,
            git_sha: sha,
            git_branch: branch,
            git_dirty: dirty,
            build_date: build_date_clean,
            deployed_at_unix,
            project,
            ..Default::default()
        };
        (!info.is_empty()).then_some(info)
    }
}

/// JSON schema of `pq-git-meta.json` generated by the robot Gradle deploy task.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DeployMeta {
    #[serde(default)]
    pub schema: Option<u32>,
    #[serde(default)]
    pub deploy_id: Option<String>,
    #[serde(default)]
    pub git_sha: Option<String>,
    #[serde(default)]
    pub git_branch: Option<String>,
    #[serde(default)]
    pub git_dirty: Option<bool>,
    #[serde(default)]
    pub deployed_at_unix: Option<i64>,
    #[serde(default)]
    pub deployed_at: Option<String>,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub commit_subject: Option<String>,
    #[serde(default)]
    pub diff_sha256: Option<String>,
    #[serde(default)]
    pub diff_bytes: Option<u64>,
    #[serde(default)]
    pub diff_truncated: bool,
    #[serde(default)]
    pub changed_files: Vec<String>,
    #[serde(default)]
    pub untracked_files: Vec<String>,
}

impl DeployMeta {
    pub fn into_deploy_info(self, patch_bytes: Option<&[u8]>, fallback_unix: i64) -> DeployInfo {
        let deployed_at_unix = self
            .deployed_at_unix
            .filter(|&t| t > 0)
            .or_else(|| self.deployed_at.as_deref().and_then(parse_timestamp_unix))
            .or_else(|| (fallback_unix > 0).then_some(fallback_unix));
        let computed_hash = patch_bytes
            .filter(|b| !b.is_empty())
            .map(sha256_hex);
        let diff_sha256 = clean_meta_str(self.diff_sha256.as_deref()).or(computed_hash);
        let git_sha = clean_meta_str(self.git_sha.as_deref());
        let git_branch = clean_meta_str(self.git_branch.as_deref());
        let git_dirty = self.git_dirty.or_else(|| {
            patch_bytes
                .map(|b| !b.is_empty())
                .filter(|&has_patch| has_patch)
        });
        let deploy_id = clean_meta_str(self.deploy_id.as_deref()).or_else(|| {
            Some(synthesize_deploy_id(
                deployed_at_unix,
                git_sha.as_deref(),
                git_dirty,
                diff_sha256.as_deref(),
            ))
        });

        DeployInfo {
            deploy_id,
            git_sha,
            git_branch,
            git_dirty,
            build_date: clean_meta_str(self.deployed_at.as_deref()),
            deployed_at_unix,
            project: clean_meta_str(self.project.as_deref()),
            commit_subject: clean_meta_str(self.commit_subject.as_deref()),
            diff_sha256,
            diff_file: None,
            meta_file: None,
            changed_files: self.changed_files,
            untracked_files: self.untracked_files,
            diff_truncated: self.diff_truncated,
        }
    }
}

/// An archived deploy snapshot discovered on disk inside a Day folder.
#[derive(Debug, Clone)]
pub struct ArchivedDeploy {
    pub day_dir: PathBuf,
    pub info: DeployInfo,
    pub meta_path: PathBuf,
    pub patch_path: Option<PathBuf>,
    pub patch_bytes: Option<u64>,
}

/// A deploy plus all sessions (Prematch + Postmatch) that ran on it.
#[derive(Debug, Clone)]
pub struct DeployGroup {
    pub key: String,
    pub info: DeployInfo,
    pub meta_path: Option<PathBuf>,
    pub patch_path: Option<PathBuf>,
    pub patch_bytes: Option<u64>,
    /// Sessions on this deploy, newest first.
    pub sessions: Vec<SessionEntry>,
    /// Sort timestamp (newest of deploy time and latest session time).
    pub sort_unix: i64,
}

impl DeployGroup {
    pub fn pass_count(&self) -> usize {
        self.sessions
            .iter()
            .filter(|s| s.latest_report().is_some_and(|r| !r.is_red()))
            .count()
    }

    pub fn fail_count(&self) -> usize {
        self.sessions
            .iter()
            .filter(|s| s.latest_report().is_some_and(|r| r.is_red()))
            .count()
    }

    pub fn prematch_count(&self) -> usize {
        self.sessions.iter().filter(|s| s.prematch.is_some()).count()
    }

    pub fn postmatch_count(&self) -> usize {
        self.sessions
            .iter()
            .filter(|s| s.postmatch.is_some())
            .count()
    }

    pub fn has_patch(&self) -> bool {
        self.patch_path.as_ref().is_some_and(|p| p.is_file())
    }

    /// Read the archived `.patch` text (capped to `MAX_INLINE_DIFF_BYTES` for UI safety).
    pub fn read_patch_preview(&self) -> Option<(String, bool)> {
        read_patch_preview(self.patch_path.as_ref()?)
    }
}

/// Read up to `MAX_INLINE_DIFF_BYTES` of a `.patch` file for inline UI preview.
pub fn read_patch_preview(path: &Path) -> Option<(String, bool)> {
    let bytes = fs::read(path).ok()?;
    if bytes.len() <= MAX_INLINE_DIFF_BYTES {
        Some((String::from_utf8_lossy(&bytes).into_owned(), false))
    } else {
        let truncated = String::from_utf8_lossy(&bytes[..MAX_INLINE_DIFF_BYTES]).into_owned();
        Some((truncated, true))
    }
}

/// One failing rule's status across two compared deploys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleComparison {
    pub rule_id: String,
    pub title: String,
    pub current_fails: usize,
    pub baseline_fails: usize,
}

/// Change in an average numeric measurement between two deploys.
#[derive(Debug, Clone, PartialEq)]
pub struct MeasurementDelta {
    pub rule_id: String,
    pub name: String,
    pub baseline_avg: f64,
    pub current_avg: f64,
    pub delta: f64,
    pub baseline_samples: usize,
    pub current_samples: usize,
}

/// Informational comparison between two deploys (`current` vs `baseline`).
#[derive(Debug, Clone)]
pub struct DeployComparison {
    pub current_pass: usize,
    pub current_fail: usize,
    pub baseline_pass: usize,
    pub baseline_fail: usize,
    pub new_failures: Vec<RuleComparison>,
    pub resolved_failures: Vec<RuleComparison>,
    pub persistent_failures: Vec<RuleComparison>,
    pub measurement_deltas: Vec<MeasurementDelta>,
}

/// Compare `current` deploy results against `baseline` deploy results.
pub fn compare_deploys(current: &DeployGroup, baseline: &DeployGroup) -> DeployComparison {
    let cur_fails = count_rule_failures(&current.sessions);
    let base_fails = count_rule_failures(&baseline.sessions);

    let mut all_rules: BTreeMap<String, String> = BTreeMap::new();
    for (id, (title, _)) in cur_fails.iter().chain(base_fails.iter()) {
        all_rules.entry(id.clone()).or_insert_with(|| title.clone());
    }

    let mut new_failures = Vec::new();
    let mut resolved_failures = Vec::new();
    let mut persistent_failures = Vec::new();

    for (rule_id, title) in all_rules {
        let cf = cur_fails.get(&rule_id).map(|(_, n)| *n).unwrap_or(0);
        let bf = base_fails.get(&rule_id).map(|(_, n)| *n).unwrap_or(0);
        let item = RuleComparison {
            rule_id,
            title,
            current_fails: cf,
            baseline_fails: bf,
        };
        match (cf > 0, bf > 0) {
            (true, false) => new_failures.push(item),
            (false, true) => resolved_failures.push(item),
            (true, true) => persistent_failures.push(item),
            (false, false) => {}
        }
    }

    let cur_meas = avg_measurements(&current.sessions);
    let base_meas = avg_measurements(&baseline.sessions);
    let mut measurement_deltas = Vec::new();
    for ((rule_id, name), (cur_avg, cur_n)) in &cur_meas {
        if let Some(&(base_avg, base_n)) = base_meas.get(&(rule_id.clone(), name.clone())) {
            let delta = cur_avg - base_avg;
            if delta.is_finite() {
                measurement_deltas.push(MeasurementDelta {
                    rule_id: rule_id.clone(),
                    name: name.clone(),
                    baseline_avg: base_avg,
                    current_avg: *cur_avg,
                    delta,
                    baseline_samples: base_n,
                    current_samples: *cur_n,
                });
            }
        }
    }
    measurement_deltas.sort_by(|a, b| {
        let rel_a = a.delta.abs() / a.baseline_avg.abs().max(1e-6);
        let rel_b = b.delta.abs() / b.baseline_avg.abs().max(1e-6);
        rel_b.total_cmp(&rel_a)
    });

    DeployComparison {
        current_pass: current.pass_count(),
        current_fail: current.fail_count(),
        baseline_pass: baseline.pass_count(),
        baseline_fail: baseline.fail_count(),
        new_failures,
        resolved_failures,
        persistent_failures,
        measurement_deltas,
    }
}

fn count_rule_failures(sessions: &[SessionEntry]) -> HashMap<String, (String, usize)> {
    let mut counts: HashMap<String, (String, usize)> = HashMap::new();
    for s in sessions {
        let Some(rep) = s.latest_report() else {
            continue;
        };
        let mut seen_in_session: HashSet<String> = HashSet::new();
        for f in &rep.failures {
            let key = f
                .rule_id
                .clone()
                .unwrap_or_else(|| f.title.to_ascii_lowercase());
            if seen_in_session.insert(key.clone()) {
                let entry = counts.entry(key).or_insert_with(|| (f.title.clone(), 0));
                entry.1 += 1;
            }
        }
    }
    counts
}

fn avg_measurements(sessions: &[SessionEntry]) -> HashMap<(String, String), (f64, usize)> {
    let mut sums: HashMap<(String, String), (f64, usize)> = HashMap::new();
    for s in sessions {
        let Some(rep) = s.latest_report() else {
            continue;
        };
        for m in &rep.measurements {
            if !m.value.is_finite() {
                continue;
            }
            let entry = sums
                .entry((m.rule_id.clone(), m.name.clone()))
                .or_insert((0.0, 0));
            entry.0 += m.value;
            entry.1 += 1;
        }
    }
    sums.into_iter()
        .map(|(k, (sum, n))| (k, (sum / n as f64, n)))
        .collect()
}

/// True if `name` is one of the optional deploy snapshot artifacts on the robot (`pq-git-meta.json`
/// or `pq-git-diff.patch`).
pub fn is_deploy_snapshot_file(name: &str) -> bool {
    name.eq_ignore_ascii_case(DEPLOY_META_FILE) || name.eq_ignore_ascii_case(DEPLOY_DIFF_FILE)
}

/// True if `name` is an archived deploy file inside a Day folder (`deploy-*.json` or
/// `deploy-*.patch`), so Sync mirrors it to Google Drive / Drive for Desktop.
pub fn is_archived_deploy_file(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("deploy-") && (lower.ends_with(".json") || lower.ends_with(".patch"))
}

/// Archive `pq-git-meta.json` and optional `pq-git-diff.patch` from `deploy_dir` into the
/// appropriate Pacific Day folder inside `library`.
///
/// Returns `Ok(Some(archived))` if a new snapshot was written, `Ok(None)` if no deploy snapshot
/// artifact is present or this exact deploy was already archived.
pub fn archive_from_deploy_dir(
    deploy_dir: &Path,
    library: &Path,
) -> std::result::Result<Option<ArchivedDeploy>, Box<dyn std::error::Error>> {
    let meta_src = deploy_dir.join(DEPLOY_META_FILE);
    let patch_src = deploy_dir.join(DEPLOY_DIFF_FILE);

    let has_meta = meta_src.is_file();
    let patch_bytes = if patch_src.is_file() {
        let b = fs::read(&patch_src)?;
        let non_empty = b.iter().any(|c| !c.is_ascii_whitespace());
        non_empty.then_some(b)
    } else {
        None
    };

    if !has_meta && patch_bytes.is_none() {
        return Ok(None);
    }

    let fallback_unix = file_mtime_unix(if has_meta { &meta_src } else { &patch_src })
        .unwrap_or_else(now_unix);

    let meta: DeployMeta = if has_meta {
        let text = fs::read_to_string(&meta_src)?;
        serde_json::from_str(&text).map_err(|e| format!("parsing {}: {e}", meta_src.display()))?
    } else {
        DeployMeta {
            git_dirty: Some(true),
            deployed_at_unix: Some(fallback_unix),
            ..Default::default()
        }
    };

    let mut info = meta.into_deploy_info(patch_bytes.as_deref(), fallback_unix);
    let stamp_unix = info.deployed_at_unix.unwrap_or(fallback_unix);
    let day = timeline::pacific_day(stamp_unix);
    let day_dir = library.join(&day);

    let key = archive_key(&info);
    let meta_name = format!("deploy-{key}.json");
    let patch_name = patch_bytes.as_ref().map(|_| format!("deploy-{key}.patch"));
    info.meta_file = Some(meta_name.clone());
    info.diff_file = patch_name.clone();

    let meta_dest = day_dir.join(&meta_name);
    let patch_dest = patch_name.as_ref().map(|n| day_dir.join(n));

    let meta_already_same = meta_dest.is_file()
        && fs::read_to_string(&meta_dest)
            .ok()
            .and_then(|t| serde_json::from_str::<DeployInfo>(&t).ok())
            .is_some_and(|existing| existing == info);
    let patch_already_same = match (&patch_bytes, &patch_dest) {
        (Some(bytes), Some(dest)) => {
            dest.is_file() && fs::read(dest).ok().is_some_and(|b| b == *bytes)
        }
        (None, None) => true,
        _ => false,
    };

    if meta_already_same && patch_already_same {
        return Ok(None);
    }

    fs::create_dir_all(&day_dir)?;
    if let (Some(bytes), Some(dest)) = (&patch_bytes, &patch_dest) {
        write_atomic(dest, bytes)?;
    }
    let json = serde_json::to_string_pretty(&info)?;
    write_atomic(&meta_dest, json.as_bytes())?;

    let patch_len = patch_bytes.as_ref().map(|b| b.len() as u64);
    Ok(Some(ArchivedDeploy {
        day_dir,
        info,
        meta_path: meta_dest,
        patch_path: patch_dest,
        patch_bytes: patch_len,
    }))
}

/// Read the active deploy snapshot (if any) directly from a Deploy Directory (without archiving).
pub fn read_deploy_dir_info(deploy_dir: &Path) -> Option<DeployInfo> {
    let meta_src = deploy_dir.join(DEPLOY_META_FILE);
    if !meta_src.is_file() {
        return None;
    }
    let text = fs::read_to_string(&meta_src).ok()?;
    let meta: DeployMeta = serde_json::from_str(&text).ok()?;
    let patch_src = deploy_dir.join(DEPLOY_DIFF_FILE);
    let patch_bytes = fs::read(&patch_src).ok().filter(|b| !b.is_empty());
    let fallback = file_mtime_unix(&meta_src).unwrap_or_else(now_unix);
    Some(meta.into_deploy_info(patch_bytes.as_deref(), fallback))
}

/// Load all archived deploy snapshots in one Day folder, newest first.
pub fn scan_day_deploys(day_dir: &Path) -> Vec<ArchivedDeploy> {
    let Ok(entries) = fs::read_dir(day_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if !lower.starts_with("deploy-") || !lower.ends_with(".json") {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(mut info) = serde_json::from_str::<DeployInfo>(&text) else {
            continue;
        };
        if info.meta_file.is_none() {
            info.meta_file = Some(name.to_string());
        }
        let patch_path = info
            .diff_file
            .as_deref()
            .map(|f| day_dir.join(f))
            .filter(|p| p.is_file())
            .or_else(|| {
                let candidate = path.with_extension("patch");
                candidate.is_file().then_some(candidate)
            });
        let patch_bytes = patch_path
            .as_ref()
            .and_then(|p| p.metadata().ok().map(|m| m.len()));
        if info.diff_file.is_none() {
            info.diff_file = patch_path
                .as_ref()
                .and_then(|p| p.file_name().and_then(|n| n.to_str()).map(str::to_string));
        }
        out.push(ArchivedDeploy {
            day_dir: day_dir.to_path_buf(),
            info,
            meta_path: path,
            patch_path,
            patch_bytes,
        });
    }
    out.sort_by(|a, b| {
        let ta = a.info.deployed_at_unix.unwrap_or(0);
        let tb = b.info.deployed_at_unix.unwrap_or(0);
        tb.cmp(&ta).then_with(|| b.meta_path.cmp(&a.meta_path))
    });
    out
}

/// Load all archived deploy snapshots across the Library, newest first.
pub fn scan_library_deploys(library: &Path) -> Vec<ArchivedDeploy> {
    let Ok(entries) = fs::read_dir(library) else {
        return Vec::new();
    };
    let mut days: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    days.sort();
    days.reverse();
    let mut out = Vec::new();
    for day in days {
        out.extend(scan_day_deploys(&day));
    }
    out.sort_by(|a, b| {
        let ta = a.info.deployed_at_unix.unwrap_or(0);
        let tb = b.info.deployed_at_unix.unwrap_or(0);
        tb.cmp(&ta).then_with(|| b.meta_path.cmp(&a.meta_path))
    });
    out
}

/// Find the best matching archived deploy for a run that started at `run_unix` with optional
/// log-derived `DeployInfo`.
pub fn match_archived_deploy<'a>(
    log_info: Option<&DeployInfo>,
    run_unix: i64,
    candidates: &'a [ArchivedDeploy],
) -> Option<&'a ArchivedDeploy> {
    if candidates.is_empty() {
        return None;
    }
    // 1. Exact deploy_id match.
    if let Some(id) = log_info.and_then(|i| i.deploy_id.as_deref()) {
        if let Some(found) = candidates
            .iter()
            .find(|c| c.info.deploy_id.as_deref() == Some(id))
        {
            return Some(found);
        }
    }
    // 2. Same git commit SHA: prefer the latest deploy at or before `run_unix` (+60s clock skew),
    //    or if none is before, the closest in time.
    if let Some(info) = log_info.filter(|i| i.git_sha.is_some()) {
        let sha_matches: Vec<&ArchivedDeploy> = candidates
            .iter()
            .filter(|c| info.same_commit(&c.info))
            .collect();
        if !sha_matches.is_empty() {
            if run_unix > 0 {
                if let Some(prior) = sha_matches
                    .iter()
                    .copied()
                    .filter(|c| c.info.deployed_at_unix.is_some_and(|t| t <= run_unix + 60))
                    .max_by_key(|c| c.info.deployed_at_unix.unwrap_or(0))
                {
                    return Some(prior);
                }
                return sha_matches.into_iter().min_by_key(|c| {
                    c.info
                        .deployed_at_unix
                        .map(|t| (run_unix - t).abs())
                        .unwrap_or(i64::MAX)
                });
            }
            return sha_matches.into_iter().next();
        }
        // Log explicitly named a different commit SHA than all archived deploys — don't misattribute!
        return None;
    }
    // 3. Log had no git SHA (e.g. a project without BuildConstants): pick the latest deploy
    //    deployed at or before `run_unix` (within 7 days).
    if run_unix > 0 {
        const MAX_AGE_S: i64 = 7 * 86_400;
        return candidates
            .iter()
            .filter(|c| {
                c.info
                    .deployed_at_unix
                    .is_some_and(|t| t <= run_unix + 60 && run_unix - t <= MAX_AGE_S)
            })
            .max_by_key(|c| c.info.deployed_at_unix.unwrap_or(0));
    }
    None
}

/// Group sessions by deploy (newest deploy first), including newly archived deploys that don't
/// have sessions yet.
pub fn group_sessions_by_deploy(
    sessions: &[SessionEntry],
    archived: &[ArchivedDeploy],
) -> Vec<DeployGroup> {
    let mut groups: HashMap<String, DeployGroup> = HashMap::new();

    for arch in archived {
        let key = arch.info.group_key();
        let sort_unix = arch.info.deployed_at_unix.unwrap_or(0);
        groups
            .entry(key.clone())
            .and_modify(|g| {
                g.info.merge_from(&arch.info);
                if g.patch_path.is_none() {
                    g.patch_path = arch.patch_path.clone();
                    g.patch_bytes = arch.patch_bytes;
                }
                if g.meta_path.is_none() {
                    g.meta_path = Some(arch.meta_path.clone());
                }
                g.sort_unix = g.sort_unix.max(sort_unix);
            })
            .or_insert_with(|| DeployGroup {
                key,
                info: arch.info.clone(),
                meta_path: Some(arch.meta_path.clone()),
                patch_path: arch.patch_path.clone(),
                patch_bytes: arch.patch_bytes,
                sessions: Vec::new(),
                sort_unix,
            });
    }

    for session in sessions {
        let mut info = session_deploy_info(session).cloned().unwrap_or_default();
        let matched_arch = match_archived_deploy(
            (!info.is_empty()).then_some(&info),
            session.ended_unix.unwrap_or(0),
            archived,
        );
        if let Some(arch) = matched_arch {
            info.merge_from(&arch.info);
        }
        let key = info.group_key();
        let sess_ts = session.ended_unix.unwrap_or(0);
        let group = groups.entry(key.clone()).or_insert_with(|| DeployGroup {
            key,
            info: info.clone(),
            meta_path: matched_arch.map(|a| a.meta_path.clone()),
            patch_path: matched_arch.and_then(|a| a.patch_path.clone()),
            patch_bytes: matched_arch.and_then(|a| a.patch_bytes),
            sessions: Vec::new(),
            sort_unix: info.deployed_at_unix.unwrap_or(0),
        });
        group.info.merge_from(&info);
        if group.patch_path.is_none() {
            if let Some(df) = group.info.diff_file.as_deref() {
                let candidate = session.path.join(df);
                if candidate.is_file() {
                    group.patch_bytes = candidate.metadata().ok().map(|m| m.len());
                    group.patch_path = Some(candidate);
                }
            }
        }
        if group.meta_path.is_none() {
            if let Some(mf) = group.info.meta_file.as_deref() {
                let candidate = session.path.join(mf);
                if candidate.is_file() {
                    group.meta_path = Some(candidate);
                }
            }
        }
        group.sort_unix = group.sort_unix.max(sess_ts);
        group.sessions.push(session.clone());
    }

    let mut list: Vec<DeployGroup> = groups.into_values().collect();
    for g in &mut list {
        g.sessions
            .sort_by(|a, b| b.ended_unix.unwrap_or(0).cmp(&a.ended_unix.unwrap_or(0)));
    }
    list.sort_by(|a, b| {
        let a_unknown = a.key == "unknown";
        let b_unknown = b.key == "unknown";
        a_unknown
            .cmp(&b_unknown)
            .then_with(|| b.sort_unix.cmp(&a.sort_unix))
            .then_with(|| a.key.cmp(&b.key))
    });
    list
}

/// Return the latest known deploy (and its sessions) for the "Since Last Deploy" filter.
pub fn latest_deploy_group(
    sessions: &[SessionEntry],
    archived: &[ArchivedDeploy],
) -> Option<DeployGroup> {
    let groups = group_sessions_by_deploy(sessions, archived);
    groups
        .iter()
        .find(|g| g.key != "unknown")
        .cloned()
        .or_else(|| groups.into_iter().next())
}

/// Return only sessions belonging to the latest deploy, plus that deploy's info.
pub fn filter_since_last_deploy(
    sessions: &[SessionEntry],
    archived: &[ArchivedDeploy],
) -> (Option<DeployInfo>, Vec<SessionEntry>) {
    match latest_deploy_group(sessions, archived) {
        Some(group) if group.key != "unknown" => (Some(group.info), group.sessions),
        Some(group) => (None, group.sessions),
        None => (None, Vec::new()),
    }
}

/// Extract `DeployInfo` from a `SessionEntry` (preferring Postmatch then Prematch).
pub fn session_deploy_info(entry: &SessionEntry) -> Option<&DeployInfo> {
    entry
        .postmatch
        .as_ref()
        .and_then(|r| r.deploy.as_ref())
        .or_else(|| entry.prematch.as_ref().and_then(|r| r.deploy.as_ref()))
}

/// Resolve the `.patch` path for a report if an archived diff exists in `day_dir` or `archived`.
pub fn resolve_patch_for_report(
    day_dir: &Path,
    report: &SavedReport,
    archived: &[ArchivedDeploy],
) -> Option<PathBuf> {
    let info = report.deploy.as_ref()?;
    if let Some(df) = info.diff_file.as_deref() {
        let p = day_dir.join(df);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Some(id) = info.deploy_id.as_deref() {
        if let Some(a) = archived
            .iter()
            .find(|a| a.info.deploy_id.as_deref() == Some(id))
        {
            if let Some(p) = &a.patch_path {
                if p.is_file() {
                    return Some(p.clone());
                }
            }
        }
    }
    if let Some(h) = info.diff_sha256.as_deref() {
        if let Some(a) = archived
            .iter()
            .find(|a| a.info.diff_sha256.as_deref() == Some(h))
        {
            if let Some(p) = &a.patch_path {
                if p.is_file() {
                    return Some(p.clone());
                }
            }
        }
    }
    None
}

/// Parse AdvantageKit / Gradle dirty strings into `Some(true)` / `Some(false)` / `None`.
pub fn parse_dirty_str(raw: &str) -> Option<bool> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() || lower == "unknown" || lower == "n/a" {
        return None;
    }
    if lower == "true"
        || lower == "1"
        || lower == "dirty"
        || lower.contains("uncommit")
        || lower.contains("uncomit")
    {
        return Some(true);
    }
    if lower == "false"
        || lower == "0"
        || lower == "clean"
        || lower.contains("all changes commit")
        || lower.contains("all changes comit")
    {
        return Some(false);
    }
    None
}

/// Parse RFC3339, `gversion` (`YYYY-MM-DD HH:MM:SS PDT`), or `YYYY-MM-DD_HH-MM-SS` into unix secs.
pub fn parse_timestamp_unix(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.timestamp());
    }
    if let Ok(n) = s.parse::<i64>() {
        if n > 1_000_000_000 {
            return Some(n);
        }
    }
    // Common gversion format: "2026-04-10 14:32:10 PDT" or "2026-04-10 14:32:10 -0700"
    let parts: Vec<&str> = s.split_whitespace().collect();
    if parts.len() >= 2 {
        if let (Ok(date), Ok(time)) = (
            NaiveDate::parse_from_str(parts[0], "%Y-%m-%d"),
            NaiveTime::parse_from_str(parts[1], "%H:%M:%S"),
        ) {
            let naive = NaiveDateTime::new(date, time);
            if let Some(&tz) = parts.get(2) {
                if let Some(offset_s) = parse_tz_offset_secs(tz) {
                    return FixedOffset::east_opt(offset_s)
                        .and_then(|o| o.from_local_datetime(&naive).single())
                        .map(|dt| dt.timestamp());
                }
            }
            return Los_Angeles
                .from_local_datetime(&naive)
                .single()
                .map(|dt| dt.timestamp());
        }
    }
    timeline::parse_stamp(s)
}

fn parse_tz_offset_secs(tz: &str) -> Option<i32> {
    match tz.to_ascii_uppercase().as_str() {
        "UTC" | "GMT" | "Z" => Some(0),
        "PST" => Some(-8 * 3600),
        "PDT" => Some(-7 * 3600),
        "MST" => Some(-7 * 3600),
        "MDT" => Some(-6 * 3600),
        "CST" => Some(-6 * 3600),
        "CDT" => Some(-5 * 3600),
        "EST" => Some(-5 * 3600),
        "EDT" => Some(-4 * 3600),
        other => {
            // +HHMM / -HHMM / +HH:MM / -HH:MM
            let b = other.as_bytes();
            let sign = match *b.first()? {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            let rest = &other[1..].replace(':', "");
            if rest.len() == 4 {
                let h: i32 = rest[0..2].parse().ok()?;
                let m: i32 = rest[2..4].parse().ok()?;
                return Some(sign * (h * 3600 + m * 60));
            }
            None
        }
    }
}

fn clean_meta_str(raw: Option<&str>) -> Option<String> {
    let s = raw?.trim();
    if s.is_empty()
        || s.eq_ignore_ascii_case("unknown")
        || s.eq_ignore_ascii_case("n/a")
        || s.eq_ignore_ascii_case("null")
    {
        return None;
    }
    Some(s.to_string())
}

fn synthesize_deploy_id(
    deployed_at_unix: Option<i64>,
    git_sha: Option<&str>,
    git_dirty: Option<bool>,
    diff_sha256: Option<&str>,
) -> String {
    let stamp = deployed_at_unix
        .map(timeline::stamp_label)
        .unwrap_or_else(|| "undated".into());
    let sha = git_sha
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| &s[..s.len().min(7)])
        .unwrap_or("nogit");
    match (git_dirty, diff_sha256) {
        (Some(true), Some(h)) if !h.is_empty() => {
            format!("{stamp}-{sha}-dirty-{}", &h[..h.len().min(8)])
        }
        (Some(true), _) => format!("{stamp}-{sha}-dirty"),
        (Some(false), _) => format!("{stamp}-{sha}-clean"),
        (None, Some(h)) if !h.is_empty() => format!("{stamp}-{sha}-{}", &h[..h.len().min(8)]),
        (None, _) => format!("{stamp}-{sha}"),
    }
}

fn archive_key(info: &DeployInfo) -> String {
    let raw = info
        .deploy_id
        .as_deref()
        .map(sanitize_key_part)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            synthesize_deploy_id(
                info.deployed_at_unix,
                info.git_sha.as_deref(),
                info.git_dirty,
                info.diff_sha256.as_deref(),
            )
        });
    if raw.len() > 64 {
        raw[..64].to_string()
    } else {
        raw
    }
}

fn sanitize_key_part(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn write_atomic(dest: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut tmp_name = dest.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(".pqpart");
    let tmp = dest.with_file_name(tmp_name);
    fs::write(&tmp, bytes)?;
    if dest.exists() {
        let _ = fs::remove_file(dest);
    }
    fs::rename(&tmp, dest)?;
    Ok(())
}

fn file_mtime_unix(path: &Path) -> Option<i64> {
    path.metadata()
        .ok()?
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs() as i64)
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::{SavedFailure, SavedMeasurement};

    fn make_session(
        label: &str,
        kind: &str,
        verdict: &str,
        ended: i64,
        deploy: Option<DeployInfo>,
        failures: Vec<(&str, &str)>,
        measurements: Vec<(&str, &str, f64)>,
    ) -> SessionEntry {
        let rep = SavedReport {
            kind: kind.into(),
            verdict: verdict.into(),
            event: None,
            match_number: (kind == "postmatch").then(|| label.into()),
            utility_mode: (kind == "prematch").then(|| label.into()),
            failures: failures
                .into_iter()
                .map(|(id, title)| SavedFailure {
                    rule_id: Some(id.into()),
                    title: title.into(),
                    detail: "bad".into(),
                    note: None,
                    cause: None,
                    wiring: false,
                    when: vec![],
                    lanes: vec![],
                    fields: vec![],
                })
                .collect(),
            silenced: vec![],
            eval_ms: None,
            wiring: None,
            clock: None,
            measurements: measurements
                .into_iter()
                .map(|(rule_id, name, value)| SavedMeasurement {
                    rule_id: rule_id.into(),
                    name: name.into(),
                    value,
                    unit: None,
                    rule_title: None,
                    baseline_eligible: false,
                    baseline: None,
                })
                .collect(),
            using_builtin_rules: false,
            log_files: vec![],
            deploy,
        };
        SessionEntry {
            path: PathBuf::from("2026-03-14"),
            label: label.into(),
            kind: if kind == "prematch" {
                "Prematch".into()
            } else {
                "Match".into()
            },
            prematch: (kind == "prematch").then(|| rep.clone()),
            postmatch: (kind == "postmatch").then_some(rep),
            ended_unix: Some(ended),
            report_file: None,
        }
    }

    #[test]
    fn parses_akit_dirty_strings_including_gversion_typo() {
        assert_eq!(parse_dirty_str("Uncommitted changes"), Some(true));
        assert_eq!(parse_dirty_str("Uncomitted changes"), Some(true));
        assert_eq!(parse_dirty_str("All changes committed"), Some(false));
        assert_eq!(parse_dirty_str("true"), Some(true));
        assert_eq!(parse_dirty_str("0"), Some(false));
        assert_eq!(parse_dirty_str("Unknown"), None);
    }

    #[test]
    fn parses_rfc3339_and_gversion_build_dates() {
        let iso = parse_timestamp_unix("2026-04-10T21:32:10Z").unwrap();
        let pdt = parse_timestamp_unix("2026-04-10 14:32:10 PDT").unwrap();
        assert_eq!(iso, pdt);
    }

    #[test]
    fn archives_deploy_meta_and_patch_idempotently_into_pacific_day() {
        let root = std::env::temp_dir().join("pq-deploy-archive-test");
        let _ = fs::remove_dir_all(&root);
        let deploy_dir = root.join("deploy-cache");
        let library = root.join("library");
        fs::create_dir_all(&deploy_dir).unwrap();
        fs::create_dir_all(&library).unwrap();

        let meta = serde_json::json!({
            "schema": 1,
            "git_sha": "a1b2c3d4e5f6789012345678901234567890abcd",
            "git_branch": "feat/shooter",
            "git_dirty": true,
            "deployed_at_unix": 1775858400, // 2026-04-10 PDT
            "commit_subject": "Tune hood PID",
            "changed_files": ["src/main/java/frc/robot/Shooter.java"]
        });
        fs::write(
            deploy_dir.join(DEPLOY_META_FILE),
            serde_json::to_string_pretty(&meta).unwrap(),
        )
        .unwrap();
        let patch = "diff --git a/Shooter.java b/Shooter.java\n@@ -1 +1 @@\n-kP = 1.0;\n+kP = 1.5;\n";
        fs::write(deploy_dir.join(DEPLOY_DIFF_FILE), patch).unwrap();

        // First call archives into the Pacific Day folder.
        let archived = archive_from_deploy_dir(&deploy_dir, &library)
            .unwrap()
            .expect("should archive new deploy");
        assert!(archived.meta_path.is_file());
        assert!(archived.patch_path.as_ref().unwrap().is_file());
        assert_eq!(
            archived.day_dir.file_name().unwrap().to_str().unwrap(),
            "2026-04-10"
        );
        assert_eq!(archived.info.short_sha(), Some("a1b2c3d"));
        assert_eq!(archived.info.git_dirty, Some(true));
        assert!(archived.info.diff_sha256.is_some());

        // Second call with identical files is a no-op.
        assert!(archive_from_deploy_dir(&deploy_dir, &library)
            .unwrap()
            .is_none());

        // A new dirty edit on the SAME commit produces a second archive without overwriting.
        fs::write(
            deploy_dir.join(DEPLOY_DIFF_FILE),
            "diff --git a/Shooter.java b/Shooter.java\n@@ -1 +1 @@\n-kP = 1.0;\n+kP = 2.0;\n",
        )
        .unwrap();
        let second = archive_from_deploy_dir(&deploy_dir, &library)
            .unwrap()
            .expect("should archive second dirty deploy");
        assert_ne!(archived.meta_path, second.meta_path);

        let found = scan_library_deploys(&library);
        assert_eq!(found.len(), 2);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn degrades_gracefully_when_deploy_files_are_absent() {
        let root = std::env::temp_dir().join("pq-deploy-absent-test");
        let _ = fs::remove_dir_all(&root);
        let deploy_dir = root.join("deploy-cache");
        let library = root.join("library");
        fs::create_dir_all(&deploy_dir).unwrap();
        fs::write(deploy_dir.join("rules.yaml"), "name: test\n").unwrap();

        assert!(archive_from_deploy_dir(&deploy_dir, &library)
            .unwrap()
            .is_none());
        assert!(scan_library_deploys(&library).is_empty());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn groups_sessions_since_last_deploy_and_compares_across_deploys() {
        let d1 = DeployInfo {
            deploy_id: Some("d1".into()),
            git_sha: Some("1111111aaaa".into()),
            git_branch: Some("main".into()),
            git_dirty: Some(false),
            deployed_at_unix: Some(1_000),
            ..Default::default()
        };
        let d2 = DeployInfo {
            deploy_id: Some("d2".into()),
            git_sha: Some("2222222bbbb".into()),
            git_branch: Some("feat/intake".into()),
            git_dirty: Some(true),
            deployed_at_unix: Some(2_000),
            ..Default::default()
        };

        let sessions = vec![
            make_session(
                "SelfTest",
                "prematch",
                "red",
                1_100,
                Some(d1.clone()),
                vec![("batt", "Battery"), ("can", "CAN Drop")],
                vec![("friction", "Indexer", 10.0)],
            ),
            make_session(
                "Q1",
                "postmatch",
                "green",
                1_200,
                Some(d1.clone()),
                vec![],
                vec![("friction", "Indexer", 12.0)],
            ),
            make_session(
                "SelfTest",
                "prematch",
                "red",
                2_100,
                Some(d2.clone()),
                vec![("can", "CAN Drop"), ("vision", "Vision")],
                vec![("friction", "Indexer", 15.0)],
            ),
            make_session(
                "Q2",
                "postmatch",
                "green",
                2_200,
                Some(d2.clone()),
                vec![],
                vec![],
            ),
        ];

        let groups = group_sessions_by_deploy(&sessions, &[]);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].key, "d2");
        assert_eq!(groups[0].sessions.len(), 2);
        assert_eq!(groups[0].pass_count(), 1);
        assert_eq!(groups[0].fail_count(), 1);
        assert_eq!(groups[1].key, "d1");

        let (latest_info, since_latest) = filter_since_last_deploy(&sessions, &[]);
        assert_eq!(latest_info.unwrap().deploy_id.as_deref(), Some("d2"));
        assert_eq!(since_latest.len(), 2);

        let cmp = compare_deploys(&groups[0], &groups[1]);
        assert_eq!(cmp.new_failures.len(), 1);
        assert_eq!(cmp.new_failures[0].rule_id, "vision");
        assert_eq!(cmp.resolved_failures.len(), 1);
        assert_eq!(cmp.resolved_failures[0].rule_id, "batt");
        assert_eq!(cmp.persistent_failures.len(), 1);
        assert_eq!(cmp.persistent_failures[0].rule_id, "can");
        assert_eq!(cmp.measurement_deltas.len(), 1);
        assert!((cmp.measurement_deltas[0].baseline_avg - 11.0).abs() < 1e-6);
        assert!((cmp.measurement_deltas[0].current_avg - 15.0).abs() < 1e-6);
    }
}
