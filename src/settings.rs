//! Shared persistent settings for Penguin Quality (app UI and CLI).

use serde::{Deserialize, Serialize};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Settings {
    #[serde(default)]
    pub deploy_directory: Option<PathBuf>,
    #[serde(default)]
    pub opened_folder: Option<PathBuf>,
    #[serde(default)]
    pub photon_hosts: Vec<String>,
    #[serde(default)]
    pub season_directory: Option<PathBuf>,
}

pub fn settings_path() -> PathBuf {
    if let Some(base) = env::var_os("LOCALAPPDATA") {
        return PathBuf::from(base).join("PenguinQuality").join("settings.json");
    }
    env::temp_dir()
        .join("PenguinQuality")
        .join("settings.json")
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

/// Resolve the live robot Deploy Directory: CLI `--deploy` > `PENGUIN_QUALITY_DEPLOY` > `settings.json`.
pub fn resolve_deploy_dir(cli_deploy: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = cli_deploy {
        return Some(p.to_path_buf());
    }
    if let Ok(val) = env::var("PENGUIN_QUALITY_DEPLOY") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    load().deploy_directory
}
