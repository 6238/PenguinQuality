//! Auto-update: keep the installed copy on the newest GitHub Release without the pit noticing.
//! The policy (when an update may apply, and rollback) is ADR 0007.
//!
//! A background thread checks the Releases at startup and every few hours, downloads the new
//! exes into `updates\staging\<version>`, and checks each against the Release's
//! `SHA256SUMS.txt`. The app swaps the staged build into `bin` when [`hold_reason`] allows it,
//! or at the next launch, and keeps the build it replaced in `updates\previous`. The old process
//! then launches the new one and waits for it to say it started; if it doesn't, the old process
//! puts the previous build back, marks that version bad, and reopens it.
//!
//! A failed check or download is quiet: it shows in Settings and nowhere else. Being offline on
//! the robot radio is the normal case.

use std::collections::HashMap;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{settings, shortcut, timeline};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// This build's version, from Cargo.toml. Release tags are `v` + this.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// The repo's Releases API. Public, so no sign-in; 60 anonymous requests an hour is plenty.
pub const DEFAULT_RELEASES_URL: &str = "https://api.github.com/repos/6238/PenguinQuality/releases";
/// Points the updater at another Releases API: a fork, or a local mock server for testing.
pub const URL_ENV: &str = "PENGUIN_QUALITY_UPDATE_URL";
/// `1` turns update checks off.
pub const OFF_ENV: &str = "PENGUIN_QUALITY_NO_UPDATE";
/// Set on the new build by the old one: the file to write once it has started.
const TRIAL_ENV: &str = "PENGUIN_QUALITY_UPDATE_TRIAL";
/// The Release asset that lists `<sha256>  <file>` for every exe.
pub const SUMS_ASSET: &str = "SHA256SUMS.txt";
pub const APP_EXE: &str = if cfg!(windows) {
    "penguin-quality.exe"
} else {
    "penguin-quality"
};

/// The GitHub Release asset name matching a local binary (`APP_EXE` or `SIM_EXE`).
fn release_asset_name(local_name: &str) -> &str {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        if local_name == APP_EXE {
            return "penguin-quality-macos-arm64";
        }
        if local_name == shortcut::SIM_EXE {
            return "pq-matchsim-macos-arm64";
        }
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        if local_name == APP_EXE {
            return "penguin-quality-macos-x86_64";
        }
        if local_name == shortcut::SIM_EXE {
            return "pq-matchsim-macos-x86_64";
        }
    }
    local_name
}

const FIRST_CHECK_AFTER: Duration = Duration::from_secs(15);
const CHECK_EVERY: Duration = Duration::from_secs(4 * 3600);
/// After a failed check (usually: no internet on the robot radio), try again sooner.
const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(30 * 60);
/// No mouse or keyboard for this long before the app restarts itself into an update.
pub const IDLE_BEFORE_APPLY: Duration = Duration::from_secs(120);
/// How long the new build has to run before it counts as started.
pub const HEALTHY_AFTER: Duration = Duration::from_secs(8);
/// How long the old build waits for that.
const TRIAL_TIMEOUT: Duration = Duration::from_secs(120);
const API_TIMEOUT: Duration = Duration::from_secs(20);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const MAX_ASSET_BYTES: u64 = 400 * 1024 * 1024;

// --- versions ------------------------------------------------------------------------------

/// `v1.2.3` or `1.2.3-beta.1` → a semver Version.
pub fn parse_version(tag: &str) -> Option<Version> {
    let t = tag.trim();
    let t = t
        .strip_prefix('v')
        .or_else(|| t.strip_prefix('V'))
        .unwrap_or(t);
    Version::parse(t).ok()
}

pub fn current_version() -> Version {
    Version::parse(VERSION).expect("Cargo.toml version is semver")
}

/// One Release from the GitHub API (only the fields used).
#[derive(Debug, Clone, Deserialize)]
pub struct GhRelease {
    pub tag_name: String,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub prerelease: bool,
    #[serde(default)]
    pub assets: Vec<GhAsset>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GhAsset {
    pub name: String,
    pub browser_download_url: String,
}

impl GhRelease {
    fn asset(&self, name: &str) -> Option<&GhAsset> {
        self.assets
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case(name))
    }
}

/// The newest Release this laptop should move to: newer than `current`, not a draft, not a
/// version that already failed to start here, and not a pre-release unless on the beta channel.
pub fn pick_release<'a>(
    releases: &'a [GhRelease],
    current: &Version,
    beta: bool,
    bad: &[String],
) -> Option<(&'a GhRelease, Version)> {
    releases
        .iter()
        .filter(|r| !r.draft && (beta || !r.prerelease))
        .filter_map(|r| parse_version(&r.tag_name).map(|v| (r, v)))
        .filter(|(_, v)| beta || v.pre.is_empty())
        .filter(|(_, v)| v.cmp_precedence(current).is_gt())
        .filter(|(_, v)| !bad.iter().any(|b| *b == v.to_string()))
        .max_by(|a, b| a.1.cmp_precedence(&b.1))
}

