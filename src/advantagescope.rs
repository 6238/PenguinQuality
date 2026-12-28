//! Cross-platform discovery and launching of AdvantageScope for Penguin Quality Reports and Failures.
//!
//! AdvantageScope (Electron) accepts a log file path (`.wpilog`, `.hoot`, `.dslog`, etc.) as a
//! command-line argument on Windows/Linux and via macOS `open -a <app> <file>` (`open-file`
//! Apple Event). It does not expose CLI flags for layout JSON files or timestamp seeking, so
//! Penguin Quality opens the right log file directly and formats the failure's timestamp(s) and
//! relevant signal paths for one-click clipboard copy alongside the launch.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::report::{self, MatchClock, Names, Ruleset, SavedFailure, SavedReport, SessionEntry};
use crate::timeline::{Timeline, TimelineFile, TimelineReport};

/// Environment variable allowing teams or developers to point directly at AdvantageScope.
pub const ENV_OVERRIDE: &str = "PENGUIN_QUALITY_ADVANTAGESCOPE";

/// Official AdvantageScope installation guide, shown when AdvantageScope isn't installed.
pub const DOWNLOAD_URL: &str = "https://docs.advantagescope.org/getting-started/installation/";

/// Target OS for discovery and command construction (parameterized for cross-platform tests).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Windows,
    MacOs,
    Linux,
}

impl Platform {
    pub fn current() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else if cfg!(target_os = "macos") {
            Self::MacOs
        } else {
            Self::Linux
        }
    }
}

/// How AdvantageScope is invoked on this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdvantageScopeApp {
    /// Direct binary path (Windows `AdvantageScope.exe` / `AdvantageScope (WPILib).exe`, or Linux binary).
    Executable(PathBuf),
    /// macOS `.app` bundle launched via `open -a <bundle> <log>` so Electron receives `open-file`.
    MacBundle(PathBuf),
    /// macOS LaunchServices name fallback via `open -a <name> <log>`.
    MacOpenByName(&'static str),
}

impl AdvantageScopeApp {
    pub fn display_name(&self) -> String {
        match self {
            Self::Executable(p) | Self::MacBundle(p) => p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.display().to_string()),
            Self::MacOpenByName(name) => (*name).to_string(),
        }
    }
}

/// Pure representation of the OS process invocation used to launch AdvantageScope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchCommand {
    pub program: PathBuf,
    pub args: Vec<OsString>,
}

/// Build the OS command to open `log_path` in `app`. Pure.
pub fn build_launch_command(app: &AdvantageScopeApp, log_path: &Path) -> LaunchCommand {
    match app {
        AdvantageScopeApp::Executable(exe) => LaunchCommand {
            program: exe.clone(),
            args: vec![log_path.as_os_str().to_os_string()],
        },
        AdvantageScopeApp::MacBundle(bundle) => LaunchCommand {
            program: PathBuf::from("open"),
            args: vec![
                OsString::from("-a"),
                bundle.as_os_str().to_os_string(),
                log_path.as_os_str().to_os_string(),
            ],
        },
        AdvantageScopeApp::MacOpenByName(name) => LaunchCommand {
            program: PathBuf::from("open"),
            args: vec![
                OsString::from("-a"),
                OsString::from(name),
                log_path.as_os_str().to_os_string(),
            ],
        },
    }
}

/// Environment snapshot used for AdvantageScope discovery (injectable for unit tests).
#[derive(Debug, Clone, Default)]
pub struct DiscoveryEnv {
    pub env_override: Option<PathBuf>,
    pub local_app_data: Option<PathBuf>,
    pub program_files: Option<PathBuf>,
    pub program_files_x86: Option<PathBuf>,
    pub home_dir: Option<PathBuf>,
    /// WPILib year directories (e.g. `C:\Users\Public\wpilib\2026`, `~/wpilib/2026`),
    /// sorted newest year first.
    pub wpilib_year_dirs: Vec<PathBuf>,
    pub path_dirs: Vec<PathBuf>,
    /// Windows `.wpilog` file association command string, if registered.
    pub wpilog_assoc_command: Option<String>,
}

impl DiscoveryEnv {
    /// Collect discovery inputs from the current OS environment.
    pub fn from_system() -> Self {
        let env_override = env::var_os(ENV_OVERRIDE)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let local_app_data = env::var_os("LOCALAPPDATA").map(PathBuf::from);
        let program_files = env::var_os("ProgramFiles").map(PathBuf::from);
        let program_files_x86 = env::var_os("ProgramFiles(x86)").map(PathBuf::from);
        let home_dir = env::var_os("HOME")
            .or_else(|| env::var_os("USERPROFILE"))
            .map(PathBuf::from);
        let path_dirs = env::var_os("PATH")
            .map(|p| env::split_paths(&p).collect())
            .unwrap_or_default();

        let mut wpilib_roots: Vec<PathBuf> = Vec::new();
        if cfg!(windows) {
            if let Some(public) = env::var_os("PUBLIC").filter(|v| !v.is_empty()) {
                wpilib_roots.push(PathBuf::from(public).join("wpilib"));
            }
            let fallback = PathBuf::from(r"C:\Users\Public\wpilib");
            if !wpilib_roots.contains(&fallback) {
                wpilib_roots.push(fallback);
            }
        } else {
            if let Some(home) = &home_dir {
                wpilib_roots.push(home.join("wpilib"));
            }
            if cfg!(target_os = "macos") {
                wpilib_roots.push(PathBuf::from("/Users/Shared/wpilib"));
            }
        }

        let wpilib_year_dirs = collect_wpilib_year_dirs(&wpilib_roots);
        let wpilog_assoc_command = read_windows_wpilog_assoc();

        Self {
            env_override,
            local_app_data,
            program_files,
            program_files_x86,
            home_dir,
            wpilib_year_dirs,
            path_dirs,
            wpilog_assoc_command,
        }
    }
}

/// Scan WPILib root directories for year subdirectories (e.g. `2026`, `2027_alpha7`), newest first.
pub fn collect_wpilib_year_dirs(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut dirs: Vec<(u32, String, PathBuf)> = Vec::new();
    for root in roots {
        let Ok(entries) = fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let year_prefix: String = name.chars().take_while(|c| c.is_ascii_digit()).collect();
            if year_prefix.len() == 4 {
                if let Ok(year) = year_prefix.parse::<u32>() {
                    dirs.push((year, name.to_string(), path));
                }
            }
        }
    }
    // Prefer higher year, then stable release names (e.g. "2026") over pre-release ("2026_alpha1").
    dirs.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| (a.1.len() == 4).cmp(&(b.1.len() == 4)).reverse())
            .then_with(|| b.1.cmp(&a.1))
    });
    dirs.into_iter().map(|(_, _, p)| p).collect()
}

