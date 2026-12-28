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
    /// Opt in to polling Phoenix Diagnostic Server (port 1250) in the pit for Live Watch.
    /// Off by default: CTRE Phoenix 26.70.0-alpha-2 `JsonServer` on SystemCore can corrupt the
    /// robot JVM heap (`libCTRE_PhoenixTools.so`) when polled.
    #[serde(default)]
    pub live_watch_diag: bool,
    #[serde(default)]
    pub local_robot_logs: Option<PathBuf>,
    /// Where synced Days are kept. `None` = `<app data>\sessions`.
    #[serde(default)]
    pub library_directory: Option<PathBuf>,
    /// Where the Library is backed up. `None` = the team's default folder.
    #[serde(default)]
    pub cloud_directory: Option<PathBuf>,
    /// Shared Drive path (e.g. `Popcorn Penguins/RobotLogs/2026-Offseason`) used when signed in
    /// directly with Google Workspace OAuth (no Drive for Desktop needed).
    #[serde(default)]
    pub google_drive_path: Option<String>,
    /// Optional explicit Google Drive folder ID override.
    #[serde(default)]
    pub google_drive_folder_id: Option<String>,
    /// Cloud backup switched off in Settings.
    #[serde(default)]
    pub cloud_off: bool,
    /// Driver Station log folder. `None` = the FRC Driver Station default.
    #[serde(default)]
    pub ds_directory: Option<PathBuf>,
    /// Take pre-release builds too (the beta channel). Off for the team.
    #[serde(default)]
    pub update_beta: bool,
    /// Setup wizard step IDs already completed or skipped on this machine.
    /// Adding a new step ID in a future release automatically prompts existing users
    /// for just the new question(s) after they update.
    #[serde(default)]
    pub completed_setup_steps: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeploySource {
    Override,
    RobotCache,
}

/// Real OS user data directory (ignoring `PENGUIN_QUALITY_HOME`).
fn os_data_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(base) = env::var_os("LOCALAPPDATA") {
            return PathBuf::from(base).join("PenguinQuality");
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = env::var_os("HOME") {
            return PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("PenguinQuality");
        }
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        if let Some(xdg) = env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(xdg).join("PenguinQuality");
        }
        if let Some(home) = env::var_os("HOME") {
            return PathBuf::from(home)
                .join(".local")
                .join("share")
                .join("PenguinQuality");
        }
    }
    env::temp_dir().join("PenguinQuality")
}

/// `%LOCALAPPDATA%\PenguinQuality` on Windows, `~/Library/Application Support/PenguinQuality`
/// on macOS, or `PENGUIN_QUALITY_HOME` when set (used by the Match Simulator sandbox).
pub fn app_data_dir() -> PathBuf {
    if let Some(home) = env::var_os("PENGUIN_QUALITY_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(home);
    }
    os_data_dir()
}

/// Started by the Match Simulator (`PENGUIN_QUALITY_SANDBOX=1`), so the window says so.
pub fn is_sandboxed() -> bool {
    env::var("PENGUIN_QUALITY_SANDBOX").is_ok_and(|v| v.trim() == "1")
}

/// Where the installed executable lives: `%LOCALAPPDATA%\PenguinQuality\bin` on Windows, or
/// `<Penguin Quality.app>/Contents/MacOS` when running from a macOS `.app` bundle.
pub fn install_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        if let Ok(exe) = env::current_exe() {
            if let Some(macos_dir) = exe.parent() {
                if macos_dir.file_name().and_then(|n| n.to_str()) == Some("MacOS")
                    && macos_dir
                        .parent()
                        .and_then(|c| c.parent())
                        .and_then(|a| a.extension())
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("app"))
                {
                    return macos_dir.to_path_buf();
                }
            }
        }
    }
    os_data_dir().join("bin")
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_watch_diag_defaults_to_false_for_systemcore_safety() {
        assert!(!Settings::default().live_watch_diag);
        let parsed: Settings = serde_json::from_str("{}").unwrap();
        assert!(!parsed.live_watch_diag);
    }
}
