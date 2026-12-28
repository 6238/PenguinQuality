//! Version & firmware inventory, parsing, and PASS/FAIL evaluation across the whole robot.
//!
//! Collects version facts from safe sources (AdvantageKit `.wpilog`, Phoenix `.hoot` logs via
//! owlet, PhotonVision logs and live NT4 topics, Driver Station logs, `pq-versions.json` /
//! `vendordeps/*.json` / `build.gradle`, SSH-cached `robot-info.json`, and opt-in `:1250` diag
//! inventory when explicitly enabled by the user). Never polls `:1250` on its own.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::phoenix::PhoenixDevice;
use crate::wiring::DeviceType;

/// Build-time manifest written into `src/main/deploy/pq-versions.json` (optional).
pub const VERSIONS_MANIFEST_FILE: &str = "pq-versions.json";
/// Robot OS metadata cached by SSH Sync into `deploy-cache/robot-info.json` (optional).
pub const ROBOT_INFO_CACHE_FILE: &str = "robot-info.json";

/// Strict PASS/FAIL/SKIP verdict for a version rule (never emits warning tiers).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionVerdict {
    Pass,
    Fail,
    Skip,
}

/// Declarative expectations for `check: versions` in `rules.yaml`.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct VersionExpect {
    /// Exact normalized version must match another component (e.g. `photonlib`).
    #[serde(rename = "match", default)]
    pub match_component: Option<String>,
    /// Season year (e.g. 2026, 2027) must match another component (e.g. `wpilib`).
    #[serde(default)]
    pub year_of: Option<String>,
    /// Major (and `.70` alpha-line minor) must be compatible with another component (e.g. `phoenix6`).
    #[serde(default)]
    pub compatible_with: Option<String>,
    /// Exact normalized version string pinned by the team (e.g. `"limelightosr-2027.0.0-beta15"`).
    #[serde(default)]
    pub pinned: Option<String>,
    /// Minimum version string (e.g. `"17"` or `"2027.0.0-alpha.1"`).
    #[serde(default)]
    pub min: Option<String>,
    /// Minimum version taken from another component (e.g. `java_target`).
    #[serde(default)]
    pub min_of: Option<String>,
    /// Per-model minimum firmware versions (e.g. `{ TalonFX: "26.3.0", CANcoder: "26.1.1" }`).
    #[serde(default)]
    pub min_per_model: BTreeMap<String, String>,
    /// Every observed instance (e.g. all PhotonVision coprocessors) must run the same version.
    #[serde(default)]
    pub same_across: bool,
    /// Every Phoenix device of the same model must run the same firmware version.
    #[serde(default)]
    pub same_per_model: bool,
    /// Whether an `"unknown"` / `"dev-unknown"` version fails (default follows `on_missing`).
    #[serde(default)]
    pub fail_on_unknown: Option<bool>,
}

/// One CTRE / CAN device's firmware version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceFirmware {
    /// Canonical model key: `TalonFX`, `TalonFXS`, `CANcoder`, `Pigeon2`, `CANdle`, `CANrange`, `CANdi`.
    pub model: String,
    pub id: Option<u32>,
    pub bus: Option<String>,
    /// Display name, e.g. `TalonFX-54` or the device's name from `names.yaml`.
    pub key: String,
    /// Firmware version string, e.g. `26.3.0.0`.
    pub version: String,
}

/// All version & firmware facts gathered for one Report or Live Watch session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VersionInventory {
    /// Single-valued components (`os_image`, `wpilib`, `java`, `java_target`, `photonlib`,
    /// `phoenix6`, `advantagekit`, `penguinquality`, `fpga_version`, ...).
    pub components: BTreeMap<String, String>,
    /// Observed PhotonVision coprocessor versions: `(source_label, version)`.
    pub photonvision: Vec<(String, String)>,
    /// Observed Phoenix device firmware, keyed by canonical device ID (`bus/Model-ID` or `Model-ID`).
    pub phoenix_firmware: BTreeMap<String, DeviceFirmware>,
    /// Explicit Phoenix firmware mismatch alerts seen in console or Driver Station logs.
    pub phoenix_firmware_alerts: Vec<String>,
    /// Explicit PhotonVision/PhotonLib version mismatch alerts seen in console or DS logs.
    pub photon_version_alerts: Vec<String>,
    /// Errors encountered while reading a component's source (e.g. missing owlet compliancy).
    pub source_errors: BTreeMap<String, String>,
}

impl VersionInventory {
    pub fn set_component(&mut self, name: impl Into<String>, value: impl Into<String>) {
        let key = normalize_component_name(&name.into());
        let val = value.into().trim().to_string();
        if !key.is_empty() && !val.is_empty() {
            self.components.insert(key, val);
        }
    }

    pub fn set_component_if_absent(&mut self, name: impl Into<String>, value: impl Into<String>) {
        let key = normalize_component_name(&name.into());
        let val = value.into().trim().to_string();
        if !key.is_empty() && !val.is_empty() {
            self.components.entry(key).or_insert(val);
        }
    }

    pub fn add_photonvision(&mut self, source: impl Into<String>, version: impl Into<String>) {
        let source = source.into();
        let version = version.into().trim().to_string();
        if version.is_empty() {
            return;
        }
        if let Some(existing) = self.photonvision.iter_mut().find(|(s, _)| *s == source) {
            existing.1 = version;
        } else {
            self.photonvision.push((source, version));
        }
    }

    pub fn add_device_firmware(&mut self, dev: DeviceFirmware) {
        if is_unknown(&dev.version) {
            return;
        }
        let map_key = match &dev.bus {
            Some(b) if !b.is_empty() => format!("{}/{}", b.to_ascii_lowercase(), dev.key),
            _ => dev.key.clone(),
        };
        self.phoenix_firmware.insert(map_key, dev);
    }

    pub fn add_phoenix_devices(&mut self, devices: &[PhoenixDevice]) {
        for d in devices {
            if d.kind == DeviceType::Other {
                continue;
            }
            let Some(fw) = &d.firmware else {
                continue;
            };
            let key = d
                .name
                .as_deref()
                .filter(|n| !n.trim().is_empty())
                .map(|n| format!("{n} ({})", d.key()))
                .unwrap_or_else(|| d.key());
            self.add_device_firmware(DeviceFirmware {
                model: d.kind.key_name().to_string(),
                id: Some(d.id),
                bus: d.bus.clone(),
                key,
                version: fw.clone(),
            });
        }
    }

    pub fn add_phoenix_alert(&mut self, msg: String) {
        if !msg.is_empty() && !self.phoenix_firmware_alerts.contains(&msg) {
            self.phoenix_firmware_alerts.push(msg);
        }
    }

    pub fn add_photon_alert(&mut self, msg: String) {
        if !msg.is_empty() && !self.photon_version_alerts.contains(&msg) {
            self.photon_version_alerts.push(msg);
        }
    }

    /// Merge missing values from `fallback` into `self` (existing values in `self` win).
    pub fn merge_fallback(&mut self, fallback: &VersionInventory) {
        for (k, v) in &fallback.components {
            self.components.entry(k.clone()).or_insert_with(|| v.clone());
        }
        if self.photonvision.is_empty() {
            self.photonvision = fallback.photonvision.clone();
        }
        for (k, v) in &fallback.phoenix_firmware {
            self.phoenix_firmware
                .entry(k.clone())
                .or_insert_with(|| v.clone());
        }
        for a in &fallback.phoenix_firmware_alerts {
            self.add_phoenix_alert(a.clone());
        }
        for a in &fallback.photon_version_alerts {
            self.add_photon_alert(a.clone());
        }
        for (k, v) in &fallback.source_errors {
            self.source_errors
                .entry(k.clone())
                .or_insert_with(|| v.clone());
        }
    }
}

pub fn normalize_component_name(name: &str) -> String {
    let lower = name.trim().to_ascii_lowercase().replace('-', "_");
    match lower.as_str() {
        "os" | "image" | "systemcore" | "roborio" | "os_version" => "os_image".into(),
        "jdk" | "jre" | "java_version" => "java".into(),
        "gradlerio" | "wpilib_version" => "wpilib".into(),
        "photon" | "pv" => "photonvision".into(),
        "photon_lib" => "photonlib".into(),
        "phoenix" | "phoenix_6" | "ctre" => "phoenix6".into(),
        "firmware" | "ctre_firmware" | "motor_firmware" => "phoenix_firmware".into(),
        "akit" => "advantagekit".into(),
        "pq" | "penguin_quality" => "penguinquality".into(),
        _ => lower,
    }
}

