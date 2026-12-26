//! Local diagnostics, crash capture, rotating activity log, and one-click `.zip` bug-report export.
//!
//! Everything stays strictly on-device until the user explicitly clicks **Export diagnostics** or
//! **Send to team Drive**. OAuth tokens (`gdrive-auth.json`, `google-oauth.json`) are never
//! included in exported bundles.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use flate2::write::DeflateEncoder;
use flate2::{Compression, Crc};
use serde_json::{json, Value};

use crate::settings;
use crate::sync;
use crate::update::VERSION;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

const ACTIVITY_MAX_BYTES: u64 = 2 * 1024 * 1024;
const SYNC_LOG_TAIL_BYTES: usize = 512 * 1024;

static ACTIVITY_LOCK: Mutex<()> = Mutex::new(());

pub fn activity_log_path() -> PathBuf {
    settings::app_data_dir().join("activity.jsonl")
}

pub fn crashes_dir() -> PathBuf {
    settings::app_data_dir().join("crashes")
}

pub fn crash_count() -> usize {
    fs::read_dir(crashes_dir())
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_file())
        .count()
}

/// Install a panic hook that persists crashes with backtraces into `%LOCALAPPDATA%\PenguinQuality\crashes`
/// and appends a `panic` event to `activity.jsonl`.
pub fn install_panic_hook(role: &'static str) {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown".into());
        let message = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "non-string panic payload".into()
        };
        let bt = std::backtrace::Backtrace::force_capture();
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
        let body = format!(
            "Penguin Quality {VERSION} ({role}) panic at {stamp}\n\
             OS: {} ({})\n\
             Location: {location}\n\
             Message: {message}\n\n\
             Backtrace:\n{bt}\n",
            std::env::consts::OS,
            std::env::consts::ARCH,
        );
        let dir = crashes_dir();
        if fs::create_dir_all(&dir).is_ok() {
            let file = dir.join(format!("crash-{stamp}-{role}.txt"));
            let _ = fs::write(file, &body);
        }
        record(
            "panic",
            json!({ "role": role, "location": location, "message": message }),
        );
        prev(info);
    }));
}

/// Append one compact diagnostic event line to `activity.jsonl` (auto-rotates at 2 MiB).
pub fn record(kind: &str, data: Value) {
    let Ok(_guard) = ACTIVITY_LOCK.lock() else {
        return;
    };
    let path = activity_log_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if path.metadata().is_ok_and(|m| m.len() > ACTIVITY_MAX_BYTES) {
        let _ = fs::rename(&path, path.with_extension("jsonl.old"));
    }
    let ts_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let mut obj = serde_json::Map::new();
    obj.insert("ts_ms".into(), json!(ts_ms));
    obj.insert("v".into(), json!(VERSION));
    obj.insert("kind".into(), json!(kind));
    if let Value::Object(extra) = data {
        for (k, v) in extra {
            obj.insert(k, v);
        }
    } else if !data.is_null() {
        obj.insert("data".into(), data);
    }
    let Ok(line) = serde_json::to_string(&Value::Object(obj)) else {
        return;
    };
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{line}");
    }
}

pub fn default_bundle_filename() -> String {
    let host = computer_name();
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    format!("penguin-quality-diagnostics-{host}-{stamp}.zip")
}

fn computer_name() -> String {
    let raw = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "laptop".into());
    let clean: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if clean.is_empty() {
        "laptop".into()
    } else {
        clean
    }
}

/// Build a sanitized diagnostic `.zip` bundle at `dest`.
/// Never includes OAuth tokens (`gdrive-auth.json`, `google-oauth.json`) or raw `.wpilog`/`.hoot` blobs.
pub fn export_bundle(dest: &Path, include_latest_day: bool) -> Result<u64> {
    export_bundle_from(
        &settings::app_data_dir(),
        &sync::library_dir(),
        dest,
        include_latest_day,
    )
}

