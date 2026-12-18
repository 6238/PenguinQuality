//! When is a Log File finished? Sync keeps re-copying a growing Log File into the Library so the
//! Library always holds the newest bytes, but the Cloud only gets a Log File once it is finished
//! (ADR 0007):
//!
//! - a newer Log File of the same series exists on the same source, or
//! - the robot has been unreachable for [`GONE_AFTER`] (powered off, or the laptop left the
//!   robot network), so the Library copy is as complete as it will ever get.
//!
//! A series is one source's run of files that differ only by their timestamp digits: the
//! AdvantageKit wpilogs, the hoots of one CAN bus, the Driver Station logs, one coprocessor's
//! PhotonVision logs. The newest file of each series on a reachable source is open; every other
//! file is finished. The Driver Station only writes while it talks to the robot, so its newest
//! log is open exactly while the robot is.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long the robot has to stay unreachable before its open Log Files count as finished. Long
/// enough that a radio blip or a slow SSH answer doesn't finish a file that is still growing.
pub const GONE_AFTER: Duration = Duration::from_secs(30);

/// Source names used by Sync.
pub const RIO: &str = "rio";
pub const DS: &str = "ds";

pub fn photon_source(host: &str) -> String {
    format!("photon:{host}")
}

/// The file name with its timestamp digits removed: files of one series share it.
pub fn series_key(name: &str) -> String {
    name.chars()
        .filter(|c| !c.is_ascii_digit())
        .flat_map(char::to_lowercase)
        .collect()
}

/// The newest file of each series in one source's listing of (Library name, start time).
pub fn newest_per_series(files: &[(String, i64)]) -> BTreeSet<String> {
    let mut newest: BTreeMap<String, (i64, &str)> = BTreeMap::new();
    for (name, start) in files {
        let entry = newest
            .entry(series_key(name))
            .or_insert((*start, name.as_str()));
        if (*start, name.as_str()) > (entry.0, entry.1) {
            *entry = (*start, name.as_str());
        }
    }
    newest.into_values().map(|(_, n)| n.to_string()).collect()
}

/// Which Library Log Files are still open, per source. Saved to disk so a restarted Sync still
/// holds back files that were growing when it stopped.
#[derive(Debug)]
pub struct Finished {
    open: BTreeMap<String, BTreeSet<String>>,
    pending: BTreeMap<String, u64>,
    /// The robot was last seen unreachable since this instant (None = reachable).
    down_since: Option<Instant>,
    path: Option<PathBuf>,
}

impl Finished {
    /// No memory, robot already gone: everything is finished until a listing says otherwise.
    /// For one-shot runs.
    pub fn gone(now: Instant) -> Self {
        Self {
            open: BTreeMap::new(),
            pending: BTreeMap::new(),
            down_since: Some(now.checked_sub(GONE_AFTER).unwrap_or(now)),
            path: None,
        }
    }