// --- Version parsing & comparison ------------------------------------------------------------

/// True for placeholder/unpopulated version strings like `"dev-unknown"`, `"unknown"`, `"0.0.0.0"`.
pub fn is_unknown(v: &str) -> bool {
    let trimmed = v.trim();
    if trimmed.is_empty() {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    let stripped = lower.strip_prefix("dev-").unwrap_or(&lower);
    let stripped = stripped.strip_prefix('v').unwrap_or(stripped);
    if matches!(
        stripped,
        "" | "unknown" | "none" | "null" | "n/a" | "na" | "unset"
    ) {
        return true;
    }
    // All-zero firmware version like "0.0.0.0" means the device never reported firmware.
    stripped.contains('0') && stripped.chars().all(|c| c == '0' || c == '.')
}

/// Normalize a version string for equality comparison:
/// `"dev-v2027.0.0-alpha-2"` -> `"2027.0.0-alpha-2"`, `"v2026.3.1"` -> `"2026.3.1"`.
pub fn normalize_version(v: &str) -> String {
    let s = v.trim();
    let s = s.strip_prefix("dev-").unwrap_or(s);
    if let Some(rest) = s.strip_prefix('v').or_else(|| s.strip_prefix('V')) {
        if rest.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            return rest.to_string();
        }
    }
    s.to_string()
}

/// Extract the 4-digit FRC season year (2020..=2099) from any version string:
/// - `"limelightosr-2027.0.0-beta15"` -> `Some(2027)`
/// - `"FRC_roboRIO2_2026_v2.0"` -> `Some(2026)`
/// - `"dev-v2027.0.0-alpha-2"` -> `Some(2027)`
/// - `"2026.3.1"` -> `Some(2026)`
pub fn version_year(v: &str) -> Option<u32> {
    if is_unknown(v) {
        return None;
    }
    let norm = normalize_version(v);
    for token in norm.split(|c: char| !c.is_ascii_digit()) {
        if token.len() == 4 {
            if let Ok(year) = token.parse::<u32>() {
                if (2020..=2099).contains(&year) {
                    return Some(year);
                }
            }
        }
    }
    None
}

/// Extract the leading dotted numeric version tuple from a version string:
/// - `"26.70.0.0"` -> `[26, 70, 0, 0]`
/// - `"limelightosr-2027.0.0-beta15"` -> `[2027, 0, 0]`
/// - `"17.0.12"` -> `[17, 0, 12]`
/// - `"FRC_roboRIO2_2026_v2.0"` -> `[2026, 2, 0]`
pub fn version_numbers(v: &str) -> Vec<u32> {
    let s = normalize_version(v);
    // Special case: FRC roboRIO image names like `FRC_roboRIO2_2026_v2.0`.
    let lower = s.to_ascii_lowercase();
    if lower.contains("roborio") {
        let mut out = Vec::new();
        if let Some(year) = version_year(&s) {
            out.push(year);
        }
        if let Some(pos) = lower.rfind("_v") {
            let tail = &s[pos + 2..];
            for part in tail.split('.') {
                let digits: String = part.chars().take_while(|c| c.is_ascii_digit()).collect();
                if let Ok(n) = digits.parse::<u32>() {
                    out.push(n);
                } else {
                    break;
                }
            }
        }
        if !out.is_empty() {
            return out;
        }
    }
    // Find the first digit run that starts a version number.
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() && !bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i >= bytes.len() {
        return Vec::new();
    }
    let tail = &s[i..];
    let mut nums = Vec::new();
    for part in tail.split('.') {
        let digits: String = part.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            break;
        }
        if let Ok(n) = digits.parse::<u32>() {
            nums.push(n);
        } else {
            break;
        }
        // Stop if this segment had a non-digit suffix like `-alpha` or `-beta15`.
        if digits.len() < part.len() {
            break;
        }
    }
    nums
}

/// Extract any pre-release suffix after the numeric tuple (e.g. `"-alpha-2"`, `"-beta15"`).
fn prerelease_tag(v: &str) -> Option<String> {
    let s = normalize_version(v);
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() && !bytes[i].is_ascii_digit() {
        i += 1;
    }
    let tail = &s[i..];
    // Walk past digits and dots.
    let mut j = 0;
    let tb = tail.as_bytes();
    while j < tb.len() && (tb[j].is_ascii_digit() || tb[j] == b'.') {
        j += 1;
    }
    let rest = tail[j..].trim();
    if let Some(tag) = rest.strip_prefix('-') {
        let tag = tag.trim();
        if !tag.is_empty() {
            return Some(tag.to_ascii_lowercase());
        }
    }
    None
}

/// True if `actual >= min` using numeric tuple comparison (with pre-release awareness).
pub fn version_gte(actual: &str, min: &str) -> Option<bool> {
    if is_unknown(actual) || is_unknown(min) {
        return None;
    }
    let a = version_numbers(actual);
    let b = version_numbers(min);
    if a.is_empty() || b.is_empty() {
        return None;
    }
    let len = a.len().max(b.len());
    for i in 0..len {
        let av = a.get(i).copied().unwrap_or(0);
        let bv = b.get(i).copied().unwrap_or(0);
        if av != bv {
            return Some(av > bv);
        }
    }
    // Same numeric tuple: a final release is >= any pre-release.
    match (prerelease_tag(actual), prerelease_tag(min)) {
        (None, None) => Some(true),
        (None, Some(_)) => Some(true),
        (Some(_), None) => Some(false),
        (Some(ap), Some(bp)) => Some(ap >= bp),
    }
}

/// True if `a` and `b` represent the same normalized version.
pub fn same_version(a: &str, b: &str) -> bool {
    normalize_version(a).eq_ignore_ascii_case(&normalize_version(b))
}

/// Check Phoenix firmware vs Phoenix 6 API compatibility (or general season-year compatibility
/// for 4-digit versions).
///
/// For CTRE Phoenix 6:
/// - Standard season (e.g. API `26.1.0`, firmware `26.3.0.0`): major version must match (`26 == 26`).
/// - Next-season alpha/beta line where minor >= 50 (e.g. SystemCore API `26.70.0-alpha-2`,
///   firmware `26.70.0.0`): BOTH major and minor must match (`26.70 == 26.70`), so a `26.3.0.0`
///   spare motor fails clearly against `26.70.0-alpha-2`!
pub fn phoenix_compatible(firmware: &str, api: &str) -> Option<bool> {
    if is_unknown(firmware) || is_unknown(api) {
        return None;
    }
    let fw = version_numbers(firmware);
    let ap = version_numbers(api);
    if fw.is_empty() || ap.is_empty() {
        return None;
    }
    if fw[0] != ap[0] {
        return Some(false);
    }
    let fw_min = fw.get(1).copied().unwrap_or(0);
    let ap_min = ap.get(1).copied().unwrap_or(0);
    if fw_min >= 50 || ap_min >= 50 {
        return Some(fw_min == ap_min);
    }
    Some(true)
}

/// General compatibility check between two components:
/// - If both have 4-digit season years, years must match.
/// - Otherwise (e.g. Phoenix 26.x / 26.70.x), uses [`phoenix_compatible`].
pub fn versions_compatible(actual: &str, reference: &str) -> Option<bool> {
    if let (Some(ay), Some(ry)) = (version_year(actual), version_year(reference)) {
        return Some(ay == ry);
    }
    phoenix_compatible(actual, reference)
}

// --- Parsing files & signals -----------------------------------------------------------------

#[derive(Debug, Deserialize, Default)]
struct VersionsManifestFile {
    #[serde(default)]
    wpilib: Option<String>,
    #[serde(default)]
    gradlerio: Option<String>,
    #[serde(default)]
    java: Option<String>,
    #[serde(default)]
    java_target: Option<String>,
    #[serde(default)]
    os_image: Option<String>,
    #[serde(default)]
    vendordeps: BTreeMap<String, String>,
    #[serde(default)]
    versions: BTreeMap<String, String>,
}

#[derive(Debug, Serialize, Deserialize, Default)]
pub struct RobotInfoCache {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_image: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub java: Option<String>,
}