/// Parse the executable path from a Windows `shell\open\command` registry value, e.g.:
/// - `"C:\Program Files\AdvantageScope\AdvantageScope.exe" "%1"`
/// - `C:\Users\ryan\AppData\Local\Programs\advantagescope\AdvantageScope.exe "%1"`
pub fn parse_assoc_command(cmd: &str) -> Option<PathBuf> {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('"') {
        let end = rest.find('"')?;
        let exe = rest[..end].trim();
        return (!exe.is_empty()).then(|| PathBuf::from(exe));
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(idx) = lower.find(".exe") {
        let exe = trimmed[..idx + 4].trim();
        return (!exe.is_empty()).then(|| PathBuf::from(exe));
    }
    let first = trimmed.split_whitespace().next()?;
    Some(PathBuf::from(first))
}

fn looks_like_advantagescope(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.to_ascii_lowercase().contains("advantagescope"))
}

#[cfg(windows)]
fn read_windows_wpilog_assoc() -> Option<String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let query_default = |key: &str| -> Option<String> {
        let out = Command::new("reg.exe")
            .args(["query", key, "/ve"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        parse_reg_default_value(&String::from_utf8_lossy(&out.stdout))
    };

    for root in [r"HKCU\Software\Classes", "HKCR"] {
        let Some(prog_id) = query_default(&format!(r"{root}\.wpilog")) else {
            continue;
        };
        if let Some(cmd) = query_default(&format!(r"{root}\{prog_id}\shell\open\command")) {
            return Some(cmd);
        }
    }
    None
}

#[cfg(not(windows))]
fn read_windows_wpilog_assoc() -> Option<String> {
    None
}

/// Parse `reg.exe query <key> /ve` stdout for the `(Default)` REG_SZ / REG_EXPAND_SZ value.
pub fn parse_reg_default_value(stdout: &str) -> Option<String> {
    for line in stdout.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with("(Default)") {
            continue;
        }
        for marker in ["REG_SZ", "REG_EXPAND_SZ"] {
            if let Some((_, rhs)) = trimmed.split_once(marker) {
                let val = rhs.trim();
                if !val.is_empty() {
                    return Some(val.to_string());
                }
            }
        }
    }
    None
}

/// Ordered candidate AdvantageScope installations for `platform` given `env`. Pure.
pub fn candidate_apps(platform: Platform, env: &DiscoveryEnv) -> Vec<AdvantageScopeApp> {
    let mut out: Vec<AdvantageScopeApp> = Vec::new();
    let mut push = |app: AdvantageScopeApp| {
        if !out.contains(&app) {
            out.push(app);
        }
    };

    if let Some(override_path) = &env.env_override {
        if platform == Platform::MacOs
            && override_path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("app"))
        {
            push(AdvantageScopeApp::MacBundle(override_path.clone()));
        } else {
            push(AdvantageScopeApp::Executable(override_path.clone()));
        }
    }

    match platform {
        Platform::Windows => {
            if let Some(local) = &env.local_app_data {
                let programs = local.join("Programs");
                push(AdvantageScopeApp::Executable(
                    programs.join("advantagescope").join("AdvantageScope.exe"),
                ));
                push(AdvantageScopeApp::Executable(
                    programs.join("AdvantageScope").join("AdvantageScope.exe"),
                ));
                push(AdvantageScopeApp::Executable(
                    programs
                        .join("AdvantageScope (WPILib)")
                        .join("AdvantageScope (WPILib).exe"),
                ));
            }
            if let Some(pf) = &env.program_files {
                push(AdvantageScopeApp::Executable(
                    pf.join("AdvantageScope").join("AdvantageScope.exe"),
                ));
                push(AdvantageScopeApp::Executable(
                    pf.join("AdvantageScope (WPILib)")
                        .join("AdvantageScope (WPILib).exe"),
                ));
            }
            if let Some(pf86) = &env.program_files_x86 {
                push(AdvantageScopeApp::Executable(
                    pf86.join("AdvantageScope").join("AdvantageScope.exe"),
                ));
            }
            for year_dir in &env.wpilib_year_dirs {
                let as_dir = year_dir.join("advantagescope");
                push(AdvantageScopeApp::Executable(
                    as_dir.join("AdvantageScope (WPILib).exe"),
                ));
                push(AdvantageScopeApp::Executable(
                    as_dir.join("AdvantageScope.exe"),
                ));
                push(AdvantageScopeApp::Executable(
                    year_dir.join("tools").join("AdvantageScope.exe"),
                ));
            }
            if let Some(cmd) = &env.wpilog_assoc_command {
                if let Some(exe) = parse_assoc_command(cmd) {
                    if looks_like_advantagescope(&exe) {
                        push(AdvantageScopeApp::Executable(exe));
                    }
                }
            }
            for dir in &env.path_dirs {
                push(AdvantageScopeApp::Executable(
                    dir.join("AdvantageScope.exe"),
                ));
                push(AdvantageScopeApp::Executable(
                    dir.join("advantagescope.exe"),
                ));
            }
        }
        Platform::MacOs => {
            push(AdvantageScopeApp::MacBundle(PathBuf::from(
                "/Applications/AdvantageScope.app",
            )));
            push(AdvantageScopeApp::MacBundle(PathBuf::from(
                "/Applications/AdvantageScope (WPILib).app",
            )));
            if let Some(home) = &env.home_dir {
                let user_apps = home.join("Applications");
                push(AdvantageScopeApp::MacBundle(
                    user_apps.join("AdvantageScope.app"),
                ));
                push(AdvantageScopeApp::MacBundle(
                    user_apps.join("AdvantageScope (WPILib).app"),
                ));
            }
            for year_dir in &env.wpilib_year_dirs {
                let as_dir = year_dir.join("advantagescope");
                push(AdvantageScopeApp::MacBundle(
                    as_dir.join("AdvantageScope (WPILib).app"),
                ));
                push(AdvantageScopeApp::MacBundle(
                    as_dir.join("AdvantageScope.app"),
                ));
            }
            for dir in &env.path_dirs {
                push(AdvantageScopeApp::Executable(dir.join("advantagescope")));
                push(AdvantageScopeApp::Executable(dir.join("AdvantageScope")));
            }
        }
        Platform::Linux => {
            for dir in &env.path_dirs {
                push(AdvantageScopeApp::Executable(dir.join("advantagescope")));
                push(AdvantageScopeApp::Executable(dir.join("AdvantageScope")));
            }
            push(AdvantageScopeApp::Executable(PathBuf::from(
                "/opt/AdvantageScope/advantagescope",
            )));
            push(AdvantageScopeApp::Executable(PathBuf::from(
                "/usr/bin/advantagescope",
            )));
            push(AdvantageScopeApp::Executable(PathBuf::from(
                "/usr/local/bin/advantagescope",
            )));
            for year_dir in &env.wpilib_year_dirs {
                push(AdvantageScopeApp::Executable(
                    year_dir.join("advantagescope").join("advantagescope"),
                ));
            }
        }
    }

    out
}

