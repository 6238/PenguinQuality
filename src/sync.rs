//! Sync: pull Log Files off SystemCore (rio), Driver Station, and PhotonVision
//! into Pacific-Time Day folders, then rebuild each Day's Timeline and write Reports.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use russh::client::{self, Handle};
use russh_sftp::client::SftpSession;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use serde::{Deserialize, Serialize};

use crate::finished::{self, Finished};
use crate::nt::{self, FmsState, VerdictPayload};
use crate::report::{self, PhotonHostSpec, SavedReport};
use crate::settings;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const ROBOT_USER: &str = "systemcore";
const ROBOT_PASS: &str = "systemcore";
const ROBOT_HOME: &str = "/home/systemcore";
const ROBOT_LOGS: &str = "/home/systemcore/logs";
const ROBOT_PSTORE_DIR: &str = "/var/lib/systemd/pstore";
const ROBOT_COREDUMP_DIR: &str = "/var/lib/systemd/coredump";
const ROBOT_PERIWATCHDOG_DIR: &str = "/var/lib/periwatchdog";
const ROBOT_DEPLOY_DIRS: &[&str] = &["/home/systemcore/deploy", "/home/lvuser/deploy"];
const PHOTON_HOST: &str = "photonvision.local";
const PHOTON_USER: &str = "photon";
const PHOTON_PASS: &str = "vision";
const PHOTON_LEGACY_USER: &str = "pi";
const PHOTON_LEGACY_PASS: &str = "raspberry";
const PHOTON_LOGS: &str = "/opt/photonvision/photonvision_config/logs";
const CONNECT_TIMEOUT_SECS: u64 = 4;
const SSH_LIST_TIMEOUT_SECS: u64 = 10;
const SSH_STREAM_TIMEOUT_SECS: u64 = 60;
const OS_CURRENT_REFRESH_SECS: i64 = 30;
const POLL_SECS: u64 = 4;
const IDLE_SECS: u64 = 12;
/// Don't keep stalling Sync on an unreachable PhotonVision coprocessor every cycle.
const PHOTON_BACKOFF_SECS: u64 = 60;
const WAKE_POLL_MS: u64 = 10;
pub const DEFAULT_CLOUD: &str = r"G:\Shared drives\Popcorn Penguins\RobotLogs\2026-Offseason";
const DEFAULT_CLOUD_REL: &str = r"Shared drives\Popcorn Penguins\RobotLogs\2026-Offseason";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LiveStatus {
    pub phase: String,
    pub active_utility_mode: Option<String>,
    pub analyzing_utility_mode: Option<String>,
    /// A Game Piece Utility Mode is waiting for the crew to load this.
    pub game_piece_prompt: Option<String>,
    pub last_led: Option<String>,
    pub last_report: Option<(PathBuf, SavedReport)>,
    /// Bumped every time a Report is written, so two Reports for the same Day, Utility Mode, or
    /// Match still count as new.
    pub report_seq: u64,
    /// Why the last Utility Mode produced no Prematch Report, if it didn't.
    pub prematch_note: Option<String>,
    /// A Match is running or just ended and its Postmatch isn't written yet.
    pub match_pending: bool,
    /// A Practice Match Utility Mode is actively running on NT4 right now.
    pub practice_match_active: bool,
    /// FMS was attached at the last robot read.
    pub fms_attached: bool,
    pub update_requested: bool,
    pub update_paused: bool,
    /// Why the last Match produced no Postmatch Report, if it didn't.
    pub postmatch_note: Option<String>,
    pub cloud: CloudStatus,
    /// Set by the app's "Back up now"; Sync clears it when it starts the backup.
    pub backup_now: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum CloudState {
    /// Not checked yet this run.
    #[default]
    Checking,
    Off,
    BackingUp,
    UpToDate,
    /// Copied into the Drive folder, but there's no internet: Drive for Desktop holds the
    /// uploads and sends them when it's back online.
    Offline,
    DriveMissing,
    Failed,
}

/// One Day in the Library and how much of it is still only on this computer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudDay {
    pub day: String,
    pub files: usize,
    pub waiting: usize,
    /// Log Files still being written on the robot; they go to the Cloud once finished.
    #[serde(default)]
    pub open: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CloudStatus {
    pub state: CloudState,
    pub folder: Option<PathBuf>,
    /// Signed-in Google Workspace email when using direct Google Drive API backup.
    pub google_account: Option<String>,
    /// When the Drive folder last matched the Library.
    pub last_ok: Option<SystemTime>,
    /// Files copied by the last backup that copied anything, and when.
    pub last_copied: Option<(usize, SystemTime)>,
    pub days: Vec<CloudDay>,
    pub error: Option<String>,
}

impl CloudStatus {
    pub fn waiting(&self) -> usize {
        self.days.iter().map(|d| d.waiting).sum()
    }

    /// Log Files held back because they're still being written.
    pub fn open(&self) -> usize {
        self.days.iter().map(|d| d.open).sum()
    }
}

impl Default for LiveStatus {
    fn default() -> Self {
        Self {
            phase: "Waiting for robot".into(),
            active_utility_mode: None,
            analyzing_utility_mode: None,
            game_piece_prompt: None,
            last_led: None,
            last_report: None,
            report_seq: 0,
            prematch_note: None,
            match_pending: false,
            practice_match_active: false,
            fms_attached: false,
            update_requested: false,
            update_paused: false,
            postmatch_note: None,
            cloud: CloudStatus::default(),
            backup_now: false,
        }
    }
}

pub fn run(args: &[String]) -> Result<ExitCode> {
    let cfg = parse_args(args)?;
    if cfg.help {
        print_usage();
        return Ok(ExitCode::SUCCESS);
    }
    let _lock = crate::background::SyncLock::acquire()?;
    if crate::background::update_pending() {
        return Err("Sync paused for update".into());
    }
    if cfg.background {
        return crate::background::run(move |status| {
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(watch(&cfg, Some(status), None, None))
        });
    }
    let rt = tokio::runtime::Runtime::new()?;
    if cfg.once || cfg.cli_from || cfg.cli_photon_from {
        let mut done = if cfg.cli_from || cfg.dry_run {
            Finished::gone(std::time::Instant::now())
        } else {
            Finished::load(
                &crate::background::open_files_path(),
                std::time::Instant::now(),
            )
        };
        rt.block_on(sync_once(&cfg, None, None, &mut done, true, false))?;
    } else {
        rt.block_on(watch(&cfg, None, None, None))?;
    }
    Ok(ExitCode::SUCCESS)
}

pub fn run_sandbox_watch(status: Arc<Mutex<LiveStatus>>) -> Result<()> {
    run_sandbox_watch_with_wake(
        status,
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(|| {}),
    )
}

pub fn run_sandbox_watch_with_wake(
    status: Arc<Mutex<LiveStatus>>,
    wake: Arc<tokio::sync::Notify>,
    on_update: Arc<dyn Fn() + Send + Sync>,
) -> Result<()> {
    let _lock = crate::background::SyncLock::acquire()?;
    let cfg = parse_args(&[])?;
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(watch(&cfg, Some(status), Some(wake), Some(on_update)))
}

// Only acknowledge a restart between copies, after polling the robot. The UI
// rechecks the holds and releases this pause if the swap fails or input resumes.
async fn pause_for_update(status: Option<&Arc<Mutex<LiveStatus>>>) {
    let Some(status) = status else { return };
    while status.lock().is_ok_and(|mut st| {
        st.update_paused = st.update_requested;
        st.update_paused
    }) {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn update_status(
    status: Option<&Arc<Mutex<LiveStatus>>>,
    on_update: Option<&Arc<dyn Fn() + Send + Sync>>,
    f: impl FnOnce(&mut LiveStatus),
) {
    if let Some(s) = status {
        if let Ok(mut guard) = s.lock() {
            f(&mut guard);
        }
    }
    if let Some(cb) = on_update {
        cb();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PhotonTarget {
    host: String,
    label: Option<String>,
    user: Option<String>,
    password: Option<String>,
    logs: String,
}

impl PhotonTarget {
    fn from_host(host: String, logs: &str) -> Self {
        Self {
            host,
            label: None,
            user: None,
            password: None,
            logs: logs.to_string(),
        }
    }

    fn from_spec(spec: &PhotonHostSpec, default_logs: &str) -> Self {
        match spec {
            PhotonHostSpec::Host(h) => Self::from_host(h.clone(), default_logs),
            PhotonHostSpec::Detailed {
                host,
                name,
                user,
                password,
                logs,
            } => Self {
                host: host.clone(),
                label: name.clone(),
                user: user.clone(),
                password: password.clone(),
                logs: logs.clone().unwrap_or_else(|| default_logs.to_string()),
            },
        }
    }

    fn creds(&self) -> Vec<(String, String)> {
        if let Some(u) = &self.user {
            let p = self
                .password
                .clone()
                .or_else(|| std::env::var("PENGUIN_QUALITY_PHOTON_PASSWORD").ok())
                .unwrap_or_else(|| PHOTON_PASS.into());
            return vec![(u.clone(), p)];
        }
        if let Ok(u) = std::env::var("PENGUIN_QUALITY_PHOTON_USER") {
            if !u.trim().is_empty() {
                let p = env_or("PENGUIN_QUALITY_PHOTON_PASSWORD", PHOTON_PASS);
                return vec![(u, p)];
            }
        }
        vec![
            (PHOTON_USER.into(), PHOTON_PASS.into()),
            (PHOTON_LEGACY_USER.into(), PHOTON_LEGACY_PASS.into()),
        ]
    }
}

#[derive(Clone)]
struct SyncConfig {
    robot: String,
    robot_logs: String,
    robot_deploy: Option<String>,
    from: Option<PathBuf>,
    cli_from: bool,
    photons: Vec<PhotonTarget>,
    photon_logs: String,
    photon_from: Option<PathBuf>,
    /// `--photon-from` on the command line (one pass). The env var keeps watching.
    cli_photon_from: bool,
    no_photon: bool,
    cli_photons: Vec<String>,
    ds: PathBuf,
    out: PathBuf,
    cloud: Option<PathBuf>,
    deploy: Option<PathBuf>,
    cli_deploy: Option<PathBuf>,
    /// Set on the command line, so Settings changes don't replace them.
    cli_robot: bool,
    cli_ds: bool,
    cli_out: bool,
    cli_cloud: bool,
    dry_run: bool,
    once: bool,
    /// `--background`: the login process the app attaches to.
    background: bool,
    help: bool,
}

fn parse_args(args: &[String]) -> Result<SyncConfig> {
    let saved = settings::load();
    let photon_logs = env_or("PENGUIN_QUALITY_PHOTON_LOGS", PHOTON_LOGS);
    let local_logs = std::env::var_os("PENGUIN_QUALITY_ROBOT_LOCAL_LOGS")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or(saved.local_robot_logs);
    let robot_deploy = std::env::var("PENGUIN_QUALITY_ROBOT_DEPLOY")
        .ok()
        .filter(|v| !v.trim().is_empty());
    let mut cfg = SyncConfig {
        robot: default_robot_host(),
        robot_logs: ROBOT_LOGS.to_string(),
        robot_deploy,
        from: local_logs,
        cli_from: false,
        photons: Vec::new(),
        photon_logs,
        photon_from: std::env::var_os("PENGUIN_QUALITY_PHOTON_FROM")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from),
        cli_photon_from: false,
        no_photon: false,
        cli_photons: Vec::new(),
        ds: default_ds_dir(),
        out: default_out_dir(),
        cloud: resolve_cloud(),
        deploy: None,
        cli_deploy: None,
        cli_robot: false,
        cli_ds: false,
        cli_out: false,
        cli_cloud: false,
        dry_run: false,
        once: false,
        background: false,
        help: false,
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => cfg.help = true,
            "--dry-run" => cfg.dry_run = true,
            "--once" => cfg.once = true,
            "--background" => cfg.background = true,
            "--no-photon" => cfg.no_photon = true,
            "--robot" => {
                i += 1;
                cfg.robot = args.get(i).ok_or("--robot needs a host")?.clone();
                cfg.cli_robot = true;
            }
            "--robot-logs" => {
                i += 1;
                cfg.robot_logs = args.get(i).ok_or("--robot-logs needs a path")?.clone();
            }
            "--robot-deploy" => {
                i += 1;
                cfg.robot_deploy = Some(args.get(i).ok_or("--robot-deploy needs a path")?.clone());
            }
            "--from" => {
                i += 1;
                cfg.from = Some(PathBuf::from(args.get(i).ok_or("--from needs a path")?));
                cfg.cli_from = true;
            }
            "--photon" => {
                i += 1;
                let raw = args.get(i).ok_or("--photon needs a host")?;
                for part in raw.split(',') {
                    let h = part.trim();
                    if !h.is_empty() {
                        cfg.cli_photons.push(h.to_string());
                    }
                }
            }
            "--photon-logs" => {
                i += 1;
                cfg.photon_logs = args.get(i).ok_or("--photon-logs needs a path")?.clone();
            }
            "--photon-from" => {
                i += 1;
                cfg.photon_from = Some(PathBuf::from(
                    args.get(i).ok_or("--photon-from needs a path")?,
                ));
                cfg.cli_photon_from = true;
            }
            "--deploy" => {
                i += 1;
                cfg.cli_deploy = Some(report::clean_user_path(
                    args.get(i).ok_or("--deploy needs a path")?,
                ));
            }
            "--ds" => {
                i += 1;
                cfg.ds = PathBuf::from(args.get(i).ok_or("--ds needs a path")?);
                cfg.cli_ds = true;
            }
            "--out" => {
                i += 1;
                cfg.out = PathBuf::from(args.get(i).ok_or("--out needs a path")?);
                cfg.cli_out = true;
            }
            "--cloud" => {
                i += 1;
                cfg.cloud = Some(PathBuf::from(args.get(i).ok_or("--cloud needs a path")?));
                cfg.cli_cloud = true;
            }
            "--no-cloud" => {
                cfg.cloud = None;
                cfg.cli_cloud = true;
            }
            flag if flag.starts_with('-') => {
                return Err(format!("unknown flag {flag}").into());
            }
            other => return Err(format!("unexpected argument {other}").into()),
        }
        i += 1;
    }
    if cfg.robot.chars().all(|c| c.is_ascii_digit()) {
        cfg.robot = "robot.local".into();
    }
    let resolved_deploy = settings::resolve_deploy_dir(cfg.cli_deploy.as_deref());
    cfg.deploy = resolved_deploy;
    cfg.photons = resolve_photon_targets(
        cfg.no_photon,
        &cfg.cli_photons,
        cfg.deploy.as_deref(),
        &cfg.photon_logs,
    );
    Ok(cfg)
}

fn resolve_photon_targets(
    no_photon: bool,
    cli_hosts: &[String],
    deploy: Option<&Path>,
    default_logs: &str,
) -> Vec<PhotonTarget> {
    if no_photon {
        return Vec::new();
    }
    if !cli_hosts.is_empty() {
        return cli_hosts
            .iter()
            .map(|h| PhotonTarget::from_host(h.clone(), default_logs))
            .collect();
    }
    if let Ok(env_hosts) = std::env::var("PENGUIN_QUALITY_PHOTON") {
        let parsed: Vec<PhotonTarget> = env_hosts
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|h| PhotonTarget::from_host(h.to_string(), default_logs))
            .collect();
        if !parsed.is_empty() {
            return parsed;
        }
    }
    if let Some(dir) = deploy {
        if let Some(rules_path) = report::rules_path_in_deploy(dir) {
            if let Ok(ruleset) = report::load_ruleset(&rules_path) {
                if !ruleset.photon.is_empty() {
                    return ruleset
                        .photon
                        .iter()
                        .map(|spec| PhotonTarget::from_spec(spec, default_logs))
                        .collect();
                }
            }
        }
    }
    let saved = settings::load();
    if !saved.photon_hosts.is_empty() {
        return saved
            .photon_hosts
            .into_iter()
            .map(|h| h.trim().to_string())
            .filter(|h| !h.is_empty())
            .map(|h| PhotonTarget::from_host(h, default_logs))
            .collect();
    }
    vec![PhotonTarget::from_host(PHOTON_HOST.into(), default_logs)]
}

fn print_usage() {
    eprintln!(
        "Penguin Quality — Sync\n\n\
         usage: penguin-quality sync [--robot HOST] [--photon HOST]... [--no-photon] [--deploy DIR] [--from DIR] [--photon-from DIR] [--ds DIR] [--out DIR] [--cloud DIR] [--no-cloud] [--once] [--background] [--dry-run]\n\n\
         One cycle pulls rio + Driver Station + PhotonVision Log Files into Pacific-Time Day folders.\n\
         A source that does not answer is a Gap, not a wait.\n\
         Does not sync while FMS is attached (USB tether can still reach SFTP on the field).\n\
         When internet and the Drive folder are up, mirrors Days to --cloud.\n\
         --photon may be repeated or comma-separated for multiple coprocessors (or set `photon:` in deploy rules.yaml).\n\
         --once runs a single pass and exits. --from / --photon-from read local dumps instead of SFTP."
    );
}

pub fn library_dir() -> PathBuf {
    default_out_dir()
}

/// The Library folder from Settings, or `<app data>\\sessions`.
fn default_out_dir() -> PathBuf {
    settings::load()
        .library_directory
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(builtin_library_dir)
}

/// The Library folder when Settings doesn't name one.
pub fn builtin_library_dir() -> PathBuf {
    settings::app_data_dir().join("sessions")
}

/// `PENGUIN_QUALITY_CLOUD`, when set, overrides Settings: a folder, or `off` / `none` / `0`.
pub fn cloud_env() -> Option<String> {
    std::env::var("PENGUIN_QUALITY_CLOUD")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Locate the team Shared Drive folder across mounted Drive for Desktop locations (`G:` then
/// `D:`–`Z:` on Windows, `~/Library/CloudStorage/GoogleDrive-*` on macOS), falling back to
/// [`DEFAULT_CLOUD`].
fn detect_team_drive_folder() -> PathBuf {
    #[cfg(windows)]
    {
        let mut letters = vec!['G'];
        for c in 'D'..='Z' {
            if c != 'G' {
                letters.push(c);
            }
        }
        for drive in letters {
            let candidate = PathBuf::from(format!(r"{drive}:\{DEFAULT_CLOUD_REL}"));
            if candidate.is_dir() || candidate.parent().is_some_and(Path::is_dir) {
                return candidate;
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME") {
            let cloud_storage = PathBuf::from(home).join("Library").join("CloudStorage");
            if let Ok(entries) = fs::read_dir(&cloud_storage) {
                let mut mounts: Vec<PathBuf> = entries
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| {
                        p.is_dir()
                            && p.file_name()
                                .and_then(|n| n.to_str())
                                .is_some_and(|n| n.starts_with("GoogleDrive"))
                    })
                    .collect();
                mounts.sort();
                for mount in mounts {
                    let candidate = mount
                        .join("Shared drives")
                        .join("Popcorn Penguins")
                        .join("RobotLogs")
                        .join("2026-Offseason");
                    if candidate.is_dir() || candidate.parent().is_some_and(Path::is_dir) {
                        return candidate;
                    }
                }
            }
            return cloud_storage
                .join("GoogleDrive")
                .join("Shared drives")
                .join("Popcorn Penguins")
                .join("RobotLogs")
                .join("2026-Offseason");
        }
    }
    PathBuf::from(DEFAULT_CLOUD)
}

/// Where the Library is backed up, or `None` when backup is off:
/// `PENGUIN_QUALITY_CLOUD` > Settings > the team Drive folder.
pub fn resolve_cloud() -> Option<PathBuf> {
    if let Some(v) = cloud_env() {
        let off = matches!(v.to_ascii_lowercase().as_str(), "off" | "none" | "0");
        return (!off).then(|| PathBuf::from(v));
    }
    let saved = settings::load();
    if saved.cloud_off {
        return None;
    }
    Some(
        saved
            .cloud_directory
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(detect_team_drive_folder),
    )
}

/// The backup folder even when backup is switched off (for finding old Days).
pub fn default_cloud_dir() -> PathBuf {
    match cloud_env() {
        Some(v) if !matches!(v.to_ascii_lowercase().as_str(), "off" | "none" | "0") => {
            PathBuf::from(v)
        }
        _ => settings::load()
            .cloud_directory
            .unwrap_or_else(detect_team_drive_folder),
    }
}

pub fn default_robot_host() -> String {
    if let Ok(v) = std::env::var("PENGUIN_QUALITY_ROBOT") {
        if !v.trim().is_empty() {
            return v;
        }
    }
    if let Some(h) = settings::load().robot_host {
        if !h.trim().is_empty() {
            return h;
        }
    }
    "robot.local".into()
}

pub fn default_ds_dir() -> PathBuf {
    if let Some(p) = std::env::var_os("PENGUIN_QUALITY_DS") {
        return PathBuf::from(p);
    }
    if let Some(p) = settings::load()
        .ds_directory
        .filter(|p| !p.as_os_str().is_empty())
    {
        return p;
    }
    builtin_ds_dir()
}

/// Where the FRC Driver Station writes its logs.
pub fn builtin_ds_dir() -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(r"C:\Users\Public\Documents\FIRSTDriverStation\Logs")
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .map(|h| PathBuf::from(h).join(".firstds"))
            .unwrap_or_else(|| PathBuf::from(".firstds"))
    }
}

fn env_or(key: &str, fallback: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| fallback.to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileKind {
    RobotWpilog,
    Hoot,
    DriverStation,
    Photon,
    SystemCoreOs,
    CrashDump,
}

#[derive(Debug, Clone)]
struct IncomingFile {
    name: String,
    #[allow(dead_code)]
    kind: FileKind,
    start: i64,
    #[allow(dead_code)]
    stamped: bool,
    size: u64,
    source: FileSource,
}

#[derive(Debug, Clone)]
enum FileSource {
    RobotRemote(String),
    /// Remote crash dump that may require `sudo -n cat` if SFTP open hits permission denied.
    RobotCrashRemote(String),
    PhotonRemote {
        target_idx: usize,
        path: String,
    },
    Local(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OsBootLog {
    index: i64,
    boot_id: String,
    start_secs: i64,
    last_entry_secs: i64,
    name: String,
}

#[derive(Debug, Deserialize)]
struct JournalBootJson {
    index: i64,
    boot_id: String,
    first_entry: i64,
    last_entry: i64,
}

#[derive(Debug, Clone)]
struct DayPlan {
    day: String,
    files: Vec<IncomingFile>,
}

impl SyncConfig {
    /// The config with Settings read again, except what the command line set.
    fn refreshed(&self) -> SyncConfig {
        let mut c = self.clone();
        if !c.cli_robot {
            c.robot = default_robot_host();
        }
        if !c.cli_ds {
            c.ds = default_ds_dir();
        }
        if !c.cli_out {
            c.out = default_out_dir();
        }
        if !c.cli_cloud {
            c.cloud = resolve_cloud();
        }
        c
    }
}

async fn watch(
    base: &SyncConfig,
    status: Option<Arc<Mutex<LiveStatus>>>,
    wake: Option<Arc<tokio::sync::Notify>>,
    on_update: Option<Arc<dyn Fn() + Send + Sync>>,
) -> Result<()> {
    let cfg = base;
    let mut done = Finished::load(
        &crate::background::open_files_path(),
        std::time::Instant::now(),
    );
    println!("Penguin Quality Sync");
    if let Some(cloud) = &cfg.cloud {
        println!("cloud → {}", cloud.display());
    }
    if let Err(err) = rehome_store(&cfg.out) {
        println!("rehome skipped: {err}");
    }
    let photon_summary = if cfg.photons.is_empty() {
        "none".to_string()
    } else {
        cfg.photons
            .iter()
            .map(|p| p.host.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    println!(
        "waiting for rio ({}) / PhotonVision ({photon_summary}) …",
        cfg.robot
    );
    let mut seen = false;
    let mut blocked = false;
    let mut active_utility: Option<String> = None;
    let mut last_sync = tokio::time::Instant::now() - Duration::from_secs(IDLE_SECS);
    let mut cloud_offline = false;
    let mut last_cloud = tokio::time::Instant::now();
    let mut last_ds = tokio::time::Instant::now() - Duration::from_secs(IDLE_SECS);
    let mut clock_synced_at: Option<tokio::time::Instant> = None;
    let mut utility_unconfirmed = false;
    let mut photon_backoff: HashMap<String, tokio::time::Instant> = HashMap::new();
    let mut pending_sync_req: Option<Option<String>> = None;
    loop {
        if crate::background::update_pending() {
            return Ok(());
        }
        if pending_sync_req.is_none() {
            pending_sync_req = crate::background::take_sync_request();
        }
        // Settings may have changed (Library, Drive folder, robot address, DS folder).
        let fresh = base.refreshed();
        let cfg = &fresh;
        let backup_now = status
            .as_ref()
            .and_then(|s| s.lock().ok())
            .is_some_and(|mut st| std::mem::take(&mut st.backup_now))
            | crate::background::take_backup_request();
        if backup_now || last_cloud.elapsed() >= Duration::from_secs(IDLE_SECS) {
            report_cloud(
                push_cloud(cfg, status.as_ref(), &mut done).await,
                &mut cloud_offline,
            );
            last_cloud = tokio::time::Instant::now();
        }
        let rio_up = if cfg.from.is_some() {
            nt4_reachable(&cfg.robot).await
        } else {
            host_reachable(&cfg.robot).await || nt4_reachable(&cfg.robot).await
        };
        let now = std::time::Instant::now();
        done.source_reachable(finished::RIO, rio_up, now);
        done.source_reachable(finished::SYSTEMCORE_OS, rio_up, now);
        done.source_reachable(finished::DS, rio_up, now);
        let mut any_photon_up = false;
        let skip_photon_probe = pending_sync_req.is_some() && rio_up;
        for target in &cfg.photons {
            let backed_off = photon_backoff
                .get(&target.host)
                .is_some_and(|t| t.elapsed() < Duration::from_secs(PHOTON_BACKOFF_SECS));
            let up = if backed_off || skip_photon_probe {
                false
            } else {
                let ok = host_reachable(&target.host).await;
                if ok {
                    photon_backoff.remove(&target.host);
                } else {
                    photon_backoff.insert(target.host.clone(), tokio::time::Instant::now());
                }
                ok
            };
            done.source_reachable(
                &finished::photon_source(&target.host),
                up,
                std::time::Instant::now(),
            );
            any_photon_up |= up;
        }
        if !rio_up && !any_photon_up {
            clock_synced_at = None;
            // Powered off or out of reach: the Library copies of its open Log Files are as
            // complete as they'll get, so they're finished and go to the Cloud now.
            // Driver Station can flush after the radio drops. Collect it without
            // contacting the robot, including on subsequent offline cycles.
            if last_ds.elapsed() >= Duration::from_secs(IDLE_SECS)
                || !done.robot_gone(std::time::Instant::now())
            {
                if let Err(err) = refresh_ds(cfg, &mut done) {
                    println!("Driver Station copy failed ({err}) - Gap");
                }
                last_ds = tokio::time::Instant::now();
            }
            let finished_now = done.robot_missing(std::time::Instant::now());
            if !finished_now.is_empty() {
                println!(
                    "robot gone {}s — {} Log File(s) finished",
                    finished::GONE_AFTER.as_secs(),
                    finished_now.len()
                );
                report_cloud(
                    push_cloud(cfg, status.as_ref(), &mut done).await,
                    &mut cloud_offline,
                );
                last_cloud = tokio::time::Instant::now();
            }
            if seen {
                println!("robot/coprocessor disconnected, waiting …");
                crate::diagnostics::record(
                    "robot_disconnect",
                    serde_json::json!({ "host": cfg.robot }),
                );
                seen = false;
                active_utility = None;
            }
            update_status(status.as_ref(), on_update.as_ref(), |st| {
                st.phase = "Waiting for robot".into();
                st.active_utility_mode = None;
                st.practice_match_active = false;
                st.game_piece_prompt = None;
                st.analyzing_utility_mode = None;
            });
            if !utility_unconfirmed {
                pause_for_update(status.as_ref()).await;
            }
            pending_sync_req = sleep_or_wake(Duration::from_secs(POLL_SECS), wake.as_deref()).await;
            continue;
        }
        done.robot_seen();
        if blocked && !rio_up {
            pending_sync_req = sleep_or_wake(Duration::from_secs(POLL_SECS), wake.as_deref()).await;
            continue;
        }
        if !seen {
            println!("connected");
            crate::diagnostics::record("robot_connect", serde_json::json!({ "host": cfg.robot }));
            seen = true;
            update_status(status.as_ref(), on_update.as_ref(), |st| {
                st.phase = "Connected".into();
            });
        }

        // Refresh deploy/photon targets in case the user changed Deploy Directory override or robot cache updated.
        let mut live_cfg = cfg.clone();
        live_cfg.deploy = settings::resolve_deploy_dir(live_cfg.cli_deploy.as_deref());
        live_cfg.photons = resolve_photon_targets(
            live_cfg.no_photon,
            &live_cfg.cli_photons,
            live_cfg.deploy.as_deref(),
            &live_cfg.photon_logs,
        );
        let loaded_ruleset = report::load_deploy_or_builtin(live_cfg.deploy.as_deref())
            .ok()
            .map(|(r, _, _)| r);
        let utility_field = loaded_ruleset
            .as_ref()
            .map(|r| report::ruleset_utility_mode_field(r).to_string())
            .unwrap_or_else(|| report::UTILITY_MODE_FIELD.to_string());
        let is_practice_mode =
            |mode: &str| report::is_practice_match_mode(loaded_ruleset.as_ref(), mode);

        let mut immediate_sync = false;
        let mut ended_utility: Option<String> = None;
        // Fast path: Live Watch already saw the Utility Mode end on its persistent NT4 socket.
        // Skip re-opening a second NT4 read when we know FMS isn't attached.
        let fast_live_end = pending_sync_req.as_ref().is_some_and(|m| m.is_some()) && !blocked;
        if rio_up && !fast_live_end {
            let state = nt::read_robot_state(&cfg.robot, &utility_field).await;
            // An event today: the app won't update itself until tomorrow (ADR 0007).
            if state.fms == FmsState::Attached || state.event_name.is_some() {
                crate::update::note_event_day();
            }
            update_status(status.as_ref(), on_update.as_ref(), |st| {
                if state.fms != FmsState::Unknown {
                    st.fms_attached = state.fms == FmsState::Attached;
                }
            });
            match state.fms {
                FmsState::Attached => {
                    if !blocked {
                        println!("FMS attached — not syncing until the Match ends");
                        blocked = true;
                    }
                    update_status(status.as_ref(), on_update.as_ref(), |st| {
                        st.phase = "In Match (FMS)".into();
                        st.active_utility_mode = None;
                        st.practice_match_active = false;
                        st.game_piece_prompt = None;
                        st.match_pending = true;
                        st.postmatch_note = None;
                    });
                    tokio::time::sleep(Duration::from_secs(POLL_SECS)).await;
                    continue;
                }
                FmsState::Clear => {
                    if blocked {
                        println!("FMS detached — syncing after Match");
                        immediate_sync = true;
                    }
                    blocked = false;
                }
                FmsState::Unknown => {
                    if blocked {
                        println!("FMS state unknown, waiting");
                        tokio::time::sleep(Duration::from_secs(POLL_SECS)).await;
                        continue;
                    }
                }
            }

            if state.utility_known {
                utility_unconfirmed = state.utility_mode.is_some();
            }
            if state.fms == FmsState::Clear
                && !utility_unconfirmed
                && !immediate_sync
                && active_utility.is_none()
            {
                pause_for_update(status.as_ref()).await;
            }
            match (&active_utility, state.utility_mode) {
                (None, Some(mode)) => {
                    let practice = is_practice_mode(&mode);
                    if practice {
                        println!("Practice Match '{mode}' active — waiting for it to finish");
                    } else {
                        println!("Utility Mode '{mode}' active — waiting for it to finish");
                    }
                    update_status(status.as_ref(), on_update.as_ref(), |st| {
                        if practice {
                            st.phase = "In Practice Match".into();
                            st.active_utility_mode = Some(mode.clone());
                            st.practice_match_active = true;
                            st.match_pending = true;
                            st.game_piece_prompt = None;
                            st.analyzing_utility_mode = None;
                            st.postmatch_note = None;
                        } else {
                            st.phase = format!("Running {mode}");
                            st.active_utility_mode = Some(mode.clone());
                            st.practice_match_active = false;
                            st.game_piece_prompt = state.game_piece_prompt.clone();
                            st.analyzing_utility_mode = None;
                            st.prematch_note = None;
                        }
                    });
                    active_utility = Some(mode);
                    pending_sync_req =
                        sleep_or_wake(Duration::from_millis(250), wake.as_deref()).await;
                    continue;
                }
                (Some(_), Some(mode)) => {
                    let practice = is_practice_mode(&mode);
                    update_status(status.as_ref(), on_update.as_ref(), |st| {
                        if practice {
                            st.phase = "In Practice Match".into();
                            st.active_utility_mode = Some(mode.clone());
                            st.practice_match_active = true;
                            st.match_pending = true;
                            st.game_piece_prompt = None;
                        } else {
                            st.phase = format!("Running {mode}");
                            st.active_utility_mode = Some(mode.clone());
                            st.practice_match_active = false;
                            st.game_piece_prompt = state.game_piece_prompt.clone();
                        }
                    });
                    active_utility = Some(mode);
                    pending_sync_req =
                        sleep_or_wake(Duration::from_millis(250), wake.as_deref()).await;
                    continue;
                }
                (Some(prev), None) => {
                    if is_practice_mode(prev) {
                        println!("Practice Match '{prev}' ended — syncing Postmatch immediately");
                    } else {
                        println!("Utility Mode '{prev}' ended — syncing immediately");
                    }
                    ended_utility = Some(prev.clone());
                    active_utility = None;
                    immediate_sync = true;
                }
                (None, None) => {}
            }
        }

        if let Some(req_mode) = pending_sync_req.take() {
            if ended_utility.is_none() {
                ended_utility = req_mode;
            }
            active_utility = None;
            utility_unconfirmed = false;
            if let Some(mode) = &ended_utility {
                if is_practice_mode(mode) {
                    println!("Practice Match '{mode}' ended (live) — syncing Postmatch immediately");
                } else {
                    println!("Utility Mode '{mode}' ended (live) — syncing immediately");
                }
            }
            immediate_sync = true;
        }

        let ended_is_practice = ended_utility.as_deref().is_some_and(is_practice_mode);
        let ended_prematch = if ended_is_practice {
            None
        } else {
            ended_utility.clone()
        };

        // Skip coprocessors that recently timed out (and skip slow photon probes during an
        // immediate Prematch sync so the pit crew gets the verdict right away; Practice Matches
        // run full Postmatch checks including PhotonVision & hoots).
        live_cfg.photons.retain(|p| {
            !photon_backoff
                .get(&p.host)
                .is_some_and(|t| t.elapsed() < Duration::from_secs(PHOTON_BACKOFF_SECS))
                && ended_prematch.is_none()
        });

        if rio_up
            && !live_cfg.photons.is_empty()
            && clock_synced_at.map_or(true, |t| t.elapsed() >= CLOCK_RESYNC)
        {
            if let Err(err) = sync_photon_clocks(&cfg.robot, &live_cfg.photons).await {
                println!("PhotonVision clocks not set: {err}");
            }
            clock_synced_at = Some(tokio::time::Instant::now());
        }

        if !immediate_sync && last_sync.elapsed() < Duration::from_secs(IDLE_SECS) {
            update_status(status.as_ref(), on_update.as_ref(), |st| {
                st.phase = "Watching".into();
                st.active_utility_mode = None;
                st.practice_match_active = false;
                st.game_piece_prompt = None;
                st.analyzing_utility_mode = None;
            });
            pending_sync_req = sleep_or_wake(Duration::from_secs(2), wake.as_deref()).await;
            continue;
        }

        update_status(status.as_ref(), on_update.as_ref(), |st| {
            if ended_is_practice {
                st.phase = "Syncing Practice Match…".into();
                st.active_utility_mode = None;
                st.practice_match_active = false;
                st.game_piece_prompt = None;
                st.analyzing_utility_mode = None;
                st.match_pending = true;
                st.postmatch_note = None;
            } else {
                st.phase = if let Some(m) = &ended_prematch {
                    format!("Analyzing {m}…")
                } else {
                    "Syncing…".into()
                };
                st.active_utility_mode = None;
                st.practice_match_active = false;
                st.game_piece_prompt = None;
                st.analyzing_utility_mode = ended_prematch.clone();
            }
        });

        let report_before = report_key(status.as_ref());
        let prematch_fast = ended_prematch.is_some();
        let force_os_current = immediate_sync && !prematch_fast;
        let mut result = sync_once(
            &live_cfg,
            status.as_ref(),
            on_update.as_ref(),
            &mut done,
            force_os_current,
            prematch_fast,
        )
        .await;
        // If AdvantageKit on a real robot hadn't flushed its final sample yet when we ran at 0 ms,
        // give it one brief 200 ms retry before reporting no Prematch / no Practice Match.
        let mut got_prematch = status
            .as_ref()
            .and_then(|s| s.lock().ok().and_then(|st| st.last_report.clone()))
            .is_some_and(|(_, r)| r.kind == "prematch")
            && report_key(status.as_ref()) != report_before;
        if ended_prematch.is_some() && !got_prematch {
            tokio::time::sleep(Duration::from_millis(200)).await;
            result = sync_once(
                &live_cfg,
                status.as_ref(),
                on_update.as_ref(),
                &mut done,
                force_os_current,
                prematch_fast,
            )
            .await;
            got_prematch = status
                .as_ref()
                .and_then(|s| s.lock().ok().and_then(|st| st.last_report.clone()))
                .is_some_and(|(_, r)| r.kind == "prematch")
                && report_key(status.as_ref()) != report_before;
        }
        let mut got_practice_postmatch = ended_is_practice
            && report_key(status.as_ref()) != report_before
            && status
                .as_ref()
                .and_then(|s| s.lock().ok().and_then(|st| st.last_report.clone()))
                .is_some_and(|(_, r)| r.kind == "postmatch");
        if ended_is_practice && !got_practice_postmatch {
            tokio::time::sleep(Duration::from_millis(200)).await;
            result = sync_once(
                &live_cfg,
                status.as_ref(),
                on_update.as_ref(),
                &mut done,
                force_os_current,
                prematch_fast,
            )
            .await;
            got_practice_postmatch = report_key(status.as_ref()) != report_before
                && status
                    .as_ref()
                    .and_then(|s| s.lock().ok().and_then(|st| st.last_report.clone()))
                    .is_some_and(|(_, r)| r.kind == "postmatch");
        }
        if got_practice_postmatch {
            let _ = crate::background::take_sync_request();
        }
        // Only the app tracks Reports in LiveStatus; the CLI prints each Report itself.
        if let (Some(mode), Some(_)) = (&ended_prematch, status.as_ref()) {
            if got_prematch {
                // Consume any duplicate live sync-now written by the GUI for this same Utility Mode.
                let _ = crate::background::take_sync_request();
            }
            let note = if got_prematch {
                None
            } else {
                Some(format!(
                    "'{mode}' ended, but the synced robot logs have no Prematch for it. The robot code has to log the Utility Mode to {utility_field} for Penguin Quality to find it."
                ))
            };
            if let Some(n) = &note {
                println!("{n}");
            }
            update_status(status.as_ref(), on_update.as_ref(), |st| {
                st.prematch_note = note
            });
        }
        // The first Sync after a Match or Practice Match settles it: a Postmatch, or a note saying why not.
        if let Some(st) = status
            .as_ref()
            .and_then(|s| s.lock().ok())
            .filter(|st| st.match_pending)
        {
            drop(st);
            let got_postmatch = report_key(status.as_ref()) != report_before
                && status
                    .as_ref()
                    .and_then(|s| s.lock().ok().and_then(|st| st.last_report.clone()))
                    .is_some_and(|(_, r)| r.kind == "postmatch");
            if got_postmatch || result.is_ok() {
                let note = (!got_postmatch).then(|| {
                    if let Some(mode) = ended_utility.as_deref().filter(|_| ended_is_practice) {
                        format!(
                            "Practice Match '{mode}' ended, but the synced robot logs have no Practice Match in them yet. The robot code has to log the Utility Mode to {utility_field}."
                        )
                    } else {
                        "The Match ended, but the synced robot logs have no Match in them yet. Penguin Quality checks again on the next Sync.".to_string()
                    }
                });
                update_status(status.as_ref(), on_update.as_ref(), |st| {
                    st.match_pending = false;
                    st.practice_match_active = false;
                    st.postmatch_note = note;
                });
            }
        }
        match result {
            Ok(copied) if copied > 0 => {
                println!("idle — watching for new Log Files");
            }
            Ok(_) => {}
            Err(err) => {
                println!("sync failed: {err}");
                crate::diagnostics::record(
                    "sync_error",
                    serde_json::json!({ "error": err.to_string() }),
                );
            }
        }
        update_status(status.as_ref(), on_update.as_ref(), |st| {
            st.phase = "Watching".into();
            st.analyzing_utility_mode = None;
        });
        last_sync = tokio::time::Instant::now();
        report_cloud(
            push_cloud(&live_cfg, status.as_ref(), &mut done).await,
            &mut cloud_offline,
        );
        last_cloud = tokio::time::Instant::now();
        pending_sync_req = sleep_or_wake(Duration::from_secs(2), wake.as_deref()).await;
    }
}

/// Sleep up to `dur`, returning early if the GUI requests an immediate Sync or an update pauses Sync.
async fn sleep_or_wake(
    dur: Duration,
    wake: Option<&tokio::sync::Notify>,
) -> Option<Option<String>> {
    let deadline = tokio::time::Instant::now() + dur;
    loop {
        if let Some(req) = crate::background::take_sync_request() {
            return Some(req);
        }
        if crate::background::update_pending() {
            return None;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return None;
        }
        let step = (deadline - now).min(Duration::from_millis(WAKE_POLL_MS));
        if let Some(notify) = wake {
            tokio::select! {
                _ = notify.notified() => {}
                _ = tokio::time::sleep(step) => {}
            }
        } else {
            tokio::time::sleep(step).await;
        }
    }
}

fn report_key(status: Option<&Arc<Mutex<LiveStatus>>>) -> Option<u64> {
    let st = status?.lock().ok()?;
    st.last_report.as_ref()?;
    Some(st.report_seq)
}

async fn host_reachable(host: &str) -> bool {
    tokio::time::timeout(
        Duration::from_secs(CONNECT_TIMEOUT_SECS),
        tokio::net::TcpStream::connect((host, 22u16)),
    )
    .await
    .ok()
    .and_then(|r| r.ok())
    .is_some()
}

async fn nt4_reachable(host: &str) -> bool {
    let (host, port) = nt::split_host_port(host);
    tokio::time::timeout(
        Duration::from_millis(800),
        tokio::net::TcpStream::connect((host.as_str(), port)),
    )
    .await
    .ok()
    .and_then(|r| r.ok())
    .is_some()
}

fn record_listing(cfg: &SyncConfig, done: &mut Finished, source: &str, files: &[IncomingFile]) {
    if cfg.dry_run {
        return;
    }
    done.require_sizes(files.iter().filter_map(|f| {
        let dir = cfg.out.join(crate::timeline::pacific_day(f.start));
        needs_copy(&dir, &f.name, f.size).map(|_| (f.name.clone(), f.size))
    }));
    let previous_hoots: Vec<_> = files
        .iter()
        .filter(|f| f.kind == FileKind::Hoot && done.is_open(&f.name))
        .map(|f| f.name.clone())
        .collect();
    // Crash dumps are complete static snapshots, never open growing log streams.
    let listing: Vec<_> = files
        .iter()
        .filter(|f| f.kind != FileKind::CrashDump)
        .map(|f| (f.name.clone(), f.start))
        .collect();
    done.listed(source, &listing, std::time::Instant::now());
    for file in files.iter().filter(|f| f.kind == FileKind::Hoot) {
        if previous_hoots.contains(&file.name) || done.is_open(&file.name) {
            done.require_refresh(&file.name, file.size);
        }
    }
}

fn os_boot_dest(out: &Path, boot: &OsBootLog) -> PathBuf {
    out.join(crate::timeline::pacific_day(boot.start_secs))
        .join(&boot.name)
}

fn os_boot_needs_pull(
    dest: &Path,
    last_entry_secs: i64,
    is_current: bool,
    force_current: bool,
) -> bool {
    let Ok(meta) = dest.metadata() else {
        return true;
    };
    if !meta.is_file() || meta.len() == 0 {
        return true;
    }
    let local_mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    if !is_current {
        return local_mtime < last_entry_secs;
    }
    if force_current {
        local_mtime < last_entry_secs
    } else {
        last_entry_secs >= local_mtime.saturating_add(OS_CURRENT_REFRESH_SECS)
    }
}

fn record_os_boot_listing(
    cfg: &SyncConfig,
    done: &mut Finished,
    boots: &[OsBootLog],
    force_current: bool,
) {
    if cfg.dry_run || boots.is_empty() {
        return;
    }
    for boot in boots {
        let dest = os_boot_dest(&cfg.out, boot);
        let needs = os_boot_needs_pull(&dest, boot.last_entry_secs, boot.index == 0, force_current);
        if needs {
            if boot.index < 0 && done.is_open(&boot.name) {
                done.require_refresh(&boot.name, 1);
            } else {
                done.require_sizes(std::iter::once((boot.name.clone(), 1)));
            }
        }
    }
    let listing: Vec<_> = boots.iter().map(|b| (b.name.clone(), b.index)).collect();
    done.listed(finished::SYSTEMCORE_OS, &listing, std::time::Instant::now());
}

fn source_copy_dest(day_dir: &Path, file: &IncomingFile, done: &Finished) -> Option<PathBuf> {
    if done.must_refresh(&file.name) {
        let existing = std::iter::once(day_dir.to_path_buf())
            .chain(crate::timeline::neighbor_days(day_dir))
            .map(|d| d.join(&file.name))
            .find(|p| p.is_file());
        if let Some(path) = existing {
            // Never replace a known longer recording with a shorter snapshot.
            if path.metadata().is_ok_and(|m| m.len() > file.size) {
                return None;
            }
            return Some(path);
        }
        return Some(day_dir.join(&file.name));
    }
    needs_copy(day_dir, &file.name, file.size)
}

fn confirm_received(out: &Path, done: &mut Finished, days: &[DayPlan], os_boots: &[OsBootLog]) {
    let paths: HashMap<_, _> = days
        .iter()
        .flat_map(|d| {
            d.files
                .iter()
                .map(move |f| (f.name.as_str(), out.join(&d.day)))
        })
        .collect();
    let os_map: HashMap<_, _> = os_boots.iter().map(|b| (b.name.as_str(), b)).collect();
    done.received(|name, size| {
        if let Some(boot) = os_map.get(name) {
            let dest = os_boot_dest(out, boot);
            return !os_boot_needs_pull(&dest, boot.last_entry_secs, false, false);
        }
        paths
            .get(name)
            .is_some_and(|dir| needs_copy(dir, name, size).is_none())
    });
}

fn refresh_ds(cfg: &SyncConfig, done: &mut Finished) -> Result<()> {
    if cfg.dry_run || !cfg.ds.is_dir() {
        return Ok(());
    }
    let files = collect_local(&cfg.ds, LocalSourceKind::DriverStation)?;
    record_listing(cfg, done, finished::DS, &files);
    let days = group_days(&files);
    for day in &days {
        let dir = cfg.out.join(&day.day);
        for file in &day.files {
            if let FileSource::Local(src) = &file.source {
                if needs_copy(&dir, &file.name, file.size).is_some() {
                    fs::create_dir_all(&dir)?;
                    copy_local(src, &dir, &file.name, file.size)?;
                }
            }
        }
    }
    confirm_received(&cfg.out, done, &days, &[]);
    Ok(())
}

async fn sync_once(
    cfg: &SyncConfig,
    status: Option<&Arc<Mutex<LiveStatus>>>,
    on_update: Option<&Arc<dyn Fn() + Send + Sync>>,
    done: &mut Finished,
    force_os_current: bool,
    prematch_fast: bool,
) -> Result<usize> {
    if let Err(err) = rehome_store(&cfg.out) {
        println!("rehome skipped: {err}");
    }
    let mut incoming = Vec::new();
    let mut os_boots = Vec::new();
    let mut rio_ok = false;

    // 1. Robot / SystemCore (Log Files + OS journals + Crash dumps + Deploy Directory cache)
    let deploy_cache = settings::robot_deploy_cache_dir();
    if let Some(from) = &cfg.from {
        println!("reading robot Log Files from {}", from.display());
        match collect_local(from, LocalSourceKind::Robot) {
            Ok(files) => {
                rio_ok = true;
                record_listing(cfg, done, finished::RIO, &files);
                incoming.extend(files);
            }
            Err(err) => println!("rio ({}) unreadable ({err}) — Gap", from.display()),
        }
        // In local Simulation mode (`<robot-repo>/logs`), also cache `<robot-repo>/src/main/deploy`.
        if !cfg.dry_run {
            if let Some(local_deploy) = from
                .parent()
                .map(|p| p.join("src").join("main").join("deploy"))
            {
                if local_deploy.is_dir() {
                    if let Ok(n) = sync_robot_deploy_local(&local_deploy, &deploy_cache) {
                        if n > 0 {
                            println!(
                                "cached {n} robot deploy file(s) → {}",
                                deploy_cache.display()
                            );
                        }
                    }
                    archive_deploy_snapshot(&deploy_cache, &cfg.out);
                }
            }
        }
    } else {
        println!("connecting to rio ({}) …", cfg.robot);
        match collect_remote_robot(&cfg.robot, &cfg.robot_logs).await {
            Ok((files, boots)) => {
                rio_ok = true;
                done.robot_seen();
                record_listing(cfg, done, finished::RIO, &files);
                record_os_boot_listing(cfg, done, &boots, force_os_current);
                incoming.extend(files);
                os_boots = boots;
            }
            Err(err) => println!("rio ({}) did not answer ({err}) — Gap", cfg.robot),
        }
        if rio_ok && !cfg.dry_run {
            match sync_robot_deploy_remote(&cfg.robot, cfg.robot_deploy.as_deref(), &deploy_cache)
                .await
            {
                Ok(n) if n > 0 => {
                    println!(
                        "cached {n} robot deploy file(s) → {}",
                        deploy_cache.display()
                    );
                }
                Ok(_) => {}
                Err(err) => println!("robot deploy cache skipped ({err})"),
            }
            archive_deploy_snapshot(&deploy_cache, &cfg.out);
        }
    }

    // 2. Driver Station
    if cfg.ds.is_dir() {
        match collect_local(&cfg.ds, LocalSourceKind::DriverStation) {
            Ok(files) => {
                record_listing(cfg, done, finished::DS, &files);
                incoming.extend(files)
            }
            Err(err) => println!(
                "Driver Station ({}) unreadable ({err}) — Gap",
                cfg.ds.display()
            ),
        }
    } else {
        println!("Driver Station folder missing ({}) — Gap", cfg.ds.display());
    }

    // 3. PhotonVision (one or more coprocessors)
    if let Some(photon_from) = &cfg.photon_from {
        println!(
            "reading PhotonVision Log Files from {}",
            photon_from.display()
        );
        match collect_local(photon_from, LocalSourceKind::Photon) {
            Ok(files) => {
                record_listing(cfg, done, &finished::photon_source("local"), &files);
                incoming.extend(files)
            }
            Err(err) => println!(
                "PhotonVision ({}) unreadable ({err}) — Gap",
                photon_from.display()
            ),
        }
    } else if !cfg.photons.is_empty() {
        let multi = cfg.photons.len() > 1;
        for (idx, target) in cfg.photons.iter().enumerate() {
            println!("connecting to PhotonVision ({}) …", target.host);
            match collect_remote_photon(target, idx, multi).await {
                Ok(files) => {
                    done.robot_seen();
                    record_listing(cfg, done, &finished::photon_source(&target.host), &files);
                    incoming.extend(files)
                }
                Err(err) => println!(
                    "PhotonVision ({}) did not answer ({err}) — Gap",
                    target.host
                ),
            }
        }
    }

    if incoming.is_empty() && os_boots.is_empty() {
        println!("no Log Files found");
        return Ok(0);
    }

    let stamped = apply_mtimes(&cfg.out, &incoming)?;
    if stamped > 0 {
        println!("restored robot clock on {stamped} Log File(s)");
        if let Err(err) = rehome_store(&cfg.out) {
            println!("rehome skipped: {err}");
        }
    }

    let days = group_days(&incoming);
    let mut copied = 0usize;

    for day in &days {
        let dest = cfg.out.join(&day.day);
        if !cfg.dry_run {
            fs::create_dir_all(&dest)?;
        }
        for file in &day.files {
            match &file.source {
                FileSource::Local(src) => {
                    if let Some(target) = source_copy_dest(&dest, file, done) {
                        if cfg.dry_run {
                            println!("    {}", file.name);
                        } else {
                            fs::create_dir_all(target.parent().unwrap())?;
                            copy_whole(src, &target)?;
                            done.copied(&file.name, target.metadata()?.len());
                        }
                        copied += 1;
                    }
                }
                FileSource::RobotRemote(_)
                | FileSource::RobotCrashRemote(_)
                | FileSource::PhotonRemote { .. } => {
                    if let Some(_target) = source_copy_dest(&dest, file, done) {
                        if cfg.dry_run {
                            println!("    {}", file.name);
                            copied += 1;
                        }
                    }
                }
            }
        }
    }

    if cfg.dry_run {
        for boot in &os_boots {
            let dest = os_boot_dest(&cfg.out, boot);
            if os_boot_needs_pull(
                &dest,
                boot.last_entry_secs,
                boot.index == 0,
                force_os_current,
            ) {
                println!("    {}", boot.name);
                copied += 1;
            }
        }
    }

    if !cfg.dry_run {
        if rio_ok && cfg.from.is_none() {
            let deploy_for_prematch = settings::resolve_deploy_dir(cfg.cli_deploy.as_deref())
                .or_else(|| cfg.deploy.clone());
            let skip_heavy_for_prematch = prematch_fast
                && !report::load_deploy_or_builtin(deploy_for_prematch.as_deref())
                    .is_ok_and(|(r, _, _)| report::ruleset_prematch_needs_hoot(&r));
            match pull_robot_remote_files(
                &cfg.robot,
                &cfg.out,
                &days,
                if skip_heavy_for_prematch {
                    &[]
                } else {
                    &os_boots
                },
                force_os_current,
                skip_heavy_for_prematch,
                done,
            )
            .await
            {
                Ok(n) => copied += n,
                Err(err) => println!("rio download failed ({err}) — Gap"),
            }
        }
        if cfg.photon_from.is_none() && !cfg.photons.is_empty() {
            for (idx, target) in cfg.photons.iter().enumerate() {
                match pull_photon_remote_files(target, idx, &cfg.out, &days, done).await {
                    Ok(n) => copied += n,
                    Err(err) => println!(
                        "PhotonVision ({}) download failed ({err}) — Gap",
                        target.host
                    ),
                }
            }
        }
    }

    if !cfg.dry_run {
        confirm_received(&cfg.out, done, &days, &os_boots);
        // Resolve Deploy Directory AFTER caching from the robot so the very first Sync uses it.
        let active_deploy =
            settings::resolve_deploy_dir(cfg.cli_deploy.as_deref()).or_else(|| cfg.deploy.clone());
        let mut newest_report: Option<(PathBuf, SavedReport)> = None;
        // Rebuild each Day, moving robot logs into the Day their robot clock says; Days that
        // gained files get Reports too.
        let mut day_dirs: Vec<PathBuf> = days.iter().map(|d| cfg.out.join(&d.day)).collect();
        for boot in &os_boots {
            let dir = cfg.out.join(crate::timeline::pacific_day(boot.start_secs));
            if dir.is_dir() && !day_dirs.contains(&dir) {
                day_dirs.push(dir);
            }
        }
        let mut i = 0;
        while i < day_dirs.len() {
            match crate::timeline::settle_day(&day_dirs[i]) {
                Ok(more) => {
                    for d in more {
                        if !day_dirs.contains(&d) {
                            day_dirs.push(d);
                        }
                    }
                }
                Err(err) => println!("timeline {}: {err}", day_dirs[i].display()),
            }
            i += 1;
        }
        // Only hold back unclosed Utility Mode spans on live SFTP robot logs that are still
        // actively being written; local `--from` simulator drops complete static files.
        let open_wpilogs: HashSet<String> = if cfg.from.is_none() {
            incoming
                .iter()
                .filter(|f| f.kind == FileKind::RobotWpilog && done.is_open(&f.name))
                .map(|f| f.name.clone())
                .collect()
        } else {
            HashSet::new()
        };
        day_dirs.sort();
        let report_deploy = active_deploy.as_deref().filter(|d| d.is_dir());
        for day_dir in &day_dirs {
            match report::maybe_write_day_reports_with_open_or_builtin(
                day_dir,
                report_deploy,
                &open_wpilogs,
            ) {
                Ok(Some(saved)) => newest_report = Some((day_dir.clone(), saved)),
                Ok(None) => {}
                Err(err) => println!("report {}: {err}", day_dir.display()),
            }
        }
        if let Some((day_dir, saved)) = newest_report {
            let failed_rules: Vec<&str> = saved
                .failures
                .iter()
                .filter_map(|f| f.rule_id.as_deref())
                .collect();
            crate::diagnostics::record(
                "report_written",
                serde_json::json!({
                    "kind": saved.kind,
                    "verdict": saved.verdict,
                    "utility_mode": saved.utility_mode,
                    "match_number": saved.match_number,
                    "eval_ms": saved.eval_ms,
                    "failures": failed_rules,
                }),
            );
            update_status(status, on_update, |st| {
                st.last_report = Some((day_dir.clone(), saved.clone()));
                st.report_seq += 1;
                st.analyzing_utility_mode = None;
                st.prematch_note = None;
                st.phase = "Watching".into();
                if saved.kind == "postmatch" {
                    st.match_pending = false;
                    st.practice_match_active = false;
                    st.postmatch_note = None;
                }
            });
            if rio_ok {
                let robot = cfg.robot.clone();
                let payload = VerdictPayload::from_saved(&saved);
                let st_bg = status.cloned();
                let cb_bg = on_update.cloned();
                let publish = async move {
                    if nt4_reachable(&robot).await {
                        match nt::publish_verdict(&robot, &payload).await {
                            Ok(()) => {
                                let word = payload.verdict.to_ascii_uppercase();
                                println!("published {word} ({}) to {}", payload.kind, robot);
                                update_status(st_bg.as_ref(), cb_bg.as_ref(), |st| {
                                    st.last_led = Some(word);
                                });
                            }
                            Err(err) => {
                                println!("verdict publish skipped ({err})");
                                update_status(st_bg.as_ref(), cb_bg.as_ref(), |st| {
                                    st.last_led = Some("offline".into());
                                });
                            }
                        }
                    }
                };
                if cfg.once {
                    publish.await;
                } else {
                    // Don't block the Prematch UI / Sync loop on the 80 ms LED publish settle.
                    tokio::spawn(publish);
                }
            }
        }
    }

    if copied == 0 {
        println!(
            "up to date ({} Log File(s) already stored)",
            incoming.len() + os_boots.len()
        );
    } else {
        println!(
            "synced {copied} Log File(s) into {} Day(s) → {}",
            days.len().max(1),
            cfg.out.display()
        );
    }
    if cfg.once {
        match push_cloud(cfg, status, done).await {
            Ok(CloudPush::Copied(n)) => {
                if let Some(cloud) = &cfg.cloud {
                    println!("cloud synced {n} Log File(s) → {}", cloud.display());
                }
            }
            Ok(CloudPush::Unavailable) => {
                println!(
                    "cloud skipped — Drive folder missing (is Google Drive for desktop running?)"
                );
            }
            Ok(_) => {}
            Err(err) => println!("cloud sync failed: {err}"),
        }
    }
    Ok(copied)
}

/// Place every Log File on its Pacific-Time Day. DS files stay even with no robot log.
fn group_days(files: &[IncomingFile]) -> Vec<DayPlan> {
    use std::collections::BTreeMap;
    let mut days: BTreeMap<String, Vec<IncomingFile>> = BTreeMap::new();
    for file in files {
        days.entry(crate::timeline::pacific_day(file.start))
            .or_default()
            .push(file.clone());
    }
    days.into_iter()
        .map(|(day, files)| DayPlan { day, files })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LocalSourceKind {
    Robot,
    DriverStation,
    Photon,
}

fn collect_local(root: &Path, source_kind: LocalSourceKind) -> Result<Vec<IncomingFile>> {
    let mut out = Vec::new();
    visit_local(root, root, source_kind, &mut out)?;
    Ok(out)
}

fn visit_local(
    root: &Path,
    dir: &Path,
    source_kind: LocalSourceKind,
    out: &mut Vec<IncomingFile>,
) -> Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(err) => return Err(format!("reading {}: {err}", dir.display()).into()),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            visit_local(root, &path, source_kind, out)?;
            continue;
        }
        let raw_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        let (name, kind) = match source_kind {
            LocalSourceKind::Photon => {
                if !is_photon_log_file(&raw_name) {
                    continue;
                }
                (photon_dest_name(None, &raw_name, false), FileKind::Photon)
            }
            LocalSourceKind::DriverStation => {
                let Some(k) = classify_name(&raw_name, true) else {
                    continue;
                };
                (raw_name, k)
            }
            LocalSourceKind::Robot => {
                let Some(k) = classify_name(&raw_name, false) else {
                    continue;
                };
                (raw_name, k)
            }
        };
        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
        if size == 0 {
            continue;
        }
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let (start, stamped) = start_from_path(&path, root, mtime);
        out.push(IncomingFile {
            name,
            kind,
            start,
            stamped,
            size,
            source: FileSource::Local(path),
        });
    }
    Ok(())
}

fn is_photon_log_file(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".log") || lower.ends_with(".wpilog")
}

fn photon_dest_name(host_label: Option<&str>, remote_name: &str, multi: bool) -> String {
    let lower = remote_name.to_ascii_lowercase();
    let has_photon = lower.contains("photon");
    if let Some(label) = host_label {
        let clean: String = label
            .trim_end_matches(".local")
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect::<String>()
            .trim_matches('-')
            .to_string();
        if !clean.is_empty() && (multi || !has_photon) {
            let prefix = if clean.to_ascii_lowercase().contains("photon") {
                clean
            } else {
                format!("photon-{clean}")
            };
            return format!("{prefix}_{remote_name}");
        }
    }
    if has_photon {
        remote_name.to_string()
    } else {
        format!("photon_{remote_name}")
    }
}

fn classify_name(name: &str, force_ds: bool) -> Option<FileKind> {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".hoot") {
        return Some(FileKind::Hoot);
    }
    if lower.starts_with("systemcore-os_") && lower.ends_with(".log") {
        return Some(FileKind::SystemCoreOs);
    }
    if crate::timeline::is_crash_dump_name(&lower) {
        return Some(FileKind::CrashDump);
    }
    if lower.ends_with(".log") && lower.contains("photon") {
        return Some(FileKind::Photon);
    }
    if !lower.ends_with(".wpilog") {
        return None;
    }
    if force_ds || lower.contains("first_ds") {
        Some(FileKind::DriverStation)
    } else if lower.contains("photon") {
        Some(FileKind::Photon)
    } else {
        Some(FileKind::RobotWpilog)
    }
}

fn start_from_path(path: &Path, root: &Path, mtime: SystemTime) -> (i64, bool) {
    if let Some(stamp) = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(crate::timeline::parse_stamp)
    {
        return (stamp, true);
    }
    if let Some(parent) = path.parent() {
        if let Some(name) = parent.file_name().and_then(|n| n.to_str()) {
            if let Some(noon) = crate::timeline::day_noon(name) {
                return (noon, true);
            }
        }
        if let Some(grand) = parent.parent() {
            if let Some(name) = grand.file_name().and_then(|n| n.to_str()) {
                if let Some(noon) = crate::timeline::day_noon(name) {
                    return (noon, true);
                }
            }
        }
    }
    if let Ok(rel) = path.strip_prefix(root) {
        for part in rel.iter() {
            if let Some(stamp) = part.to_str().and_then(crate::timeline::parse_stamp) {
                return (stamp, true);
            }
        }
    }
    let start = mtime
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    (start, false)
}

/// Like `dest_for`, but a file already settled into the Day before or after (by its robot
/// clock) also counts as stored, so Sync doesn't pull it into its filename Day again.
fn needs_copy(day_dir: &Path, name: &str, size: u64) -> Option<PathBuf> {
    let settled = crate::timeline::neighbor_days(day_dir).iter().any(|d| {
        d.join(name)
            .metadata()
            .is_ok_and(|m| m.is_file() && m.len() >= size)
    });
    if settled {
        return None;
    }
    dest_for(day_dir, name, size)
}

fn dest_for(dir: &Path, name: &str, size: u64) -> Option<PathBuf> {
    let dest = dir.join(name);
    if dest.is_file()
        && dest
            .metadata()
            .map(|m| m.len() == size || (classify_name(name, false).is_some() && m.len() > size))
            .unwrap_or(false)
    {
        return None;
    }
    Some(dest)
}

#[derive(Debug, PartialEq, Eq)]
enum CloudPush {
    Disabled,
    Unavailable,
    UpToDate,
    Copied(usize),
}

/// Tests pretend the laptop is on the robot radio with no internet.
#[cfg(test)]
static FORCE_OFFLINE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

async fn internet_up() -> bool {
    #[cfg(test)]
    if FORCE_OFFLINE.load(std::sync::atomic::Ordering::SeqCst) {
        return false;
    }
    for host in ["1.1.1.1", "8.8.8.8"] {
        let ok = tokio::time::timeout(
            Duration::from_secs(2),
            tokio::net::TcpStream::connect((host, 443u16)),
        )
        .await
        .ok()
        .and_then(|r| r.ok())
        .is_some();
        if ok {
            return true;
        }
    }
    false
}

fn cloud_root_ready(cloud: &Path) -> bool {
    if cloud.is_dir() {
        return true;
    }
    cloud
        .parent()
        .is_some_and(|parent| parent.is_dir() && fs::create_dir_all(cloud).is_ok())
}

async fn push_cloud(
    cfg: &SyncConfig,
    status: Option<&Arc<Mutex<LiveStatus>>>,
    done: &mut Finished,
) -> Result<CloudPush> {
    let saved_settings = settings::load();
    let use_gdrive_api = !cfg.cli_cloud
        && cloud_env().is_none()
        && !saved_settings.cloud_off
        && crate::gdrive::is_signed_in();
    if use_gdrive_api {
        return push_cloud_gdrive(cfg, &saved_settings, status, done).await;
    }

    let set = |state: CloudState, f: &dyn Fn(&mut CloudStatus)| {
        update_status(status, None, |st| {
            st.cloud.state = state;
            st.cloud.folder = cfg.cloud.clone();
            st.cloud.google_account = None;
            f(&mut st.cloud);
        });
    };
    let Some(cloud) = &cfg.cloud else {
        set(CloudState::Off, &|c| c.error = None);
        return Ok(CloudPush::Disabled);
    };
    let open = |name: &str| done.is_open(name);
    let dirty = |name: &str| done.cloud_dirty(name);
    // Only the app shows what's waiting; skip the extra walk for the CLI.
    let days = if status.is_some() {
        mirror_backlog(&cfg.out, cloud, &open, &dirty)
    } else {
        Vec::new()
    };
    let waiting: usize = days.iter().map(|d| d.waiting).sum();
    if !cloud_root_ready(cloud) {
        set(CloudState::DriveMissing, &|c| {
            c.days = days.clone();
            c.error = None;
        });
        return Ok(CloudPush::Unavailable);
    }
    // No internet check before copying: the Cloud folder is a Google Drive for desktop folder,
    // which keeps what is copied into it and uploads it once the laptop is online again. At the
    // shop the laptop is on the robot radio with no internet, and copying anyway is what gets
    // the Log Files to Drive without anyone pressing a button later.
    if waiting > 0 {
        set(CloudState::BackingUp, &|c| c.days = days.clone());
    }
    match mirror_store(&cfg.out, cloud, cfg.dry_run, &open, &dirty) {
        Ok(copied) => {
            let now = SystemTime::now();
            let state = if internet_up().await {
                CloudState::UpToDate
            } else {
                CloudState::Offline
            };
            set(state, &|c| {
                c.days = days
                    .iter()
                    .map(|d| CloudDay {
                        waiting: 0,
                        ..d.clone()
                    })
                    .collect();
                c.last_ok = Some(now);
                if copied > 0 {
                    c.last_copied = Some((copied, now));
                }
                c.error = None;
            });
            if !cfg.dry_run {
                done.cloud_received();
            }
            Ok(if copied == 0 {
                CloudPush::UpToDate
            } else {
                CloudPush::Copied(copied)
            })
        }
        Err(err) => {
            let msg = err.to_string();
            set(CloudState::Failed, &|c| {
                c.days = mirror_backlog(&cfg.out, cloud, &open, &dirty);
                c.error = Some(msg.clone());
            });
            Err(err)
        }
    }
}

async fn push_cloud_gdrive(
    cfg: &SyncConfig,
    saved: &settings::Settings,
    status: Option<&Arc<Mutex<LiveStatus>>>,
    done: &mut Finished,
) -> Result<CloudPush> {
    let email = crate::gdrive::signed_in_email();
    let target_path = saved
        .google_drive_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(crate::gdrive::DEFAULT_DRIVE_PATH)
        .to_string();
    let folder_id_override = saved.google_drive_folder_id.clone();

    let set = |state: CloudState, f: &dyn Fn(&mut CloudStatus)| {
        update_status(status, None, |st| {
            st.cloud.state = state;
            st.cloud.folder = Some(PathBuf::from(&target_path));
            st.cloud.google_account = email.clone();
            f(&mut st.cloud);
        });
    };

    let open_names: HashSet<String> = {
        let mut s = HashSet::new();
        if let Ok(days) = fs::read_dir(&cfg.out) {
            for d in days.flatten().filter(|e| e.path().is_dir()) {
                if let Ok(files) = fs::read_dir(d.path()) {
                    for f in files.flatten() {
                        let name = f.file_name().to_string_lossy().into_owned();
                        if done.is_open(&name) {
                            s.insert(name);
                        }
                    }
                }
            }
        }
        s
    };
    let dirty_names: HashSet<String> = {
        let mut s = HashSet::new();
        if let Ok(days) = fs::read_dir(&cfg.out) {
            for d in days.flatten().filter(|e| e.path().is_dir()) {
                if let Ok(files) = fs::read_dir(d.path()) {
                    for f in files.flatten() {
                        let name = f.file_name().to_string_lossy().into_owned();
                        if done.cloud_dirty(&name) {
                            s.insert(name);
                        }
                    }
                }
            }
        }
        s
    };

    let open_fn = |name: &str| open_names.contains(name);
    let dirty_fn = |name: &str| dirty_names.contains(name);
    let mirror_fn = |name: &str| should_mirror(name);

    if !internet_up().await {
        let days = crate::gdrive::offline_backlog(&cfg.out, &open_fn, &dirty_fn, &mirror_fn);
        set(CloudState::Offline, &|c| {
            c.days = days.clone();
            c.error = None;
        });
        return Ok(CloudPush::UpToDate);
    }

    let out = cfg.out.clone();
    let dry_run = cfg.dry_run;
    let status_bg = status.cloned();
    let target_bg = target_path.clone();
    let email_bg = email.clone();

    let res = tokio::task::spawn_blocking(move || {
        let open_cb = |name: &str| open_names.contains(name);
        let dirty_cb = |name: &str| dirty_names.contains(name);
        let mirror_cb = |name: &str| should_mirror(name);
        let mut on_backing_up = |days: Vec<CloudDay>| {
            update_status(status_bg.as_ref(), None, |st| {
                st.cloud.state = CloudState::BackingUp;
                st.cloud.folder = Some(PathBuf::from(&target_bg));
                st.cloud.google_account = email_bg.clone();
                st.cloud.days = days;
                st.cloud.error = None;
            });
        };
        crate::gdrive::sync_library(
            &out,
            &target_bg,
            folder_id_override.as_deref(),
            dry_run,
            &open_cb,
            &dirty_cb,
            &mirror_cb,
            &mut on_backing_up,
        )
    })
    .await
    .map_err(|e| format!("gdrive task panicked: {e}"))?;

    match res {
        Ok((copied, days)) => {
            let now = SystemTime::now();
            set(CloudState::UpToDate, &|c| {
                c.days = days.clone();
                c.last_ok = Some(now);
                if copied > 0 {
                    c.last_copied = Some((copied, now));
                }
                c.error = None;
            });
            if !cfg.dry_run {
                done.cloud_received();
            }
            Ok(if copied == 0 {
                CloudPush::UpToDate
            } else {
                CloudPush::Copied(copied)
            })
        }
        Err(crate::gdrive::SyncError::Offline(_)) => {
            let days = crate::gdrive::offline_backlog(
                &cfg.out,
                &|n| done.is_open(n),
                &|n| done.cloud_dirty(n),
                &should_mirror,
            );
            set(CloudState::Offline, &|c| {
                c.days = days.clone();
                c.error = None;
            });
            Ok(CloudPush::UpToDate)
        }
        Err(err) => {
            let msg = err.to_string();
            let days = crate::gdrive::offline_backlog(
                &cfg.out,
                &|n| done.is_open(n),
                &|n| done.cloud_dirty(n),
                &should_mirror,
            );
            set(CloudState::Failed, &|c| {
                c.days = days.clone();
                c.error = Some(msg.clone());
            });
            Err(Box::new(err))
        }
    }
}

/// Per Day: files the backup would copy, how many of them the Drive folder lacks, and how many
/// more wait because they're still being written.
fn cloud_needs_copy(dir: &Path, name: &str, size: u64, dirty: bool) -> bool {
    dest_for(dir, name, size).is_some()
        || (dirty && dir.join(name).metadata().is_ok_and(|m| m.len() == size))
}

fn mirror_backlog(
    from: &Path,
    to: &Path,
    open: &dyn Fn(&str) -> bool,
    dirty: &dyn Fn(&str) -> bool,
) -> Vec<CloudDay> {
    let mut days = Vec::new();
    let Ok(entries) = fs::read_dir(from) else {
        return days;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let day = entry.file_name().to_string_lossy().into_owned();
        let mut count = CloudDay {
            day,
            files: 0,
            waiting: 0,
            open: 0,
        };
        backlog_walk(from, &path, to, open, dirty, &mut count);
        if count.files > 0 {
            days.push(count);
        }
    }
    days.sort_by(|a, b| b.day.cmp(&a.day));
    days
}

fn backlog_walk(
    root: &Path,
    dir: &Path,
    to: &Path,
    open: &dyn Fn(&str) -> bool,
    dirty: &dyn Fn(&str) -> bool,
    count: &mut CloudDay,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            backlog_walk(root, &path, to, open, dirty, count);
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let size = path.metadata().map(|m| m.len()).unwrap_or(0);
        if size == 0 || !should_mirror(&name) {
            continue;
        }
        count.files += 1;
        if open(&name) {
            count.open += 1;
            continue;
        }
        let rel = path.strip_prefix(root).unwrap_or(&path);
        let dest_dir = rel.parent().map(|p| to.join(p)).unwrap_or(to.to_path_buf());
        if cloud_needs_copy(&dest_dir, &name, size, dirty(&name)) {
            count.waiting += 1;
        }
    }
}

fn report_cloud(result: Result<CloudPush>, missing: &mut bool) {
    match result {
        Ok(CloudPush::Copied(n)) => {
            *missing = false;
            println!("cloud: copied {n} file(s) into the Drive folder");
        }
        Ok(CloudPush::Unavailable) => {
            if !*missing {
                println!(
                    "cloud skipped — Drive folder missing (is Google Drive for desktop running?)"
                );
                *missing = true;
            }
        }
        Ok(_) => *missing = false,
        Err(err) => println!("cloud sync failed: {err}"),
    }
}

/// Copy every finished Log File (and Timeline / Report) the Drive folder lacks or has shorter.
/// Files `open` says are still being written wait.
fn mirror_store(
    from: &Path,
    to: &Path,
    dry_run: bool,
    open: &dyn Fn(&str) -> bool,
    dirty: &dyn Fn(&str) -> bool,
) -> Result<usize> {
    if !from.is_dir() {
        return Ok(0);
    }
    mirror_walk(from, from, to, dry_run, open, dirty)
}

fn mirror_walk(
    root: &Path,
    dir: &Path,
    to: &Path,
    dry_run: bool,
    open: &dyn Fn(&str) -> bool,
    dirty: &dyn Fn(&str) -> bool,
) -> Result<usize> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return Ok(0),
    };
    let mut copied = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            copied += mirror_walk(root, &path, to, dry_run, open, dirty)?;
            continue;
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        if !should_mirror(&name) || open(&name) {
            continue;
        }
        let size = path.metadata().map(|m| m.len()).unwrap_or(0);
        if size == 0 {
            continue;
        }
        let rel = path.strip_prefix(root).unwrap_or(&path);
        let dest_dir = match rel.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => to.join(parent),
            _ => to.to_path_buf(),
        };
        let baselines_updated = name == crate::baseline::BASELINES_FILE
            && src_newer_or_diff_size(&path, &dest_dir.join(&name));
        if !baselines_updated && !cloud_needs_copy(&dest_dir, &name, size, dirty(&name)) {
            continue;
        }
        let dest = dest_dir.join(&name);
        let rel_s = rel.display();
        if dest.exists() {
            println!("    cloud replace {rel_s}");
        } else {
            println!("    cloud {rel_s}");
        }
        if !dry_run {
            fs::create_dir_all(&dest_dir)
                .map_err(|e| format!("creating {}: {e}", dest_dir.display()))?;
            copy_whole(&path, &dest)
                .map_err(|e| format!("cloud copy {} → {}: {e}", path.display(), dest.display()))?;
        }
        copied += 1;
    }
    Ok(copied)
}