/// Parse `src/main/deploy/pq-versions.json` into a [`VersionInventory`].
pub fn parse_versions_manifest(json: &str) -> Option<VersionInventory> {
    let manifest: VersionsManifestFile = serde_json::from_str(json).ok()?;
    let mut inv = VersionInventory::default();
    if let Some(w) = manifest.wpilib.or(manifest.gradlerio) {
        inv.set_component("wpilib", w);
    }
    if let Some(j) = manifest.java {
        inv.set_component("java", j);
    }
    if let Some(jt) = manifest.java_target {
        inv.set_component("java_target", jt);
    }
    if let Some(os) = manifest.os_image {
        inv.set_component("os_image", os);
    }
    for (k, v) in manifest.vendordeps.into_iter().chain(manifest.versions) {
        inv.set_component(k, v);
    }
    Some(inv)
}

/// Parse WPILib GradleRIO version and Java target version from `build.gradle` / `build.gradle.kts`.
pub fn parse_gradle_versions(text: &str) -> (Option<String>, Option<String>) {
    let mut wpilib: Option<String> = None;
    let mut java_target: Option<String> = None;

    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with("//") || line.starts_with('*') {
            continue;
        }
        if wpilib.is_none()
            && (line.contains("GradleRIO") || line.contains("gradlerio"))
            && line.contains("version")
        {
            if let Some(after_ver) = line.split("version").nth(1) {
                if let Some(v) = first_quoted(after_ver) {
                    if !v.is_empty() {
                        wpilib = Some(v);
                    }
                }
            }
        }
        if java_target.is_none() {
            if let Some(pos) = line.find("JavaVersion.VERSION_") {
                let tail = &line[pos + "JavaVersion.VERSION_".len()..];
                let num = tail
                    .strip_prefix("1_")
                    .unwrap_or(tail)
                    .chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect::<String>();
                if !num.is_empty() {
                    java_target = Some(num);
                }
            } else if let Some(pos) = line.find("JavaLanguageVersion.of(") {
                let tail = &line[pos + "JavaLanguageVersion.of(".len()..];
                let num: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
                if !num.is_empty() {
                    java_target = Some(num);
                }
            } else if line.contains("sourceCompatibility") || line.contains("targetCompatibility") {
                if let Some(rhs) = line.split('=').nth(1) {
                    let rhs = rhs.trim().trim_matches('"').trim_matches('\'');
                    let num: String = rhs.chars().take_while(|c| c.is_ascii_digit()).collect();
                    if !num.is_empty() {
                        java_target = Some(num);
                    }
                }
            }
        }
    }
    (wpilib, java_target)
}

fn first_quoted(s: &str) -> Option<String> {
    for q in ['"', '\''] {
        if let Some(start) = s.find(q) {
            let rest = &s[start + 1..];
            if let Some(end) = rest.find(q) {
                return Some(rest[..end].trim().to_string());
            }
        }
    }
    None
}

/// Parse roboRIO `/etc/natinst/share/ni-rt.ini` for `IMAGEVERSION = "FRC_roboRIO2_2026_v2.0"`.
pub fn parse_ni_rt_image_version(text: &str) -> Option<String> {
    for line in text.lines() {
        let trimmed = line.trim();
        let Some((k, v)) = trimmed.split_once('=') else {
            continue;
        };
        if k.trim().eq_ignore_ascii_case("IMAGEVERSION") {
            let cleaned = v.trim().trim_matches('"').trim_matches('\'').trim();
            if !cleaned.is_empty() {
                return Some(cleaned.to_string());
            }
        }
    }
    None
}

/// Parse `/etc/os-release` for `PRETTY_NAME` or `VERSION_ID` (fallback for Linux/SystemCore SSH).
pub fn parse_os_release_version(text: &str) -> Option<String> {
    let mut pretty = None;
    let mut version_id = None;
    for line in text.lines() {
        let Some((k, v)) = line.trim().split_once('=') else {
            continue;
        };
        let cleaned = v.trim().trim_matches('"').trim_matches('\'').trim();
        if cleaned.is_empty() {
            continue;
        }
        match k.trim() {
            "VERSION" | "VERSION_ID" => version_id = Some(cleaned.to_string()),
            "PRETTY_NAME" => pretty = Some(cleaned.to_string()),
            _ => {}
        }
    }
    pretty
        .filter(|p| version_year(p).is_some())
        .or(version_id)
}

/// Map a vendordep filename (`photonlib.json`, `Phoenix6-26.70.0-alpha-2.json`, etc.) or its
/// JSON `name` field to a canonical component name.
pub fn vendordep_component_key(file_name: &str, json_name: Option<&str>) -> Option<String> {
    let f = file_name.to_ascii_lowercase();
    let n = json_name.unwrap_or("").to_ascii_lowercase();
    if f.contains("photonlib") || n.contains("photonlib") {
        Some("photonlib".into())
    } else if f.contains("phoenix6") || n.contains("phoenix6") || n.contains("phoenix 6") {
        Some("phoenix6".into())
    } else if f.contains("advantagekit") || n.contains("advantagekit") {
        Some("advantagekit".into())
    } else if f.contains("penguinquality") || n.contains("penguinquality") {
        Some("penguinquality".into())
    } else if f.contains("revlib") || n.contains("revlib") {
        Some("revlib".into())
    } else {
        None
    }
}

type RepoVersionCache = HashMap<(PathBuf, String), VersionInventory>;
static REPO_CACHE: Mutex<Option<RepoVersionCache>> = Mutex::new(None);

/// Collect version references from the Deploy Directory (`pq-versions.json`, `robot-info.json`)
/// and, when the deploy directory lives inside a robot project / git repo, `build.gradle` and
/// `vendordeps/*.json` (preferring `git show <sha>:...` when `git_sha` is supplied).
pub fn collect_from_deploy(deploy: Option<&Path>, git_sha: Option<&str>) -> VersionInventory {
    let mut inv = VersionInventory::default();
    let Some(deploy) = deploy else {
        return inv;
    };

    // 1. Build-time manifest (`pq-versions.json`) right inside the deploy dir or deploy cache.
    if let Ok(text) = fs::read_to_string(deploy.join(VERSIONS_MANIFEST_FILE)) {
        if let Some(m) = parse_versions_manifest(&text) {
            inv.merge_fallback(&m);
        }
    }

    // 2. SSH-cached robot OS/Java info (`robot-info.json`) inside deploy cache.
    if let Ok(text) = fs::read_to_string(deploy.join(ROBOT_INFO_CACHE_FILE)) {
        if let Ok(info) = serde_json::from_str::<RobotInfoCache>(&text) {
            if let Some(os) = info.os_image {
                inv.set_component_if_absent("os_image", os);
            }
            if let Some(java) = info.java {
                inv.set_component_if_absent("java", java);
            }
        }
    }

    // 3. Project files (`build.gradle`, `vendordeps/*.json`) walking up from Deploy Directory.
    let project_root = deploy.ancestors().find(|d| {
        d.join("build.gradle").is_file()
            || d.join("build.gradle.kts").is_file()
            || d.join("vendordeps").is_dir()
    });
    let Some(project_root) = project_root else {
        return inv;
    };
    let git_root = project_root.ancestors().find(|d| d.join(".git").exists());
    let sha_key = git_sha.map(str::trim).unwrap_or("").to_string();
    let cache_key = (project_root.to_path_buf(), sha_key.clone());

    let repo_inv = {
        let cached = REPO_CACHE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert_with(HashMap::new)
            .get(&cache_key)
            .cloned();
        if let Some(hit) = cached {
            hit
        } else {
            let fresh = read_project_versions(project_root, git_root, (!sha_key.is_empty()).then_some(sha_key.as_str()));
            REPO_CACHE
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_or_insert_with(HashMap::new)
                .insert(cache_key, fresh.clone());
            fresh
        }
    };
    inv.merge_fallback(&repo_inv);
    inv
}