/// Find the first existing AdvantageScope installation using custom file/dir existence checks. Pure.
pub fn discover_with(
    platform: Platform,
    env: &DiscoveryEnv,
    is_file: impl Fn(&Path) -> bool,
    is_dir: impl Fn(&Path) -> bool,
) -> Option<AdvantageScopeApp> {
    for app in candidate_apps(platform, env) {
        let present = match &app {
            AdvantageScopeApp::Executable(p) => is_file(p),
            AdvantageScopeApp::MacBundle(p) => is_dir(p),
            AdvantageScopeApp::MacOpenByName(_) => true,
        };
        if present {
            return Some(app);
        }
    }
    None
}

/// Discover AdvantageScope on the current machine.
pub fn discover() -> Option<AdvantageScopeApp> {
    let platform = Platform::current();
    let env = DiscoveryEnv::from_system();
    if let Some(app) = discover_with(platform, &env, Path::is_file, Path::is_dir) {
        return Some(app);
    }
    #[cfg(target_os = "macos")]
    {
        for name in ["AdvantageScope", "AdvantageScope (WPILib)"] {
            if macos_app_registered(name) {
                return Some(AdvantageScopeApp::MacOpenByName(name));
            }
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn macos_app_registered(name: &str) -> bool {
    Command::new("open")
        .args(["-Ra", name])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Result of launching AdvantageScope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenOutcome {
    pub app: AdvantageScopeApp,
    pub opened_path: PathBuf,
    pub converted_from_hoot: bool,
    pub hoot_fallback_note: Option<String>,
}

/// Failure modes when opening a log in AdvantageScope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenError {
    NotInstalled {
        log_path: PathBuf,
        message: String,
        download_url: &'static str,
    },
    NoLogFile {
        message: String,
    },
    SpawnFailed {
        app: AdvantageScopeApp,
        log_path: PathBuf,
        message: String,
    },
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotInstalled { message, .. }
            | Self::NoLogFile { message }
            | Self::SpawnFailed { message, .. } => f.write_str(message),
        }
    }
}

/// Prepared file path ready to hand to AdvantageScope (after optional `.hoot` → `.wpilog` conversion).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedLog {
    pub path: PathBuf,
    pub converted_from_hoot: bool,
    pub fallback_note: Option<String>,
}

pub fn is_hoot_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("hoot"))
}

/// Prepare a log file for AdvantageScope. If `path` is a `.hoot`, convert it via `owlet::convert`
/// (reusing the cached `.wpilog` when available); if conversion fails, fall back to opening the
/// `.hoot` directly since AdvantageScope natively reads `.hoot` and downloads owlet on demand.
pub fn prepare_log_path_with(
    path: &Path,
    convert_hoot: impl FnOnce(&Path) -> Result<PathBuf, String>,
) -> PreparedLog {
    if !is_hoot_file(path) {
        return PreparedLog {
            path: path.to_path_buf(),
            converted_from_hoot: false,
            fallback_note: None,
        };
    }
    match convert_hoot(path) {
        Ok(wpilog) => PreparedLog {
            path: wpilog,
            converted_from_hoot: true,
            fallback_note: None,
        },
        Err(err) => PreparedLog {
            path: path.to_path_buf(),
            converted_from_hoot: false,
            fallback_note: Some(err),
        },
    }
}

/// Open `log_path` in AdvantageScope. Non-blocking once spawned; call on a worker thread if `log_path`
/// may be an uncached `.hoot` requiring `owlet::convert`.
pub fn open_log(log_path: &Path) -> Result<OpenOutcome, OpenError> {
    if !log_path.is_file() {
        return Err(OpenError::NoLogFile {
            message: format!("Log file not found: {}", log_path.display()),
        });
    }
    let Some(app) = discover() else {
        return Err(OpenError::NotInstalled {
            log_path: log_path.to_path_buf(),
            message: format!(
                "AdvantageScope wasn't found on this computer. Install it from {} (or set {ENV_OVERRIDE}).",
                DOWNLOAD_URL
            ),
            download_url: DOWNLOAD_URL,
        });
    };
    let prepared = prepare_log_path_with(log_path, crate::owlet::convert);
    let cmd = build_launch_command(&app, &prepared.path);
    spawn_detached(&cmd).map_err(|err| OpenError::SpawnFailed {
        app: app.clone(),
        log_path: prepared.path.clone(),
        message: format!("Couldn't start {}: {err}", app.display_name()),
    })?;
    Ok(OpenOutcome {
        app,
        opened_path: prepared.path,
        converted_from_hoot: prepared.converted_from_hoot,
        hoot_fallback_note: prepared.fallback_note,
    })
}