/// Copy `src` to `dest` through a temporary name and one rename, so `dest` only ever holds a
/// whole copy: a Sync stopped mid-copy (closed, updated, laptop asleep) leaves a `.pqpart`
/// file, never a half-written Log File under its real name for Drive to upload.
fn copy_whole(src: &Path, dest: &Path) -> std::io::Result<()> {
    let mut tmp_name = dest.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(".pqpart");
    let tmp = dest.with_file_name(tmp_name);
    let result = (|| {
        let expected = src.metadata()?.len();
        let copied = fs::copy(src, &tmp)?;
        if copied < expected {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "short local copy",
            ));
        }
        if let Ok(mtime) = src.metadata().and_then(|m| m.modified()) {
            let _ = fs::OpenOptions::new()
                .write(true)
                .open(&tmp)
                .and_then(|f| f.set_modified(mtime));
        }
        fs::rename(&tmp, dest)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn src_newer_or_diff_size(src: &Path, dest: &Path) -> bool {
    let Ok(sm) = src.metadata() else {
        return false;
    };
    let Ok(dm) = dest.metadata() else {
        return true;
    };
    if sm.len() != dm.len() {
        return true;
    }
    match (sm.modified(), dm.modified()) {
        (Ok(st), Ok(dt)) => st > dt,
        _ => false,
    }
}

fn should_mirror(name: &str) -> bool {
    classify_name(name, false).is_some()
        || name == crate::timeline::TIMELINE_FILE
        || name == crate::baseline::BASELINES_FILE
        || crate::deploy::is_archived_deploy_file(name)
        || ((name.starts_with("prematch")
            || name.starts_with("postmatch")
            || name.starts_with("checklist-"))
            && name.ends_with(".json"))
}

fn copy_local(src: &Path, dest_dir: &Path, name: &str, size: u64) -> Result<()> {
    let Some(dest) = dest_for(dest_dir, name, size) else {
        return Ok(());
    };
    if dest.exists() {
        println!("    replace {name}");
    } else {
        println!("    {name}");
    }
    copy_whole(src, &dest)
        .map_err(|e| format!("copying {} → {}: {e}", src.display(), dest.display()))?;
    Ok(())
}

fn rehome_store(out: &Path) -> Result<usize> {
    if !out.is_dir() {
        return Ok(0);
    }
    drop_empty_logs(out)?;
    let mut moved = flatten_time_subdirs(out)?;
    moved += rehome_nested_sidecars(out)?;
    let files = collect_local(out, LocalSourceKind::Robot)?;
    if !files.is_empty() {
        for day in group_days(&files) {
            let dest = out.join(&day.day);
            fs::create_dir_all(&dest)?;
            for file in &day.files {
                if let FileSource::Local(src) = &file.source {
                    moved += relocate(src, &dest, &file.name)?;
                }
            }
            let _ = crate::timeline::rebuild(&dest);
        }
    }
    remove_empty_dirs(out)?;
    if moved > 0 {
        println!("rehomed {moved} Log File(s) into Day folders");
    }
    Ok(moved)
}

fn flatten_time_subdirs(out: &Path) -> Result<usize> {
    let Ok(days) = fs::read_dir(out) else {
        return Ok(0);
    };
    let mut moved = 0usize;
    for day in days.flatten() {
        let day_dir = day.path();
        if !day_dir.is_dir() {
            continue;
        }
        let Some(day_name) = day_dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !crate::timeline::is_day_name(day_name) {
            continue;
        }
        let Ok(children) = fs::read_dir(&day_dir) else {
            continue;
        };
        for child in children.flatten() {
            let nested = child.path();
            if !nested.is_dir() {
                continue;
            }
            let Ok(files) = fs::read_dir(&nested) else {
                continue;
            };
            for file in files.flatten() {
                let src = file.path();
                if !src.is_file() {
                    continue;
                }
                let name = src
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_string();
                if classify_name(&name, false).is_none() {
                    continue;
                }
                moved += relocate(&src, &day_dir, &name)?;
            }
        }
    }
    Ok(moved)
}

fn rehome_nested_sidecars(out: &Path) -> Result<usize> {
    let Ok(days) = fs::read_dir(out) else {
        return Ok(0);
    };
    let mut moved = 0usize;
    for day in days.flatten() {
        let day_dir = day.path();
        if !day_dir.is_dir() {
            continue;
        }
        let Some(day_name) = day_dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !crate::timeline::is_day_name(day_name) {
            continue;
        }
        let Ok(children) = fs::read_dir(&day_dir) else {
            continue;
        };
        for child in children.flatten() {
            let nested = child.path();
            if !nested.is_dir() {
                continue;
            }
            let time = nested
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("session");
            let Ok(files) = fs::read_dir(&nested) else {
                continue;
            };
            for file in files.flatten() {
                let src = file.path();
                if !src.is_file() {
                    continue;
                }
                let fname = src.file_name().and_then(|n| n.to_str()).unwrap_or("");
                let dest_name = if fname == "postmatch.json" {
                    format!("postmatch-{time}.json")
                } else if fname == "prematch.json" {
                    format!("prematch-{time}.json")
                } else if should_mirror(fname) && classify_name(fname, false).is_none() {
                    fname.to_string()
                } else {
                    continue;
                };
                moved += relocate(&src, &day_dir, &dest_name)?;
            }
        }
    }
    Ok(moved)
}

fn relocate(src: &Path, dest_dir: &Path, name: &str) -> Result<usize> {
    let dest = dest_dir.join(name);
    if src == dest {
        return Ok(0);
    }
    if dest.exists() {
        fs::remove_file(&dest).map_err(|e| format!("replacing {}: {e}", dest.display()))?;
    }
    fs::rename(src, &dest)
        .map_err(|e| format!("moving {} → {}: {e}", src.display(), dest.display()))?;
    Ok(1)
}

fn drop_empty_logs(root: &Path) -> Result<()> {
    let entries = match fs::read_dir(root) {
        Ok(e) => e,
        Err(_) => return Ok(()),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            drop_empty_logs(&path)?;
            continue;
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let empty = path.metadata().map(|m| m.len() == 0).unwrap_or(false);
        if empty && classify_name(name, false).is_some() {
            let _ = fs::remove_file(&path);
        }
    }
    Ok(())
}

fn remove_empty_dirs(root: &Path) -> Result<()> {
    let entries = match fs::read_dir(root) {
        Ok(e) => e,
        Err(_) => return Ok(()),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            remove_empty_dirs(&path)?;
            if fs::read_dir(&path).map(|i| i.count()).unwrap_or(1) == 0 {
                let _ = fs::remove_dir(&path);
            }
        }
    }
    Ok(())
}