fn export_bundle_from(
    app_dir: &Path,
    lib_dir: &Path,
    dest: &Path,
    include_latest_day: bool,
) -> Result<u64> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut zip = ZipBuilder::new();
    let saved = settings::load();

    // 1. System & environment summary.
    let cloud_mode = if saved.cloud_off {
        "off"
    } else if crate::gdrive::is_signed_in() {
        "google_drive_api"
    } else {
        "mounted_folder"
    };
    let sys_info = json!({
        "version": VERSION,
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "computer": computer_name(),
        "exported_at": chrono::Local::now().to_rfc3339(),
        "exe": std::env::current_exe().ok().map(|p| p.display().to_string()),
        "app_data_dir": app_dir.display().to_string(),
        "library_dir": lib_dir.display().to_string(),
        "cloud_mode": cloud_mode,
        "google_signed_in": crate::gdrive::is_signed_in(),
        "sync_running": crate::background::is_running(),
        "crash_count": crash_count(),
    });
    zip.add_file(
        "system-info.json",
        serde_json::to_string_pretty(&sys_info)?.as_bytes(),
    )?;

    // 2. Sanitized settings (pure Settings struct — no secrets/tokens live in Settings).
    if let Ok(text) = serde_json::to_string_pretty(&saved) {
        zip.add_file("settings.json", text.as_bytes())?;
    }

    // 3. Live Sync status.
    if let Ok(bytes) = fs::read(app_dir.join("sync-status.json")) {
        zip.add_file("sync-status.json", &bytes)?;
    }

    // 4. Rotating activity logs.
    if let Ok(bytes) = fs::read(app_dir.join("activity.jsonl")) {
        zip.add_file("activity.jsonl", &bytes)?;
    }
    if let Ok(bytes) = fs::read(app_dir.join("activity.jsonl.old")) {
        zip.add_file("activity.jsonl.old", &bytes)?;
    }

    // 5. Tail of sync.log (capped to keep bundles lightweight).
    if let Ok(bytes) = read_tail(&app_dir.join("sync.log"), SYNC_LOG_TAIL_BYTES) {
        zip.add_file("sync.log", &bytes)?;
    }

    // 6. Crash reports.
    if let Ok(entries) = fs::read_dir(app_dir.join("crashes")) {
        for e in entries.flatten() {
            let p = e.path();
            if p.is_file() {
                if let (Some(name), Ok(bytes)) =
                    (p.file_name().and_then(|n| n.to_str()), fs::read(&p))
                {
                    zip.add_file(&format!("crashes/{name}"), &bytes)?;
                }
            }
        }
    }

    // 7. Cached robot deploy YAML files (rules.yaml, names.yaml, checklist.yaml).
    let deploy_cache = app_dir.join("deploy-cache");
    if let Ok(entries) = fs::read_dir(&deploy_cache) {
        for e in entries.flatten() {
            let p = e.path();
            if p.is_file() {
                if let (Some(name), Ok(bytes)) =
                    (p.file_name().and_then(|n| n.to_str()), fs::read(&p))
                {
                    zip.add_file(&format!("deploy-cache/{name}"), &bytes)?;
                }
            }
        }
    }

    // 8. Latest Day's timeline, report JSONs, and log file size inventory (never raw huge logs).
    if include_latest_day {
        if let Some((day_name, day_dir)) = newest_day_dir(lib_dir) {
            let mut inventory = Vec::new();
            if let Ok(entries) = fs::read_dir(&day_dir) {
                for e in entries.flatten() {
                    let p = e.path();
                    if !p.is_file() {
                        continue;
                    }
                    let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
                        continue;
                    };
                    let size = p.metadata().map(|m| m.len()).unwrap_or(0);
                    inventory.push(json!({ "name": name, "bytes": size }));
                    if name.ends_with(".json") {
                        if let Ok(bytes) = fs::read(&p) {
                            zip.add_file(&format!("latest-day/{day_name}/{name}"), &bytes)?;
                        }
                    }
                }
            }
            zip.add_file(
                &format!("latest-day/{day_name}/log-inventory.json"),
                serde_json::to_string_pretty(&inventory)?.as_bytes(),
            )?;
        }
    }

    let tmp = dest.with_extension("zip.part");
    let data = zip.finish()?;
    fs::write(&tmp, &data)?;
    fs::rename(&tmp, dest)?;
    record(
        "diagnostics_exported",
        json!({ "bytes": data.len(), "include_latest_day": include_latest_day }),
    );
    Ok(data.len() as u64)
}