fn spawn_detached(cmd: &LaunchCommand) -> std::io::Result<()> {
    Command::new(&cmd.program)
        .args(&cmd.args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

/// Open the AdvantageScope download page in the user's default web browser.
pub fn open_download_page() {
    #[cfg(windows)]
    {
        let _ = Command::new("rundll32.exe")
            .args(["url.dll,FileProtocolHandler", DOWNLOAD_URL])
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("open").arg(DOWNLOAD_URL).spawn();
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        let _ = Command::new("xdg-open").arg(DOWNLOAD_URL).spawn();
    }
}

// --- Session / Failure -> Log File, Timestamp, and Signals resolution ------------------------

/// Everything needed to open a Report or Failure in AdvantageScope and copy inspection context.
#[derive(Debug, Clone, PartialEq)]
pub struct LaunchContext {
    /// Resolved log file (`.wpilog`, or `.hoot` if no `.wpilog` is present).
    pub log_path: Option<PathBuf>,
    /// Human-readable Match or Prematch label (e.g. `"2026cawr Q12"` or `"SelfTest"`).
    pub session_label: String,
    /// Failure title when launched from a specific Failure card.
    pub failure_title: Option<String>,
    /// Formatted match-clock stretches (e.g. `"Auto 0:04"`, `"Teleop 0:45 for 3 s"`).
    pub match_times: Vec<String>,
    /// First failure offset in seconds on the Match/Prematch clock (0 = first enable).
    pub first_match_s: Option<f64>,
    /// First failure timestamp in seconds on the `.wpilog` clock, when known.
    pub first_log_s: Option<f64>,
    /// Relevant AdvantageScope / WPILib signal paths to inspect.
    pub signals: Vec<String>,
}

/// Resolve the best log file for `session` / `report`, optionally targeting a specific
/// `failure_offset_s` (seconds from first enable) when a Match spans multiple `.wpilog` files.
pub fn resolve_session_log(
    session: &SessionEntry,
    report: Option<&SavedReport>,
    failure_offset_s: Option<f64>,
) -> Option<PathBuf> {
    let dir = &session.path;
    let timeline = Timeline::load(dir);

    // 1. Exact log files recorded on newer SavedReports.
    if let Some(rep) = report {
        let recorded: Vec<PathBuf> = rep
            .log_files
            .iter()
            .map(|name| {
                let p = PathBuf::from(name);
                if p.is_absolute() {
                    p
                } else {
                    dir.join(p)
                }
            })
            .filter(|p| p.is_file())
            .collect();
        if !recorded.is_empty() {
            return pick_piece_for_offset(
                &recorded,
                timeline.as_ref(),
                session,
                rep,
                failure_offset_s,
            );
        }
    }

    // 2. Match against `timeline.json` in Day folders (works retroactively for all existing Reports).
    if let Some(tl) = &timeline {
        if let Some(tr) = find_timeline_report(tl, session, report) {
            if let Some(path) =
                log_from_timeline_window(dir, tl, tr, report, failure_offset_s)
            {
                return Some(path);
            }
        }
    }

    // 3. Fallback: direct scan of `session.path` (legacy session folder or Day without timeline.json).
    fallback_dir_log(dir)
}

fn find_timeline_report<'a>(
    tl: &'a Timeline,
    session: &SessionEntry,
    report: Option<&SavedReport>,
) -> Option<&'a TimelineReport> {
    if let Some(file) = &session.report_file {
        if let Some(found) = tl.reports.iter().find(|r| &r.file == file) {
            return Some(found);
        }
    }
    let rep = report?;
    let mut candidates: Vec<&TimelineReport> = tl
        .reports
        .iter()
        .filter(|r| r.kind == rep.kind)
        .filter(|r| {
            if rep.kind == "postmatch" {
                r.match_number == rep.match_number
                    && (rep.event.is_none() || r.event == rep.event)
            } else {
                true
            }
        })
        .collect();
    if candidates.is_empty() {
        return None;
    }
    if rep.kind == "prematch" {
        if let Some(mode) = &rep.utility_mode {
            let needle = sanitize_for_filename(mode);
            let mode_matches: Vec<&TimelineReport> = candidates
                .iter()
                .copied()
                .filter(|r| r.file.to_ascii_lowercase().contains(&needle))
                .collect();
            if !mode_matches.is_empty() {
                candidates = mode_matches;
            }
        }
    }
    if let Some(ended) = session.ended_unix {
        candidates.sort_by_key(|r| (r.end.unwrap_or(r.start) - ended).abs());
    }
    candidates.first().copied()
}

fn sanitize_for_filename(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .trim_matches('-')
        .to_ascii_lowercase()
}

fn log_from_timeline_window(
    dir: &Path,
    tl: &Timeline,
    tr: &TimelineReport,
    report: Option<&SavedReport>,
    failure_offset_s: Option<f64>,
) -> Option<PathBuf> {
    let win_start = tr.start;
    let win_end = tr.end.unwrap_or(tr.start).max(tr.start);
    let pad = 5;

    let collect_kind = |want_wpilog: bool| -> Vec<(&TimelineFile, PathBuf)> {
        tl.files
            .iter()
            .filter(|f| {
                let lower = f.name.to_ascii_lowercase();
                if want_wpilog {
                    f.kind == "akit" || lower.ends_with(".wpilog")
                } else {
                    f.kind == "hoot" || lower.ends_with(".hoot")
                }
            })
            .filter(|f| {
                let fs = f.start;
                let fe = f.end.unwrap_or(f.start).max(f.start);
                fe >= win_start - pad && fs <= win_end + pad
            })
            .filter_map(|f| {
                let path = dir.join(&f.name);
                path.is_file().then_some((f, path))
            })
            .collect()
    };

    let matches = {
        let wpilogs = collect_kind(true);
        if !wpilogs.is_empty() {
            wpilogs
        } else {
            collect_kind(false)
        }
    };
    if matches.is_empty() {
        return None;
    }
    if matches.len() == 1 {
        return Some(matches[0].1.clone());
    }

    if let Some(target_unix) = estimate_failure_unix(tr, report, failure_offset_s) {
        if let Some((_, path)) = matches.iter().find(|(f, _)| {
            let fe = f.end.unwrap_or(f.start).max(f.start);
            target_unix >= f.start - 2 && target_unix <= fe + 2
        }) {
            return Some(path.clone());
        }
    }

    matches
        .into_iter()
        .max_by_key(|(f, _)| {
            let fe = f.end.unwrap_or(f.start).max(f.start);
            let overlap = (fe.min(win_end) - f.start.max(win_start)).max(0);
            (overlap, std::cmp::Reverse(f.start))
        })
        .map(|(_, path)| path)
}

fn pick_piece_for_offset(
    recorded: &[PathBuf],
    timeline: Option<&Timeline>,
    session: &SessionEntry,
    report: &SavedReport,
    failure_offset_s: Option<f64>,
) -> Option<PathBuf> {
    if recorded.len() == 1 {
        return Some(recorded[0].clone());
    }
    if let (Some(tl), Some(offset)) = (timeline, failure_offset_s) {
        if let Some(tr) = find_timeline_report(tl, session, Some(report)) {
            if let Some(target_unix) = estimate_failure_unix(tr, Some(report), Some(offset)) {
                for p in recorded {
                    if let Some((s, e)) = tl.file_span(p) {
                        if target_unix >= s - 2 && target_unix <= e.max(s) + 2 {
                            return Some(p.clone());
                        }
                    }
                }
            }
        }
    }
    recorded.first().cloned()
}

fn estimate_failure_unix(
    tr: &TimelineReport,
    report: Option<&SavedReport>,
    failure_offset_s: Option<f64>,
) -> Option<i64> {
    let offset = failure_offset_s?;
    // MatchClock 0:00 is first enable, which is usually shortly after `tr.start` (FMS attach).
    // When `tr.end` and `clock.length_s` are both known, `tr.end - clock.length_s` is a tighter
    // estimate of first enable than `tr.start` (which includes disabled queue time).
    let base = match (tr.end, report.and_then(|r| r.clock)) {
        (Some(end), Some(clock)) if end >= tr.start => {
            let est = end - clock.length_s.round() as i64;
            est.max(tr.start)
        }
        _ => tr.start,
    };
    Some(base + offset.round() as i64)
}

fn fallback_dir_log(dir: &Path) -> Option<PathBuf> {
    let entries = fs::read_dir(dir).ok()?;
    let mut akit = Vec::new();
    let mut wpilog = Vec::new();
    let mut hoot = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if name.ends_with(".wpilog") {
            if name.starts_with("akit_") {
                akit.push(path);
            } else {
                wpilog.push(path);
            }
        } else if name.ends_with(".hoot") {
            hoot.push(path);
        }
    }
    akit.sort();
    wpilog.sort();
    hoot.sort();
    akit.pop().or_else(|| wpilog.pop()).or_else(|| hoot.pop())
}

