//! Sync as a background process: `penguin-quality sync --background`, started at Windows login
//! (and by the app if it isn't running), so Log Files reach the Library and the Cloud with the
//! window closed. The app attaches to it through two files in the app data folder:
//!
//! - `sync-status.json`: the live status, rewritten when it changes and every few seconds as a
//!   heartbeat.
//! - `sync-backup-now`: "Back up now" pressed; Sync deletes it when it starts the backup.
//!
//! `sync.lock` is held open for the life of the process, so only one Sync runs per app data folder.
//! The installer (and the updater) stop it by killing the process: each Log File
//! copy goes through a temporary name and a rename, so that is safe at any moment.

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::settings;
use crate::sync::LiveStatus;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// The status file older than this means Sync isn't running (or is stuck).
const STALE_AFTER: Duration = Duration::from_secs(20);
const HEARTBEAT: Duration = Duration::from_secs(5);
/// How long the app waits between tries to start Sync.
const RESTART_EVERY: Duration = Duration::from_secs(30);
const LOG_MAX_BYTES: u64 = 4 * 1024 * 1024;

pub fn status_path() -> PathBuf {
    settings::app_data_dir().join("sync-status.json")
}

pub fn open_files_path() -> PathBuf {
    settings::app_data_dir().join("sync-open.json")
}

fn lock_path() -> PathBuf {
    settings::app_data_dir().join("sync.lock")
}

fn backup_request_path() -> PathBuf {
    settings::app_data_dir().join("sync-backup-now")
}

pub fn log_path() -> PathBuf {
    settings::app_data_dir().join("sync.log")
}

/// Held for as long as this process is the one Sync.
pub struct SyncLock {
    _file: fs::File,
}

impl SyncLock {
    pub fn acquire() -> Result<Self> {
        let path = lock_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        match open_exclusive(&path) {
            Ok(mut file) => {
                use std::io::Write;
                let _ = file.set_len(0);
                let _ = write!(file, "{}", std::process::id());
                Ok(Self { _file: file })
            }
            Err(_) => Err(
                "Sync is already running (it starts at login and keeps running \
                           in the background)"
                    .into(),
            ),
        }
    }
}

/// Open for writing, letting others only read. Windows refuses a second writer until the
/// holder exits, crash included.
fn open_exclusive(path: &Path) -> std::io::Result<fs::File> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        opts.share_mode(FILE_SHARE_READ);
    }
    let file = opts.open(path)?;
    #[cfg(not(windows))]
    file.try_lock().map_err(std::io::Error::from)?;
    Ok(file)
}

/// Some Sync holds the lock.
pub fn is_running() -> bool {
    let path = lock_path();
    if !path.exists() {
        return false;
    }
    open_exclusive(&path).is_err()
}

fn pause_path() -> PathBuf {
    settings::app_data_dir().join("sync-update.lock")
}