fn git_show(git_root: &Path, sha: &str, rel_path: &str) -> Option<String> {
    let mut cmd = std::process::Command::new("git");
    cmd.arg("-C")
        .arg(git_root)
        .arg("show")
        .arg(format!("{sha}:{rel_path}"));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = cmd.output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn read_project_file(
    path: &Path,
    git_root: Option<&Path>,
    sha: Option<&str>,
) -> Option<String> {
    if let (Some(root), Some(sha)) = (git_root, sha) {
        if let Ok(rel) = path.strip_prefix(root) {
            let rel_s = rel.to_string_lossy().replace('\\', "/");
            if let Some(text) = git_show(root, sha, &rel_s) {
                return Some(text);
            }
        }
    }
    fs::read_to_string(path).ok()
}

fn read_project_versions(
    project_root: &Path,
    git_root: Option<&Path>,
    sha: Option<&str>,
) -> VersionInventory {
    let mut inv = VersionInventory::default();
    for gradle_name in ["build.gradle", "build.gradle.kts"] {
        let gradle = project_root.join(gradle_name);
        if gradle.is_file() {
            if let Some(text) = read_project_file(&gradle, git_root, sha) {
                let (wpilib, java_target) = parse_gradle_versions(&text);
                if let Some(w) = wpilib {
                    inv.set_component_if_absent("wpilib", w);
                }
                if let Some(j) = java_target {
                    inv.set_component_if_absent("java_target", j);
                }
            }
        }
    }
    let vd_dir = project_root.join("vendordeps");
    if let Ok(entries) = fs::read_dir(&vd_dir) {
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("json"))
            })
            .collect();
        paths.sort();
        for path in paths {
            let fname = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("");
            let Some(text) = read_project_file(&path, git_root, sha) else {
                continue;
            };
            let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else {
                continue;
            };
            let json_name = val.get("name").and_then(|v| v.as_str());
            let Some(comp) = vendordep_component_key(fname, json_name) else {
                continue;
            };
            if let Some(ver) = val.get("version").and_then(|v| v.as_str()) {
                inv.set_component_if_absent(comp, ver);
            }
        }
    }
    inv
}

// --- Topic & signal parsers (wpilog, hoot, NT4, console) -------------------------------------

/// Parse a Phoenix hoot or NT4 version-component signal key:
/// - `Phoenix6/TalonFX-54/VersionMajor` -> `("TalonFX", Some(54), "VersionMajor")`
/// - `/AdvantageKit/Phoenix6/CANcoder-3/VersionMinor` -> `("CANcoder", Some(3), "VersionMinor")`
pub fn parse_phoenix_version_signal(key: &str) -> Option<(String, Option<u32>, &'static str)> {
    let part = if key.ends_with("/VersionMajor") {
        "VersionMajor"
    } else if key.ends_with("/VersionMinor") {
        "VersionMinor"
    } else if key.ends_with("/VersionBugfix") {
        "VersionBugfix"
    } else if key.ends_with("/VersionBuild") {
        "VersionBuild"
    } else {
        return None;
    };
    let head = key.strip_suffix(&format!("/{part}"))?;
    let device_seg = head.rsplit('/').next()?;
    let (model, id) = parse_device_segment(device_seg)?;
    Some((model, id, part))
}

/// Parse a direct firmware string topic published by robot code or PenguinQuality Java lib:
/// - `/PenguinQuality/Firmware/TalonFX-54`
/// - `/AdvantageKit/RealOutputs/PenguinQuality/Firmware/TalonFX-54`
/// - `/AdvantageKit/RealMetadata/PQ/Firmware/TalonFX-54`
/// - `/Phoenix6/TalonFX-54/FirmwareVersion`
pub fn parse_firmware_topic(topic: &str) -> Option<(String, Option<u32>, String)> {
    for prefix in [
        "/PenguinQuality/Firmware/",
        "/AdvantageKit/RealOutputs/PenguinQuality/Firmware/",
        "/RealOutputs/PenguinQuality/Firmware/",
        "/AdvantageKit/RealMetadata/PQ/Firmware/",
        "/RealMetadata/PQ/Firmware/",
    ] {
        if let Some(rest) = topic.strip_prefix(prefix) {
            let dev = rest.trim_matches('/');
            if dev.is_empty() {
                return None;
            }
            if let Some((model, id)) = parse_device_segment(dev) {
                return Some((model, id, dev.to_string()));
            }
            // Fallback: use prefix before `-` or `/` as model.
            let model = dev.split(['-', '_', ' ', '/']).next().unwrap_or(dev);
            if !model.is_empty() {
                return Some((model.to_string(), None, dev.to_string()));
            }
        }
    }
    if let Some(head) = topic
        .strip_suffix("/FirmwareVersion")
        .or_else(|| topic.strip_suffix("/Firmware"))
    {
        let seg = head.rsplit('/').next()?;
        let (model, id) = parse_device_segment(seg)?;
        return Some((model, id, seg.to_string()));
    }
    None
}

/// Parse a device segment like `TalonFX-54`, `CANcoder-3`, `Pigeon2-1` -> `(model, Some(id))`.
pub fn parse_device_segment(seg: &str) -> Option<(String, Option<u32>)> {
    let (raw_model, raw_id) = seg.rsplit_once('-')?;
    let id = raw_id.parse::<u32>().ok()?;
    let kind = crate::phoenix::device_type(raw_model);
    if kind == DeviceType::Other {
        return None;
    }
    Some((kind.key_name().to_string(), Some(id)))
}

/// Map an AdvantageKit/NT4 topic name to a component version key (excluding PhotonVision, which
/// is handled separately as a multi-instance component).
pub fn parse_version_topic(topic: &str) -> Option<String> {
    match topic {
        "/SystemStats/OS/Version" | "/AdvantageKit/SystemStats/OS/Version" => {
            return Some("os_image".into());
        }
        "/SystemStats/OS/Slot" | "/AdvantageKit/SystemStats/OS/Slot" => {
            return Some("os_slot".into());
        }
        "/SystemStats/FPGAVersion" | "/AdvantageKit/SystemStats/FPGAVersion" => {
            return Some("fpga_version".into());
        }
        _ => {}
    }
    for prefix in [
        "/PenguinQuality/Versions/",
        "/AdvantageKit/RealOutputs/PenguinQuality/Versions/",
        "/RealOutputs/PenguinQuality/Versions/",
        "/AdvantageKit/RealMetadata/PQ/Version/",
        "/RealMetadata/PQ/Version/",
    ] {
        if let Some(rest) = topic.strip_prefix(prefix) {
            let key = rest.trim_matches('/');
            if !key.is_empty() && !key.contains('/') {
                return Some(normalize_component_name(key));
            }
        }
    }
    None
}

/// True if an NT4 topic carries a PhotonVision version string.
pub fn is_photonvision_version_topic(topic: &str) -> bool {
    let lower = topic.to_ascii_lowercase();
    lower == "/photonvision/version"
        || (lower.starts_with("/photonvision/") && lower.ends_with("/version"))
}

/// True if a hoot wpilog entry carries Phoenix device firmware version signals.
pub fn is_hoot_version_key(name: &str) -> bool {
    parse_phoenix_version_signal(name).is_some()
}

/// Assemble `(Major, Minor, Bugfix, Build)` numeric parts into `"M.m.b.B"` firmware strings.
#[derive(Debug, Default, Clone)]
pub struct FirmwarePartsAccumulator {
    /// `(bus_opt, model, id_opt, display_key)` -> `[major, minor, bugfix, build]`
    parts: BTreeMap<(Option<String>, String, Option<u32>, String), [Option<u32>; 4]>,
}

impl FirmwarePartsAccumulator {
    pub fn record(
        &mut self,
        bus: Option<String>,
        model: String,
        id: Option<u32>,
        display_key: String,
        part: &str,
        value: f64,
    ) {
        if !value.is_finite() || value < 0.0 || value > u32::MAX as f64 {
            return;
        }
        let idx = match part {
            "VersionMajor" => 0,
            "VersionMinor" => 1,
            "VersionBugfix" => 2,
            "VersionBuild" => 3,
            _ => return,
        };
        let entry = self
            .parts
            .entry((bus, model, id, display_key))
            .or_insert([None; 4]);
        entry[idx] = Some(value.round() as u32);
    }

    pub fn devices(&self) -> Vec<DeviceFirmware> {
        self.collect_devices(false)
    }

    /// Only emit devices whose `VersionMajor`, `VersionMinor`, `VersionBugfix`, and
    /// `VersionBuild` have all been received — prevents transient false mixed-firmware failures
    /// while NT4 frames arrive one signal at a time.
    pub fn complete_devices(&self) -> Vec<DeviceFirmware> {
        self.collect_devices(true)
    }