    /// Resume from `path`. The robot counts as just-lost, so the open files saved there stay
    /// held for [`GONE_AFTER`] unless the robot answers first.
    pub fn load(path: &Path, now: Instant) -> Self {
        let (open, pending) = fs::read_to_string(path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        Self {
            open,
            pending,
            down_since: Some(now),
            path: Some(path.to_path_buf()),
        }
    }

    pub fn robot_gone(&self, now: Instant) -> bool {
        self.down_since
            .is_some_and(|t| now.saturating_duration_since(t) >= GONE_AFTER)
    }

    /// The robot (rio or a coprocessor) answered.
    pub fn robot_seen(&mut self) {
        self.down_since = None;
    }

    /// The robot didn't answer. Returns the files that just became finished because it has now
    /// been gone long enough.
    pub fn robot_missing(&mut self, now: Instant) -> Vec<String> {
        let since = *self.down_since.get_or_insert(now);
        if now.saturating_duration_since(since) < GONE_AFTER || self.open.is_empty() {
            return Vec::new();
        }
        let done: Vec<String> = self.open.values().flatten().cloned().collect();
        self.open.clear();
        self.save();
        done
    }

    /// A source was listed: its newest file of each series is open; the rest are finished. While
    /// the robot is gone nothing is open (the Driver Station folder is still listed then).
    pub fn listed(&mut self, source: &str, files: &[(String, i64)], now: Instant) {
        let open = if self.robot_gone(now) {
            BTreeSet::new()
        } else {
            newest_per_series(files)
        };
        let changed = self
            .open
            .get(source)
            .map_or(!open.is_empty(), |o| *o != open);
        if open.is_empty() {
            self.open.remove(source);
        } else {
            self.open.insert(source.to_string(), open);
        }
        if changed {
            self.save();
        }
    }

    /// Record known growth before rotation can release a shorter Library copy.
    pub fn require_sizes(&mut self, files: impl Iterator<Item = (String, u64)>) {
        let mut changed = false;
        for (name, size) in files {
            if self.pending.get(&name).copied().unwrap_or_default() < size {
                self.pending.insert(name, size);
                changed = true;
            }
        }
        if changed {
            self.save();
        }
    }

    pub fn received(&mut self, complete: impl Fn(&str, u64) -> bool) {
        let before = self.pending.len();
        self.pending.retain(|name, size| !complete(name, *size));
        if before != self.pending.len() {
            self.save();
        }
    }

    pub fn is_open(&self, name: &str) -> bool {
        self.pending.contains_key(name) || self.open.values().any(|s| s.contains(name))
    }

    pub fn open_count(&self) -> usize {
        self.open.values().map(BTreeSet::len).sum()
    }

    fn save(&self) {
        let Some(path) = &self.path else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(text) = serde_json::to_string(&(&self.open, &self.pending)) {
            let tmp = path.with_extension("tmp");
            if fs::write(&tmp, text).is_ok() {
                let _ = fs::rename(&tmp, path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(list: &[(&str, i64)]) -> Vec<(String, i64)> {
        list.iter().map(|(n, t)| (n.to_string(), *t)).collect()
    }

    #[test]
    fn series_ignores_timestamp_digits_but_keeps_bus_names() {
        assert_eq!(
            series_key("akit_2026-11-05_15-23-01.wpilog"),
            series_key("akit_2026-11-06_09-00-00.wpilog")
        );
        assert_ne!(
            series_key("rio_2026-11-05_15-23-01.hoot"),
            series_key("canivore_2026-11-05_15-23-01.hoot")
        );
        assert_ne!(
            series_key("akit_2026-11-05_15-23-01.wpilog"),
            series_key("2026-11-05_15-23-01.hoot")
        );
    }

    #[test]
    fn only_the_newest_file_of_each_series_is_open() {
        let listing = files(&[
            ("akit_2026-11-05_09-00-00.wpilog", 100),
            ("akit_2026-11-05_10-00-00.wpilog", 200),
            ("2026-11-05_09-00-01.hoot", 101),
            ("2026-11-05_10-00-01.hoot", 201),
        ]);
        let open = newest_per_series(&listing);
        assert_eq!(
            open.into_iter().collect::<Vec<_>>(),
            vec![
                "2026-11-05_10-00-01.hoot".to_string(),
                "akit_2026-11-05_10-00-00.wpilog".to_string(),
            ]
        );
    }

    #[test]
    fn a_newer_file_finishes_the_older_one() {
        let now = Instant::now();
        let mut f = Finished::gone(now);
        f.robot_seen();
        f.listed(RIO, &files(&[("akit_09.wpilog", 100)]), now);
        assert!(f.is_open("akit_09.wpilog"));
        f.listed(
            RIO,
            &files(&[("akit_09.wpilog", 100), ("akit_10.wpilog", 200)]),
            now,
        );
        assert!(!f.is_open("akit_09.wpilog"));
        assert!(f.is_open("akit_10.wpilog"));
    }

    /// The last file of the day has no newer file; the robot powering off finishes it.
    #[test]
    fn the_last_file_finishes_when_the_robot_stays_gone() {
        let t0 = Instant::now();
        let mut f = Finished::gone(t0);
        f.robot_seen();
        f.listed(RIO, &files(&[("akit_last.wpilog", 100)]), t0);
        f.listed(DS, &files(&[("FIRST_DS_1.wpilog", 100)]), t0);
        assert_eq!(f.open_count(), 2);

        // A blip shorter than GONE_AFTER finishes nothing.
        assert!(f.robot_missing(t0 + Duration::from_secs(1)).is_empty());
        assert!(f
            .robot_missing(t0 + GONE_AFTER - Duration::from_secs(1))
            .is_empty());
        assert!(f.is_open("akit_last.wpilog"));

        let done = f.robot_missing(t0 + GONE_AFTER + Duration::from_secs(1));
        assert_eq!(done.len(), 2);
        assert!(!f.is_open("akit_last.wpilog"));
        assert!(!f.is_open("FIRST_DS_1.wpilog"));
    }

    #[test]
    fn the_robot_answering_again_resets_the_gone_clock() {
        let t0 = Instant::now();
        let mut f = Finished::gone(t0);
        f.robot_seen();
        f.listed(RIO, &files(&[("akit.wpilog", 1)]), t0);
        f.robot_missing(t0 + Duration::from_secs(20));
        f.robot_seen();
        assert!(f.robot_missing(t0 + Duration::from_secs(40)).is_empty());
        assert!(f.is_open("akit.wpilog"));
    }

    /// With no robot around, the Driver Station folder holds nothing open.
    #[test]
    fn nothing_is_open_while_the_robot_is_gone() {
        let now = Instant::now();
        let mut f = Finished::gone(now);
        f.listed(DS, &files(&[("FIRST_DS_1.wpilog", 1)]), now);
        assert!(!f.is_open("FIRST_DS_1.wpilog"));
    }

    /// Sync restarting while the robot is up still holds back the file that was growing.
    #[test]
    fn open_files_survive_a_restart_until_the_robot_is_gone() {
        let dir = std::env::temp_dir().join("pq-finished-restart");
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("sync-open.json");
        let t0 = Instant::now();
        let mut f = Finished::load(&path, t0);
        f.robot_seen();
        f.listed(RIO, &files(&[("akit.wpilog", 1)]), t0);

        let t1 = t0 + Duration::from_secs(5);
        let mut again = Finished::load(&path, t1);
        assert!(again.is_open("akit.wpilog"));
        assert!(again.robot_missing(t1 + Duration::from_secs(5)).is_empty());
        assert_eq!(again.robot_missing(t1 + GONE_AFTER).len(), 1);
        assert!(!Finished::load(&path, t1).is_open("akit.wpilog"));
        let _ = fs::remove_dir_all(&dir);
    }
    #[test]
    fn known_short_copy_waits_even_after_disconnect_and_restart() {
        let path = std::env::temp_dir().join("pq-known-short.json");
        let t = Instant::now();
        let mut f = Finished::load(&path, t);
        f.require_sizes(std::iter::once(("a.hoot".into(), 42)));
        let mut f = Finished::load(&path, t);
        f.robot_missing(t + GONE_AFTER);
        f.received(|_, size| 41 >= size);
        assert!(f.is_open("a.hoot"));
        f.received(|_, size| 42 >= size);
        assert!(!f.is_open("a.hoot"));
        let _ = fs::remove_file(path);
    }
}