struct AcceptAll;

impl client::Handler for AcceptAll {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        _key: &russh::keys::ssh_key::PublicKey,
    ) -> std::result::Result<bool, Self::Error> {
        Ok(true)
    }
}

async fn connect_sftp(
    host: &str,
    creds: &[(String, String)],
) -> Result<(Handle<AcceptAll>, SftpSession)> {
    let handle = connect_ssh(host, creds).await?;
    let channel = handle
        .channel_open_session()
        .await
        .map_err(|e| format!("ssh channel: {e}"))?;
    channel
        .request_subsystem(true, "sftp")
        .await
        .map_err(|e| format!("sftp subsystem: {e}"))?;
    let sftp = SftpSession::new(channel.into_stream())
        .await
        .map_err(|e| format!("sftp session: {e}"))?;
    Ok((handle, sftp))
}

/// Log in with the first of `creds` that works.
async fn connect_ssh(host: &str, creds: &[(String, String)]) -> Result<Handle<AcceptAll>> {
    let mut last_err: Option<String> = None;
    for (user, pass) in creds {
        let config = client::Config::default();
        let addr = (host, 22u16);
        let stream = tokio::time::timeout(
            Duration::from_secs(CONNECT_TIMEOUT_SECS),
            tokio::net::TcpStream::connect(addr),
        )
        .await
        .map_err(|_| format!("timed out connecting to {host}:22"))?
        .map_err(|e| format!("connecting to {host}:22: {e}"))?;
        let mut handle = client::connect_stream(std::sync::Arc::new(config), stream, AcceptAll)
            .await
            .map_err(|e| format!("ssh to {host}: {e}"))?;
        let ok = handle
            .authenticate_password(user, pass)
            .await
            .map_err(|e| format!("auth: {e}"))?;
        if !ok.success() {
            last_err = Some(format!("password auth failed for {user}@{host}"));
            continue;
        }
        return Ok(handle);
    }
    Err(last_err
        .unwrap_or_else(|| format!("no credentials for {host}"))
        .into())
}