/// Resolve relevant AdvantageScope signal paths for a Failure, using saved `failure.fields`,
/// active `Ruleset` + `Names` lookup (narrowed to failing lanes when possible), and path tokens
/// found in `failure.detail`.
pub fn resolve_failure_signals(
    failure: &SavedFailure,
    ruleset: Option<&Ruleset>,
    names: Option<&Names>,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let push_unique = |out: &mut Vec<String>, s: String| {
        if !s.is_empty() && !out.iter().any(|e| e == &s) {
            out.push(s);
        }
    };

    for f in &failure.fields {
        push_unique(&mut out, f.clone());
    }

    if out.is_empty() {
        if let (Some(rule_id), Some(rs)) = (failure.rule_id.as_deref(), ruleset) {
            let all = rs.rule_fields(rule_id, names);
            if !failure.lanes.is_empty() {
                let matched: Vec<String> = all
                    .iter()
                    .filter(|field| {
                        let label = names
                            .map(|n| n.field(field))
                            .unwrap_or_else(|| fallback_leaf(field));
                        failure
                            .lanes
                            .iter()
                            .any(|l| l.name == label || l.name == **field)
                    })
                    .cloned()
                    .collect();
                if !matched.is_empty() {
                    for f in matched {
                        push_unique(&mut out, f);
                    }
                } else {
                    for f in all {
                        push_unique(&mut out, f);
                    }
                }
            } else {
                for f in all {
                    push_unique(&mut out, f);
                }
            }
        }
    }

    for token in extract_slash_paths(&failure.detail) {
        push_unique(&mut out, token);
    }

    if out.is_empty() {
        for lane in &failure.lanes {
            push_unique(&mut out, lane.name.clone());
        }
    }

    out
}

fn fallback_leaf(field: &str) -> String {
    field
        .trim_start_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(field)
        .to_string()
}

fn extract_slash_paths(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in text.split_whitespace() {
        let tok = raw.trim_matches(|c: char| matches!(c, ',' | ';' | ':' | '(' | ')' | '[' | ']' | '"' | '\''));
        if tok.starts_with('/')
            && tok[1..].contains('/')
            && tok.len() >= 4
            && !out.iter().any(|e| e == tok)
        {
            out.push(tok.to_string());
        }
    }
    out
}

/// Build a `LaunchContext` for a whole Session / Report (no specific Failure).
pub fn resolve_session_context(
    session: &SessionEntry,
    report: Option<&SavedReport>,
    session_label: String,
) -> LaunchContext {
    let log_path = resolve_session_log(session, report, None);
    let first_log_s = report.and_then(|r| r.clock).and_then(|c| c.start_log_s);
    LaunchContext {
        log_path,
        session_label,
        failure_title: None,
        match_times: Vec::new(),
        first_match_s: None,
        first_log_s,
        signals: Vec::new(),
    }
}

/// Build a `LaunchContext` for a specific Failure card (resolving its log piece, timestamp, and signals).
pub fn resolve_failure_context(
    session: &SessionEntry,
    report: &SavedReport,
    failure: &SavedFailure,
    session_label: String,
    deploy: Option<&Path>,
) -> LaunchContext {
    let loaded = deploy.and_then(|d| report::load_deploy(d).ok());
    let ruleset = loaded.as_ref().map(|(rs, _)| rs);
    let names = loaded.as_ref().map(|(_, n)| n);
    resolve_failure_context_with(session, report, failure, session_label, ruleset, names)
}

/// Pure-deploy variant of [`resolve_failure_context`] for tests and callers that already loaded rules.
pub fn resolve_failure_context_with(
    session: &SessionEntry,
    report: &SavedReport,
    failure: &SavedFailure,
    session_label: String,
    ruleset: Option<&Ruleset>,
    names: Option<&Names>,
) -> LaunchContext {
    let first_match_s = failure
        .when
        .iter()
        .map(|s| s[0])
        .reduce(f64::min)
        .or_else(|| {
            failure
                .lanes
                .iter()
                .flat_map(|l| l.when.iter().map(|s| s[0]))
                .reduce(f64::min)
        });
    let first_log_s = report
        .clock
        .and_then(|c| c.start_log_s)
        .zip(first_match_s)
        .map(|(base, off)| ((base + off) * 10.0).round() / 10.0);
    let match_times = match report.clock {
        Some(clock) if !failure.when.is_empty() => format_spans(&clock, &failure.when),
        _ => Vec::new(),
    };
    let log_path = resolve_session_log(session, Some(report), first_match_s);
    let signals = resolve_failure_signals(failure, ruleset, names);

    LaunchContext {
        log_path,
        session_label,
        failure_title: Some(failure.title.clone()),
        match_times,
        first_match_s,
        first_log_s,
        signals,
    }
}

fn format_mmss(s: f64) -> String {
    let t = s.max(0.0).round() as u64;
    format!("{}:{:02}", t / 60, t % 60)
}

fn format_spans(clock: &MatchClock, spans: &[[f64; 2]]) -> Vec<String> {
    let mut sorted = spans.to_vec();
    sorted.sort_by(|a, b| a[0].total_cmp(&b[0]));
    let mut merged: Vec<[f64; 2]> = Vec::new();
    for s in sorted {
        match merged.last_mut() {
            Some(last) if s[0] <= last[1] + 0.1 => last[1] = last[1].max(s[1]),
            _ => merged.push(s),
        }
    }
    let mut out = Vec::new();
    for s in merged.iter().take(6) {
        let phase = match clock.auto_s {
            Some(a) if s[0] < a => "Auto ",
            Some(_) => "Teleop ",
            None => "",
        };
        let mut label = format!("{phase}{}", format_mmss(s[0]));
        if s[1] - s[0] >= 1.5 {
            label.push_str(&format!(" for {:.0} s", s[1] - s[0]));
        }
        out.push(label);
    }
    if merged.len() > 6 {
        out.push(format!("(+{} more)", merged.len() - 6));
    }
    out
}

/// Format the inspection context (session, failure, log filename, timestamp(s), and signals) for
/// pasting into AdvantageScope's signal filter, Slack/Discord, or pit notes.
pub fn format_clipboard_summary(ctx: &LaunchContext) -> String {
    let mut lines: Vec<String> = Vec::new();
    match &ctx.failure_title {
        Some(title) => lines.push(format!("{} — {title}", ctx.session_label)),
        None => lines.push(ctx.session_label.clone()),
    }
    if let Some(p) = &ctx.log_path {
        let name = p
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| p.display().to_string());
        lines.push(format!("Log: {name}"));
    }
    if !ctx.match_times.is_empty() {
        let mut line = format!("Time: {}", ctx.match_times.join(", "));
        if let Some(log_s) = ctx.first_log_s {
            line.push_str(&format!(" (log ~{log_s:.1}s)"));
        }
        lines.push(line);
    } else if let Some(log_s) = ctx.first_log_s {
        lines.push(format!("Enable time: log ~{log_s:.1}s"));
    }
    if !ctx.signals.is_empty() {
        lines.push("Signals:".to_string());
        for sig in &ctx.signals {
            lines.push(format!("  {sig}"));
        }
    }
    lines.join("\n")
}