    fn collect_devices(&self, require_all_parts: bool) -> Vec<DeviceFirmware> {
        let mut out = Vec::new();
        for ((bus, model, id, key), p) in &self.parts {
            let Some(major) = p[0] else { continue };
            if require_all_parts && (p[1].is_none() || p[2].is_none() || p[3].is_none()) {
                continue;
            }
            let minor = p[1].unwrap_or(0);
            let bugfix = p[2].unwrap_or(0);
            let build = p[3].unwrap_or(0);
            if major == 0 && minor == 0 && bugfix == 0 && build == 0 {
                continue;
            }
            out.push(DeviceFirmware {
                model: model.clone(),
                id: *id,
                bus: bus.clone(),
                key: key.clone(),
                version: format!("{major}.{minor}.{bugfix}.{build}"),
            });
        }
        out
    }
}

/// Console or Driver Station version-mismatch alert classified safely without `:1250`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConsoleVersionAlert {
    PhoenixFirmware(String),
    PhotonVision(String),
}

/// Detect explicit firmware-version or PhotonVision-version mismatch errors from robot console
/// lines or Driver Station `ErrorInfo` entries.
///
/// Explicitly ignores `"Device firmware could not be retrieved"` (that indicates a missing /
/// unanswered device, handled by `never_answered`, NOT a firmware version mismatch).
pub fn classify_version_error_text(location: &str, details: &str) -> Option<ConsoleVersionAlert> {
    let combined = if location.is_empty() {
        details.trim().to_string()
    } else {
        format!("{}: {}", location.trim(), details.trim())
    };
    let lower = combined.to_ascii_lowercase();

    // Missing device != version mismatch.
    if lower.contains("firmware could not be retrieved") {
        return None;
    }

    // Phoenix firmware too old / incompatible.
    if lower.contains("firmware")
        && (lower.contains("too old")
            || lower.contains("out of date")
            || lower.contains("incompatible")
            || lower.contains("version mismatch")
            || lower.contains("please update")
            || lower.contains("update firmware")
            || lower.contains("must be updated")
            || lower.contains("does not match"))
    {
        let subject = crate::can_presence::parse_location(location)
            .map(|d| format!("{} — {}", d.label(), clip_line(details, 120)))
            .unwrap_or_else(|| clip_line(&combined, 160));
        return Some(ConsoleVersionAlert::PhoenixFirmware(subject));
    }

    // PhotonLib vs PhotonVision version mismatch reported in console.
    if (lower.contains("photonvision") || lower.contains("photonlib"))
        && (lower.contains("version mismatch")
            || lower.contains("does not match")
            || lower.contains("incompatible version")
            || lower.contains("different version"))
    {
        return Some(ConsoleVersionAlert::PhotonVision(clip_line(&combined, 160)));
    }

    None
}

fn clip_line(s: &str, max: usize) -> String {
    let first = s
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    if first.chars().count() <= max {
        first.to_string()
    } else {
        format!("{}…", first.chars().take(max).collect::<String>())
    }
}

// --- Evaluation (strictly PASS / FAIL / SKIP) ------------------------------------------------

/// Evaluate one `check: versions` rule against `inv`.
/// Returns strictly `(VersionVerdict::Pass | Fail | Skip, detail)`.
pub fn evaluate(
    components: &[String],
    expect: &VersionExpect,
    on_missing_fail: bool,
    inv: &VersionInventory,
) -> (VersionVerdict, String) {
    if components.is_empty() {
        return (VersionVerdict::Skip, "rule has no component".into());
    }
    if components.len() == 1 {
        let comp = normalize_component_name(&components[0]);
        return match comp.as_str() {
            "phoenix_firmware" => eval_phoenix_firmware(expect, on_missing_fail, inv),
            "photonvision" => eval_photonvision(expect, on_missing_fail, inv),
            _ => eval_single_component(&comp, expect, on_missing_fail, inv),
        };
    }

    let mut passed = Vec::new();
    let mut failed = Vec::new();
    let mut skipped = Vec::new();
    for raw in components {
        let comp = normalize_component_name(raw);
        let (v, detail) = match comp.as_str() {
            "phoenix_firmware" => eval_phoenix_firmware(expect, on_missing_fail, inv),
            "photonvision" => eval_photonvision(expect, on_missing_fail, inv),
            _ => eval_single_component(&comp, expect, on_missing_fail, inv),
        };
        match v {
            VersionVerdict::Pass => passed.push(detail),
            VersionVerdict::Fail => failed.push(detail),
            VersionVerdict::Skip => skipped.push(detail),
        }
    }
    if !failed.is_empty() {
        (VersionVerdict::Fail, failed.join("; "))
    } else if !passed.is_empty() {
        let mut msg = passed.join("; ");
        if !skipped.is_empty() {
            msg.push_str(&format!("; skipped: {}", skipped.join("; ")));
        }
        (VersionVerdict::Pass, msg)
    } else {
        (VersionVerdict::Skip, skipped.join("; "))
    }
}

fn eval_phoenix_firmware(
    expect: &VersionExpect,
    on_missing_fail: bool,
    inv: &VersionInventory,
) -> (VersionVerdict, String) {
    let mut failures: Vec<String> = Vec::new();
    for alert in &inv.phoenix_firmware_alerts {
        failures.push(alert.clone());
    }

    let devices: Vec<&DeviceFirmware> = inv.phoenix_firmware.values().collect();
    if devices.is_empty() {
        if !failures.is_empty() {
            return (VersionVerdict::Fail, failures.join("; "));
        }
        let reason = inv
            .source_errors
            .get("phoenix_firmware")
            .cloned()
            .unwrap_or_else(|| "no Phoenix device firmware data available".into());
        return if on_missing_fail {
            (VersionVerdict::Fail, reason)
        } else {
            (VersionVerdict::Skip, reason)
        };
    }

    let mut checked_any = !failures.is_empty();

    // 1. Same firmware per model (catches a swapped spare motor / CANcoder / Pigeon2).
    if expect.same_per_model {
        checked_any = true;
        let mut by_model: BTreeMap<&str, Vec<&DeviceFirmware>> = BTreeMap::new();
        for d in &devices {
            by_model.entry(d.model.as_str()).or_default().push(d);
        }
        for (model, group) in &by_model {
            let mut counts: BTreeMap<&str, Vec<&DeviceFirmware>> = BTreeMap::new();
            for d in group {
                counts.entry(d.version.as_str()).or_default().push(d);
            }
            if counts.len() > 1 {
                // Identify majority version so the odd swapped device(s) stand out immediately.
                let mut versions: Vec<(&str, &Vec<&DeviceFirmware>)> =
                    counts.iter().map(|(v, list)| (*v, list)).collect();
                versions.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then(a.0.cmp(b.0)));
                let (maj_ver, maj_devs) = versions[0];
                let odd_devs: Vec<String> = versions[1..]
                    .iter()
                    .flat_map(|(v, list)| list.iter().map(move |d| format!("{} on {v}", d.key)))
                    .collect();
                if maj_devs.len() > 1 {
                    failures.push(format!(
                        "{model} mixed firmware: {} ({} others on {maj_ver})",
                        odd_devs.join(", "),
                        maj_devs.len()
                    ));
                } else {
                    let all: Vec<String> = group
                        .iter()
                        .map(|d| format!("{} on {}", d.key, d.version))
                        .collect();
                    failures.push(format!("{model} mixed firmware: {}", all.join(", ")));
                }
            }
        }
    }

    // 2. Compatible with Phoenix 6 API (`compatible_with` or `year_of`).
    if let Some(ref_comp) = expect
        .compatible_with
        .as_deref()
        .or(expect.year_of.as_deref())
    {
        let ref_key = normalize_component_name(ref_comp);
        if let Some(api_ver) = inv.components.get(&ref_key).filter(|v| !is_unknown(v)) {
            checked_any = true;
            let mut bad = Vec::new();
            for d in &devices {
                if phoenix_compatible(&d.version, api_ver) == Some(false) {
                    bad.push(format!("{} ({})", d.key, d.version));
                }
            }
            if !bad.is_empty() {
                failures.push(format!(
                    "firmware incompatible with {ref_key} {api_ver}: {}",
                    bad.join(", ")
                ));
            }
        }
    }

    // 3. Per-model minimums (`min_per_model`) and global `min` / `pinned`.
    for (want_model, min_ver) in &expect.min_per_model {
        let mut matched_model = false;
        let mut bad = Vec::new();
        for d in &devices {
            if d.model.eq_ignore_ascii_case(want_model) {
                matched_model = true;
                if version_gte(&d.version, min_ver) == Some(false) {
                    bad.push(format!("{} ({})", d.key, d.version));
                }
            }
        }
        if matched_model {
            checked_any = true;
        }
        if !bad.is_empty() {
            failures.push(format!(
                "{want_model} firmware below {min_ver}: {}",
                bad.join(", ")
            ));
        }
    }
    if let Some(min_ver) = &expect.min {
        checked_any = true;
        let bad: Vec<String> = devices
            .iter()
            .filter(|d| version_gte(&d.version, min_ver) == Some(false))
            .map(|d| format!("{} ({})", d.key, d.version))
            .collect();
        if !bad.is_empty() {
            failures.push(format!("firmware below {min_ver}: {}", bad.join(", ")));
        }
    }
    if let Some(pinned) = &expect.pinned {
        checked_any = true;
        let bad: Vec<String> = devices
            .iter()
            .filter(|d| !same_version(&d.version, pinned))
            .map(|d| format!("{} ({})", d.key, d.version))
            .collect();
        if !bad.is_empty() {
            failures.push(format!(
                "firmware does not match pinned {pinned}: {}",
                bad.join(", ")
            ));
        }
    }

    if !failures.is_empty() {
        return (VersionVerdict::Fail, failures.join("; "));
    }
    if !checked_any {
        return (
            VersionVerdict::Skip,
            "no firmware comparison reference available".into(),
        );
    }

    // Build concise summary grouped by model.
    let mut by_model: BTreeMap<&str, (BTreeSet<&str>, usize)> = BTreeMap::new();
    for d in &devices {
        let e = by_model.entry(d.model.as_str()).or_default();
        e.0.insert(d.version.as_str());
        e.1 += 1;
    }
    let summary: Vec<String> = by_model
        .into_iter()
        .map(|(m, (vers, count))| {
            let v = vers.into_iter().collect::<Vec<_>>().join("/");
            format!("{m} {v} ×{count}")
        })
        .collect();
    (
        VersionVerdict::Pass,
        format!("{} Phoenix device(s) ok ({})", devices.len(), summary.join(", ")),
    )
}