/// Run `cmd` over SSH; its stdout bytes, or an error if it exits non-zero.
async fn ssh_exec_bytes(
    handle: &Handle<AcceptAll>,
    cmd: &str,
    timeout_secs: u64,
) -> Result<Vec<u8>> {
    let mut channel = handle
        .channel_open_session()
        .await
        .map_err(|e| format!("ssh channel: {e}"))?;
    channel
        .exec(true, cmd)
        .await
        .map_err(|e| format!("ssh exec: {e}"))?;
    let mut out = Vec::new();
    let mut status = None;
    let read = async {
        while let Some(msg) = channel.wait().await {
            match msg {
                russh::ChannelMsg::Data { data } => out.extend_from_slice(&data),
                russh::ChannelMsg::ExitStatus { exit_status } => status = Some(exit_status),
                _ => {}
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(timeout_secs), read)
        .await
        .map_err(|_| format!("`{cmd}` timed out"))?;
    match status {
        Some(0) | None => Ok(out),
        Some(code) => Err(format!("`{cmd}` exited {code}").into()),
    }
}

/// Run `cmd` over SSH; its stdout, or an error if it exits non-zero.
async fn ssh_exec(handle: &Handle<AcceptAll>, cmd: &str) -> Result<String> {
    let out = ssh_exec_bytes(handle, cmd, CONNECT_TIMEOUT_SECS).await?;
    Ok(String::from_utf8_lossy(&out).trim().to_string())
}

/// Robot clocks before this are unset (2025-01-01 UTC).
const SANE_CLOCK_UNIX: f64 = 1_735_689_600.0;
/// Coprocessor clocks closer than this to SystemCore are left alone.
const CLOCK_TOLERANCE_S: f64 = 2.0;
/// How often to re-check coprocessor clocks while connected.
const CLOCK_RESYNC: Duration = Duration::from_secs(10 * 60);

/// Set each PhotonVision coprocessor's clock to SystemCore's. Coprocessors have no clock
/// battery and no time server on the robot network, so they boot at whatever time they last
/// saved (2024 on ours) and their Log Files land in the wrong Day. SystemCore gets the real
/// time from the Driver Station, and its clock is what the robot logs use.
async fn sync_photon_clocks(robot: &str, photons: &[PhotonTarget]) -> Result<()> {
    let user = env_or("PENGUIN_QUALITY_ROBOT_USER", ROBOT_USER);
    let pass = env_or("PENGUIN_QUALITY_ROBOT_PASSWORD", ROBOT_PASS);
    let rio = connect_ssh(robot, &[(user, pass)]).await?;
    let read_at = tokio::time::Instant::now();
    let rio_now = parse_date_output(&ssh_exec(&rio, "date +%s.%N").await?)
        .ok_or("SystemCore clock: unreadable `date` output")?;
    if rio_now < SANE_CLOCK_UNIX {
        return Err("SystemCore's clock isn't set yet (connect the Driver Station)".into());
    }
    for target in photons {
        let result: Result<Option<f64>> = async {
            let pv = connect_ssh(&target.host, &target.creds()).await?;
            let pv_now = parse_date_output(&ssh_exec(&pv, "date +%s.%N").await?)
                .ok_or("unreadable `date` output")?;
            let truth = rio_now + read_at.elapsed().as_secs_f64();
            let off = pv_now - truth;
            if off.abs() < CLOCK_TOLERANCE_S {
                return Ok(None);
            }
            let truth = rio_now + read_at.elapsed().as_secs_f64();
            // Also save it, so the next boot starts from here instead of the old time.
            ssh_exec(
                &pv,
                &format!(
                    "sudo -n date -u -s @{truth:.3} >/dev/null && \
                     (sudo -n touch /var/lib/systemd/timesync/clock 2>/dev/null; true)"
                ),
            )
            .await?;
            Ok(Some(off))
        }
        .await;
        match result {
            Ok(None) => {}
            Ok(Some(off)) => println!(
                "set PhotonVision ({}) clock from SystemCore (was {})",
                target.host,
                describe_offset(off)
            ),
            Err(err) => println!("PhotonVision ({}) clock not set: {err}", target.host),
        }
    }
    Ok(())
}

/// Unix time from `date +%s.%N`. BusyBox `date` (SystemCore) has no `%N` and prints
/// `1796510686.%N`; then it's whole seconds, taken as the middle of that second.
fn parse_date_output(out: &str) -> Option<f64> {
    let out = out.trim();
    if let Ok(t) = out.parse::<f64>() {
        return Some(t);
    }
    let secs = out.split('.').next()?.parse::<u64>().ok()?;
    Some(secs as f64 + 0.5)
}

/// "3 days 4 h behind", "12 s ahead".
fn describe_offset(off_s: f64) -> String {
    let dir = if off_s < 0.0 { "behind" } else { "ahead" };
    let s = off_s.abs().round() as u64;
    let text = if s >= 86_400 {
        format!("{} days {} h", s / 86_400, s % 86_400 / 3600)
    } else if s >= 3600 {
        format!("{} h {} min", s / 3600, s % 3600 / 60)
    } else if s >= 60 {
        format!("{} min", s / 60)
    } else {
        format!("{s} s")
    };
    format!("{text} {dir}")
}

async fn connect_robot(host: &str) -> Result<(Handle<AcceptAll>, SftpSession)> {
    // Listing, deploy cache, and downloads use separate sessions. FMS can attach
    // between them. This gate also covers one-shot CLI runs.
    match nt::read_robot_state(host, report::UTILITY_MODE_FIELD)
        .await
        .fms
    {
        FmsState::Clear => {}
        FmsState::Attached => return Err("FMS attached, robot SFTP paused".into()),
        FmsState::Unknown => return Err("FMS state unknown, robot SFTP paused".into()),
    }
    let user = env_or("PENGUIN_QUALITY_ROBOT_USER", ROBOT_USER);
    let pass = env_or("PENGUIN_QUALITY_ROBOT_PASSWORD", ROBOT_PASS);
    connect_sftp(host, &[(user, pass)]).await
}

async fn connect_photon(target: &PhotonTarget) -> Result<(Handle<AcceptAll>, SftpSession)> {
    let creds = target.creds();
    connect_sftp(&target.host, &creds).await
}

async fn collect_remote_robot(
    host: &str,
    remote_dir: &str,
) -> Result<(Vec<IncomingFile>, Vec<OsBootLog>)> {
    let (handle, sftp) = connect_robot(host).await?;
    let mut out = Vec::new();
    list_remote_robot(&sftp, remote_dir, remote_dir, &mut out).await?;
    let before_crash = out.len();
    collect_remote_crash_dumps(&sftp, &mut out).await;
    let crash_count = out.len() - before_crash;
    let os_boots = list_remote_os_boots(&handle).await;
    println!(
        "found {} robot Log Files ({} crash dump(s), {} OS boot log(s)) on {host}",
        out.len(),
        crash_count,
        os_boots.len()
    );
    Ok((out, os_boots))
}

fn parse_journal_boots(json: &str) -> Vec<OsBootLog> {
    let Ok(rows) = serde_json::from_str::<Vec<JournalBootJson>>(json) else {
        return Vec::new();
    };
    let mut boots = Vec::new();
    for row in rows {
        if row.boot_id.is_empty() || !row.boot_id.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let first_s = row.first_entry.div_euclid(1_000_000);
        let last_s = row.last_entry.div_euclid(1_000_000);
        // SystemCore boots with the image build date until DS/NTP sets the clock; if the clock
        // jumped forward by more than a week during the boot, anchor to `last_s`.
        let start_secs = if (first_s < SANE_CLOCK_UNIX as i64
            || last_s.saturating_sub(first_s) > 7 * 86_400)
            && last_s > 0
        {
            last_s
        } else {
            first_s
        };
        if start_secs <= 0 {
            continue;
        }
        let boot8 = &row.boot_id[..row.boot_id.len().min(8)];
        let name = format!(
            "systemcore-os_{}_{}.log",
            crate::timeline::stamp_label(start_secs),
            boot8
        );
        boots.push(OsBootLog {
            index: row.index,
            boot_id: row.boot_id,
            start_secs,
            last_entry_secs: last_s.max(start_secs),
            name,
        });
    }
    boots
}

async fn list_remote_os_boots(handle: &Handle<AcceptAll>) -> Vec<OsBootLog> {
    let Ok(bytes) = ssh_exec_bytes(
        handle,
        "journalctl --list-boots --output=json",
        SSH_LIST_TIMEOUT_SECS,
    )
    .await
    else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&bytes);
    parse_journal_boots(&text)
}

fn is_raw_crash_file_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("hs_err_pid")
        || lower.starts_with("replay_pid")
        || lower == "core"
        || lower.starts_with("core.")
        || lower.ends_with(".mdmp")
        || lower.ends_with(".dmp")
}