// --- checksums -----------------------------------------------------------------------------

/// Read `sha256sum` output: `<64 hex>  <name>` (or `*<name>` for binary mode) per line.
/// Returns name → lowercase hex. Lines that aren't that shape are skipped.
pub fn parse_sums(text: &str) -> HashMap<String, String> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim().trim_start_matches('\u{feff}');
            let (hash, name) = line.split_once(char::is_whitespace)?;
            let name = name.trim().trim_start_matches('*').trim();
            let ok = hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit());
            (ok && !name.is_empty()).then(|| (name.to_string(), hash.to_ascii_lowercase()))
        })
        .collect()
}

pub fn sha256_reader(mut r: impl Read) -> io::Result<String> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

pub fn sha256_file(path: &Path) -> io::Result<String> {
    sha256_reader(fs::File::open(path)?)
}

/// Err unless `path` hashes to `expected` (hex, any case).
pub fn verify_file(path: &Path, expected: &str) -> Result<()> {
    let got = sha256_file(path)?;
    if got.eq_ignore_ascii_case(expected.trim()) {
        Ok(())
    } else {
        Err(format!(
            "{} failed its checksum (expected {}, got {got})",
            path.file_name()
                .map(|n| n.to_string_lossy())
                .unwrap_or_default(),
            expected.trim()
        )
        .into())
    }
}

// --- when an update may apply ----------------------------------------------------------------

/// What the app is doing right now, for [`hold_reason`].
#[derive(Debug, Clone, Copy)]
pub struct Moment {
    /// FMS is attached to the robot.
    pub fms_attached: bool,
    /// A Match is running or its Postmatch isn't written yet.
    pub match_pending: bool,
    /// A Utility Mode is running or its Prematch is being checked.
    pub utility_mode: bool,
    /// Sync is copying Log Files or backing up to Drive.
    pub syncing: bool,
    /// Sync saw an event name or FMS today (Pacific Day).
    pub event_day: bool,
    /// Time since the last mouse or keyboard input.
    pub idle: Duration,
    /// Already staged when the app opened. Only the idle delay is waived.
    pub at_launch: bool,
}

/// Why a ready update is waiting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hold {
    EventDay,
    Match,
    UtilityMode,
    Syncing,
    InUse,
}

impl Hold {
    pub fn text(self) -> &'static str {
        match self {
            Hold::EventDay => "Waiting for tomorrow: today is an event day",
            Hold::Match => "Waiting for the Match and its Postmatch",
            Hold::UtilityMode => "Waiting for the Utility Mode to finish",
            Hold::Syncing => "Waiting for Sync to finish",
            Hold::InUse => "Installs when the app is idle for 2 minutes, or on next launch",
        }
    }
}

/// `None` when a ready update may be applied now. An event day holds it all day, even at
/// launch. Startup still needs a robot poll.
pub fn hold_reason(m: &Moment) -> Option<Hold> {
    if m.event_day {
        return Some(Hold::EventDay);
    }
    if m.fms_attached || m.match_pending {
        return Some(Hold::Match);
    }
    if m.utility_mode {
        return Some(Hold::UtilityMode);
    }
    if m.syncing {
        return Some(Hold::Syncing);
    }
    if !m.at_launch && m.idle < IDLE_BEFORE_APPLY {
        return Some(Hold::InUse);
    }
    None
}