/// Compact one-line summary of what was copied to the clipboard for UI confirmation banners.
pub fn short_clipboard_note(ctx: &LaunchContext) -> String {
    let time_part = ctx.match_times.first().cloned().or_else(|| {
        ctx.first_log_s
            .map(|s| format!("log ~{s:.1}s"))
    });
    let sig_part = match ctx.signals.len() {
        0 => None,
        1 => Some("1 signal".to_string()),
        n => Some(format!("{n} signals")),
    };
    match (time_part, sig_part) {
        (Some(t), Some(s)) => format!("copied {t} & {s}"),
        (Some(t), None) => format!("copied {t}"),
        (None, Some(s)) => format!("copied {s}"),
        (None, None) => "copied summary".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::{Lane, MatchClock, SavedFailure, SavedReport, SessionEntry};
    use crate::timeline::{Timeline, TimelineFile, TimelineReport};
    use std::collections::HashSet;

    fn tmp_dir(tag: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "pq-ascope-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn base_report(kind: &str) -> SavedReport {
        SavedReport {
            kind: kind.into(),
            verdict: "red".into(),
            event: Some("2026cawr".into()),
            match_number: Some("Q12".into()),
            utility_mode: None,
            failures: Vec::new(),
            silenced: Vec::new(),
            eval_ms: None,
            wiring: None,
            clock: Some(MatchClock {
                length_s: 150.0,
                auto_s: Some(15.0),
                start_log_s: Some(42.0),
            }),
            measurements: Vec::new(),
            using_builtin_rules: false,
            log_files: Vec::new(),
            deploy: None,
        }
    }

    #[test]
    fn windows_discovery_prefers_override_then_localappdata_then_wpilib_then_assoc() {
        let env = DiscoveryEnv {
            env_override: None,
            local_app_data: Some(PathBuf::from("C:/Users/pit/AppData/Local")),
            program_files: Some(PathBuf::from("C:/Program Files")),
            program_files_x86: None,
            home_dir: None,
            wpilib_year_dirs: vec![
                PathBuf::from("C:/Users/Public/wpilib/2027"),
                PathBuf::from("C:/Users/Public/wpilib/2026"),
            ],
            path_dirs: vec![PathBuf::from("C:/Tools")],
            wpilog_assoc_command: Some(
                r#"C:\Custom\AdvantageScope\AdvantageScope.exe "%1""#.to_string(),
            ),
        };

        // Only WPILib 2026 installed with the WPILib executable name.
        let wpilib_exe =
            PathBuf::from("C:/Users/Public/wpilib/2026/advantagescope/AdvantageScope (WPILib).exe");
        let found = discover_with(
            Platform::Windows,
            &env,
            |p| p == wpilib_exe,
            |_| false,
        );
        assert_eq!(found, Some(AdvantageScopeApp::Executable(wpilib_exe.clone())));

        // When both LocalAppData standalone and WPILib exist, LocalAppData wins.
        let local_exe =
            PathBuf::from("C:/Users/pit/AppData/Local/Programs/advantagescope/AdvantageScope.exe");
        let present: HashSet<PathBuf> = [local_exe.clone(), wpilib_exe.clone()].into();
        let found = discover_with(Platform::Windows, &env, |p| present.contains(p), |_| false);
        assert_eq!(found, Some(AdvantageScopeApp::Executable(local_exe)));

        // When only registry file association exists, that is discovered.
        let assoc_exe = PathBuf::from(r"C:\Custom\AdvantageScope\AdvantageScope.exe");
        let found = discover_with(
            Platform::Windows,
            &env,
            |p| p == assoc_exe,
            |_| false,
        );
        assert_eq!(found, Some(AdvantageScopeApp::Executable(assoc_exe)));

        // Env override beats everything.
        let mut with_override = env.clone();
        let custom = PathBuf::from("D:/Apps/MyAdvantageScope.exe");
        with_override.env_override = Some(custom.clone());
        let found = discover_with(
            Platform::Windows,
            &with_override,
            |p| p == custom || p == wpilib_exe,
            |_| false,
        );
        assert_eq!(found, Some(AdvantageScopeApp::Executable(custom)));
    }

    #[test]
    fn macos_discovery_checks_applications_user_apps_and_wpilib_bundles() {
        let env = DiscoveryEnv {
            env_override: None,
            home_dir: Some(PathBuf::from("/Users/pit")),
            wpilib_year_dirs: vec![PathBuf::from("/Users/pit/wpilib/2026")],
            ..Default::default()
        };

        // WPILib bundle found when /Applications doesn't have it.
        let wpilib_app =
            PathBuf::from("/Users/pit/wpilib/2026/advantagescope/AdvantageScope (WPILib).app");
        let found = discover_with(
            Platform::MacOs,
            &env,
            |_| false,
            |p| p == wpilib_app,
        );
        assert_eq!(found, Some(AdvantageScopeApp::MacBundle(wpilib_app)));

        // /Applications/AdvantageScope.app beats ~/Applications and WPILib.
        let sys_app = PathBuf::from("/Applications/AdvantageScope.app");
        let user_app = PathBuf::from("/Users/pit/Applications/AdvantageScope.app");
        let present: HashSet<PathBuf> = [sys_app.clone(), user_app].into();
        let found = discover_with(Platform::MacOs, &env, |_| false, |p| present.contains(p));
        assert_eq!(found, Some(AdvantageScopeApp::MacBundle(sys_app)));
    }

    #[test]
    fn command_construction_matches_platform_conventions() {
        let log = PathBuf::from("/logs/2026-04-10/akit_26-04-10_14-22-00.wpilog");

        let win = build_launch_command(
            &AdvantageScopeApp::Executable(PathBuf::from(
                r"C:\Users\pit\AppData\Local\Programs\advantagescope\AdvantageScope.exe",
            )),
            &log,
        );
        assert_eq!(
            win.program,
            PathBuf::from(r"C:\Users\pit\AppData\Local\Programs\advantagescope\AdvantageScope.exe")
        );
        assert_eq!(win.args, vec![log.as_os_str().to_os_string()]);

        let mac_bundle = build_launch_command(
            &AdvantageScopeApp::MacBundle(PathBuf::from("/Applications/AdvantageScope.app")),
            &log,
        );
        assert_eq!(mac_bundle.program, PathBuf::from("open"));
        assert_eq!(
            mac_bundle.args,
            vec![
                OsString::from("-a"),
                OsString::from("/Applications/AdvantageScope.app"),
                log.as_os_str().to_os_string(),
            ]
        );

        let mac_name =
            build_launch_command(&AdvantageScopeApp::MacOpenByName("AdvantageScope"), &log);
        assert_eq!(mac_name.program, PathBuf::from("open"));
        assert_eq!(
            mac_name.args,
            vec![
                OsString::from("-a"),
                OsString::from("AdvantageScope"),
                log.as_os_str().to_os_string(),
            ]
        );
    }

    #[test]
    fn parses_quoted_and_unquoted_windows_assoc_commands() {
        assert_eq!(
            parse_assoc_command(
                r#"C:\Users\ryan\AppData\Local\Programs\advantagescope\AdvantageScope.exe "%1""#
            ),
            Some(PathBuf::from(
                r"C:\Users\ryan\AppData\Local\Programs\advantagescope\AdvantageScope.exe"
            ))
        );
        assert_eq!(
            parse_assoc_command(
                r#""C:\Program Files\AdvantageScope (WPILib)\AdvantageScope (WPILib).exe" "%1""#
            ),
            Some(PathBuf::from(
                r"C:\Program Files\AdvantageScope (WPILib)\AdvantageScope (WPILib).exe"
            ))
        );
        assert_eq!(
            parse_assoc_command(
                r#"C:\Users\Public\wpilib\2026\advantagescope\AdvantageScope (WPILib).exe %1"#
            ),
            Some(PathBuf::from(
                r"C:\Users\Public\wpilib\2026\advantagescope\AdvantageScope (WPILib).exe"
            ))
        );
        assert_eq!(parse_assoc_command("   "), None);
    }

    #[test]
    fn parses_reg_exe_default_value() {
        let out = "\r\nHKEY_CURRENT_USER\\Software\\Classes\\.wpilog\r\n    (Default)    REG_SZ    WPILib robot log\r\n\r\n";
        assert_eq!(
            parse_reg_default_value(out),
            Some("WPILib robot log".to_string())
        );
    }

    #[test]
    fn prepare_log_path_converts_hoot_and_falls_back_gracefully() {
        let wpilog = PathBuf::from("/tmp/akit_1.wpilog");
        let prep = prepare_log_path_with(&wpilog, |_| panic!("should not convert wpilog"));
        assert_eq!(prep.path, wpilog);
        assert!(!prep.converted_from_hoot);

        let hoot = PathBuf::from("/tmp/rio_1.hoot");
        let converted = PathBuf::from("/cache/rio_1-123.wpilog");
        let prep_ok = prepare_log_path_with(&hoot, |_| Ok(converted.clone()));
        assert_eq!(prep_ok.path, converted);
        assert!(prep_ok.converted_from_hoot);
        assert!(prep_ok.fallback_note.is_none());

        let prep_fallback =
            prepare_log_path_with(&hoot, |_| Err("no owlet found for C21".into()));
        assert_eq!(prep_fallback.path, hoot);
        assert!(!prep_fallback.converted_from_hoot);
        assert!(prep_fallback
            .fallback_note
            .as_deref()
            .unwrap()
            .contains("C21"));
    }

    #[test]
    fn resolves_log_and_failure_piece_from_timeline_for_existing_reports() {
        let dir = tmp_dir("timeline-resolve");
        let log1 = dir.join("akit_26-04-10_14-00-00.wpilog");
        let log2 = dir.join("akit_26-04-10_14-01-30.wpilog");
        fs::write(&log1, b"WPILOG").unwrap();
        fs::write(&log2, b"WPILOG").unwrap();

        let tl = Timeline {
            day: "2026-04-10".into(),
            files: vec![
                TimelineFile {
                    name: "akit_26-04-10_14-00-00.wpilog".into(),
                    kind: "akit".into(),
                    start: 1000,
                    end: Some(1080),
                    size: 6,
                    name_zone_s: None,
                    shifted_s: None,
                    deploy: None,
                },
                TimelineFile {
                    name: "akit_26-04-10_14-01-30.wpilog".into(),
                    kind: "akit".into(),
                    start: 1090,
                    end: Some(1170),
                    size: 6,
                    name_zone_s: None,
                    shifted_s: None,
                    deploy: None,
                },
            ],
            deploys: Vec::new(),
            reports: vec![TimelineReport {
                file: "postmatch-2026cawr-Q12.json".into(),
                kind: "postmatch".into(),
                event: Some("2026cawr".into()),
                match_number: Some("Q12".into()),
                start: 1010,
                end: Some(1160),
            }],
            clock: 2,
        };
        tl.save(&dir).unwrap();

        let rep = base_report("postmatch");
        let entry = SessionEntry {
            path: dir.clone(),
            label: "2026cawr Q12".into(),
            kind: "Match".into(),
            prematch: None,
            postmatch: Some(rep.clone()),
            ended_unix: Some(1160),
            report_file: Some("postmatch-2026cawr-Q12.json".into()),
        };

        // Failure at 20s into match (unix ~1030) resolves to first piece (1000..1080).
        let early = resolve_session_log(&entry, Some(&rep), Some(20.0));
        assert_eq!(early, Some(log1));

        // Failure at 110s into match (unix ~1120) resolves to second piece (1090..1170).
        let late = resolve_session_log(&entry, Some(&rep), Some(110.0));
        assert_eq!(late, Some(log2));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolves_hoot_fallback_when_no_wpilog_present() {
        let dir = tmp_dir("hoot-fallback");
        let hoot = dir.join("rio_2026-04-10_14-00-00.hoot");
        fs::write(&hoot, b"HOOT").unwrap();

        let rep = base_report("prematch");
        let entry = SessionEntry {
            path: dir.clone(),
            label: "SelfTest".into(),
            kind: "Prematch".into(),
            prematch: Some(rep.clone()),
            postmatch: None,
            ended_unix: Some(1000),
            report_file: None,
        };

        assert_eq!(resolve_session_log(&entry, Some(&rep), None), Some(hoot));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolves_failure_signals_narrows_to_failing_lanes_and_formats_clipboard() {
        let dir = tmp_dir("signals");
        let log = dir.join("akit_26-04-10_14-22-00.wpilog");
        fs::write(&log, b"WPILOG").unwrap();

        let ruleset = report::parse_ruleset(
            r#"
name: test
enabled_field: /DriverStation/Enabled
rules:
  - id: motors
    title: Motors Connected
    fields:
      - /Drive/Module0/DriveConnected
      - /Shooter/FlywheelTalonConnected
    check: always_true
"#,
        )
        .unwrap();
        let names = report::parse_names(
            r#"
devices:
  - name: Front Left Drive
    fields: [/Drive/Module0/DriveConnected]
  - name: Shooter Flywheel
    fields: [/Shooter/FlywheelTalonConnected]
"#,
        )
        .unwrap();

        let mut rep = base_report("postmatch");
        rep.log_files = vec!["akit_26-04-10_14-22-00.wpilog".into()];
        let failure = SavedFailure {
            rule_id: Some("motors".into()),
            title: "Motors Connected".into(),
            detail: "Shooter Flywheel disconnected".into(),
            note: None,
            cause: None,
            wiring: false,
            when: vec![[45.0, 48.0]],
            lanes: vec![Lane {
                name: "Shooter Flywheel".into(),
                when: vec![[45.0, 48.0]],
            }],
            fields: Vec::new(), // Simulate older report without saved fields
        };
        let entry = SessionEntry {
            path: dir.clone(),
            label: "2026cawr Q12".into(),
            kind: "Match".into(),
            prematch: None,
            postmatch: Some(rep.clone()),
            ended_unix: Some(1200),
            report_file: None,
        };

        let ctx = resolve_failure_context_with(
            &entry,
            &rep,
            &failure,
            "2026cawr Q12".into(),
            Some(&ruleset),
            Some(&names),
        );
        assert_eq!(ctx.log_path, Some(log));
        assert_eq!(ctx.first_match_s, Some(45.0));
        assert_eq!(ctx.first_log_s, Some(87.0));
        assert_eq!(ctx.signals, vec!["/Shooter/FlywheelTalonConnected"]);

        let clip = format_clipboard_summary(&ctx);
        assert!(clip.contains("2026cawr Q12 — Motors Connected"), "{clip}");
        assert!(clip.contains("Log: akit_26-04-10_14-22-00.wpilog"), "{clip}");
        assert!(clip.contains("Teleop 0:45 for 3 s (log ~87.0s)"), "{clip}");
        assert!(clip.contains("/Shooter/FlywheelTalonConnected"), "{clip}");
        assert_eq!(
            short_clipboard_note(&ctx),
            "copied Teleop 0:45 for 3 s & 1 signal"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn collect_wpilib_year_dirs_orders_newest_stable_first() {
        let root = tmp_dir("wpilib-years");
        fs::create_dir_all(root.join("2025")).unwrap();
        fs::create_dir_all(root.join("2026")).unwrap();
        fs::create_dir_all(root.join("2027_alpha7")).unwrap();
        fs::create_dir_all(root.join("visualvm_221")).unwrap();

        let years = collect_wpilib_year_dirs(&[root.clone()]);
        let names: Vec<String> = years
            .iter()
            .filter_map(|p| p.file_name().and_then(|n| n.to_str()).map(str::to_string))
            .collect();
        assert_eq!(names, vec!["2027_alpha7", "2026", "2025"]);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn ignores_non_advantagescope_wpilog_association() {
        let env = DiscoveryEnv {
            wpilog_assoc_command: Some(r#""C:\Windows\notepad.exe" "%1""#.into()),
            ..Default::default()
        };
        let found = discover_with(Platform::Windows, &env, |_| true, |_| true);
        assert_eq!(found, None);
    }

    #[test]
    fn macos_app_override_uses_bundle_and_linux_discovers_on_path() {
        let mac_env = DiscoveryEnv {
            env_override: Some(PathBuf::from("/Custom/AdvantageScope.app")),
            ..Default::default()
        };
        let found = discover_with(
            Platform::MacOs,
            &mac_env,
            |_| false,
            |p| p == Path::new("/Custom/AdvantageScope.app"),
        );
        assert_eq!(
            found,
            Some(AdvantageScopeApp::MacBundle(PathBuf::from(
                "/Custom/AdvantageScope.app"
            )))
        );

        let linux_bin = PathBuf::from("/usr/local/bin/advantagescope");
        let linux_env = DiscoveryEnv {
            path_dirs: vec![PathBuf::from("/usr/local/bin")],
            ..Default::default()
        };
        let found = discover_with(Platform::Linux, &linux_env, |p| p == linux_bin, |_| false);
        assert_eq!(found, Some(AdvantageScopeApp::Executable(linux_bin)));
    }

    #[test]
    fn resolves_prematch_report_by_utility_mode_and_timestamp() {
        let dir = tmp_dir("prematch-resolve");
        let log1 = dir.join("akit_26-04-10_09-00-00.wpilog");
        let log2 = dir.join("akit_26-04-10_10-00-00.wpilog");
        fs::write(&log1, b"WPILOG").unwrap();
        fs::write(&log2, b"WPILOG").unwrap();

        let tl = Timeline {
            day: "2026-04-10".into(),
            files: vec![
                TimelineFile {
                    name: "akit_26-04-10_09-00-00.wpilog".into(),
                    kind: "akit".into(),
                    start: 500,
                    end: Some(600),
                    size: 6,
                    name_zone_s: None,
                    shifted_s: None,
                    deploy: None,
                },
                TimelineFile {
                    name: "akit_26-04-10_10-00-00.wpilog".into(),
                    kind: "akit".into(),
                    start: 900,
                    end: Some(1000),
                    size: 6,
                    name_zone_s: None,
                    shifted_s: None,
                    deploy: None,
                },
            ],
            deploys: Vec::new(),
            reports: vec![
                TimelineReport {
                    file: "prematch-SelfTest.json".into(),
                    kind: "prematch".into(),
                    event: None,
                    match_number: None,
                    start: 510,
                    end: Some(590),
                },
                TimelineReport {
                    file: "prematch-SelfTest-2.json".into(),
                    kind: "prematch".into(),
                    event: None,
                    match_number: None,
                    start: 910,
                    end: Some(990),
                },
            ],
            clock: 2,
        };
        tl.save(&dir).unwrap();

        let mut rep = base_report("prematch");
        rep.event = None;
        rep.match_number = None;
        rep.utility_mode = Some("SelfTest".into());
        let entry = SessionEntry {
            path: dir.clone(),
            label: "SelfTest".into(),
            kind: "Prematch".into(),
            prematch: Some(rep.clone()),
            postmatch: None,
            ended_unix: Some(992),
            report_file: None,
        };
        assert_eq!(resolve_session_log(&entry, Some(&rep), None), Some(log2));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn extracts_slash_paths_from_detail_and_deserializes_legacy_reports() {
        let legacy_json = r#"{
            "kind": "postmatch",
            "verdict": "red",
            "event": "2026cawr",
            "match_number": "Q5",
            "utility_mode": null,
            "failures": [{
                "rule_id": "cameras",
                "title": "Cameras Disconnected",
                "detail": "/Vision/Camera0/Connected: false, /Vision/Camera1/Connected (offline)",
                "note": null
            }],
            "clock": { "length_s": 150.0, "auto_s": 15.0 }
        }"#;
        let parsed: SavedReport = serde_json::from_str(legacy_json).unwrap();
        assert!(parsed.log_files.is_empty());
        assert_eq!(parsed.clock.unwrap().start_log_s, None);
        let sigs = resolve_failure_signals(&parsed.failures[0], None, None);
        assert_eq!(
            sigs,
            vec!["/Vision/Camera0/Connected", "/Vision/Camera1/Connected"]
        );
    }
}