fn crash_dest_name(prefix: &str, raw_name: &str, mtime_secs: i64) -> String {
    let safe_raw: String = raw_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let lower = safe_raw.to_ascii_lowercase();
    let with_ext = if safe_raw.contains('.') {
        safe_raw
    } else {
        format!("{safe_raw}.log")
    };
    if lower.starts_with("crash_") && crate::timeline::parse_stamp(&lower).is_some() {
        return with_ext;
    }
    let stamp = crate::timeline::stamp_label(mtime_secs);
    format!("crash_{stamp}_{prefix}{with_ext}")
}

async fn collect_remote_crash_dumps(sftp: &SftpSession, out: &mut Vec<IncomingFile>) {
    let fallback_now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    // (remote dir, filename prefix, include all files vs crash-named only)
    let dirs: &[(&str, &str, bool)] = &[
        (ROBOT_HOME, "", false),
        (ROBOT_PSTORE_DIR, "", true),
        (ROBOT_COREDUMP_DIR, "", true),
        (ROBOT_PERIWATCHDOG_DIR, "periwatchdog-", true),
    ];
    for &(dir, prefix, include_all) in dirs {
        let Ok(entries) = sftp.read_dir(dir).await else {
            continue;
        };
        for entry in entries {
            let raw_name = entry.file_name();
            if raw_name == "." || raw_name == ".." || entry.file_type().is_dir() {
                continue;
            }
            if !include_all && !is_raw_crash_file_name(&raw_name) {
                continue;
            }
            let attrs = entry.metadata();
            let size = attrs.size.unwrap_or(0);
            if size == 0 {
                continue;
            }
            let mtime = attrs
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .filter(|&t| t > 0)
                .unwrap_or(fallback_now);
            let path = format!("{dir}/{raw_name}");
            let name = crash_dest_name(prefix, &raw_name, mtime);
            out.push(IncomingFile {
                name,
                kind: FileKind::CrashDump,
                start: mtime,
                stamped: true,
                size,
                source: FileSource::RobotCrashRemote(path),
            });
        }
    }
}

fn is_deploy_yaml(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".yaml")
        || lower.ends_with(".yml")
        || lower == crate::versions::VERSIONS_MANIFEST_FILE
}

async fn cache_robot_os_info(sftp: &SftpSession, cache_dir: &Path) {
    let mut info = crate::versions::RobotInfoCache::default();
    if let Ok(bytes) = sftp.read("/etc/natinst/share/ni-rt.ini").await {
        let text = String::from_utf8_lossy(&bytes);
        info.os_image = crate::versions::parse_ni_rt_image_version(&text);
    }
    if info.os_image.is_none() {
        if let Ok(bytes) = sftp.read("/etc/os-release").await {
            let text = String::from_utf8_lossy(&bytes);
            info.os_image = crate::versions::parse_os_release_version(&text);
        }
    }
    if info.os_image.is_some() {
        if fs::create_dir_all(cache_dir).is_ok() {
            if let Ok(json) = serde_json::to_string_pretty(&info) {
                let _ = fs::write(
                    cache_dir.join(crate::versions::ROBOT_INFO_CACHE_FILE),
                    json,
                );
            }
        }
    }
}

fn is_deploy_artifact(name: &str) -> bool {
    is_deploy_yaml(name) || crate::deploy::is_deploy_snapshot_file(name)
}

fn archive_deploy_snapshot(deploy_cache: &Path, library: &Path) {
    match crate::deploy::archive_from_deploy_dir(deploy_cache, library) {
        Ok(Some(archived)) => {
            println!(
                "archived deploy {} → {}",
                archived.info.display_label(),
                archived.meta_path.display()
            );
            let _ = crate::timeline::rebuild(&archived.day_dir);
        }
        Ok(None) => {}
        Err(err) => println!("deploy diff archive skipped ({err})"),
    }
}

async fn sync_robot_deploy_remote(
    host: &str,
    custom_dir: Option<&str>,
    cache_dir: &Path,
) -> Result<usize> {
    let (_handle, sftp) = connect_robot(host).await?;
    cache_robot_os_info(&sftp, cache_dir).await;
    let candidates: Vec<&str> = match custom_dir {
        Some(d) => vec![d],
        None => ROBOT_DEPLOY_DIRS.to_vec(),
    };
    let mut found_dir: Option<&str> = None;
    let mut entries = Vec::new();
    for dir in candidates {
        if let Ok(list) = sftp.read_dir(dir).await {
            found_dir = Some(dir);
            entries = list.collect();
            break;
        }
    }
    let Some(remote_dir) = found_dir else {
        return Err("no /home/systemcore/deploy or /home/lvuser/deploy on robot".into());
    };

    let mut remote_files: Vec<(String, String, u64, i64)> = Vec::new();
    for entry in entries {
        if entry.file_type().is_dir() {
            continue;
        }
        let name = entry.file_name();
        if !is_deploy_artifact(&name) {
            continue;
        }
        let attrs = entry.metadata();
        let size = attrs.size.unwrap_or(0);
        if size == 0 {
            continue;
        }
        let mtime = attrs
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let remote_path = if remote_dir.ends_with('/') {
            format!("{remote_dir}{name}")
        } else {
            format!("{remote_dir}/{name}")
        };
        remote_files.push((name, remote_path, size, mtime));
    }
    if remote_files.is_empty() {
        return Ok(0);
    }

    fs::create_dir_all(cache_dir)?;
    let mut updated = 0usize;
    let mut seen_names = std::collections::HashSet::new();
    for (name, remote_path, size, mtime) in remote_files {
        seen_names.insert(name.clone());
        let dest = cache_dir.join(&name);
        if deploy_file_unchanged(&dest, size, mtime) {
            continue;
        }
        download_file(&sftp, &remote_path, &dest, size, mtime).await?;
        updated += 1;
    }
    prune_stale_deploy_artifacts(cache_dir, &seen_names);
    Ok(updated)
}