fn eval_photonvision(
    expect: &VersionExpect,
    on_missing_fail: bool,
    inv: &VersionInventory,
) -> (VersionVerdict, String) {
    let mut failures: Vec<String> = Vec::new();
    for alert in &inv.photon_version_alerts {
        failures.push(alert.clone());
    }

    if inv.photonvision.is_empty() {
        if !failures.is_empty() {
            return (VersionVerdict::Fail, failures.join("; "));
        }
        let reason = inv
            .source_errors
            .get("photonvision")
            .cloned()
            .unwrap_or_else(|| "no PhotonVision version data available".into());
        return if on_missing_fail {
            (VersionVerdict::Fail, reason)
        } else {
            (VersionVerdict::Skip, reason)
        };
    }

    let fail_unknown = expect.fail_on_unknown.unwrap_or(on_missing_fail);
    let mut known: Vec<(&str, &str)> = Vec::new();
    let mut unknown_seen: Vec<(&str, &str)> = Vec::new();
    for (src, ver) in &inv.photonvision {
        if is_unknown(ver) {
            unknown_seen.push((src.as_str(), ver.as_str()));
        } else {
            known.push((src.as_str(), ver.as_str()));
        }
    }

    if !unknown_seen.is_empty() && known.is_empty() {
        if !failures.is_empty() {
            return (VersionVerdict::Fail, failures.join("; "));
        }
        let raw = unknown_seen
            .iter()
            .map(|(_, v)| *v)
            .collect::<Vec<_>>()
            .join(", ");
        let msg = format!("coprocessor PhotonVision version is unknown ({raw}); cannot compare");
        return if fail_unknown {
            (VersionVerdict::Fail, msg)
        } else {
            (VersionVerdict::Skip, msg)
        };
    }

    let mut unique_known: Vec<&str> = Vec::new();
    for &(_, v) in &known {
        if !unique_known.iter().any(|existing| same_version(existing, v)) {
            unique_known.push(v);
        }
    }

    let mut checked_any = !failures.is_empty();

    if expect.same_across && unique_known.len() > 1 {
        checked_any = true;
        let listed: Vec<String> = known
            .iter()
            .map(|(src, v)| format!("{src} ({v})"))
            .collect();
        failures.push(format!(
            "coprocessors run different PhotonVision versions: {}",
            listed.join(", ")
        ));
    }

    if let Some(ref_comp) = &expect.match_component {
        let ref_key = normalize_component_name(ref_comp);
        match inv.components.get(&ref_key).filter(|v| !is_unknown(v)) {
            Some(lib) => {
                checked_any = true;
                let bad: Vec<&str> = unique_known
                    .iter()
                    .copied()
                    .filter(|v| !same_version(v, lib))
                    .collect();
                if !bad.is_empty() {
                    let mut detail = format!(
                        "coprocessor runs PhotonVision {}, robot code uses {ref_key} {lib}",
                        bad.join(", ")
                    );
                    if bad.iter().any(|v| {
                        matches!(
                            (version_year(v), version_year(lib)),
                            (Some(a), Some(b)) if a != b
                        )
                    }) {
                        detail.push_str(" (different seasons; they won't work together)");
                    }
                    failures.push(detail);
                }
            }
            None => {
                if on_missing_fail {
                    let why = inv
                        .source_errors
                        .get(&ref_key)
                        .cloned()
                        .unwrap_or_else(|| format!("robot {ref_key} version is unknown"));
                    failures.push(why);
                }
            }
        }
    }

    if let Some(ref_comp) = &expect.year_of {
        let ref_key = normalize_component_name(ref_comp);
        if let Some(ref_ver) = inv.components.get(&ref_key).filter(|v| !is_unknown(v)) {
            checked_any = true;
            if let Some(ry) = version_year(ref_ver) {
                let bad: Vec<&str> = unique_known
                    .iter()
                    .copied()
                    .filter(|v| version_year(v).is_some_and(|y| y != ry))
                    .collect();
                if !bad.is_empty() {
                    failures.push(format!(
                        "coprocessor PhotonVision {} season does not match {ref_key} {ref_ver} ({ry})",
                        bad.join(", ")
                    ));
                }
            }
        }
    }

    if let Some(pinned) = &expect.pinned {
        checked_any = true;
        let bad: Vec<&str> = unique_known
            .iter()
            .copied()
            .filter(|v| !same_version(v, pinned))
            .collect();
        if !bad.is_empty() {
            failures.push(format!(
                "coprocessor PhotonVision {} does not match pinned {pinned}",
                bad.join(", ")
            ));
        }
    }

    if let Some(min_ver) = &expect.min {
        checked_any = true;
        let bad: Vec<&str> = unique_known
            .iter()
            .copied()
            .filter(|v| version_gte(v, min_ver) == Some(false))
            .collect();
        if !bad.is_empty() {
            failures.push(format!(
                "coprocessor PhotonVision {} is older than {min_ver}",
                bad.join(", ")
            ));
        }
    }

    if !failures.is_empty() {
        return (VersionVerdict::Fail, failures.join("; "));
    }
    if !checked_any {
        return (
            VersionVerdict::Skip,
            format!(
                "coprocessor PhotonVision {} observed, no comparison reference available",
                unique_known.join(", ")
            ),
        );
    }

    let detail = if let Some(ref_comp) = &expect.match_component {
        let ref_key = normalize_component_name(ref_comp);
        if let Some(lib) = inv.components.get(&ref_key) {
            format!(
                "coprocessor PhotonVision {} matches robot {ref_key} {lib}",
                unique_known.join(", ")
            )
        } else {
            format!("coprocessor PhotonVision {}", unique_known.join(", "))
        }
    } else {
        format!("coprocessor PhotonVision {} ok", unique_known.join(", "))
    };
    (VersionVerdict::Pass, detail)
}