/// Export a diagnostic `.zip` and send it straight to the team Drive's `_diagnostics/` folder
/// (works with both Google Workspace Sign-In and mounted Drive folders).
pub fn send_bundle_to_team_drive(include_latest_day: bool) -> Result<String> {
    let filename = default_bundle_filename();
    let tmp_dir = settings::app_data_dir().join("tmp");
    fs::create_dir_all(&tmp_dir)?;
    let local_zip = tmp_dir.join(&filename);
    export_bundle(&local_zip, include_latest_day)?;

    let saved = settings::load();
    let result = if !saved.cloud_off && crate::gdrive::is_signed_in() {
        let target_path = saved
            .google_drive_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(crate::gdrive::DEFAULT_DRIVE_PATH);
        crate::gdrive::upload_diagnostic_file(
            &local_zip,
            &filename,
            target_path,
            saved.google_drive_folder_id.as_deref(),
        )
        .map(|_| format!("Uploaded {filename} to {target_path}/_diagnostics"))
        .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { Box::new(e) })
    } else if let Some(cloud_dir) = sync::resolve_cloud() {
        let diag_dir = cloud_dir.join("_diagnostics");
        fs::create_dir_all(&diag_dir)
            .map_err(|e| format!("Drive folder unavailable ({}): {e}", cloud_dir.display()))?;
        let dest = diag_dir.join(&filename);
        fs::copy(&local_zip, &dest)?;
        Ok(format!("Copied to {}", dest.display()))
    } else {
        Err("Cloud backup is turned off — use Export diagnostics (.zip) instead.".into())
    };
    let _ = fs::remove_file(&local_zip);
    result
}

/// Open a pre-filled GitHub Issue page in the user's default browser.
pub fn open_github_issue() {
    let title = format!("Bug report (Penguin Quality {VERSION})");
    let body = format!(
        "**Penguin Quality version:** {VERSION}\n\
         **OS:** {} ({})\n\n\
         ### What happened\n\n\n\
         ### Steps to reproduce\n\n\n\
         *(Attach the `.zip` from Settings → Export diagnostics if you have it.)*\n",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    let url = format!(
        "https://github.com/6238/PenguinQuality/issues/new?title={}&body={}",
        percent_encode(&title),
        percent_encode(&body),
    );
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("rundll32.exe")
            .args(["url.dll,FileProtocolHandler", &url])
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(&url).spawn();
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(&url).spawn();
    }
}

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn read_tail(path: &Path, max_bytes: usize) -> std::io::Result<Vec<u8>> {
    use std::io::{Seek, SeekFrom};
    let mut f = fs::File::open(path)?;
    let len = f.metadata()?.len() as usize;
    if len > max_bytes {
        f.seek(SeekFrom::Start((len - max_bytes) as u64))?;
    }
    let mut buf = Vec::with_capacity(len.min(max_bytes));
    f.read_to_end(&mut buf)?;
    Ok(buf)
}

fn newest_day_dir(library: &Path) -> Option<(String, PathBuf)> {
    let mut days: Vec<(String, PathBuf)> = fs::read_dir(library)
        .ok()?
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
        .filter(|(name, _)| crate::timeline::is_day_name(name))
        .collect();
    days.sort_by(|a, b| b.0.cmp(&a.0));
    days.into_iter().next()
}

// --- Minimal standard ZIP writer (deflate via flate2, zero extra crates) -------------------

struct ZipEntry {
    name: Vec<u8>,
    crc32: u32,
    comp_size: u32,
    uncomp_size: u32,
    local_offset: u32,
}

struct ZipBuilder {
    buf: Vec<u8>,
    entries: Vec<ZipEntry>,
}

impl ZipBuilder {
    fn new() -> Self {
        Self {
            buf: Vec::new(),
            entries: Vec::new(),
        }
    }

    fn add_file(&mut self, name: &str, data: &[u8]) -> std::io::Result<()> {
        let mut crc = Crc::new();
        crc.update(data);
        let crc32 = crc.sum();

        let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
        enc.write_all(data)?;
        let compressed = enc.finish()?;

        let name_bytes = name.as_bytes().to_vec();
        let local_offset = self.buf.len() as u32;
        let comp_size = compressed.len() as u32;
        let uncomp_size = data.len() as u32;

        // Local file header (PK\x03\x04)
        self.buf.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        self.buf.extend_from_slice(&20u16.to_le_bytes()); // version needed (2.0)
        self.buf.extend_from_slice(&0u16.to_le_bytes()); // flags
        self.buf.extend_from_slice(&8u16.to_le_bytes()); // compression: deflate
        self.buf.extend_from_slice(&0u16.to_le_bytes()); // mod time
        self.buf.extend_from_slice(&0u16.to_le_bytes()); // mod date
        self.buf.extend_from_slice(&crc32.to_le_bytes());
        self.buf.extend_from_slice(&comp_size.to_le_bytes());
        self.buf.extend_from_slice(&uncomp_size.to_le_bytes());
        self.buf
            .extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        self.buf.extend_from_slice(&0u16.to_le_bytes()); // extra len
        self.buf.extend_from_slice(&name_bytes);
        self.buf.extend_from_slice(&compressed);

        self.entries.push(ZipEntry {
            name: name_bytes,
            crc32,
            comp_size,
            uncomp_size,
            local_offset,
        });
        Ok(())
    }