fn sync_robot_deploy_local(src_deploy: &Path, cache_dir: &Path) -> Result<usize> {
    let entries = fs::read_dir(src_deploy)?;
    let mut local_files = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !is_deploy_artifact(name) {
            continue;
        }
        let Ok(meta) = path.metadata() else {
            continue;
        };
        let size = meta.len();
        if size == 0 {
            continue;
        }
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        local_files.push((name.to_string(), path, size, mtime));
    }
    if local_files.is_empty() {
        return Ok(0);
    }
    fs::create_dir_all(cache_dir)?;
    let mut updated = 0usize;
    let mut seen_names = std::collections::HashSet::new();
    for (name, src, size, mtime) in local_files {
        seen_names.insert(name.clone());
        let dest = cache_dir.join(&name);
        if deploy_file_unchanged(&dest, size, mtime) {
            continue;
        }
        let tmp = dest.with_extension("part");
        fs::copy(&src, &tmp)?;
        if dest.exists() {
            let _ = fs::remove_file(&dest);
        }
        fs::rename(&tmp, &dest)?;
        set_mtime(&dest, mtime);
        updated += 1;
    }
    prune_stale_deploy_artifacts(cache_dir, &seen_names);
    Ok(updated)
}

fn deploy_file_unchanged(dest: &Path, size: u64, mtime: i64) -> bool {
    let Ok(meta) = dest.metadata() else {
        return false;
    };
    if meta.len() != size {
        return false;
    }
    if mtime <= 0 {
        return true;
    }
    let cur = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    cur == mtime
}

fn prune_stale_deploy_artifacts(cache_dir: &Path, keep: &std::collections::HashSet<String>) {
    let Ok(entries) = fs::read_dir(cache_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if is_deploy_artifact(name) && !keep.contains(name) {
            let _ = fs::remove_file(path);
        }
    }
}

async fn collect_remote_photon(
    target: &PhotonTarget,
    target_idx: usize,
    multi: bool,
) -> Result<Vec<IncomingFile>> {
    let (_handle, sftp) = connect_photon(target).await?;
    let mut out = Vec::new();
    let label = target.label.as_deref().or(Some(target.host.as_str()));
    list_remote_photon(
        &sftp,
        &target.logs,
        &target.logs,
        target_idx,
        label,
        multi,
        &mut out,
    )
    .await?;
    println!(
        "found {} PhotonVision Log File(s) on {}",
        out.len(),
        target.host
    );
    Ok(out)
}

async fn list_remote_robot(
    sftp: &SftpSession,
    root: &str,
    dir: &str,
    out: &mut Vec<IncomingFile>,
) -> Result<()> {
    let entries = sftp
        .read_dir(dir)
        .await
        .map_err(|e| format!("listing {dir}: {e}"))?;
    for entry in entries {
        let name = entry.file_name();
        if name == "." || name == ".." {
            continue;
        }
        let path = if dir.ends_with('/') {
            format!("{dir}{name}")
        } else {
            format!("{dir}/{name}")
        };
        if entry.file_type().is_dir() {
            Box::pin(list_remote_robot(sftp, root, &path, out)).await?;
            continue;
        }
        let Some(kind) = classify_name(&name, false) else {
            continue;
        };
        let attrs = entry.metadata();
        let size = attrs.size.unwrap_or(0);
        if size == 0 {
            continue;
        }
        let mtime = attrs.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let (start, stamped) = start_from_remote(&path, root, &name, mtime);
        out.push(IncomingFile {
            name,
            kind,
            start,
            stamped,
            size,
            source: FileSource::RobotRemote(path),
        });
    }
    Ok(())
}

async fn list_remote_photon(
    sftp: &SftpSession,
    root: &str,
    dir: &str,
    target_idx: usize,
    host_label: Option<&str>,
    multi: bool,
    out: &mut Vec<IncomingFile>,
) -> Result<()> {
    let entries = sftp
        .read_dir(dir)
        .await
        .map_err(|e| format!("listing {dir}: {e}"))?;
    for entry in entries {
        let raw_name = entry.file_name();
        if raw_name == "." || raw_name == ".." {
            continue;
        }
        let path = if dir.ends_with('/') {
            format!("{dir}{raw_name}")
        } else {
            format!("{dir}/{raw_name}")
        };
        if entry.file_type().is_dir() {
            Box::pin(list_remote_photon(
                sftp, root, &path, target_idx, host_label, multi, out,
            ))
            .await?;
            continue;
        }
        if !is_photon_log_file(&raw_name) {
            continue;
        }
        let attrs = entry.metadata();
        let size = attrs.size.unwrap_or(0);
        if size == 0 {
            continue;
        }
        let mtime = attrs.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let (start, stamped) = start_from_remote(&path, root, &raw_name, mtime);
        let dest_name = photon_dest_name(host_label, &raw_name, multi);
        out.push(IncomingFile {
            name: dest_name,
            kind: FileKind::Photon,
            start,
            stamped,
            size,
            source: FileSource::PhotonRemote { target_idx, path },
        });
    }
    Ok(())
}

fn start_from_remote(path: &str, root: &str, name: &str, mtime: SystemTime) -> (i64, bool) {
    if let Some(stamp) = crate::timeline::parse_stamp(name) {
        return (stamp, true);
    }
    let rel = path.strip_prefix(root).unwrap_or(path);
    for part in rel.split('/') {
        if let Some(stamp) = crate::timeline::parse_stamp(part) {
            return (stamp, true);
        }
    }
    let start = mtime
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    (start, false)
}

async fn pull_robot_remote_files(
    host: &str,
    out: &Path,
    days: &[DayPlan],
    os_boots: &[OsBootLog],
    force_os_current: bool,
    wpilog_only: bool,
    done: &mut Finished,
) -> Result<usize> {
    let needed: Vec<(String, PathBuf, u64, i64, bool)> = days
        .iter()
        .flat_map(|d| {
            d.files.iter().filter_map(|f| {
                if wpilog_only && f.kind != FileKind::RobotWpilog {
                    return None;
                }
                match &f.source {
                    FileSource::RobotRemote(remote) => source_copy_dest(&out.join(&d.day), f, done)
                        .map(|dest| (remote.clone(), dest, f.size, f.start, false)),
                    FileSource::RobotCrashRemote(remote) => {
                        source_copy_dest(&out.join(&d.day), f, done)
                            .map(|dest| (remote.clone(), dest, f.size, f.start, true))
                    }
                    _ => None,
                }
            })
        })
        .collect();
    let needed_boots: Vec<(&OsBootLog, PathBuf)> = os_boots
        .iter()
        .filter_map(|b| {
            let dest = os_boot_dest(out, b);
            os_boot_needs_pull(&dest, b.last_entry_secs, b.index == 0, force_os_current)
                .then_some((b, dest))
        })
        .collect();
    if needed.is_empty() && needed_boots.is_empty() {
        return Ok(0);
    }
    println!(
        "downloading {} file(s) from {host} …",
        needed.len() + needed_boots.len()
    );
    let (handle, sftp) = connect_robot(host).await?;
    let mut copied = 0usize;
    for (remote, dest, size, start, allow_sudo) in needed {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        let label = dest.file_name().unwrap().to_string_lossy();
        if dest.exists() {
            println!("    replace {label} ← {remote}");
        } else {
            println!("    {label} ← {remote}");
        }
        let res = match download_file(&sftp, &remote, &dest, size, start).await {
            Ok(()) => Ok(()),
            Err(_) if allow_sudo => download_file_sudo(&handle, &remote, &dest, size, start).await,
            Err(e) => Err(e),
        };
        match res {
            Ok(()) => {
                if let Some(name) = dest.file_name().and_then(|n| n.to_str()) {
                    done.copied(name, dest.metadata()?.len());
                }
                copied += 1;
            }
            Err(err) if allow_sudo => {
                println!("    crash dump skipped ({remote}): {err}");
            }
            Err(err) => return Err(err),
        }
    }
    for (boot, dest) in needed_boots {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        if dest.exists() {
            println!("    replace {} ← journalctl -b {}", boot.name, boot.boot_id);
        } else {
            println!("    {} ← journalctl -b {}", boot.name, boot.boot_id);
        }
        match download_os_boot(&handle, boot, &dest).await {
            Ok(written) => {
                done.copied(&boot.name, written);
                copied += 1;
            }
            Err(err) => {
                println!("    OS log skipped ({}): {err}", boot.name);
            }
        }
    }
    Ok(copied)
}

fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn part_path(dest: &Path) -> PathBuf {
    let mut name = dest.file_name().unwrap_or_default().to_os_string();
    name.push(".part");
    dest.with_file_name(name)
}

async fn download_file_sudo(
    handle: &Handle<AcceptAll>,
    remote: &str,
    dest: &Path,
    size: u64,
    mtime: i64,
) -> Result<()> {
    let cmd = format!("sudo -n cat -- {}", shell_single_quote(remote));
    let bytes = ssh_exec_bytes(handle, &cmd, SSH_STREAM_TIMEOUT_SECS).await?;
    if (bytes.len() as u64) < size {
        return Err(format!(
            "short sudo download of {remote}: {} of {size} bytes",
            bytes.len()
        )
        .into());
    }
    let tmp = part_path(dest);
    let write_res = fs::write(&tmp, &bytes).and_then(|()| fs::rename(&tmp, dest));
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_res.map_err(|e| format!("writing {}: {e}", dest.display()))?;
    set_mtime(dest, mtime);
    Ok(())
}

async fn download_os_boot(
    handle: &Handle<AcceptAll>,
    boot: &OsBootLog,
    dest: &Path,
) -> Result<u64> {
    if boot.boot_id.is_empty() || !boot.boot_id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("invalid boot id".into());
    }
    let cmd = format!(
        "journalctl -b {} --no-pager -o short-iso | gzip -1",
        boot.boot_id
    );
    let gz = ssh_exec_bytes(handle, &cmd, SSH_STREAM_TIMEOUT_SECS).await?;
    let tmp = part_path(dest);
    let written = (|| -> std::io::Result<u64> {
        let mut decoder = flate2::read::GzDecoder::new(gz.as_slice());
        let mut out = fs::File::create(&tmp)?;
        let n = std::io::copy(&mut decoder, &mut out)?;
        out.sync_data()?;
        drop(out);
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "empty OS journal",
            ));
        }
        fs::rename(&tmp, dest)?;
        Ok(n)
    })();
    match written {
        Ok(n) => {
            set_mtime(dest, boot.last_entry_secs);
            Ok(n)
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(format!("writing {}: {e}", dest.display()).into())
        }
    }
}

async fn pull_photon_remote_files(
    target: &PhotonTarget,
    target_idx: usize,
    out: &Path,
    days: &[DayPlan],
    done: &mut Finished,
) -> Result<usize> {
    let needed: Vec<(String, PathBuf, u64, i64)> = days
        .iter()
        .flat_map(|d| {
            d.files.iter().filter_map(|f| match &f.source {
                FileSource::PhotonRemote {
                    target_idx: idx,
                    path: remote,
                } if *idx == target_idx => source_copy_dest(&out.join(&d.day), f, done)
                    .map(|dest| (remote.clone(), dest, f.size, f.start)),
                _ => None,
            })
        })
        .collect();
    if needed.is_empty() {
        return Ok(0);
    }
    println!(
        "downloading {} PhotonVision file(s) from {} …",
        needed.len(),
        target.host
    );
    let (_handle, sftp) = connect_photon(target).await?;
    pull_needed(&sftp, needed, done).await
}

async fn pull_needed(
    sftp: &SftpSession,
    needed: Vec<(String, PathBuf, u64, i64)>,
    done: &mut Finished,
) -> Result<usize> {
    let mut copied = 0usize;
    for (remote, dest, size, start) in needed {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        if dest.exists() {
            println!(
                "    replace {} ← {remote}",
                dest.file_name().unwrap().to_string_lossy()
            );
        } else {
            println!(
                "    {} ← {remote}",
                dest.file_name().unwrap().to_string_lossy()
            );
        }
        download_file(sftp, &remote, &dest, size, start).await?;
        if let Some(name) = dest.file_name().and_then(|n| n.to_str()) {
            done.copied(name, dest.metadata()?.len());
        }
        copied += 1;
    }
    Ok(copied)
}

async fn download_file(
    sftp: &SftpSession,
    remote: &str,
    dest: &Path,
    size: u64,
    mtime: i64,
) -> Result<()> {
    // `.wpilog` files are strictly append-only. When we already have a prefix on disk whose
    // header and trailing bytes match the remote file, stream only the newly appended tail
    // instead of re-downloading tens of MB over SFTP on every cycle.
    if dest
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("wpilog"))
    {
        if let Ok(true) = try_append_wpilog(sftp, remote, dest, size, mtime).await {
            return Ok(());
        }
    }
    let mut src = sftp
        .open(remote)
        .await
        .map_err(|e| format!("opening {remote}: {e}"))?;
    let tmp = dest.with_extension("part");
    let mut file = tokio::fs::File::create(&tmp)
        .await
        .map_err(|e| format!("creating {}: {e}", tmp.display()))?;
    let copied = tokio::io::copy(&mut src, &mut file)
        .await
        .map_err(|e| format!("downloading {remote}: {e}"))?;
    file.flush().await?;
    drop(file);
    if copied < size {
        let _ = fs::remove_file(&tmp);
        return Err(format!("short download of {remote}: {copied} of {size} bytes").into());
    }
    fs::rename(&tmp, dest).map_err(|e| format!("renaming {}: {e}", tmp.display()))?;
    set_mtime(dest, mtime);
    Ok(())
}

/// Fast incremental tail-append for growing `.wpilog` files. Returns `Ok(true)` if the tail
/// was verified and appended, or `Ok(false)` to fall back to a full download.
async fn try_append_wpilog(
    sftp: &SftpSession,
    remote: &str,
    dest: &Path,
    size: u64,
    mtime: i64,
) -> Result<bool> {
    use std::io::{Read, Seek, SeekFrom};
    const CHECK_TAIL: usize = 32;
    let Ok(meta) = fs::metadata(dest) else {
        return Ok(false);
    };
    let existing = meta.len();
    if existing < CHECK_TAIL as u64 || existing >= size {
        return Ok(false);
    }
    let mut local = fs::File::open(dest)?;
    let mut magic = [0u8; 6];
    if local.read_exact(&mut magic).is_err() || &magic != b"WPILOG" {
        return Ok(false);
    }
    let mut local_tail = [0u8; CHECK_TAIL];
    local.seek(SeekFrom::Start(existing - CHECK_TAIL as u64))?;
    local.read_exact(&mut local_tail)?;
    drop(local);

    let mut src = sftp.open(remote).await?;
    src.seek(SeekFrom::Start(existing - CHECK_TAIL as u64))
        .await?;
    let mut remote_tail = [0u8; CHECK_TAIL];
    if src.read_exact(&mut remote_tail).await.is_err() || remote_tail != local_tail {
        return Ok(false);
    }

    let mut file = tokio::fs::OpenOptions::new()
        .append(true)
        .open(dest)
        .await?;
    let added = tokio::io::copy(&mut src, &mut file).await?;
    file.flush().await?;
    drop(file);
    if existing + added < size {
        return Ok(false);
    }
    set_mtime(dest, mtime);
    Ok(true)
}

fn set_mtime(path: &Path, unix: i64) {
    if unix <= 0 {
        return;
    }
    let time = UNIX_EPOCH + Duration::from_secs(unix as u64);
    let _ = fs::OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|f| f.set_modified(time));
}

fn apply_mtimes(out: &Path, files: &[IncomingFile]) -> Result<usize> {
    if !out.is_dir() {
        return Ok(0);
    }
    let mut by_name = HashMap::new();
    for file in files {
        if file.kind != FileKind::SystemCoreOs {
            by_name.insert(file.name.clone(), file.start);
        }
    }
    Ok(apply_mtimes_walk(out, &by_name))
}

fn apply_mtimes_walk(dir: &Path, by_name: &HashMap<String, i64>) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut n = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            n += apply_mtimes_walk(&path, by_name);
            continue;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let Some(&unix) = by_name.get(name) else {
            continue;
        };
        let current = path
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64);
        if current != Some(unix) {
            set_mtime(&path, unix);
            n += 1;
        }
    }
    n
}

#[cfg(test)]
mod tests {

    #[test]
    fn parses_gnu_and_busybox_date_output() {
        assert_eq!(
            parse_date_output(
                "1796510686.250000000
"
            ),
            Some(1796510686.25)
        );
        assert_eq!(parse_date_output("1796510686.%N"), Some(1796510686.5));
        assert_eq!(parse_date_output("garbage"), None);
    }

    #[test]
    fn describe_offset_reads_like_a_person_would_say_it() {
        assert_eq!(describe_offset(-3.4), "3 s behind");
        assert_eq!(
            describe_offset(-((773 * 86_400 + 5 * 3600) as f64)),
            "773 days 5 h behind"
        );
        assert_eq!(describe_offset(7200.0 + 120.0), "2 h 2 min ahead");
    }
    use super::*;

    fn file(name: &str, kind: FileKind, start: i64) -> IncomingFile {
        IncomingFile {
            name: name.into(),
            kind,
            start,
            stamped: true,
            size: 1,
            source: FileSource::Local(PathBuf::from(name)),
        }
    }

    #[test]
    fn same_pacific_day_keeps_all_files() {
        let t = crate::timeline::ymd_hms_to_unix(2026, 11, 5, 15, 23, 1, false).unwrap();
        let files = vec![
            file("akit_2026-11-05_15-23-01.wpilog", FileKind::RobotWpilog, t),
            file("rio.hoot", FileKind::Hoot, t + 10),
            file("canivore.hoot", FileKind::Hoot, t + 12),
            file("FIRST_DS.wpilog", FileKind::DriverStation, t + 20 * 60),
        ];
        let days = group_days(&files);
        assert_eq!(days.len(), 1);
        assert_eq!(days[0].day, "2026-11-05");
        assert_eq!(days[0].files.len(), 4);
    }

    #[test]
    fn later_day_is_its_own_folder() {
        let a = crate::timeline::ymd_hms_to_unix(2026, 11, 5, 15, 23, 1, false).unwrap();
        let b = crate::timeline::ymd_hms_to_unix(2026, 11, 6, 9, 0, 0, false).unwrap();
        let files = vec![
            file("akit_a.wpilog", FileKind::RobotWpilog, a),
            file("akit_b.wpilog", FileKind::RobotWpilog, b),
        ];
        let days = group_days(&files);
        assert_eq!(days.len(), 2);
        assert_eq!(days[0].day, "2026-11-05");
        assert_eq!(days[1].day, "2026-11-06");
    }