fn eval_single_component(
    comp: &str,
    expect: &VersionExpect,
    on_missing_fail: bool,
    inv: &VersionInventory,
) -> (VersionVerdict, String) {
    let Some(actual) = inv.components.get(comp) else {
        let reason = inv
            .source_errors
            .get(comp)
            .cloned()
            .unwrap_or_else(|| format!("{comp} version not available"));
        return if on_missing_fail {
            (VersionVerdict::Fail, reason)
        } else {
            (VersionVerdict::Skip, reason)
        };
    };

    let fail_unknown = expect.fail_on_unknown.unwrap_or(on_missing_fail);
    if is_unknown(actual) {
        let msg = format!("{comp} version is unknown ({actual}); cannot compare");
        return if fail_unknown {
            (VersionVerdict::Fail, msg)
        } else {
            (VersionVerdict::Skip, msg)
        };
    }

    let mut failures: Vec<String> = Vec::new();
    let mut checked: Vec<String> = Vec::new();

    if let Some(ref_comp) = &expect.match_component {
        let ref_key = normalize_component_name(ref_comp);
        match inv.components.get(&ref_key).filter(|v| !is_unknown(v)) {
            Some(ref_ver) => {
                if !same_version(actual, ref_ver) {
                    failures.push(format!("{comp} {actual} does not match {ref_key} {ref_ver}"));
                } else {
                    checked.push(format!("matches {ref_key} {ref_ver}"));
                }
            }
            None if on_missing_fail => {
                failures.push(format!("{ref_key} version not available to compare with {comp} {actual}"));
            }
            None => {}
        }
    }

    if let Some(ref_comp) = &expect.year_of {
        let ref_key = normalize_component_name(ref_comp);
        match inv.components.get(&ref_key).filter(|v| !is_unknown(v)) {
            Some(ref_ver) => {
                match (version_year(actual), version_year(ref_ver)) {
                    (Some(ay), Some(ry)) if ay != ry => {
                        failures.push(format!(
                            "{comp} {actual} ({ay}) does not match {ref_key} {ref_ver} ({ry})"
                        ));
                    }
                    (Some(ay), Some(_)) => {
                        checked.push(format!("{ay} matches {ref_key} {ref_ver}"));
                    }
                    _ => {}
                }
            }
            None if on_missing_fail => {
                failures.push(format!("{ref_key} version not available to compare with {comp} {actual}"));
            }
            None => {}
        }
    }

    if let Some(ref_comp) = &expect.compatible_with {
        let ref_key = normalize_component_name(ref_comp);
        match inv.components.get(&ref_key).filter(|v| !is_unknown(v)) {
            Some(ref_ver) => {
                if versions_compatible(actual, ref_ver) == Some(false) {
                    failures.push(format!(
                        "{comp} {actual} is incompatible with {ref_key} {ref_ver}"
                    ));
                } else if versions_compatible(actual, ref_ver) == Some(true) {
                    checked.push(format!("compatible with {ref_key} {ref_ver}"));
                }
            }
            None if on_missing_fail => {
                failures.push(format!("{ref_key} version not available to compare with {comp} {actual}"));
            }
            None => {}
        }
    }

    if let Some(pinned) = &expect.pinned {
        if !same_version(actual, pinned) {
            failures.push(format!("{comp} {actual} does not match pinned {pinned}"));
        } else {
            checked.push(format!("matches pinned {pinned}"));
        }
    }

    if let Some(min_ver) = &expect.min {
        if version_gte(actual, min_ver) == Some(false) {
            failures.push(format!("{comp} {actual} is older than minimum {min_ver}"));
        } else if version_gte(actual, min_ver) == Some(true) {
            checked.push(format!(">= {min_ver}"));
        }
    }

    if let Some(ref_comp) = &expect.min_of {
        let ref_key = normalize_component_name(ref_comp);
        match inv.components.get(&ref_key).filter(|v| !is_unknown(v)) {
            Some(ref_ver) => {
                if version_gte(actual, ref_ver) == Some(false) {
                    failures.push(format!(
                        "{comp} {actual} is older than {ref_key} {ref_ver}"
                    ));
                } else if version_gte(actual, ref_ver) == Some(true) {
                    checked.push(format!(">= {ref_key} {ref_ver}"));
                }
            }
            None if on_missing_fail => {
                failures.push(format!("{ref_key} version not available to compare with {comp} {actual}"));
            }
            None => {}
        }
    }

    if !failures.is_empty() {
        return (VersionVerdict::Fail, failures.join("; "));
    }
    if checked.is_empty() {
        return if on_missing_fail {
            (
                VersionVerdict::Fail,
                format!("{comp} {actual} found, but no comparison reference available"),
            )
        } else {
            (
                VersionVerdict::Skip,
                format!("{comp} {actual} found, but no comparison reference available"),
            )
        };
    }
    (
        VersionVerdict::Pass,
        format!("{comp} {actual} ({})", checked.join(", ")),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_years_and_versions_across_ecosystems() {
        assert_eq!(version_year("limelightosr-2027.0.0-beta15"), Some(2027));
        assert_eq!(version_year("FRC_roboRIO2_2026_v2.0"), Some(2026));
        assert_eq!(version_year("dev-v2027.0.0-alpha-2-86-gda55d785"), Some(2027));
        assert_eq!(version_year("dev-unknown"), None);
        assert!(is_unknown("dev-unknown"));
        assert!(is_unknown("unknown"));
        assert!(is_unknown("0.0.0.0"));
        assert!(!is_unknown("26.70.0.0"));

        assert_eq!(version_numbers("limelightosr-2027.0.0-beta15"), vec![2027, 0, 0]);
        assert_eq!(version_numbers("FRC_roboRIO2_2026_v2.0"), vec![2026, 2, 0]);
        assert_eq!(version_numbers("26.70.0.0"), vec![26, 70, 0, 0]);
        assert_eq!(version_numbers("17.0.12"), vec![17, 0, 12]);
        assert_eq!(version_gte("17.0.12", "17"), Some(true));
        assert_eq!(version_gte("17.0.12", "21"), Some(false));
        assert_eq!(version_gte("2027.0.0", "2027.0.0-alpha.1"), Some(true));
        assert_eq!(version_gte("2027.0.0-alpha.1", "2027.0.0"), Some(false));
    }

    #[test]
    fn phoenix_compatibility_distinguishes_standard_and_alpha_lines() {
        assert_eq!(phoenix_compatible("26.3.0.0", "26.1.0"), Some(true));
        assert_eq!(phoenix_compatible("25.3.0.0", "26.1.0"), Some(false));
        assert_eq!(phoenix_compatible("26.70.0.0", "26.70.0-alpha-2"), Some(true));
        // A 2026 motor flashed with 26.3.0.0 must FAIL against 26.70 SystemCore API.
        assert_eq!(phoenix_compatible("26.3.0.0", "26.70.0-alpha-2"), Some(false));
    }

    #[test]
    fn phoenix_firmware_names_odd_swapped_motor_clearly() {
        let mut inv = VersionInventory::default();
        inv.set_component("phoenix6", "26.1.0");
        for id in [1, 2, 3, 11, 12, 13] {
            inv.add_device_firmware(DeviceFirmware {
                model: "TalonFX".into(),
                id: Some(id),
                bus: Some("canivore".into()),
                key: format!("TalonFX-{id}"),
                version: "26.3.0.0".into(),
            });
        }
        // Swapped spare motor on older firmware!
        inv.add_device_firmware(DeviceFirmware {
            model: "TalonFX".into(),
            id: Some(54),
            bus: Some("canivore".into()),
            key: "TalonFX-54".into(),
            version: "26.1.1.1".into(),
        });
        let expect = VersionExpect {
            compatible_with: Some("phoenix6".into()),
            same_per_model: true,
            ..Default::default()
        };
        let (v, detail) = evaluate(&["phoenix_firmware".into()], &expect, false, &inv);
        assert_eq!(v, VersionVerdict::Fail, "{detail}");
        assert!(detail.contains("TalonFX-54 on 26.1.1.1"), "{detail}");
        assert!(detail.contains("6 others on 26.3.0.0"), "{detail}");
    }

    #[test]
    fn os_image_and_java_checks_pass_and_fail_strictly() {
        let mut inv = VersionInventory::default();
        inv.set_component("os_image", "limelightosr-2027.0.0-beta15");
        inv.set_component("wpilib", "2026.2.1");
        inv.set_component("java", "17.0.12");
        inv.set_component("java_target", "21");

        let os_expect = VersionExpect {
            year_of: Some("wpilib".into()),
            ..Default::default()
        };
        let (v, detail) = evaluate(&["os_image".into()], &os_expect, false, &inv);
        assert_eq!(v, VersionVerdict::Fail, "{detail}");
        assert!(detail.contains("2027") && detail.contains("2026"), "{detail}");

        inv.set_component("wpilib", "2027.0.0-alpha-2");
        let (v, detail) = evaluate(&["os_image".into()], &os_expect, false, &inv);
        assert_eq!(v, VersionVerdict::Pass, "{detail}");

        let java_expect = VersionExpect {
            min_of: Some("java_target".into()),
            ..Default::default()
        };
        let (v, detail) = evaluate(&["java".into()], &java_expect, false, &inv);
        assert_eq!(v, VersionVerdict::Fail, "{detail}");
        assert!(detail.contains("17.0.12") && detail.contains("21"), "{detail}");

        inv.set_component("java", "21.0.5");
        let (v, detail) = evaluate(&["java".into()], &java_expect, false, &inv);
        assert_eq!(v, VersionVerdict::Pass, "{detail}");
    }

    #[test]
    fn photonvision_unknown_does_not_claim_different_seasons() {
        let mut inv = VersionInventory::default();
        inv.add_photonvision("pv1", "dev-unknown");
        inv.set_component("photonlib", "dev-v2027.0.0-alpha-2");
        let expect = VersionExpect {
            match_component: Some("photonlib".into()),
            same_across: true,
            ..Default::default()
        };
        let (v, detail) = evaluate(&["photonvision".into()], &expect, false, &inv);
        assert_eq!(v, VersionVerdict::Skip, "{detail}");
        assert!(!detail.contains("different seasons"), "{detail}");
        assert!(detail.contains("dev-unknown"), "{detail}");

        let (v_fail, detail_fail) = evaluate(&["photonvision".into()], &expect, true, &inv);
        assert_eq!(v_fail, VersionVerdict::Fail, "{detail_fail}");
        assert!(!detail_fail.contains("different seasons"), "{detail_fail}");
    }

    #[test]
    fn parses_gradle_and_ni_rt_and_console_alerts() {
        let gradle = r#"
plugins {
    id "java"
    id "org.wpilib.GradleRIO" version "2027.0.0-alpha-2"
}
java {
    sourceCompatibility = JavaVersion.VERSION_17
    targetCompatibility = JavaVersion.VERSION_17
}
"#;
        assert_eq!(
            parse_gradle_versions(gradle),
            (Some("2027.0.0-alpha-2".into()), Some("17".into()))
        );
        let ini = "[SYSTEMSETTINGS]\nIMAGEVERSION = \"FRC_roboRIO2_2026_v2.0\"\n";
        assert_eq!(
            parse_ni_rt_image_version(ini).as_deref(),
            Some("FRC_roboRIO2_2026_v2.0")
        );
        assert_eq!(
            classify_version_error_text(
                "talon fx 55 (\"rio\")",
                "Device firmware could not be retrieved."
            ),
            None
        );
        assert!(matches!(
            classify_version_error_text(
                "Talon FX 54 (\"can_s0\")",
                "Device firmware is too old (26.1.1.1), please update firmware."
            ),
            Some(ConsoleVersionAlert::PhoenixFirmware(s)) if s.contains("TalonFX 54")
        ));
        assert!(matches!(
            classify_version_error_text(
                "",
                "PhotonVision version v2026.3.1 does not match PhotonLib version v2026.3.3"
            ),
            Some(ConsoleVersionAlert::PhotonVision(_))
        ));
    }

    #[test]
    fn photonvision_multi_coprocessor_and_min_per_model_firmware_fail_clearly() {
        let mut inv = VersionInventory::default();
        inv.add_photonvision("photon-front.log", "v2026.3.3");
        inv.add_photonvision("photon-back.log", "v2026.3.1");
        inv.set_component("photonlib", "v2026.3.3");
        let pv_expect = VersionExpect {
            match_component: Some("photonlib".into()),
            same_across: true,
            ..Default::default()
        };
        let (v, detail) = evaluate(&["photonvision".into()], &pv_expect, false, &inv);
        assert_eq!(v, VersionVerdict::Fail, "{detail}");
        assert!(detail.contains("photon-front.log") && detail.contains("photon-back.log"), "{detail}");

        let mut fw_inv = VersionInventory::default();
        fw_inv.set_component("phoenix6", "26.70.0-alpha-2");
        fw_inv.add_device_firmware(DeviceFirmware {
            model: "CANcoder".into(),
            id: Some(3),
            bus: Some("can_s0".into()),
            key: "CANcoder-3".into(),
            version: "26.70.0.0".into(),
        });
        fw_inv.add_device_firmware(DeviceFirmware {
            model: "Pigeon2".into(),
            id: Some(1),
            bus: Some("can_s0".into()),
            key: "Pigeon2-1".into(),
            version: "26.1.0.0".into(),
        });
        let mut min_per_model = BTreeMap::new();
        min_per_model.insert("CANcoder".into(), "26.70.1.0".into());
        let fw_expect = VersionExpect {
            compatible_with: Some("phoenix6".into()),
            same_per_model: true,
            min_per_model,
            ..Default::default()
        };
        let (v, detail) = evaluate(&["phoenix_firmware".into()], &fw_expect, false, &fw_inv);
        assert_eq!(v, VersionVerdict::Fail, "{detail}");
        assert!(detail.contains("Pigeon2-1 (26.1.0.0)"), "{detail}");
        assert!(detail.contains("CANcoder-3 (26.70.0.0)"), "{detail}");
    }

    #[test]
    fn collect_from_deploy_reads_manifest_robot_info_gradle_and_vendordeps() {
        let root = std::env::temp_dir().join(format!(
            "pq-versions-deploy-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let deploy = root.join("src").join("main").join("deploy");
        let vd = root.join("vendordeps");
        fs::create_dir_all(&deploy).unwrap();
        fs::create_dir_all(&vd).unwrap();

        fs::write(
            root.join("build.gradle"),
            r#"
plugins {
    id "org.wpilib.GradleRIO" version "2027.0.0-alpha-2"
}
java {
    sourceCompatibility = JavaVersion.VERSION_21
}
"#,
        )
        .unwrap();
        fs::write(
            vd.join("photonlib.json"),
            r#"{"name":"photonlib","version":"v2027.0.0-alpha-2"}"#,
        )
        .unwrap();
        fs::write(
            vd.join("Phoenix6.json"),
            r#"{"name":"CTRE Phoenix 6","version":"26.70.0-alpha-2"}"#,
        )
        .unwrap();
        // Manifest overrides gradle/vendordeps when present.
        fs::write(
            deploy.join(VERSIONS_MANIFEST_FILE),
            r#"{"vendordeps":{"photonlib":"v2027.0.0-beta-1"}}"#,
        )
        .unwrap();
        fs::write(
            deploy.join(ROBOT_INFO_CACHE_FILE),
            r#"{"os_image":"FRC_roboRIO2_2027_v1.0"}"#,
        )
        .unwrap();

        let inv = collect_from_deploy(Some(&deploy), None);
        assert_eq!(inv.components.get("wpilib").map(String::as_str), Some("2027.0.0-alpha-2"));
        assert_eq!(inv.components.get("java_target").map(String::as_str), Some("21"));
        assert_eq!(inv.components.get("phoenix6").map(String::as_str), Some("26.70.0-alpha-2"));
        // Manifest takes priority over vendordeps/photonlib.json.
        assert_eq!(inv.components.get("photonlib").map(String::as_str), Some("v2027.0.0-beta-1"));
        assert_eq!(inv.components.get("os_image").map(String::as_str), Some("FRC_roboRIO2_2027_v1.0"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn firmware_parts_accumulator_assembles_devices_and_skips_zeros() {
        let mut acc = FirmwarePartsAccumulator::default();
        acc.record(Some("rio".into()), "TalonFX".into(), Some(11), "TalonFX-11".into(), "VersionMajor", 26.0);
        acc.record(Some("rio".into()), "TalonFX".into(), Some(11), "TalonFX-11".into(), "VersionMinor", 3.0);
        acc.record(Some("rio".into()), "TalonFX".into(), Some(11), "TalonFX-11".into(), "VersionBugfix", 0.0);
        acc.record(Some("rio".into()), "TalonFX".into(), Some(11), "TalonFX-11".into(), "VersionBuild", 0.0);
        // Zero-version device should be ignored.
        acc.record(Some("rio".into()), "CANcoder".into(), Some(99), "CANcoder-99".into(), "VersionMajor", 0.0);
        let devs = acc.devices();
        assert_eq!(devs.len(), 1);
        assert_eq!(devs[0].key, "TalonFX-11");
        assert_eq!(devs[0].version, "26.3.0.0");
    }
}
