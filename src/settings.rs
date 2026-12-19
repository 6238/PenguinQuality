//! Shared persistent settings for Penguin Quality (app UI and CLI).

use serde::{Deserialize, Serialize};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use crate::report;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Settings {
    /// Optional local override Deploy Directory (e.g., to run a past ruleset or local git tree).
    /// When `None`, Penguin Quality uses the cached Deploy Directory pulled from the robot.
    #[serde(default)]
    pub deploy_directory: Option<PathBuf>,
    #[serde(default)]
    pub opened_folder: Option<PathBuf>,
    #[serde(default)]
    pub photon_hosts: Vec<String>,
    #[serde(default)]
    pub season_directory: Option<PathBuf>,
    #[serde(default)]
    pub robot_host: Option<String>,
    /// Opt in to a red LED alert outside FMS only.
    #[serde(default)]
    pub live_watch_led: bool,
    #[serde(default)]
    pub local_robot_logs: Option<PathBuf>,
    /// Where synced Days are kept. `None` = `<app data>\sessions`.
    #[serde(default)]
    pub library_directory: Option<PathBuf>,
    /// The Drive folder the Library is backed up to. `None` = the team's default folder.
    #[serde(default)]
    pub cloud_directory: Option<PathBuf>,
    /// Cloud backup switched off in Settings.
    #[serde(default)]
    pub cloud_off: bool,
    /// Driver Station log folder. `None` = the FRC Driver Station default.
    #[serde(default)]
    pub ds_directory: Option<PathBuf>,
    /// Take pre-release builds too (the beta channel). Off for the team.
    #[serde(default)]
    pub update_beta: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeploySource {
    Override,
    RobotCache,
}

/// `%LOCALAPPDATA%\PenguinQuality`, or `PENGUIN_QUALITY_HOME` when set (the Match Simulator
/// uses this to run Penguin Quality in a sandbox with its own Library, settings, and silences).
pub fn app_data_dir() -> PathBuf {
    if let Some(home) = env::var_os("PENGUIN_QUALITY_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(home);
    }
    if let Some(base) = env::var_os("LOCALAPPDATA") {
        return PathBuf::from(base).join("PenguinQuality");
    }
    env::temp_dir().join("PenguinQuality")
}

/// Started by the Match Simulator (`PENGUIN_QUALITY_SANDBOX=1`), so the window says so.
pub fn is_sandboxed() -> bool {
    env::var("PENGUIN_QUALITY_SANDBOX").is_ok_and(|v| v.trim() == "1")
}

/// Where `penguin-quality install` copies the exe(s). Always the real app data folder.
pub fn install_dir() -> PathBuf {
    env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(env::temp_dir)
        .join("PenguinQuality")
        .join("bin")
}

pub fn settings_path() -> PathBuf {
    app_data_dir().join("settings.json")
}

/// Local cache of `/home/systemcore/deploy` (or `/home/lvuser/deploy`) pulled from the robot.
pub fn robot_deploy_cache_dir() -> PathBuf {
    app_data_dir().join("deploy-cache")
}

pub fn load() -> Settings {
    load_from(&settings_path()).unwrap_or_default()
}

pub fn load_from(path: &Path) -> Option<Settings> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn save(settings: &Settings) {
    let path = settings_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(text) = serde_json::to_string_pretty(settings) {
        let _ = fs::write(path, text);
    }
}

/// Resolve the active Deploy Directory and whether it came from an explicit override or the robot cache:
/// CLI `--deploy` > `PENGUIN_QUALITY_DEPLOY` > `settings.json` override > cached robot deploy.
pub fn resolve_deploy_with_source(cli_deploy: Option<&Path>) -> Option<(PathBuf, DeploySource)> {
    if let Some(p) = cli_deploy {
        return Some((p.to_path_buf(), DeploySource::Override));
    }
    if let Ok(val) = env::var("PENGUIN_QUALITY_DEPLOY") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return Some((PathBuf::from(trimmed), DeploySource::Override));
        }
    }
    if let Some(p) = load().deploy_directory {
        return Some((p, DeploySource::Override));
    }
    let cache = robot_deploy_cache_dir();
    if report::rules_path_in_deploy(&cache).is_some() {
        return Some((cache, DeploySource::RobotCache));
    }
    None
}

/// Resolve the live Deploy Directory (override or cached robot deploy).
pub fn resolve_deploy_dir(cli_deploy: Option<&Path>) -> Option<PathBuf> {
    resolve_deploy_with_source(cli_deploy).map(|(p, _)| p)
}