    #[test]
    fn rehome_flattens_session_subfolders() {
        let root = std::env::temp_dir().join("pq-rehome-days");
        let _ = fs::remove_dir_all(&root);
        let nested = root.join("2026-11-05").join("16-08-09");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("akit.wpilog"), b"robot").unwrap();
        fs::write(nested.join("FIRST_DS_20261106_000809.wpilog"), b"ds").unwrap();
        fs::write(nested.join("postmatch.json"), b"{}").unwrap();
        assert!(rehome_store(&root).unwrap() >= 2);
        let day = root.join("2026-11-05");
        assert!(day.join("akit.wpilog").is_file());
        assert!(day.join("FIRST_DS_20261106_000809.wpilog").is_file());
        assert!(!nested.exists() || fs::read_dir(&nested).map(|i| i.count()).unwrap_or(0) == 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn dest_for_replaces_when_size_changes() {
        let dir = std::env::temp_dir().join("pq-dest-for");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("log.wpilog");
        fs::write(&path, b"abc").unwrap();
        let dest = dest_for(&dir, "log.wpilog", 10).unwrap();
        assert_eq!(dest, path);
        assert!(dest_for(&dir, "log.wpilog", 3).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mirror_store_copies_missing_and_replaces_grown() {
        let root = std::env::temp_dir().join("pq-mirror");
        let from = root.join("from");
        let to = root.join("to");
        let _ = fs::remove_dir_all(&root);
        let session = from.join("2026-11-05").join("16-08-09");
        fs::create_dir_all(&session).unwrap();
        fs::write(session.join("akit.wpilog"), b"abc").unwrap();
        fs::write(session.join("notes.txt"), b"skip").unwrap();
        assert_eq!(
            mirror_store(&from, &to, false, &never_open, &never_open).unwrap(),
            1
        );
        let dest = to.join("2026-11-05").join("16-08-09").join("akit.wpilog");
        assert_eq!(fs::read(&dest).unwrap(), b"abc");
        assert!(!to
            .join("2026-11-05")
            .join("16-08-09")
            .join("notes.txt")
            .exists());
        assert_eq!(
            mirror_store(&from, &to, false, &never_open, &never_open).unwrap(),
            0
        );
        fs::write(session.join("akit.wpilog"), b"abcdef").unwrap();
        assert_eq!(
            mirror_store(&from, &to, false, &never_open, &never_open).unwrap(),
            1
        );
        assert_eq!(fs::read(&dest).unwrap(), b"abcdef");
        fs::write(session.join("akit.wpilog"), b"abc").unwrap();
        assert_eq!(
            mirror_store(&from, &to, false, &never_open, &never_open).unwrap(),
            0
        );
        assert_eq!(fs::read(&dest).unwrap(), b"abcdef");
        let _ = fs::remove_dir_all(&root);
    }

    fn never_open(_: &str) -> bool {
        false
    }

    fn cloud_cfg(out: PathBuf, cloud: PathBuf) -> SyncConfig {
        let mut cfg = parse_args(&["--no-photon".into(), "--once".into()]).unwrap();
        cfg.out = out;
        cfg.cloud = Some(cloud);
        cfg.cli_cloud = true;
        cfg
    }

    /// At the shop the laptop is on the robot radio: no internet, but Drive for desktop takes
    /// the copy and uploads it later, so Sync still copies.
    #[test]
    fn cloud_copies_into_drive_folder_with_no_internet() {
        let root = std::env::temp_dir().join("pq-cloud-offline");
        let _ = fs::remove_dir_all(&root);
        let out = root.join("library");
        let cloud = root.join("drive").join("RobotLogs");
        fs::create_dir_all(out.join("2026-11-05")).unwrap();

        fs::write(
            out.join("2026-11-05")
                .join("akit_2026-11-05_09-00-00.wpilog"),
            b"done",
        )
        .unwrap();
        fs::write(
            out.join("2026-11-05")
                .join("akit_2026-11-05_10-00-00.wpilog"),
            b"growing",
        )
        .unwrap();
        FORCE_OFFLINE.store(true, std::sync::atomic::Ordering::SeqCst);

        let cfg = cloud_cfg(out, cloud.clone());
        let mut done = Finished::gone(std::time::Instant::now());
        done.robot_seen();
        done.listed(
            finished::RIO,
            &[
                ("akit_2026-11-05_09-00-00.wpilog".into(), 1),
                ("akit_2026-11-05_10-00-00.wpilog".into(), 2),
            ],
            std::time::Instant::now(),
        );
        let status = Arc::new(Mutex::new(LiveStatus::default()));
        let rt = tokio::runtime::Runtime::new().unwrap();
        assert_eq!(
            rt.block_on(push_cloud(&cfg, Some(&status), &mut done))
                .unwrap(),
            CloudPush::Unavailable
        );
        assert_eq!(status.lock().unwrap().cloud.waiting(), 1);
        fs::create_dir_all(root.join("drive")).unwrap();
        let pushed = rt
            .block_on(push_cloud(&cfg, Some(&status), &mut done))
            .unwrap();
        FORCE_OFFLINE.store(false, std::sync::atomic::Ordering::SeqCst);

        assert_eq!(pushed, CloudPush::Copied(1));
        assert_eq!(
            fs::read(
                cloud
                    .join("2026-11-05")
                    .join("akit_2026-11-05_09-00-00.wpilog")
            )
            .unwrap(),
            b"done"
        );
        // The newest file is still being written: it waits.
        assert!(!cloud
            .join("2026-11-05")
            .join("akit_2026-11-05_10-00-00.wpilog")
            .exists());
        let st = status.lock().unwrap();
        assert_eq!(st.cloud.state, CloudState::Offline);
        assert_eq!(st.cloud.open(), 1);
        let _ = fs::remove_dir_all(&root);
    }

    /// The last Log File of the day goes to the Cloud once the robot is gone, and a file that
    /// grows after an earlier copy replaces the Cloud copy with the longer one.
    #[test]
    fn open_log_file_goes_to_cloud_once_finished() {
        let root = std::env::temp_dir().join("pq-cloud-finished");
        let _ = fs::remove_dir_all(&root);
        let from = root.join("from");
        let to = root.join("to");
        let day = from.join("2026-11-05");
        fs::create_dir_all(&day).unwrap();
        fs::write(day.join("akit.wpilog"), b"abc").unwrap();
        let t0 = std::time::Instant::now();
        let mut done = Finished::gone(t0);
        done.robot_seen();
        done.listed(finished::RIO, &[("akit.wpilog".into(), 1)], t0);
        let open = |n: &str| done.is_open(n);
        assert_eq!(
            mirror_store(&from, &to, false, &open, &never_open).unwrap(),
            0
        );

        fs::write(day.join("akit.wpilog"), b"abcdef").unwrap();
        done.robot_missing(t0);
        done.robot_missing(t0 + finished::GONE_AFTER);
        let open = |n: &str| done.is_open(n);
        assert_eq!(
            mirror_store(&from, &to, false, &open, &never_open).unwrap(),
            1
        );
        assert_eq!(
            fs::read(to.join("2026-11-05").join("akit.wpilog")).unwrap(),
            b"abcdef"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn hoot_final_copy_refreshes_same_size_bytes_and_survives_retry() {
        let root = std::env::temp_dir().join("pq-hoot-final-refresh");
        let _ = fs::remove_dir_all(&root);
        let library = root.join("library");
        let cloud = root.join("cloud");
        let day = crate::timeline::pacific_day(1_793_900_000);
        let dir = library.join(&day);
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(cloud.join(&day)).unwrap();
        let name = "can1_2026-11-05_09-00-00.hoot";
        fs::write(dir.join(name), b"oldhead").unwrap();
        fs::write(cloud.join(&day).join(name), b"oldhead").unwrap();
        let source = root.join("source.hoot");
        fs::write(&source, b"newhead").unwrap();
        let cfg = cloud_cfg(library.clone(), cloud.clone());
        let mut f = file(name, FileKind::Hoot, 1_793_900_000);
        f.size = 7;
        let state = root.join("open.json");
        let t = std::time::Instant::now();
        let mut done = Finished::load(&state, t);
        done.robot_seen();
        record_listing(&cfg, &mut done, finished::RIO, &[f.clone()]);
        let mut done = Finished::load(&state, t);
        // Equal length alone cannot confirm that the final header was fetched.
        confirm_received(&library, &mut done, &group_days(&[f.clone()]), &[]);
        done.robot_missing(t + finished::GONE_AFTER);
        assert!(done.is_open(name));
        let target = source_copy_dest(&dir, &f, &done).unwrap();
        copy_whole(&source, &target).unwrap();
        done.copied(name, 7);
        assert!(!done.is_open(name));
        let mut done = Finished::load(&state, t);
        assert!(done.cloud_dirty(name));
        assert_eq!(
            mirror_store(&library, &cloud, false, &|n| done.is_open(n), &|n| done
                .cloud_dirty(n))
            .unwrap(),
            1
        );
        assert_eq!(fs::read(cloud.join(&day).join(name)).unwrap(), b"newhead");
        done.cloud_received();
        assert_eq!(
            mirror_store(&library, &cloud, false, &|n| done.is_open(n), &|n| done
                .cloud_dirty(n))
            .unwrap(),
            0
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_failed_copy_leaves_no_partial_file() {
        let root = std::env::temp_dir().join("pq-copy-whole");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let dest = root.join("akit.wpilog");
        assert!(copy_whole(&root.join("missing.wpilog"), &dest).is_err());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);

        fs::write(&dest, b"short").unwrap();
        assert!(copy_whole(&root.join("missing.wpilog"), &dest).is_err());
        assert_eq!(fs::read(&dest).unwrap(), b"short");
        fs::write(root.join("src.wpilog"), b"longer copy").unwrap();
        copy_whole(&root.join("src.wpilog"), &dest).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"longer copy");
        assert!(!root.join("akit.wpilog.pqpart").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn mirror_backlog_counts_what_drive_lacks_per_day() {
        let root = std::env::temp_dir().join("pq-backlog");
        let from = root.join("from");
        let to = root.join("to");
        let _ = fs::remove_dir_all(&root);
        let a = from.join("2026-11-05").join("16-08-09");
        let b = from.join("2026-11-06").join("09-00-00");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        fs::write(a.join("akit.wpilog"), b"abc").unwrap();
        fs::write(b.join("akit.wpilog"), b"abc").unwrap();
        fs::write(b.join("notes.txt"), b"skip").unwrap();
        mirror_store(&from, &to, false, &never_open, &never_open).unwrap();
        fs::write(b.join("akit2.wpilog"), b"new").unwrap();
        let days = mirror_backlog(&from, &to, &never_open, &never_open);
        assert_eq!(
            days,
            vec![
                CloudDay {
                    day: "2026-11-06".into(),
                    files: 2,
                    waiting: 1,
                    open: 0,
                },
                CloudDay {
                    day: "2026-11-05".into(),
                    files: 1,
                    waiting: 0,
                    open: 0,
                },
            ]
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn classify_first_ds() {
        assert_eq!(
            classify_name("FIRST_DS_20261105_152301.wpilog", false),
            Some(FileKind::DriverStation)
        );
        assert_eq!(
            classify_name("akit_2026-11-05_15-23-01.wpilog", false),
            Some(FileKind::RobotWpilog)
        );
        assert_eq!(classify_name("canivore.hoot", false), Some(FileKind::Hoot));
    }

    #[test]
    fn classify_and_disambiguate_photon_logs() {
        assert_eq!(
            classify_name("photonvision-2026-11-05_15-23-01.log", false),
            Some(FileKind::Photon)
        );
        assert_eq!(
            classify_name("photon_2026-11-05_15-23-01.wpilog", false),
            Some(FileKind::Photon)
        );
        assert_eq!(
            photon_dest_name(
                Some("photonvision.local"),
                "photonvision-2026-11-05_15-23-01.log",
                false
            ),
            "photonvision-2026-11-05_15-23-01.log"
        );
        let multi_name = photon_dest_name(
            Some("10.62.38.11"),
            "photonvision-2026-11-05_15-23-01.log",
            true,
        );
        assert_eq!(
            multi_name,
            "photon-10-62-38-11_photonvision-2026-11-05_15-23-01.log"
        );
        assert_eq!(crate::timeline::log_kind(&multi_name), Some("photon"));
        assert!(crate::timeline::parse_stamp(&multi_name).is_some());
    }

    #[test]
    fn resolves_multiple_photon_hosts_from_deploy_rules() {
        let root = std::env::temp_dir().join("pq-sync-deploy-photon");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("rules.yaml"),
            r#"
name: 6238
photon:
  - photon-front.local
  - host: 10.62.38.12
    name: back
    user: pi
    password: raspberry
rules:
  - id: reboot
    title: Reboot
    check: reboot
"#,
        )
        .unwrap();

        let targets = resolve_photon_targets(false, &[], Some(&root), PHOTON_LOGS);
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].host, "photon-front.local");
        assert_eq!(targets[1].host, "10.62.38.12");
        assert_eq!(targets[1].label.as_deref(), Some("back"));
        assert_eq!(targets[1].user.as_deref(), Some("pi"));
        assert_eq!(targets[1].password.as_deref(), Some("raspberry"));

        // CLI overrides deploy
        let cli = resolve_photon_targets(false, &["10.62.38.99".into()], Some(&root), PHOTON_LOGS);
        assert_eq!(cli.len(), 1);
        assert_eq!(cli[0].host, "10.62.38.99");

        // --no-photon disables
        assert!(resolve_photon_targets(true, &[], Some(&root), PHOTON_LOGS).is_empty());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sync_once_places_rio_ds_and_photon_on_same_day_timeline() {
        let root = std::env::temp_dir().join("pq-sync-three-sources");
        let _ = fs::remove_dir_all(&root);
        let rio = root.join("rio");
        let ds = root.join("ds");
        let photon = root.join("photon");
        let out = root.join("library");
        fs::create_dir_all(&rio).unwrap();
        fs::create_dir_all(&ds).unwrap();
        fs::create_dir_all(&photon).unwrap();

        fs::write(rio.join("akit_2026-11-05_16-08-09.wpilog"), b"robotdata").unwrap();
        fs::write(ds.join("FIRST_DS_20261106_000809.wpilog"), b"dsdata").unwrap();
        fs::write(
            photon.join("photonvision-2026-11-05_16-08-09.log"),
            "[2026-11-05 16:08:09] [General] [INFO] boot\n\
             [2026-11-05 16:10:09] [General] [INFO] end\n",
        )
        .unwrap();

        let cfg = SyncConfig {
            robot: "robot.local".into(),
            robot_logs: ROBOT_LOGS.into(),
            robot_deploy: None,
            from: Some(rio),
            cli_from: true,
            photons: vec![],
            photon_logs: PHOTON_LOGS.into(),
            photon_from: Some(photon),
            cli_photon_from: true,
            no_photon: false,
            cli_photons: vec![],
            ds,
            out: out.clone(),
            cloud: None,
            deploy: None,
            cli_deploy: None,
            cli_robot: true,
            cli_ds: true,
            cli_out: true,
            cli_cloud: true,
            dry_run: false,
            once: true,
            background: false,
            help: false,
        };

        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut done = Finished::gone(std::time::Instant::now());
        let copied = rt
            .block_on(sync_once(&cfg, None, None, &mut done, true, false))
            .unwrap();
        assert_eq!(copied, 3);

        let day = out.join("2026-11-05");
        let tl = crate::timeline::Timeline::load(&day).expect("timeline.json written");
        let kinds: Vec<&str> = tl.files.iter().map(|f| f.kind.as_str()).collect();
        assert!(kinds.contains(&"akit"), "kinds={kinds:?}");
        assert!(kinds.contains(&"ds"), "kinds={kinds:?}");
        assert!(kinds.contains(&"photon"), "kinds={kinds:?}");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn parses_systemcore_journal_boots_and_clock_jumps() {
        let json = r#"[
            {"index":-2,"boot_id":"ac41df53ff9742718ad845b42f625932","first_entry":1760371545775991,"last_entry":1798062661392901},
            {"index":-1,"boot_id":"b9c74a1f39164c29b5b34b579e7ece63","first_entry":1798154300050739,"last_entry":1798154382522336},
            {"index":0,"boot_id":"b46f20d52772408c8ea5dc8bb140e962","first_entry":1798154362934391,"last_entry":1798157470526592},
            {"index":1,"boot_id":"bad;rm -rf /","first_entry":1798154362934391,"last_entry":1798157470526592}
        ]"#;
        let boots = parse_journal_boots(json);
        assert_eq!(boots.len(), 3);
        // Boot -2 jumped from Oct 2025 to Dec 2026 -> anchored to last_entry (2026-12-23).
        assert_eq!(
            crate::timeline::pacific_day(boots[0].start_secs),
            "2026-12-23"
        );
        assert!(boots[0].name.starts_with("systemcore-os_2026-12-23_"));
        assert!(boots[0].name.ends_with("_ac41df53.log"));
        // Boot -1 and 0 stay on 2026-12-24 and share the same Finished series key.
        assert_eq!(
            crate::timeline::pacific_day(boots[2].start_secs),
            "2026-12-24"
        );
        assert_eq!(
            classify_name(&boots[2].name, false),
            Some(FileKind::SystemCoreOs)
        );
        assert!(should_mirror(&boots[2].name));
        assert_eq!(crate::timeline::log_kind(&boots[2].name), Some("os"));
        assert_eq!(
            finished::series_key(&boots[0].name),
            finished::series_key(&boots[2].name)
        );
    }

    #[test]
    fn os_boot_pull_throttles_current_and_freezes_past_boots() {
        let root = std::env::temp_dir().join("pq-os-boot-pull");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let dest = root.join("systemcore-os_2026-12-24_15-19-22_b46f20d5.log");

        // Missing -> always pull.
        assert!(os_boot_needs_pull(&dest, 1_798_157_000, false, false));

        fs::write(&dest, b"journal lines").unwrap();
        set_mtime(&dest, 1_798_157_000);

        // Past boot with mtime >= last_entry -> never pull again.
        assert!(!os_boot_needs_pull(&dest, 1_798_157_000, false, false));
        // Past boot with newer last_entry (e.g. just rebooted) -> pull once more.
        assert!(os_boot_needs_pull(&dest, 1_798_157_005, false, false));

        // Current boot throttled until OS_CURRENT_REFRESH_SECS elapsed, unless forced.
        assert!(!os_boot_needs_pull(&dest, 1_798_157_010, true, false));
        assert!(os_boot_needs_pull(&dest, 1_798_157_010, true, true));
        assert!(os_boot_needs_pull(
            &dest,
            1_798_157_000 + OS_CURRENT_REFRESH_SECS,
            true,
            false
        ));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn crash_dumps_are_named_classified_mirrored_and_never_held_open() {
        let t = crate::timeline::ymd_hms_to_unix(2026, 12, 24, 15, 18, 19, false).unwrap();
        let pstore = crash_dest_name("", "console-ramoops-0", t);
        assert_eq!(pstore, "crash_2026-12-24_15-18-19_console-ramoops-0.log");
        let hs = crash_dest_name("", "hs_err_pid18369.log", t);
        assert_eq!(hs, "crash_2026-12-24_15-18-19_hs_err_pid18369.log");
        let wd = crash_dest_name("periwatchdog-", "events.log", t);
        assert_eq!(wd, "crash_2026-12-24_15-18-19_periwatchdog-events.log");

        for name in [&pstore, &hs, &wd] {
            assert_eq!(classify_name(name, false), Some(FileKind::CrashDump));
            assert_eq!(crate::timeline::log_kind(name), Some("crash"));
            assert!(should_mirror(name));
            assert!(crate::timeline::parse_stamp(name).is_some());
        }

        let root = std::env::temp_dir().join("pq-crash-finished");
        let _ = fs::remove_dir_all(&root);
        let out = root.join("library");
        let cloud = root.join("cloud");
        fs::create_dir_all(out.join("2026-12-24")).unwrap();
        let cfg = cloud_cfg(out.clone(), cloud);
        let mut done = Finished::gone(std::time::Instant::now());
        done.robot_seen();
        let mut crash = file(&pstore, FileKind::CrashDump, t);
        crash.size = 42;
        record_listing(&cfg, &mut done, finished::RIO, &[crash]);
        // Held while downloading (pending size), immediately finished once copied.
        assert!(done.is_open(&pstore));
        done.copied(&pstore, 42);
        assert!(!done.is_open(&pstore));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn caches_robot_deploy_yamls_and_prunes_removed() {
        let root = std::env::temp_dir().join("pq-deploy-cache-test");
        let _ = fs::remove_dir_all(&root);
        let src = root.join("robot_deploy");
        let cache = root.join("cache");
        fs::create_dir_all(&src).unwrap();

        fs::write(src.join("rules.yaml"), "name: v1\nrules: []\n").unwrap();
        fs::write(src.join("names.yaml"), "devices: []\n").unwrap();
        fs::write(src.join("checklist.yaml"), "items: []\n").unwrap();
        fs::write(src.join("pq-versions.json"), r#"{"wpilib":"2027.0.0"}"#).unwrap();
        fs::write(src.join("big_asset.json"), "{}").unwrap();

        // First sync caches YAML files and pq-versions.json, skipping unrelated JSON assets.
        assert_eq!(sync_robot_deploy_local(&src, &cache).unwrap(), 4);
        assert!(cache.join("rules.yaml").is_file());
        assert!(cache.join("names.yaml").is_file());
        assert!(cache.join("checklist.yaml").is_file());
        assert!(cache.join("pq-versions.json").is_file());
        assert!(!cache.join("big_asset.json").exists());

        // Second sync with unchanged files copies 0.
        assert_eq!(sync_robot_deploy_local(&src, &cache).unwrap(), 0);

        // Removing a YAML on robot prunes it from cache; updating rules.yaml recaches it.
        fs::remove_file(src.join("checklist.yaml")).unwrap();
        fs::write(src.join("rules.yaml"), "name: v2-updated\nrules: []\n").unwrap();
        assert_eq!(sync_robot_deploy_local(&src, &cache).unwrap(), 1);
        assert!(!cache.join("checklist.yaml").exists());
        assert!(fs::read_to_string(cache.join("rules.yaml"))
            .unwrap()
            .contains("v2-updated"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sync_caches_and_archives_deploy_diff_and_prunes_stale_patch_on_clean_deploy() {
        let root = std::env::temp_dir().join("pq-sync-deploy-diff-test");
        let _ = fs::remove_dir_all(&root);
        let src = root.join("robot_deploy");
        let cache = root.join("cache");
        let library = root.join("library");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&library).unwrap();

        fs::write(src.join("rules.yaml"), "name: v1\nrules: []\n").unwrap();
        fs::write(
            src.join(crate::deploy::DEPLOY_META_FILE),
            r#"{"schema":1,"git_sha":"abcdef123456","git_branch":"main","git_dirty":true,"deployed_at_unix":1775858400}"#,
        )
        .unwrap();
        fs::write(
            src.join(crate::deploy::DEPLOY_DIFF_FILE),
            "diff --git a/A.java b/A.java\n+line\n",
        )
        .unwrap();

        assert_eq!(sync_robot_deploy_local(&src, &cache).unwrap(), 3);
        assert!(cache.join(crate::deploy::DEPLOY_META_FILE).is_file());
        assert!(cache.join(crate::deploy::DEPLOY_DIFF_FILE).is_file());

        archive_deploy_snapshot(&cache, &library);
        let archived = crate::deploy::scan_library_deploys(&library);
        assert_eq!(archived.len(), 1);
        assert!(archived[0].patch_path.as_ref().unwrap().is_file());
        let meta_name = archived[0].meta_path.file_name().unwrap().to_str().unwrap();
        let patch_name = archived[0]
            .patch_path
            .as_ref()
            .unwrap()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap();
        assert!(should_mirror(meta_name));
        assert!(should_mirror(patch_name));

        // Clean deploy overwrites pq-git-diff.patch with 0 bytes -> stale cached patch is pruned.
        fs::write(
            src.join(crate::deploy::DEPLOY_META_FILE),
            r#"{"schema":1,"git_sha":"999999999999","git_branch":"main","git_dirty":false,"deployed_at_unix":1775859000,"commit_subject":"clean"}"#,
        )
        .unwrap();
        fs::write(src.join(crate::deploy::DEPLOY_DIFF_FILE), "").unwrap();

        assert_eq!(sync_robot_deploy_local(&src, &cache).unwrap(), 1);
        assert!(!cache.join(crate::deploy::DEPLOY_DIFF_FILE).exists());
        archive_deploy_snapshot(&cache, &library);
        let archived = crate::deploy::scan_library_deploys(&library);
        assert_eq!(archived.len(), 2);
        assert_eq!(archived[0].info.git_dirty, Some(false));
        assert!(archived[0].patch_path.is_none());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn prematch_simulator_checks_finish_under_200ms() {
        use crate::matchsim::nt_server::{NtServer, Val};
        use crate::matchsim::synth;
        use std::sync::atomic::{AtomicBool, Ordering};

        // Run in an isolated child process so PENGUIN_QUALITY_HOME never collides with other tests.
        const CHILD: &str = "PQ_PREMATCH_LATENCY_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let home =
                std::env::temp_dir().join(format!("pq-prematch-latency-{}", std::process::id()));
            let _ = fs::remove_dir_all(&home);
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "sync::tests::prematch_simulator_checks_finish_under_200ms",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("PENGUIN_QUALITY_HOME", &home)
                .env("PENGUIN_QUALITY_CLOUD", "off")
                .env("PENGUIN_QUALITY_SANDBOX", "1")
                .output()
                .unwrap();
            let _ = fs::remove_dir_all(&home);
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            print!("{stdout}");
            eprint!("{stderr}");
            assert!(
                output.status.success(),
                "child test failed:\n{stdout}\n{stderr}"
            );
            return;
        }

        let home = PathBuf::from(std::env::var_os("PENGUIN_QUALITY_HOME").unwrap());
        let robot_logs = home.join("robot").join("logs");
        let deploy = home.join("robot").join("src").join("main").join("deploy");
        let ds = home.join("ds");
        let out = home.join("sessions");
        for d in [&robot_logs, &deploy, &ds, &out] {
            fs::create_dir_all(d).unwrap();
        }
        let rules_yaml = r#"
name: sim
version: 1
header:
  event: /DriverStation/EventName
  match: /DriverStation/MatchNumber
enabled_field: /DriverStation/Enabled
only_when_enabled: true
rules:
  - id: cameras
    title: Cameras Connected
    fields: [/Vision/Camera0/Connected]
    check: always_true
  - id: battery
    title: Battery
    field: /SystemStats/BatteryVoltage
    check: min
    op: gte
    value: 12.0
"#;
        fs::write(deploy.join("rules.yaml"), rules_yaml).unwrap();
        let ruleset = report::load_ruleset(&deploy.join("rules.yaml")).unwrap();

        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let addr = format!("127.0.0.1:{port}");
        let nt_srv = NtServer::start(port);
        nt_srv.set("/FMSInfo/FMSControlData", Val::Int(32));
        nt_srv.set("/FMSInfo/EventName", Val::Str(String::new()));
        nt_srv.set("/DriverStation/FMSAttached", Val::Bool(false));
        nt_srv.set("/DriverStation/Enabled", Val::Bool(false));
        nt_srv.set(report::UTILITY_MODE_FIELD, Val::Str(String::new()));
        nt_srv.set(nt::GAME_PIECE_PROMPT_FIELD, Val::Str(String::new()));

        let live = Arc::new(Mutex::new(LiveStatus::default()));
        let wake = Arc::new(tokio::sync::Notify::new());
        let (done_tx, done_rx) = std::sync::mpsc::channel::<std::time::Instant>();
        let live_cb = Arc::clone(&live);
        let fired = Arc::new(AtomicBool::new(false));
        let fired_cb = Arc::clone(&fired);
        let on_update: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let ready = live_cb.lock().is_ok_and(|st| {
                st.analyzing_utility_mode.is_none()
                    && st
                        .last_report
                        .as_ref()
                        .is_some_and(|(_, r)| r.kind == "prematch" && r.verdict == "green")
            });
            if ready && !fired_cb.swap(true, Ordering::SeqCst) {
                let _ = done_tx.send(std::time::Instant::now());
            }
        });

        let cfg = SyncConfig {
            robot: addr.clone(),
            robot_logs: ROBOT_LOGS.into(),
            robot_deploy: None,
            from: Some(robot_logs.clone()),
            cli_from: false,
            photons: vec![],
            photon_logs: PHOTON_LOGS.into(),
            photon_from: None,
            cli_photon_from: false,
            no_photon: true,
            cli_photons: vec![],
            ds,
            out,
            cloud: None,
            deploy: Some(deploy.clone()),
            cli_deploy: Some(deploy.clone()),
            cli_robot: true,
            cli_ds: true,
            cli_out: true,
            cli_cloud: true,
            dry_run: false,
            once: false,
            background: false,
            help: false,
        };

        let live_bg = Arc::clone(&live);
        let wake_bg = Arc::clone(&wake);
        let on_upd_bg = Arc::clone(&on_update);
        std::thread::spawn(move || {
            let rt = tokio::runtime::Runtime::new().unwrap();
            let _ = rt.block_on(watch(&cfg, Some(live_bg), Some(wake_bg), Some(on_upd_bg)));
        });

        // Start Live Watch just like the GUI does, and trigger wake when UtilityMode clears.
        let (saw_running_tx, saw_running_rx) = std::sync::mpsc::channel::<()>();
        let stop_watch = Arc::new(AtomicBool::new(false));
        let stop_watch_bg = Arc::clone(&stop_watch);
        let wake_lw = Arc::clone(&wake);
        let addr_lw = addr.clone();
        std::thread::spawn(move || {
            let mut prev_mode: Option<String> = None;
            let mut announced_running = false;
            crate::live_watch::watch(&addr_lw, 0, |snap| {
                if stop_watch_bg.load(Ordering::Relaxed) {
                    return false;
                }
                if snap.utility_mode.as_deref() == Some("PitCheck") && !announced_running {
                    announced_running = true;
                    let _ = saw_running_tx.send(());
                }
                if prev_mode.is_some() && snap.utility_mode.is_none() {
                    if let Some(prev) = &prev_mode {
                        crate::background::request_sync_now(Some(prev));
                        wake_lw.notify_one();
                    }
                }
                prev_mode = snap.utility_mode.clone();
                true
            });
        });

        // Wait until Sync is connected and settled, then start Utility Mode "PitCheck".
        let wait_conn = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < wait_conn {
            if live.lock().unwrap().phase == "Watching" {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        nt_srv.set("/DriverStation/Enabled", Val::Bool(true));
        nt_srv.set(report::UTILITY_MODE_FIELD, Val::Str("PitCheck".into()));
        saw_running_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("Live Watch saw PitCheck running");
        // Let Sync also settle into its running loop.
        std::thread::sleep(Duration::from_millis(100));

        // Finish Utility Mode exactly as Match Simulator's finish_utility() does:
        // write the wpilog, then clear UtilityMode on NT4, and start the timer.
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        synth::write_prematch_log(&robot_logs, &ruleset, "PitCheck", now_unix - 8, 6, true)
            .unwrap();
        let t0 = std::time::Instant::now();
        nt_srv.set("/DriverStation/Enabled", Val::Bool(false));
        nt_srv.set(report::UTILITY_MODE_FIELD, Val::Str(String::new()));

        let finished_at = done_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("Prematch verdict did not arrive");
        stop_watch.store(true, Ordering::Relaxed);
        let elapsed = finished_at.saturating_duration_since(t0);
        println!(
            "Prematch simulator end-to-end latency: {} ms",
            elapsed.as_millis()
        );
        assert!(
            elapsed < Duration::from_millis(200),
            "Prematch check took {} ms (expected < 200 ms)",
            elapsed.as_millis()
        );
    }

    #[test]
    fn baselines_json_is_mirrored_to_cloud_and_updated_on_change() {
        assert!(should_mirror(crate::baseline::BASELINES_FILE));
        let root = std::env::temp_dir().join(format!(
            "pq-sync-baselines-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let lib = root.join("lib");
        let cloud = root.join("cloud");
        fs::create_dir_all(&lib).unwrap();
        fs::create_dir_all(&cloud).unwrap();

        let src = lib.join(crate::baseline::BASELINES_FILE);
        fs::write(&src, r#"{"version":1,"rules":{"a":{"rule_id":"a","accepted_unix":1,"values":{"x":1.0}}}}"#).unwrap();

        let n1 = mirror_store(&lib, &cloud, false, &|_| false, &|_| false).unwrap();
        assert_eq!(n1, 1);
        assert!(cloud.join(crate::baseline::BASELINES_FILE).is_file());

        // Unchanged file is skipped.
        let n2 = mirror_store(&lib, &cloud, false, &|_| false, &|_| false).unwrap();
        assert_eq!(n2, 0);

        // Updated file (even shorter!) is mirrored again.
        fs::write(&src, r#"{"version":1,"rules":{}}"#).unwrap();
        let n3 = mirror_store(&lib, &cloud, false, &|_| false, &|_| false).unwrap();
        assert_eq!(n3, 1);
        assert_eq!(
            fs::read_to_string(cloud.join(crate::baseline::BASELINES_FILE)).unwrap(),
            r#"{"version":1,"rules":{}}"#
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn practice_match_utility_mode_runs_postmatch_and_publishes_verdict_without_fms() {
        use crate::matchsim::nt_server::{NtServer, Val};
        use crate::matchsim::synth;
        use std::sync::atomic::{AtomicBool, Ordering};

        const CHILD: &str = "PQ_PRACTICE_MATCH_SYNC_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let home = std::env::temp_dir()
                .join(format!("pq-practice-match-sync-{}", std::process::id()));
            let _ = fs::remove_dir_all(&home);
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "sync::tests::practice_match_utility_mode_runs_postmatch_and_publishes_verdict_without_fms",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("PENGUIN_QUALITY_HOME", &home)
                .env("PENGUIN_QUALITY_CLOUD", "off")
                .env("PENGUIN_QUALITY_SANDBOX", "1")
                .output()
                .unwrap();
            let _ = fs::remove_dir_all(&home);
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            print!("{stdout}");
            eprint!("{stderr}");
            assert!(
                output.status.success(),
                "child test failed:\n{stdout}\n{stderr}"
            );
            return;
        }

        let home = PathBuf::from(std::env::var_os("PENGUIN_QUALITY_HOME").unwrap());
        let robot_logs = home.join("robot").join("logs");
        let deploy = home.join("robot").join("src").join("main").join("deploy");
        let ds = home.join("ds");
        let out = home.join("sessions");
        for d in [&robot_logs, &deploy, &ds, &out] {
            fs::create_dir_all(d).unwrap();
        }
        let rules_yaml = r#"
name: sim
version: 1
header:
  event: /DriverStation/EventName
  match: /DriverStation/MatchNumber
enabled_field: /DriverStation/Enabled
only_when_enabled: true
rules:
  - id: reboot_during_match
    title: Reboot during Match
    check: reboot
    expr: "play_reboots == 0 && play_max_gap_s <= 5.0"
    when: postmatch
  - id: comms_disable
    title: Comms
    field: /SystemStats/CommsDisableCount
    check: last
    op: eq
    value: 0
    when: postmatch
  - id: cameras
    title: Cameras Connected
    fields: [/Vision/Camera0/Connected]
    check: always_true
  - id: prematch_only
    title: Prematch Only
    field: /Prematch/Missing
    check: always_true
    when: prematch
"#;
        fs::write(deploy.join("rules.yaml"), rules_yaml).unwrap();
        let ruleset = report::load_ruleset(&deploy.join("rules.yaml")).unwrap();

        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let addr = format!("127.0.0.1:{port}");
        let nt_srv = NtServer::start(port);
        nt_srv.set("/FMSInfo/FMSControlData", Val::Int(32));
        nt_srv.set("/FMSInfo/EventName", Val::Str(String::new()));
        nt_srv.set("/DriverStation/FMSAttached", Val::Bool(false));
        nt_srv.set("/DriverStation/Enabled", Val::Bool(false));
        nt_srv.set(report::UTILITY_MODE_FIELD, Val::Str(String::new()));
        nt_srv.set(nt::GAME_PIECE_PROMPT_FIELD, Val::Str(String::new()));

        let live = Arc::new(Mutex::new(LiveStatus::default()));
        let wake = Arc::new(tokio::sync::Notify::new());
        let (done_tx, done_rx) = std::sync::mpsc::channel::<SavedReport>();
        let live_cb = Arc::clone(&live);
        let fired = Arc::new(AtomicBool::new(false));
        let fired_cb = Arc::clone(&fired);
        let on_update: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let saved = live_cb.lock().ok().and_then(|st| {
                if !st.match_pending && !st.practice_match_active {
                    st.last_report
                        .as_ref()
                        .filter(|(_, r)| r.kind == "postmatch")
                        .map(|(_, r)| r.clone())
                } else {
                    None
                }
            });
            if let Some(rep) = saved {
                if !fired_cb.swap(true, Ordering::SeqCst) {
                    let _ = done_tx.send(rep);
                }
            }
        });

        let cfg = SyncConfig {
            robot: addr.clone(),
            robot_logs: ROBOT_LOGS.into(),
            robot_deploy: None,
            from: Some(robot_logs.clone()),
            cli_from: false,
            photons: vec![],
            photon_logs: PHOTON_LOGS.into(),
            photon_from: None,
            cli_photon_from: false,
            no_photon: true,
            cli_photons: vec![],
            ds,
            out: out.clone(),
            cloud: None,
            deploy: Some(deploy.clone()),
            cli_deploy: Some(deploy.clone()),
            cli_robot: true,
            cli_ds: true,
            cli_out: true,
            cli_cloud: true,
            dry_run: false,
            once: false,
            background: false,
            help: false,
        };

        let live_bg = Arc::clone(&live);
        let wake_bg = Arc::clone(&wake);
        let on_upd_bg = Arc::clone(&on_update);
        std::thread::spawn(move || {
            let rt = tokio::runtime::Runtime::new().unwrap();
            let _ = rt.block_on(watch(&cfg, Some(live_bg), Some(wake_bg), Some(on_upd_bg)));
        });

        let (saw_running_tx, saw_running_rx) = std::sync::mpsc::channel::<()>();
        let stop_watch = Arc::new(AtomicBool::new(false));
        let stop_watch_bg = Arc::clone(&stop_watch);
        let wake_lw = Arc::clone(&wake);
        let addr_lw = addr.clone();
        std::thread::spawn(move || {
            let mut prev_mode: Option<String> = None;
            let mut announced_running = false;
            crate::live_watch::watch(&addr_lw, 0, |snap| {
                if stop_watch_bg.load(Ordering::Relaxed) {
                    return false;
                }
                if snap.utility_mode.as_deref() == Some("PracticeMatch") && !announced_running {
                    announced_running = true;
                    let _ = saw_running_tx.send(());
                }
                if prev_mode.is_some() && snap.utility_mode.is_none() {
                    if let Some(prev) = &prev_mode {
                        crate::background::request_sync_now(Some(prev));
                        wake_lw.notify_one();
                    }
                }
                prev_mode = snap.utility_mode.clone();
                true
            });
        });

        let wait_conn = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < wait_conn {
            if live.lock().unwrap().phase == "Watching" {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        // Start PracticeMatch on NT4 with FMSAttached = false.
        nt_srv.set("/DriverStation/Enabled", Val::Bool(true));
        nt_srv.set(report::UTILITY_MODE_FIELD, Val::Str("PracticeMatch".into()));
        saw_running_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("Live Watch saw PracticeMatch running");

        // Wait for Sync to observe the running Practice Match state.
        let wait_running = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < wait_running {
            let st = live.lock().unwrap().clone();
            if st.practice_match_active {
                assert!(st.match_pending);
                assert!(!st.fms_attached);
                assert_eq!(st.phase, "In Practice Match");
                assert_eq!(st.analyzing_utility_mode, None);
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            live.lock().unwrap().practice_match_active,
            "Sync did not enter live Practice Match state"
        );

        // End PracticeMatch: drop log and clear UtilityMode on NT4.
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        synth::write_practice_match_log(
            &robot_logs,
            &ruleset,
            "PracticeMatch",
            now_unix - 10,
            2,
            6,
            true,
        )
        .unwrap();
        nt_srv.set("/DriverStation/Enabled", Val::Bool(false));
        nt_srv.set(report::UTILITY_MODE_FIELD, Val::Str(String::new()));

        let saved = done_rx
            .recv_timeout(Duration::from_secs(4))
            .expect("Practice Match Postmatch verdict did not arrive");
        stop_watch.store(true, Ordering::Relaxed);

        assert_eq!(saved.kind, "postmatch");
        assert_eq!(saved.verdict, "green", "failures={:?}", saved.failures);
        assert!(saved.is_practice_match());
        assert_eq!(saved.utility_mode.as_deref(), Some("PracticeMatch"));
        assert!(saved
            .match_number
            .as_deref()
            .is_some_and(|s| s.starts_with("Practice Match #1")));

        let final_st = live.lock().unwrap().clone();
        assert!(!final_st.match_pending);
        assert!(!final_st.practice_match_active);
        assert_eq!(final_st.prematch_note, None);
        assert_eq!(final_st.postmatch_note, None);

        // Verify LED verdict was published as postmatch green.
        let wait_led = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < wait_led {
            if nt_srv.client_value("/PenguinQuality/Verdict").is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            nt_srv.client_value("/PenguinQuality/Verdict").as_deref(),
            Some("green")
        );
        assert_eq!(
            nt_srv.client_value("/PenguinQuality/VerdictKind").as_deref(),
            Some("postmatch")
        );

        // Ensure no prematch-*.json was written anywhere in the Library.
        for day_entry in fs::read_dir(&out).unwrap().flatten() {
            if day_entry.path().is_dir() {
                for f in fs::read_dir(day_entry.path()).unwrap().flatten() {
                    let name = f.file_name().to_string_lossy().into_owned();
                    assert!(
                        !name.starts_with("prematch"),
                        "unexpected Prematch report written for PracticeMatch: {name}"
                    );
                }
            }
        }
    }
}