/// While the updater holds this file, Sync exits between cycles and the GUI cannot
/// respawn it. Drop after swap or rollback, then call start with the installed exe.
/// An updater crash releases the lock automatically.
pub fn pause_for_update(timeout: Duration) -> Result<fs::File> {
    fs::create_dir_all(settings::app_data_dir())?;
    let pause = open_exclusive(&pause_path())?;
    let started = Instant::now();
    while is_running() {
        if started.elapsed() >= timeout {
            return Err("Sync is still busy".into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(pause)
}

pub fn update_pending() -> bool {
    let path = pause_path();
    path.exists() && open_exclusive(&path).is_err()
}

pub fn request_backup_now() {
    let path = backup_request_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(path, b"");
}

/// "Back up now" was pressed in the app since the last check.
pub fn take_backup_request() -> bool {
    fs::remove_file(backup_request_path()).is_ok()
}

#[derive(Serialize, Deserialize)]
struct StatusFile {
    pid: u32,
    /// Unix seconds when written; the heartbeat.
    written: u64,
    status: LiveStatus,
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn write_status(status: &LiveStatus) {
    let file = StatusFile {
        pid: std::process::id(),
        written: unix_now(),
        status: status.clone(),
    };
    let Ok(text) = serde_json::to_string(&file) else {
        return;
    };
    let path = status_path();
    let tmp = path.with_extension("tmp");
    if fs::write(&tmp, text).is_ok() {
        let _ = fs::rename(&tmp, &path);
    }
}

/// The running Sync's status, or None when it isn't running.
fn read_status() -> Option<LiveStatus> {
    let text = fs::read_to_string(status_path()).ok()?;
    let file: StatusFile = serde_json::from_str(&text).ok()?;
    let age = unix_now().saturating_sub(file.written);
    let owner = fs::read_to_string(lock_path()).ok()?;
    (age <= STALE_AFTER.as_secs() && owner == file.pid.to_string() && is_running())
        .then_some(file.status)
}

/// The background process: log to `sync.log`, publish status, run Sync until killed.
pub fn run(watch: impl FnOnce(Arc<Mutex<LiveStatus>>) -> Result<()>) -> Result<ExitCode> {
    redirect_output_to_log();
    let status = Arc::new(Mutex::new(LiveStatus::default()));
    {
        let status = Arc::clone(&status);
        std::thread::spawn(move || {
            let mut last: Option<String> = None;
            let mut last_write = Instant::now() - HEARTBEAT;
            loop {
                let snapshot = status.lock().map(|s| s.clone()).unwrap_or_default();
                let text = serde_json::to_string(&snapshot).ok();
                if text != last || last_write.elapsed() >= HEARTBEAT {
                    write_status(&snapshot);
                    last = text;
                    last_write = Instant::now();
                }
                std::thread::sleep(Duration::from_millis(250));
            }
        });
    }
    match watch(status) {
        Ok(()) => Ok(ExitCode::SUCCESS),
        Err(err) => {
            println!("sync stopped: {err}");
            Err(err)
        }
    }
}

/// No console in the background: send `println!` to `sync.log` instead.
fn redirect_output_to_log() {
    let path = log_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if path.metadata().is_ok_and(|m| m.len() > LOG_MAX_BYTES) {
        let _ = fs::rename(&path, path.with_extension("log.old"));
    }
    let Ok(file) = fs::OpenOptions::new().create(true).append(true).open(&path) else {
        return;
    };
    #[cfg(windows)]
    {
        use std::os::windows::io::IntoRawHandle;
        #[link(name = "kernel32")]
        extern "system" {
            fn FreeConsole() -> i32;
            fn SetStdHandle(which: u32, handle: *mut core::ffi::c_void) -> i32;
        }
        const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
        const STD_ERROR_HANDLE: u32 = -12i32 as u32;
        let handle = file.into_raw_handle();
        // SAFETY: plain Win32 calls; the handle is leaked on purpose and lives as long as the
        // process.
        unsafe {
            FreeConsole();
            SetStdHandle(STD_OUTPUT_HANDLE, handle as _);
            SetStdHandle(STD_ERROR_HANDLE, handle as _);
        }
    }
    #[cfg(not(windows))]
    drop(file);
    println!(
        "--- Sync started {} (pid {}) ---",
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
        std::process::id()
    );
}

/// The command Windows runs at login (and the app runs if Sync isn't running): `conhost
/// --headless` gives the console program a console nobody sees, so no window flashes up and
/// Windows Terminal doesn't open one.
pub fn login_command(exe: &Path) -> String {
    format!(
        "conhost.exe --headless \"{}\" sync --background",
        exe.display()
    )
}

/// Register the installed binary for this Windows user. Reinstall updates the same value.
pub fn install(exe: &Path) -> Result<()> {
    let output = std::process::Command::new("reg.exe")
        .args([
            "add",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
            "/v",
            "PenguinQualitySync",
            "/t",
            "REG_SZ",
            "/d",
            &login_command(exe),
            "/f",
        ])
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "registering Sync at login: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    start(exe)
}

/// Also used after replacing the installed executable. Never inherit the installer's pipes.
pub fn start(exe: &Path) -> Result<()> {
    use std::process::{Command, Stdio};
    if is_running() || update_pending() {
        return Ok(());
    }
    let mut cmd = Command::new(exe);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd.args(["sync", "--background"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

/// The exe the app starts Sync from: the installed copy when there is one, so a Sync started
/// by a development build never locks `target\`.
fn sync_exe() -> Option<PathBuf> {
    let name = if cfg!(windows) {
        "penguin-quality.exe"
    } else {
        "penguin-quality"
    };
    let installed = settings::install_dir().join(name);
    if installed.is_file() {
        return Some(installed);
    }
    std::env::current_exe().ok()
}

/// The app's side: keep `live` filled from the running Sync, starting Sync when it isn't
/// running. Fields the app sets itself (the LED word after it publishes) are kept until Sync
/// reports a new one.
pub fn attach(live: Arc<Mutex<LiveStatus>>) {
    std::thread::spawn(move || {
        let mut last_start: Option<Instant> = None;
        let mut sync_led: Option<String> = None;
        loop {
            match read_status() {
                Some(fresh) => {
                    if let Ok(mut st) = live.lock() {
                        let led = if fresh.last_led != sync_led {
                            fresh.last_led.clone()
                        } else {
                            st.last_led.clone()
                        };
                        sync_led = fresh.last_led.clone();
                        *st = fresh;
                        st.last_led = led;
                    }
                }
                None => {
                    if let Ok(mut st) = live.lock() {
                        st.phase = "Starting Sync…".into();
                    }
                    if last_start.is_none_or(|t| t.elapsed() >= RESTART_EVERY) {
                        last_start = Some(Instant::now());
                        if !is_running() && !update_pending() {
                            if let Some(exe) = sync_exe() {
                                if let Err(err) = start(&exe) {
                                    eprintln!("sync: {err}");
                                }
                            }
                        }
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_holder_of_the_lock() {
        let dir = std::env::temp_dir().join("pq-sync-lock");
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("sync.lock");
        let first = open_exclusive(&path).unwrap();
        if cfg!(windows) {
            assert!(open_exclusive(&path).is_err());
        }
        drop(first);
        assert!(open_exclusive(&path).is_ok());
    }

    #[test]
    fn login_command_quotes_the_exe() {
        assert_eq!(
            login_command(Path::new(
                r"C:\Users\Ryan Le\PenguinQuality\bin\penguin-quality.exe"
            )),
            r#"conhost.exe --headless "C:\Users\Ryan Le\PenguinQuality\bin\penguin-quality.exe" sync --background"#
        );
    }
}