fn event_day_file() -> PathBuf {
    settings::app_data_dir().join("event-day.txt")
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Sync saw FMS or an event name: no update applies for the rest of today (Pacific).
pub fn note_event_day() {
    let today = timeline::pacific_day(now_unix());
    let path = event_day_file();
    if fs::read_to_string(&path).is_ok_and(|d| d.trim() == today) {
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(path, today);
}

pub fn is_event_day() -> bool {
    let today = timeline::pacific_day(now_unix());
    fs::read_to_string(event_day_file()).is_ok_and(|d| d.trim() == today)
}

// --- state on disk ---------------------------------------------------------------------------

/// `<app_data_dir>\updates` (`%LOCALAPPDATA%\PenguinQuality\updates` on Windows,
/// `~/Library/Application Support/PenguinQuality/updates` on macOS).
pub fn updates_dir() -> PathBuf {
    settings::app_data_dir().join("updates")
}

fn staging_dir(version: &str) -> PathBuf {
    updates_dir().join("staging").join(version)
}

fn previous_dir() -> PathBuf {
    updates_dir().join("previous")
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct State {
    /// A downloaded, verified version waiting in `staging\<version>`.
    #[serde(default)]
    staged: Option<String>,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    source: String,
    /// Versions that failed to start here; never offered again.
    #[serde(default)]
    bad: Vec<String>,
    /// The last rollback, for Settings.
    #[serde(default)]
    note: Option<String>,
}

static STATE_LOCK: Mutex<()> = Mutex::new(());

fn load_state() -> State {
    fs::read_to_string(updates_dir().join("state.json"))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn save_state(state: &State) {
    let dir = updates_dir();
    let _ = fs::create_dir_all(&dir);
    if let Ok(text) = serde_json::to_string_pretty(state) {
        let tmp = dir.join("state.json.tmp");
        if fs::write(&tmp, text).is_ok() {
            let _ = fs::rename(&tmp, dir.join("state.json"));
        }
    }
}

fn edit_state<T>(f: impl FnOnce(&mut State) -> T) -> T {
    let _guard = STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut state = load_state();
    let out = f(&mut state);
    save_state(&state);
    out
}

// --- can this copy update itself? ------------------------------------------------------------

/// Why this copy won't download or apply updates, if it won't. Only the installed copy in
/// `%LOCALAPPDATA%\PenguinQuality\bin` updates itself; a `cargo run` build never does.
pub fn blocked_reason() -> Option<String> {
    if env_is_on(OFF_ENV) {
        return Some(format!("Updates are off ({OFF_ENV})."));
    }
    if settings::is_sandboxed() {
        return Some("The Match Simulator sandbox doesn't update.".into());
    }
    if !cfg!(windows) && !cfg!(target_os = "macos") {
        return Some("Auto-updates are supported on Windows and macOS.".into());
    }
    let installed = settings::install_dir().join(APP_EXE);
    let me = std::env::current_exe().ok();
    let same = match (
        me.and_then(|p| p.canonicalize().ok()),
        installed.canonicalize(),
    ) {
        (Some(a), Ok(b)) => a == b,
        _ => false,
    };
    if !same {
        return Some("This is a development build. Only the installed copy updates itself.".into());
    }
    None
}

fn env_is_on(var: &str) -> bool {
    std::env::var(var).is_ok_and(|v| v.trim() == "1")
}

pub fn releases_url() -> String {
    std::env::var(URL_ENV)
        .ok()
        .map(|v| v.trim().trim_end_matches('/').to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DEFAULT_RELEASES_URL.to_string())
}

// --- the background checker ------------------------------------------------------------------

/// What Settings and the top bar show.
#[derive(Debug, Clone, Default)]
pub struct UpdateStatus {
    pub checking: bool,
    /// Downloading this version.
    pub downloading: Option<String>,
    /// This version is downloaded, verified, and waiting for a safe moment.
    pub ready: Option<String>,
    /// A newer version this copy can't install itself (a development build).
    pub available: Option<String>,
    pub last_check: Option<SystemTime>,
    /// The last check's error, shown only in Settings.
    pub last_error: Option<String>,
    /// The last rollback.
    pub note: Option<String>,
    /// Why this copy doesn't update itself.
    pub blocked: Option<String>,
    /// Set by "Check now"; the checker clears it.
    pub check_now: bool,
    /// The app is restarting into `ready`.
    pub restarting: bool,
}

pub type Shared = Arc<Mutex<UpdateStatus>>;

/// Start the checker thread (no thread when updates are off).
pub fn start() -> Shared {
    let state = load_state();
    let blocked = blocked_reason();
    let ready = ready_at_launch();
    if blocked.is_none() && std::env::var_os(TRIAL_ENV).is_none() {
        cleanup_old();
    }
    let shared = Arc::new(Mutex::new(UpdateStatus {
        ready,
        note: state.note,
        blocked: blocked.clone(),
        ..Default::default()
    }));
    if disabled() {
        return shared;
    }
    let s = Arc::clone(&shared);
    std::thread::spawn(move || {
        let mut next = Instant::now() + FIRST_CHECK_AFTER;
        loop {
            let asked = s
                .lock()
                .map(|mut st| std::mem::take(&mut st.check_now))
                .unwrap_or(false);
            if asked || Instant::now() >= next {
                let ok = run_check(&s);
                next = Instant::now() + if ok { CHECK_EVERY } else { RETRY_AFTER_FAILURE };
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    });
    shared
}

fn set(shared: &Shared, f: impl FnOnce(&mut UpdateStatus)) {
    if let Ok(mut st) = shared.lock() {
        f(&mut st);
    }
}

/// One check (and download, if there's something new). Returns whether it reached GitHub.
fn run_check(shared: &Shared) -> bool {
    set(shared, |st| {
        st.checking = true;
        st.last_error = None;
    });
    let result = check_and_stage(shared);
    let ok = result.is_ok();
    set(shared, |st| {
        st.checking = false;
        st.downloading = None;
        st.last_check = Some(SystemTime::now());
        match result {
            Ok(found) => {
                st.ready = found.ready;
                st.available = found.available;
            }
            Err(e) => st.last_error = Some(short_error(&e.to_string())),
        }
    });
    ok
}

#[derive(Default)]
struct Found {
    ready: Option<String>,
    available: Option<String>,
}

fn check_and_stage(shared: &Shared) -> Result<Found> {
    let beta = settings::load().update_beta;
    let current = current_version();
    let releases = fetch_releases(beta)?;
    let bad = load_state().bad;
    let pick = pick_release(&releases, &current, beta, &bad);

    if blocked_reason().is_some() {
        return Ok(Found {
            ready: None,
            available: pick.map(|(_, v)| v.to_string()),
        });
    }
    let Some((release, version)) = pick else {
        // Nothing newer for this channel (e.g. beta switched off): drop a stale staged build.
        discard_staged();
        return Ok(Found::default());
    };
    let version = version.to_string();
    let staged = ready_at_launch();
    if staged.as_deref() == Some(version.as_str()) && verify_staged(&staging_dir(&version)).is_ok()
    {
        return Ok(Found {
            ready: Some(version),
            available: None,
        });
    }
    set(shared, |st| st.downloading = Some(version.clone()));
    stage(release, &version)?;
    Ok(Found {
        ready: Some(version),
        available: None,
    })
}

fn agent(timeout: Duration) -> ureq::Agent {
    use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
    ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .user_agent(format!("PenguinQuality/{VERSION}"))
        .tls_config(
            TlsConfig::builder()
                .provider(TlsProvider::NativeTls)
                .root_certs(RootCerts::PlatformVerifier)
                .build(),
        )
        .build()
        .into()
}

/// Stable: `releases/latest` (GitHub's newest non-pre-release). Beta: the release list.
fn fetch_releases(beta: bool) -> Result<Vec<GhRelease>> {
    let base = releases_url();
    let agent = agent(API_TIMEOUT);
    let url = if beta {
        base.clone()
    } else {
        format!("{base}/latest")
    };
    let resp = agent
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .call();
    let mut resp = match resp {
        Ok(r) => r,
        // No Releases yet.
        Err(ureq::Error::StatusCode(404)) => return Ok(Vec::new()),
        Err(e) => return Err(format!("checking {url}: {e}").into()),
    };
    let text = resp.body_mut().read_to_string()?;
    if beta {
        Ok(serde_json::from_str(&text)?)
    } else {
        Ok(vec![serde_json::from_str(&text)?])
    }
}

fn download(agent: &ureq::Agent, url: &str, dest: &Path) -> Result<()> {
    let mut resp = agent
        .get(url)
        .header("Accept", "application/octet-stream")
        .call()
        .map_err(|e| format!("downloading {url}: {e}"))?;
    let mut reader = resp
        .body_mut()
        .with_config()
        .limit(MAX_ASSET_BYTES)
        .reader();
    let mut file = fs::File::create(dest)?;
    io::copy(&mut reader, &mut file)?;
    file.flush()?;
    Ok(())
}

/// Download this Release's exes into `staging\<version>`, each checked against
/// `SHA256SUMS.txt`, and record it as staged. The Match Simulator comes too when it's installed.
fn stage(release: &GhRelease, version: &str) -> Result<()> {
    let agent = agent(DOWNLOAD_TIMEOUT);
    let sums_asset = release
        .asset(SUMS_ASSET)
        .ok_or_else(|| format!("{} has no {SUMS_ASSET}", release.tag_name))?;
    let mut sums_text = String::new();
    agent
        .get(&sums_asset.browser_download_url)
        .call()
        .map_err(|e| format!("downloading {SUMS_ASSET}: {e}"))?
        .body_mut()
        .as_reader()
        .read_to_string(&mut sums_text)?;
    let sums = parse_sums(&sums_text);

    let mut wanted = vec![APP_EXE];
    if installed_sim_path().is_some() {
        wanted.push(shortcut::SIM_EXE);
    }

    let staging = updates_dir().join("staging");
    let part = staging.join(format!("{version}.part"));
    let _ = fs::remove_dir_all(&part);
    fs::create_dir_all(&part)?;
    let mut kept_lines = Vec::new();
    for name in &wanted {
        let remote_name = release_asset_name(name);
        let asset = release
            .asset(remote_name)
            .ok_or_else(|| format!("{} has no {remote_name}", release.tag_name))?;
        let expected = sums
            .get(remote_name)
            .ok_or_else(|| format!("{SUMS_ASSET} doesn't list {remote_name}"))?;
        let dest = part.join(name);
        download(&agent, &asset.browser_download_url, &dest)?;
        if let Err(e) = verify_file(&dest, expected) {
            let _ = fs::remove_dir_all(&part);
            return Err(e);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(0o755));
        }
        kept_lines.push(format!("{expected}  {name}\n"));
    }
    // Keep only the lines for what was downloaded, to check again just before applying.
    let kept: String = kept_lines.concat();
    fs::write(part.join(SUMS_ASSET), kept)?;

    // One staged build at a time.
    if let Ok(entries) = fs::read_dir(&staging) {
        for e in entries.flatten() {
            if e.path() != part {
                let _ = fs::remove_dir_all(e.path());
            }
        }
    }
    fs::rename(&part, staging_dir(version))?;
    edit_state(|s| {
        s.staged = Some(version.to_string());
        s.prerelease = release.prerelease;
        s.source = releases_url();
    });
    Ok(())
}

/// Check every exe in a staged folder against the sums saved with it.
fn verify_staged(dir: &Path) -> Result<()> {
    let sums = parse_sums(&fs::read_to_string(dir.join(SUMS_ASSET))?);
    if !sums.contains_key(APP_EXE) || !dir.join(APP_EXE).is_file() {
        return Err(format!("{} is missing from {}", APP_EXE, dir.display()).into());
    }
    if dir.join(shortcut::SIM_EXE).exists() && !sums.contains_key(shortcut::SIM_EXE) {
        return Err("missing simulator checksum".into());
    }
    for (name, hash) in &sums {
        verify_file(&dir.join(name), hash)?;
    }
    Ok(())
}

fn discard_staged() {
    edit_state(|s| {
        if let Some(v) = s.staged.take().filter(|v| Version::parse(v).is_ok()) {
            let _ = fs::remove_dir_all(staging_dir(&v));
        }
    });
}

fn short_error(e: &str) -> String {
    let lower = e.to_ascii_lowercase();
    if lower.contains("dns")
        || lower.contains("resolve")
        || lower.contains("connect")
        || lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("host")
    {
        "No internet".into()
    } else if lower.contains("403") || lower.contains("429") {
        "GitHub rate limit; will try later".into()
    } else {
        e.chars().take(160).collect()
    }
}

// --- applying --------------------------------------------------------------------------------

/// A staged build swapped into `bin`, not yet confirmed to start.
#[derive(Debug, Clone)]
pub struct Swap {
    pub version: String,
    pub previous: String,
}

/// The swap the app made before closing its window; `after_ui` hands off to it.
static PENDING: Mutex<Option<Swap>> = Mutex::new(None);

/// Put the staged build into `bin`, keeping the current one in `updates\previous`. Windows
/// won't overwrite a running exe but will rename it, so the running exe becomes
/// `penguin-quality.exe.old` and the next launch deletes it. A running Match Simulator is
/// closed, replaced, and reopened by `shortcut::copy_exe`.
pub fn swap_in() -> Result<Swap> {
    if let Some(why) = blocked_reason() {
        return Err(why.into());
    }
    let version = ready_at_launch().ok_or("no eligible update is staged")?;
    let staged = staging_dir(&version);
    if let Err(e) = verify_staged(&staged) {
        discard_staged();
        return Err(e);
    }
    let bin = settings::install_dir();
    let app = bin.join(APP_EXE);

    let prev = previous_dir();
    let _ = fs::remove_dir_all(&prev);
    fs::create_dir_all(&prev)?;
    fs::copy(&app, prev.join(APP_EXE))?;
    let sim = installed_sim_path();
    if let Some(sim_path) = &sim {
        let _ = fs::copy(sim_path, prev.join(shortcut::SIM_EXE));
    }
    fs::write(prev.join("version.txt"), VERSION)?;

    let old = old_path(&bin);
    let _ = fs::remove_file(&old);
    let old = if old.exists() {
        // A previous .old is still locked; use a fresh name.
        bin.join(format!("{APP_EXE}.{}.old", std::process::id()))
    } else {
        old
    };
    if is_event_day() {
        return Err("event day".into());
    }
    fs::rename(&app, &old)?;
    if let Err(e) = move_executable(&staged.join(APP_EXE), &app) {
        let _ = fs::rename(&old, &app);
        return Err(format!("installing {version}: {e}").into());
    }
    #[cfg(target_os = "macos")]
    resign_macos_bundle(&bin);
    let staged_sim = staged.join(shortcut::SIM_EXE);
    if staged_sim.is_file() {
        if let Some(sim_path) = &sim {
            update_sim_binary(&staged_sim, sim_path);
        }
    }
    Ok(Swap {
        version,
        previous: VERSION.to_string(),
    })
}

/// Where `pq-matchsim` is installed on this machine, if at all.
fn installed_sim_path() -> Option<PathBuf> {
    let bin = settings::install_dir();
    let beside = bin.join(shortcut::SIM_EXE);
    if beside.is_file() {
        return Some(beside);
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(apps_dir) = bin.parent().and_then(|c| c.parent()).and_then(|a| a.parent()) {
            let sibling = apps_dir
                .join("PQ Match Simulator.app")
                .join("Contents")
                .join("MacOS")
                .join(shortcut::SIM_EXE);
            if sibling.is_file() {
                return Some(sibling);
            }
        }
        let global = PathBuf::from(
            "/Applications/PQ Match Simulator.app/Contents/MacOS/pq-matchsim",
        );
        if global.is_file() {
            return Some(global);
        }
    }
    None
}

fn update_sim_binary(src: &Path, dest: &Path) {
    let Some(dest_dir) = dest.parent() else {
        return;
    };
    #[cfg(windows)]
    {
        let mut reopen = Vec::new();
        match shortcut::copy_exe(src, dest_dir, &mut reopen) {
            Ok(_) => shortcut::reopen_all(dest_dir, &reopen),
            Err(e) => eprintln!("update: Match Simulator not updated: {e}"),
        }
    }
    #[cfg(not(windows))]
    {
        if let Err(e) = move_executable(src, dest) {
            eprintln!("update: Match Simulator not updated: {e}");
        } else {
            #[cfg(target_os = "macos")]
            resign_macos_bundle(dest_dir);
        }
    }
}

fn old_path(bin: &Path) -> PathBuf {
    bin.join(format!("{APP_EXE}.old"))
}

/// Move a staged executable into `dest`, falling back to copy + delete when `src` and `dest`
/// live on different volumes (e.g. `~/Library/Application Support` -> `/Applications` on macOS).
fn move_executable(src: &Path, dest: &Path) -> io::Result<()> {
    match fs::rename(src, dest) {
        Ok(()) => Ok(()),
        Err(_) => {
            fs::copy(src, dest)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(dest, fs::Permissions::from_mode(0o755));
            }
            let _ = fs::remove_file(src);
            Ok(())
        }
    }
}

/// After replacing the binary inside `Penguin Quality.app/Contents/MacOS`, refresh the ad-hoc
/// bundle signature so Apple Silicon macOS launches it without complaint.
#[cfg(target_os = "macos")]
fn resign_macos_bundle(bin: &Path) {
    if let Some(app_bundle) = bin.parent().and_then(|c| c.parent()) {
        if app_bundle
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("app"))
        {
            let _ = Command::new("codesign")
                .args(["--force", "--deep", "--sign", "-"])
                .arg(app_bundle)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

/// Delete `.old` exes left by an earlier update (they're free once that process exited).
fn cleanup_old() {
    let bin = settings::install_dir();
    if let Ok(entries) = fs::read_dir(&bin) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with(APP_EXE) && name.ends_with(".old") {
                let _ = fs::remove_file(e.path());
            }
        }
    }
}

/// The app swapped an update in and is closing its window; `after_ui` takes it from here.
pub fn request_restart(swap: Swap) {
    *PENDING.lock().unwrap_or_else(|e| e.into_inner()) = Some(swap);
}

pub fn disabled() -> bool {
    env_is_on(OFF_ENV) || settings::is_sandboxed()
}

/// Recheck the channel and source offline, including after a manual install.
pub fn ready_at_launch() -> Option<String> {
    if blocked_reason().is_some() {
        return None;
    }
    let state = load_state();
    let tag = state.staged?;
    let version = Version::parse(&tag).ok()?;
    (version.cmp_precedence(&current_version()).is_gt()
        && state.source == releases_url()
        && !state.bad.contains(&tag)
        && (settings::load().update_beta || (!state.prerelease && version.pre.is_empty())))
    .then_some(tag)
}

/// Call after the window closes. Hands off to the update the app swapped in, if any.
pub fn after_ui() -> ExitCode {
    let pending = PENDING.lock().unwrap_or_else(|e| e.into_inner()).take();
    match pending {
        Some(swap) => handoff(swap),
        None => ExitCode::SUCCESS,
    }
}

fn healthy_marker(version: &str) -> PathBuf {
    updates_dir().join(format!("healthy-{version}"))
}

/// Start the installed exe. With `trial`, it writes that file once it has started.
fn launch(trial: Option<&Path>) -> io::Result<Child> {
    let bin = settings::install_dir();
    let mut cmd = Command::new(bin.join(APP_EXE));
    cmd.current_dir(&bin)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env_remove(TRIAL_ENV);
    if let Some(t) = trial {
        cmd.env(TRIAL_ENV, t);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.spawn()
}

/// Launch the swapped-in build and wait for it to say it started. If it exits with an error
/// or doesn't start in time, put the previous build back, never offer that version again,
/// and reopen the previous build.
pub fn handoff(swap: Swap) -> ExitCode {
    let marker = healthy_marker(&swap.version);
    let _ = fs::remove_file(&marker);
    let outcome = match launch(Some(&marker)) {
        Err(e) => Err(format!("couldn't start: {e}")),
        Ok(child) => wait_for_start(child, &marker, &swap.version),
    };
    let _ = fs::remove_file(&marker);
    match outcome {
        Ok(()) => {
            edit_state(|s| {
                s.staged = None;
                s.note = None;
            });
            let _ = fs::remove_dir_all(staging_dir(&swap.version));
        }
        Err(why) => {
            eprintln!("update: {} {why}; rolling back", swap.version);
            rollback(&swap, &why);
            let _ = launch(None);
        }
    }
    ExitCode::SUCCESS
}

fn wait_for_start(
    mut child: Child,
    marker: &Path,
    version: &str,
) -> std::result::Result<(), String> {
    let started = Instant::now();
    loop {
        if fs::read_to_string(marker).is_ok_and(|v| v == version) {
            return Ok(());
        }
        match child.try_wait() {
            Ok(Some(st)) => return Err(format!("exited ({st})")),
            Ok(None) => {}
            Err(e) => return Err(format!("lost track of it: {e}")),
        }
        if started.elapsed() >= TRIAL_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            return Err("didn't open within 2 minutes".into());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Copy `updates\previous` back into `bin` and remember the version as bad.
fn rollback(swap: &Swap, why: &str) {
    let bin = settings::install_dir();
    let prev = previous_dir();
    let app = bin.join(APP_EXE);
    for _ in 0..40 {
        if fs::copy(prev.join(APP_EXE), &app).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    let prev_sim = prev.join(shortcut::SIM_EXE);
    if prev_sim.is_file() && bin.join(shortcut::SIM_EXE).is_file() {
        let mut reopen = Vec::new();
        if shortcut::copy_exe(&prev_sim, &bin, &mut reopen).is_ok() {
            shortcut::reopen_all(&bin, &reopen);
        }
    }
    edit_state(|s| {
        if !s.bad.contains(&swap.version) {
            s.bad.push(swap.version.clone());
        }
        s.staged = None;
        s.note = Some(format!(
            "{} didn't start ({why}), so Penguin Quality went back to {}.",
            swap.version, swap.previous
        ));
    });
    let _ = fs::remove_dir_all(staging_dir(&swap.version));
}

/// The new build calls this every frame: once it has run `HEALTHY_AFTER`, it tells the old
/// build it started.
pub fn mark_started(running_for: Duration) {
    static DONE: AtomicBool = AtomicBool::new(false);
    if running_for < HEALTHY_AFTER || DONE.load(Ordering::Relaxed) {
        return;
    }
    DONE.store(true, Ordering::Relaxed);
    if let Some(marker) = std::env::var_os(TRIAL_ENV) {
        let _ = fs::write(PathBuf::from(marker), VERSION);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rel(tag: &str, prerelease: bool) -> GhRelease {
        GhRelease {
            tag_name: tag.into(),
            draft: false,
            prerelease,
            assets: Vec::new(),
        }
    }

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap()
    }

    #[test]
    fn tags_parse_with_or_without_v() {
        assert_eq!(parse_version("v1.2.3"), Some(v("1.2.3")));
        assert_eq!(parse_version("1.2.3"), Some(v("1.2.3")));
        assert_eq!(parse_version(" V0.4.0-beta.2 "), Some(v("0.4.0-beta.2")));
        assert_eq!(parse_version("v1.2"), None);
        assert_eq!(parse_version("latest"), None);
    }

    #[test]
    fn versions_compare_as_semver_not_text() {
        assert!(v("0.10.0") > v("0.9.0"));
        assert!(v("1.0.0") > v("1.0.0-rc.1"));
        assert!(v("1.0.0-beta.11") > v("1.0.0-beta.2"));
        assert!(v("1.0.0-rc.1") > v("1.0.0-beta.2"));
    }

    #[test]
    fn current_version_matches_cargo() {
        assert_eq!(current_version().to_string(), VERSION);
    }

    #[test]
    fn stable_picks_newest_full_release_only() {
        let rs = vec![
            rel("v0.3.0-beta.1", true),
            rel("v0.2.1", false),
            rel("v0.2.0", false),
            rel("v0.1.0", false),
        ];
        let (r, ver) = pick_release(&rs, &v("0.1.0"), false, &[]).unwrap();
        assert_eq!(r.tag_name, "v0.2.1");
        assert_eq!(ver, v("0.2.1"));
    }

    #[test]
    fn stable_ignores_pre_tag_even_if_not_flagged() {
        let rs = vec![rel("v0.3.0-rc.1", false)];
        assert!(pick_release(&rs, &v("0.2.0"), false, &[]).is_none());
        assert!(pick_release(&rs, &v("0.2.0"), true, &[]).is_some());
    }

    #[test]
    fn beta_picks_prereleases_and_full_releases() {
        let rs = vec![rel("v0.3.0-beta.1", true), rel("v0.2.1", false)];
        let (r, _) = pick_release(&rs, &v("0.2.1"), true, &[]).unwrap();
        assert_eq!(r.tag_name, "v0.3.0-beta.1");
        // The full release beats its own betas.
        let rs = vec![rel("v0.3.0-beta.1", true), rel("v0.3.0", false)];
        let (r, _) = pick_release(&rs, &v("0.2.1"), true, &[]).unwrap();
        assert_eq!(r.tag_name, "v0.3.0");
    }

    #[test]
    fn never_downgrades_or_repeats() {
        let rs = vec![rel("v0.1.0", false), rel("v0.0.9", false)];
        assert!(pick_release(&rs, &v("0.1.0"), false, &[]).is_none());
        // A beta tester on 0.3.0-beta.1 isn't moved back to stable 0.2.1.
        let rs = vec![rel("v0.2.1", false)];
        assert!(pick_release(&rs, &v("0.3.0-beta.1"), false, &[]).is_none());
    }

    #[test]
    fn skips_drafts_junk_tags_and_bad_versions() {
        let mut draft = rel("v9.0.0", false);
        draft.draft = true;
        let rs = vec![
            draft,
            rel("nightly", false),
            rel("v0.2.0", false),
            rel("v0.1.5", false),
        ];
        let (r, _) = pick_release(&rs, &v("0.1.0"), false, &["0.2.0".into()]).unwrap();
        assert_eq!(r.tag_name, "v0.1.5");
    }

    fn calm() -> Moment {
        Moment {
            fms_attached: false,
            match_pending: false,
            utility_mode: false,
            syncing: false,
            event_day: false,
            idle: Duration::from_secs(600),
            at_launch: false,
        }
    }

    #[test]
    fn safe_when_nothing_is_happening() {
        assert_eq!(hold_reason(&calm()), None);
    }

    #[test]
    fn holds_for_match_utility_mode_sync_and_use() {
        let m = Moment {
            fms_attached: true,
            ..calm()
        };
        assert_eq!(hold_reason(&m), Some(Hold::Match));
        let m = Moment {
            match_pending: true,
            ..calm()
        };
        assert_eq!(hold_reason(&m), Some(Hold::Match));
        let m = Moment {
            utility_mode: true,
            ..calm()
        };
        assert_eq!(hold_reason(&m), Some(Hold::UtilityMode));
        let m = Moment {
            syncing: true,
            ..calm()
        };
        assert_eq!(hold_reason(&m), Some(Hold::Syncing));
        let m = Moment {
            idle: Duration::from_secs(30),
            ..calm()
        };
        assert_eq!(hold_reason(&m), Some(Hold::InUse));
    }

    #[test]
    fn event_day_holds_even_at_launch() {
        let m = Moment {
            event_day: true,
            ..calm()
        };
        assert_eq!(hold_reason(&m), Some(Hold::EventDay));
        let m = Moment {
            event_day: true,
            at_launch: true,
            ..calm()
        };
        assert_eq!(hold_reason(&m), Some(Hold::EventDay));
    }

    #[test]
    fn launch_only_waives_idle() {
        let m = Moment {
            at_launch: true,
            idle: Duration::ZERO,
            match_pending: true,
            ..calm()
        };
        assert_eq!(hold_reason(&m), Some(Hold::Match));
        let startup = Moment {
            match_pending: false,
            ..m
        };
        assert_eq!(hold_reason(&startup), None);
        assert_eq!(
            hold_reason(&Moment {
                utility_mode: true,
                ..startup
            }),
            Some(Hold::UtilityMode)
        );
        assert_eq!(
            hold_reason(&Moment {
                fms_attached: true,
                ..startup
            }),
            Some(Hold::Match)
        );
    }

    #[test]
    fn event_day_outranks_match() {
        let m = Moment {
            event_day: true,
            fms_attached: true,
            ..calm()
        };
        assert_eq!(hold_reason(&m), Some(Hold::EventDay));
    }

    const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    #[test]
    fn sha256_of_known_text() {
        assert_eq!(sha256_reader(&b"abc"[..]).unwrap(), ABC);
        assert_eq!(
            sha256_reader(&b""[..]).unwrap(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn sums_file_parses_both_sha256sum_modes() {
        let text = format!(
            "\u{feff}{ABC}  penguin-quality.exe\r\n{}  *pq-matchsim.exe\n\nnot a line\nabc123  short.exe\n",
            ABC.to_uppercase()
        );
        let sums = parse_sums(&text);
        assert_eq!(sums.len(), 2);
        assert_eq!(sums["penguin-quality.exe"], ABC);
        assert_eq!(sums["pq-matchsim.exe"], ABC);
    }

    #[test]
    fn verify_accepts_match_and_rejects_tampering() {
        let dir = std::env::temp_dir().join(format!("pq-update-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let f = dir.join(APP_EXE);
        fs::write(&f, b"abc").unwrap();
        assert!(verify_file(&f, ABC).is_ok());
        assert!(verify_file(&f, &ABC.to_uppercase()).is_ok());
        fs::write(&f, b"abd").unwrap();
        let err = verify_file(&f, ABC).unwrap_err().to_string();
        assert!(err.contains("failed its checksum"), "{err}");

        // A staged folder is checked against the sums saved with it.
        fs::write(&f, b"abc").unwrap();
        fs::write(dir.join(SUMS_ASSET), format!("{ABC}  {APP_EXE}\n")).unwrap();
        assert!(verify_staged(&dir).is_ok());
        fs::write(&f, b"tampered").unwrap();
        assert!(verify_staged(&dir).is_err());
        fs::remove_file(&f).unwrap();
        assert!(verify_staged(&dir).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn release_json_from_github_parses() {
        let json = r#"{"tag_name":"v0.2.0","draft":false,"prerelease":false,"name":"x",
            "assets":[{"name":"penguin-quality.exe","browser_download_url":"https://x/y","size":3}]}"#;
        let r: GhRelease = serde_json::from_str(json).unwrap();
        assert_eq!(r.tag_name, "v0.2.0");
        assert_eq!(
            r.asset("Penguin-Quality.exe").unwrap().browser_download_url,
            "https://x/y"
        );
    }

    #[test]
    fn offline_errors_read_as_no_internet() {
        assert_eq!(
            short_error("checking https://api.github.com: io: dns failed"),
            "No internet"
        );
        assert_eq!(short_error("Connection refused"), "No internet");
    }
}