    fn finish(mut self) -> std::io::Result<Vec<u8>> {
        let cd_offset = self.buf.len() as u32;
        for e in &self.entries {
            // Central directory header (PK\x01\x02)
            self.buf.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            self.buf.extend_from_slice(&20u16.to_le_bytes()); // version made by
            self.buf.extend_from_slice(&20u16.to_le_bytes()); // version needed
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // flags
            self.buf.extend_from_slice(&8u16.to_le_bytes()); // deflate
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // mod time
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // mod date
            self.buf.extend_from_slice(&e.crc32.to_le_bytes());
            self.buf.extend_from_slice(&e.comp_size.to_le_bytes());
            self.buf.extend_from_slice(&e.uncomp_size.to_le_bytes());
            self.buf
                .extend_from_slice(&(e.name.len() as u16).to_le_bytes());
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // extra len
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // comment len
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // disk start
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
            self.buf.extend_from_slice(&0u32.to_le_bytes()); // external attrs
            self.buf.extend_from_slice(&e.local_offset.to_le_bytes());
            self.buf.extend_from_slice(&e.name);
        }
        let cd_size = self.buf.len() as u32 - cd_offset;
        let count = self.entries.len() as u16;
        // End of central directory record (PK\x05\x06)
        self.buf.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        self.buf.extend_from_slice(&0u16.to_le_bytes()); // disk number
        self.buf.extend_from_slice(&0u16.to_le_bytes()); // cd start disk
        self.buf.extend_from_slice(&count.to_le_bytes());
        self.buf.extend_from_slice(&count.to_le_bytes());
        self.buf.extend_from_slice(&cd_size.to_le_bytes());
        self.buf.extend_from_slice(&cd_offset.to_le_bytes());
        self.buf.extend_from_slice(&0u16.to_le_bytes()); // comment len
        Ok(self.buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::DeflateDecoder;

    #[test]
    fn zip_builder_produces_valid_deflated_archive() {
        let mut z = ZipBuilder::new();
        let sample = b"hello penguin quality diagnostics!";
        z.add_file("system-info.json", sample).unwrap();
        let bytes = z.finish().unwrap();
        // Verify local header signature & EOCD signature.
        assert_eq!(&bytes[0..4], b"PK\x03\x04");
        let name_len = u16::from_le_bytes([bytes[26], bytes[27]]) as usize;
        let comp_len = u32::from_le_bytes([bytes[18], bytes[19], bytes[20], bytes[21]]) as usize;
        assert_eq!(&bytes[30..30 + name_len], b"system-info.json");
        let comp = &bytes[30 + name_len..30 + name_len + comp_len];
        let mut dec = DeflateDecoder::new(comp);
        let mut out = Vec::new();
        dec.read_to_end(&mut out).unwrap();
        assert_eq!(out, sample);
        let eocd = bytes.len() - 22;
        assert_eq!(&bytes[eocd..eocd + 4], b"PK\x05\x06");
    }

    #[test]
    fn export_bundle_never_includes_oauth_secrets() {
        let home = std::env::temp_dir().join(format!("pq-diag-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(&home).unwrap();
        fs::write(
            home.join("gdrive-auth.json"),
            r#"{"refresh_token":"SECRET"}"#,
        )
        .unwrap();
        fs::write(
            home.join("google-oauth.json"),
            r#"{"client_secret":"SECRET"}"#,
        )
        .unwrap();
        fs::write(home.join("sync.log"), "sync started\n").unwrap();
        fs::write(home.join("activity.jsonl"), "{\"kind\":\"test_event\"}\n").unwrap();

        let out_zip = home.join("diag.zip");
        let sz = export_bundle_from(&home, &home.join("sessions"), &out_zip, false).unwrap();
        assert!(sz > 64);
        let raw = fs::read(&out_zip).unwrap();
        let raw_str = String::from_utf8_lossy(&raw);
        assert!(raw_str.contains("system-info.json"));
        assert!(raw_str.contains("activity.jsonl"));
        assert!(!raw_str.contains("gdrive-auth.json"));
        assert!(!raw_str.contains("google-oauth.json"));

        let _ = fs::remove_dir_all(&home);
    }
}
