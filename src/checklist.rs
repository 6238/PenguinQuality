//! Pit-crew human Checklist for competition Matches.
//! Items live in the Deploy Directory (`checklist.yaml`); ticks belong to each Match.
//! None on a shop day. Never a Rule and never makes a Verdict Red.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

pub const CHECKLIST_FILE: &str = "checklist.yaml";

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct ChecklistConfig {
    #[serde(default)]
    pub items: Vec<ChecklistItem>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ChecklistItem {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MatchChecklist {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
    pub match_number: String,
    #[serde(default)]
    pub checked: BTreeSet<String>,
}

impl MatchChecklist {
    pub fn fresh(event: Option<String>, match_number: String) -> Self {
        Self {
            event,
            match_number,
            checked: BTreeSet::new(),
        }
    }

    pub fn is_checked(&self, id: &str) -> bool {
        self.checked.contains(id)
    }

    pub fn set_checked(&mut self, id: &str, value: bool) {
        if value {
            self.checked.insert(id.to_string());
        } else {
            self.checked.remove(id);
        }
    }

    pub fn checked_count(&self, items: &[ChecklistItem]) -> usize {
        items
            .iter()
            .filter(|i| self.checked.contains(&i.id))
            .count()
    }
}

pub fn load_items(deploy: &Path) -> Option<ChecklistConfig> {
    let path = deploy.join(CHECKLIST_FILE);
    let text = fs::read_to_string(&path).ok()?;
    let cfg: ChecklistConfig = serde_yaml::from_str(&text).ok()?;
    if cfg.items.is_empty() {
        None
    } else {
        Some(cfg)
    }
}

pub fn state_file_name(event: Option<&str>, match_number: &str) -> String {
    let mut parts = vec!["checklist".to_string()];
    if let Some(e) = event {
        let s = sanitize(e);
        if !s.is_empty() {
            parts.push(s);
        }
    }
    let m = sanitize(match_number);
    if !m.is_empty() {
        parts.push(m);
    }
    format!("{}.json", parts.join("-"))
}

pub fn state_path(folder: &Path, event: Option<&str>, match_number: &str) -> PathBuf {
    folder.join(state_file_name(event, match_number))
}

pub fn load_match_state(folder: &Path, event: Option<&str>, match_number: &str) -> MatchChecklist {
    let path = state_path(folder, event, match_number);
    fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| {
            MatchChecklist::fresh(event.map(str::to_string), match_number.to_string())
        })
}

pub fn save_match_state(folder: &Path, state: &MatchChecklist) -> Result<()> {
    let path = state_path(folder, state.event.as_deref(), &state.match_number);
    let text = serde_json::to_string_pretty(state)?;
    fs::write(&path, text).map_err(|e| format!("writing {}: {e}", path.display()).into())
}

fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checklist_loads_deploy_items_and_isolates_ticks_per_match() {
        let root = std::env::temp_dir().join("pq-checklist-test");
        let _ = fs::remove_dir_all(&root);
        let deploy = root.join("deploy");
        let day = root.join("2026-10-20");
        fs::create_dir_all(&deploy).unwrap();
        fs::create_dir_all(&day).unwrap();

        fs::write(
            deploy.join(CHECKLIST_FILE),
            r#"
items:
  - id: battery
    label: Fresh battery strapped
  - id: bumpers
    label: Bumpers bolted
"#,
        )
        .unwrap();

        let cfg = load_items(&deploy).unwrap();
        assert_eq!(cfg.items.len(), 2);

        // Q1 ticks save and reload.
        let mut q1 = load_match_state(&day, Some("cc"), "Q1");
        assert_eq!(q1.checked_count(&cfg.items), 0);
        q1.set_checked("battery", true);
        save_match_state(&day, &q1).unwrap();

        let q1_reloaded = load_match_state(&day, Some("cc"), "Q1");
        assert!(q1_reloaded.is_checked("battery"));
        assert!(!q1_reloaded.is_checked("bumpers"));
        assert_eq!(q1_reloaded.checked_count(&cfg.items), 1);

        // Q2 starts completely fresh (unchecked).
        let q2 = load_match_state(&day, Some("cc"), "Q2");
        assert_eq!(q2.checked_count(&cfg.items), 0);

        let _ = fs::remove_dir_all(&root);
    }
}
