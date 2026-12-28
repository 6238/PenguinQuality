//! Direct Google Sign-In (OAuth 2.0 PKCE) and Google Drive API v3 resumable backup.
//!
//! Designed for a Google Workspace "Internal" Desktop OAuth app (zero Google verification review,
//! permanent refresh tokens, no Google Drive for Desktop required). Credentials are injected at
//! Release build time via GitHub Actions Secrets, or read from `google-oauth.json` / env vars on
//! dev machines so nothing secret ever lives in the public git repository.

use std::collections::{BTreeMap, HashMap};
use std::error::Error;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::settings;
use crate::sync::CloudDay;
use crate::update::VERSION;

pub type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

/// Default Shared Drive target: `<Shared Drive Name>/<Folder>/<Subfolder>`.
pub const DEFAULT_DRIVE_PATH: &str = "Popcorn Penguins/RobotLogs/2026-Offseason";

const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const REVOKE_URL: &str = "https://oauth2.googleapis.com/revoke";
const DRIVE_API: &str = "https://www.googleapis.com/drive/v3";
const DRIVE_UPLOAD_API: &str = "https://www.googleapis.com/upload/drive/v3";
const SCOPE: &str = "https://www.googleapis.com/auth/drive email";
const FOLDER_MIME: &str = "application/vnd.google-apps.folder";
/// Multiple of 256 KiB as required by Google Drive resumable uploads.
const CHUNK_BYTES: usize = 8 * 1024 * 1024;
const API_TIMEOUT: Duration = Duration::from_secs(30);
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(120);
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(180);

const BUILTIN_CLIENT_ID: Option<&str> = option_env!("PENGUIN_QUALITY_GOOGLE_CLIENT_ID");
const BUILTIN_CLIENT_SECRET: Option<&str> = option_env!("PENGUIN_QUALITY_GOOGLE_CLIENT_SECRET");

#[derive(Debug, Clone, Deserialize)]
struct OAuthClient {
    client_id: String,
    #[serde(default)]
    client_secret: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredAuth {
    email: String,
    refresh_token: String,
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    expires_at_unix: u64,
    #[serde(default)]
    cached_root_path: Option<String>,
    #[serde(default)]
    cached_root_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct SyncedIndex {
    #[serde(default)]
    root_id: String,
    /// `"YYYY-MM-DD/filename"` -> uploaded byte size.
    #[serde(default)]
    files: BTreeMap<String, u64>,
}

#[derive(Debug)]
pub enum SyncError {
    Offline(String),
    AuthExpired(String),
    Other(String),
}

impl std::fmt::Display for SyncError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SyncError::Offline(s) | SyncError::AuthExpired(s) | SyncError::Other(s) => {
                f.write_str(s)
            }
        }
    }
}

impl Error for SyncError {}

pub fn auth_path() -> PathBuf {
    settings::app_data_dir().join("gdrive-auth.json")
}

pub fn oauth_config_path() -> PathBuf {
    settings::app_data_dir().join("google-oauth.json")
}

fn synced_index_path() -> PathBuf {
    settings::app_data_dir().join("gdrive-synced.json")
}

fn resolve_oauth_client() -> Option<OAuthClient> {
    if let Ok(id) = std::env::var("PENGUIN_QUALITY_GOOGLE_CLIENT_ID") {
        let id = id.trim().to_string();
        if !id.is_empty() {
            let secret = std::env::var("PENGUIN_QUALITY_GOOGLE_CLIENT_SECRET")
                .unwrap_or_default()
                .trim()
                .to_string();
            return Some(OAuthClient {
                client_id: id,
                client_secret: secret,
            });
        }
    }
    if let Ok(text) = fs::read_to_string(oauth_config_path()) {
        // Accept either flat `{ "client_id": ..., "client_secret": ... }` or Google's downloaded
        // Desktop JSON `{ "installed": { "client_id": ..., "client_secret": ... } }`.
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) {
            let obj = val.get("installed").unwrap_or(&val);
            if let Ok(c) = serde_json::from_value::<OAuthClient>(obj.clone()) {
                if !c.client_id.trim().is_empty() {
                    return Some(OAuthClient {
                        client_id: c.client_id.trim().to_string(),
                        client_secret: c.client_secret.trim().to_string(),
                    });
                }
            }
        }
    }
    let id = BUILTIN_CLIENT_ID?.trim();
    if id.is_empty() {
        return None;
    }
    Some(OAuthClient {
        client_id: id.to_string(),
        client_secret: BUILTIN_CLIENT_SECRET.unwrap_or("").trim().to_string(),
    })
}

/// Whether this build / machine has a Google OAuth client configured.
pub fn is_configured() -> bool {
    resolve_oauth_client().is_some()
}

fn load_auth() -> Option<StoredAuth> {
    let text = fs::read_to_string(auth_path()).ok()?;
    let auth: StoredAuth = serde_json::from_str(&text).ok()?;
    (!auth.refresh_token.trim().is_empty()).then_some(auth)
}

fn save_auth(auth: &StoredAuth) -> Result<()> {
    let path = auth_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, serde_json::to_string_pretty(auth)?)?;
    fs::rename(&tmp, &path)?;
    Ok(())
}

fn load_synced_index() -> SyncedIndex {
    fs::read_to_string(synced_index_path())
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn save_synced_index(idx: &SyncedIndex) {
    let path = synced_index_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(text) = serde_json::to_string(idx) {
        let tmp = path.with_extension("tmp");
        if fs::write(&tmp, text).is_ok() {
            let _ = fs::rename(&tmp, &path);
        }
    }
}

pub fn is_signed_in() -> bool {
    load_auth().is_some()
}

pub fn signed_in_email() -> Option<String> {
    load_auth().map(|a| a.email)
}

pub fn sign_out() {
    if let Some(auth) = load_auth() {
        let token = auth.refresh_token;
        std::thread::spawn(move || {
            let body = format!("token={}", url_encode(&token));
            let _ = http_agent(Duration::from_secs(5), true)
                .post(REVOKE_URL)
                .header("Content-Type", "application/x-www-form-urlencoded")
                .send(body.as_bytes());
        });
    }
    let _ = fs::remove_file(auth_path());
    let _ = fs::remove_file(synced_index_path());
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn http_agent(timeout: Duration, status_as_error: bool) -> ureq::Agent {
    use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
    let mut b = ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .user_agent(format!("PenguinQuality/{VERSION}"))
        .http_status_as_error(status_as_error)
        .tls_config(
            TlsConfig::builder()
                .provider(TlsProvider::NativeTls)
                .root_certs(RootCerts::PlatformVerifier)
                .build(),
        );
    if !status_as_error {
        b = b.max_redirects(0);
    }
    b.build().into()
}

fn is_network_error(err: &ureq::Error) -> bool {
    matches!(
        err,
        ureq::Error::Timeout(_)
            | ureq::Error::HostNotFound
            | ureq::Error::ConnectionFailed
            | ureq::Error::Io(_)
    )
}

// --- OAuth 2.0 Desktop PKCE sign-in --------------------------------------------------------

/// Run an interactive browser sign-in on a local loopback callback, returning the signed-in email.
pub fn sign_in_interactive(cancel: Arc<AtomicBool>) -> Result<String> {
    let client = resolve_oauth_client().ok_or(
        "Google Sign-In isn't configured in this build yet. Add google-oauth.json or set the GitHub Actions secrets.",
    )?;
    let verifier = random_token(32)?;
    let challenge = pkce_challenge(&verifier);
    let state = random_token(16)?;

    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    listener.set_nonblocking(true)?;
    let redirect_uri = format!("http://127.0.0.1:{port}/callback");

    let auth_url = format!(
        "{AUTH_URL}?client_id={}&redirect_uri={}&response_type=code&scope={}&code_challenge={}&code_challenge_method=S256&state={}&access_type=offline&prompt=consent",
        url_encode(&client.client_id),
        url_encode(&redirect_uri),
        url_encode(SCOPE),
        url_encode(&challenge),
        url_encode(&state),
    );
    open_browser(&auth_url)?;

    let started = Instant::now();
    let mut stream = loop {
        if cancel.load(Ordering::Relaxed) {
            return Err("Sign-in cancelled".into());
        }
        if started.elapsed() >= SIGN_IN_TIMEOUT {
            return Err("Sign-in timed out waiting for the browser".into());
        }
        match listener.accept() {
            Ok((s, _)) => break s,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(e.into()),
        }
    };

    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut buf = [0u8; 8192];
    let n = stream.read(&mut buf)?;
    let req = String::from_utf8_lossy(&buf[..n]);
    let parsed = parse_oauth_callback(&req);

    match parsed {
        Ok((code, returned_state)) if returned_state == state => {
            let _ = write_http_html(
                &mut stream,
                200,
                "Signed in to Penguin Quality",
                "You're signed in. You can close this tab and go back to Penguin Quality.",
            );
            let mut auth = exchange_code(&client, &code, &verifier, &redirect_uri)?;
            if auth.email.is_empty() {
                if let Ok(email) = fetch_user_email(&auth.access_token) {
                    auth.email = email;
                }
            }
            if auth.email.is_empty() {
                auth.email = "Google account".into();
            }
            let email = auth.email.clone();
            save_auth(&auth)?;
            Ok(email)
        }
        Ok(_) => {
            let _ = write_http_html(
                &mut stream,
                400,
                "Sign-in failed",
                "Security state did not match. Please try signing in again.",
            );
            Err("OAuth state mismatch".into())
        }
        Err(msg) => {
            let _ = write_http_html(&mut stream, 400, "Sign-in cancelled", &msg);
            Err(msg.into())
        }
    }
}

fn write_http_html(
    stream: &mut std::net::TcpStream,
    status: u16,
    title: &str,
    body: &str,
) -> std::io::Result<()> {
    let html = format!(
        "<!doctype html><html><head><meta charset='utf-8'><title>{title}</title>\
         <style>body{{background:#0b0d10;color:#eceef1;font-family:system-ui,sans-serif;\
         display:flex;align-items:center;justify-content:center;height:100vh;margin:0;}}\
         .card{{background:#14171c;border:1px solid #252a32;border-radius:12px;padding:32px 36px;max-width:440px;}}\
         h1{{margin:0 0 8px;font-size:20px;color:#ffef00;}}p{{margin:0;color:#a3aab5;line-height:1.5;}}</style>\
         </head><body><div class='card'><h1>{title}</h1><p>{body}</p></div></body></html>"
    );
    let reason = if status == 200 { "OK" } else { "Bad Request" };
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
        html.len()
    );
    stream.write_all(resp.as_bytes())?;
    stream.flush()
}

fn open_browser(url: &str) -> Result<()> {
    #[cfg(windows)]
    {
        Command::new("rundll32.exe")
            .args(["url.dll,FileProtocolHandler", url])
            .spawn()?;
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("open").arg(url).spawn()?;
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        Command::new("xdg-open").arg(url).spawn()?;
    }
    Ok(())
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: u64,
}

fn exchange_code(
    client: &OAuthClient,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
) -> Result<StoredAuth> {
    let mut form = format!(
        "code={}&client_id={}&redirect_uri={}&grant_type=authorization_code&code_verifier={}",
        url_encode(code),
        url_encode(&client.client_id),
        url_encode(redirect_uri),
        url_encode(verifier),
    );
    if !client.client_secret.is_empty() {
        form.push_str("&client_secret=");
        form.push_str(&url_encode(&client.client_secret));
    }
    let mut resp = http_agent(API_TIMEOUT, false)
        .post(TOKEN_URL)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .send(form.as_bytes())?;
    let status = resp.status().as_u16();
    let text = resp.body_mut().read_to_string()?;
    if status != 200 {
        return Err(format!("Google token exchange failed ({status}): {text}").into());
    }
    let tok: TokenResponse = serde_json::from_str(&text)?;
    let refresh = tok
        .refresh_token
        .filter(|s| !s.trim().is_empty())
        .ok_or("Google did not return a refresh token — try signing in again")?;
    Ok(StoredAuth {
        email: String::new(),
        refresh_token: refresh,
        access_token: tok.access_token,
        expires_at_unix: unix_now() + tok.expires_in.max(60),
        cached_root_path: None,
        cached_root_id: None,
    })
}

fn fetch_user_email(access_token: &str) -> Result<String> {
    let mut resp = http_agent(API_TIMEOUT, true)
        .get(&format!("{DRIVE_API}/about?fields=user(emailAddress)"))
        .header("Authorization", &format!("Bearer {access_token}"))
        .call()?;
    let val: serde_json::Value = serde_json::from_str(&resp.body_mut().read_to_string()?)?;
    Ok(val["user"]["emailAddress"]
        .as_str()
        .unwrap_or("")
        .to_string())
}

fn ensure_access_token(auth: &mut StoredAuth) -> std::result::Result<String, SyncError> {
    let now = unix_now();
    if !auth.access_token.is_empty() && auth.expires_at_unix > now + 60 {
        return Ok(auth.access_token.clone());
    }
    let client = resolve_oauth_client().ok_or_else(|| {
        SyncError::Other("Google Sign-In client is not configured in this build".into())
    })?;
    let mut form = format!(
        "refresh_token={}&client_id={}&grant_type=refresh_token",
        url_encode(&auth.refresh_token),
        url_encode(&client.client_id),
    );
    if !client.client_secret.is_empty() {
        form.push_str("&client_secret=");
        form.push_str(&url_encode(&client.client_secret));
    }
    let mut resp = http_agent(API_TIMEOUT, false)
        .post(TOKEN_URL)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .send(form.as_bytes())
        .map_err(|e| {
            if is_network_error(&e) {
                SyncError::Offline(format!("no internet: {e}"))
            } else {
                SyncError::Other(format!("token refresh failed: {e}"))
            }
        })?;
    let status = resp.status().as_u16();
    let text = resp.body_mut().read_to_string().unwrap_or_default();
    if status != 200 {
        if text.contains("invalid_grant") || status == 400 || status == 401 {
            return Err(SyncError::AuthExpired(
                "Google sign-in expired — sign in again in Settings".into(),
            ));
        }
        return Err(SyncError::Other(format!(
            "Google token refresh failed ({status}): {text}"
        )));
    }
    let tok: TokenResponse = serde_json::from_str(&text)
        .map_err(|e| SyncError::Other(format!("parsing token response: {e}")))?;
    auth.access_token = tok.access_token.clone();
    auth.expires_at_unix = unix_now() + tok.expires_in.max(60);
    let _ = save_auth(auth);
    Ok(tok.access_token)
}

// --- Google Drive v3 API sync --------------------------------------------------------------

/// Local-only backlog estimate while offline, using the cached index of already-uploaded files.
pub fn offline_backlog(
    library: &Path,
    open: &dyn Fn(&str) -> bool,
    dirty: &dyn Fn(&str) -> bool,
    should_mirror: &dyn Fn(&str) -> bool,
) -> Vec<CloudDay> {
    let idx = load_synced_index();
    let mut days = Vec::new();
    let Ok(entries) = fs::read_dir(library) else {
        return days;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let day = entry.file_name().to_string_lossy().into_owned();
        let mut count = CloudDay {
            day: day.clone(),
            files: 0,
            waiting: 0,
            open: 0,
        };
        if let Ok(files) = fs::read_dir(&path) {
            for f in files.flatten() {
                let fp = f.path();
                if !fp.is_file() {
                    continue;
                }
                let name = f.file_name().to_string_lossy().into_owned();
                let size = fp.metadata().map(|m| m.len()).unwrap_or(0);
                if size == 0 || !should_mirror(&name) {
                    continue;
                }
                count.files += 1;
                if open(&name) {
                    count.open += 1;
                    continue;
                }
                let key = format!("{day}/{name}");
                let synced_size = idx.files.get(&key).copied();
                if file_needs_upload(&name, size, synced_size, dirty(&name)) {
                    count.waiting += 1;
                }
            }
        }
        if count.files > 0 {
            days.push(count);
        }
    }
    days.sort_by(|a, b| b.day.cmp(&a.day));
    days
}

fn file_needs_upload(name: &str, local_size: u64, remote_size: Option<u64>, dirty: bool) -> bool {
    match remote_size {
        None => true,
        Some(rs) if rs < local_size => true,
        Some(rs) if dirty && rs == local_size => true,
        Some(rs) if name.eq_ignore_ascii_case("timeline.json") && rs != local_size => true,
        Some(_) => false,
    }
}

/// Sync all finished files from `library` to Google Drive via the Drive v3 API.
/// Returns `(uploaded_count, updated_day_statuses)`.
#[allow(clippy::too_many_arguments)]
pub fn sync_library(
    library: &Path,
    target_path: &str,
    folder_id_override: Option<&str>,
    dry_run: bool,
    open: &dyn Fn(&str) -> bool,
    dirty: &dyn Fn(&str) -> bool,
    should_mirror: &dyn Fn(&str) -> bool,
    on_backing_up: &mut dyn FnMut(Vec<CloudDay>),
) -> std::result::Result<(usize, Vec<CloudDay>), SyncError> {
    let mut auth = load_auth()
        .ok_or_else(|| SyncError::AuthExpired("Not signed in to Google Drive".into()))?;
    let token = ensure_access_token(&mut auth)?;
    let root_id = resolve_root_folder(&mut auth, &token, target_path, folder_id_override)?;

    let mut idx = load_synced_index();
    if idx.root_id != root_id {
        idx = SyncedIndex {
            root_id: root_id.clone(),
            files: BTreeMap::new(),
        };
    }

    let mut remote_days = list_child_folders(&token, &root_id)?;

    let mut local_days: Vec<(String, PathBuf)> = fs::read_dir(library)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
        .collect();
    local_days.sort_by(|a, b| b.0.cmp(&a.0));

    struct PendingUpload {
        day: String,
        name: String,
        path: PathBuf,
        size: u64,
        existing_id: Option<String>,
    }

    let mut days_status = Vec::new();
    let mut uploads = Vec::new();
    let mut remote_files_by_day: HashMap<String, HashMap<String, (String, u64)>> = HashMap::new();

    for (day, day_path) in &local_days {
        let mut local_files: Vec<(String, PathBuf, u64)> = fs::read_dir(day_path)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                if !p.is_file() {
                    return None;
                }
                let name = e.file_name().to_string_lossy().into_owned();
                let size = p.metadata().map(|m| m.len()).unwrap_or(0);
                if size == 0 || !should_mirror(&name) {
                    return None;
                }
                Some((name, p, size))
            })
            .collect();
        if local_files.is_empty() {
            continue;
        }
        local_files.sort_by(|a, b| a.0.cmp(&b.0));

        let remote_files = if let Some(day_folder_id) = remote_days.get(day) {
            list_child_files(&token, day_folder_id)?
        } else {
            HashMap::new()
        };

        let mut count = CloudDay {
            day: day.clone(),
            files: local_files.len(),
            waiting: 0,
            open: 0,
        };
        for (name, path, size) in local_files {
            if open(&name) {
                count.open += 1;
                continue;
            }
            let key = format!("{day}/{name}");
            let remote = remote_files.get(&name);
            let remote_size = remote.map(|(_, s)| *s);
            if file_needs_upload(&name, size, remote_size, dirty(&name)) {
                count.waiting += 1;
                uploads.push(PendingUpload {
                    day: day.clone(),
                    name,
                    path,
                    size,
                    existing_id: remote.map(|(id, _)| id.clone()),
                });
            } else {
                idx.files.insert(key, size);
            }
        }
        remote_files_by_day.insert(day.clone(), remote_files);
        days_status.push(count);
    }
    save_synced_index(&idx);

    let mut uploaded = 0usize;
    let baselines_path = library.join(crate::baseline::BASELINES_FILE);
    if baselines_path.is_file() {
        if let Ok(meta) = baselines_path.metadata() {
            let size = meta.len();
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            if size > 0 {
                let remote_root = list_child_files(&token, &root_id)?;
                let remote = remote_root.get(crate::baseline::BASELINES_FILE);
                let mtime_key = format!("{}#mtime", crate::baseline::BASELINES_FILE);
                let needs = remote.is_none_or(|(_, rs)| *rs != size)
                    || idx.files.get(&mtime_key).copied() != Some(mtime);
                if needs {
                    if remote.is_some() {
                        println!("    gdrive replace {}", crate::baseline::BASELINES_FILE);
                    } else {
                        println!("    gdrive {}", crate::baseline::BASELINES_FILE);
                    }
                    if !dry_run {
                        let _ = upload_resumable(
                            &token,
                            &root_id,
                            crate::baseline::BASELINES_FILE,
                            &baselines_path,
                            size,
                            remote.map(|(id, _)| id.as_str()),
                        )?;
                        idx.files
                            .insert(crate::baseline::BASELINES_FILE.to_string(), size);
                        idx.files.insert(mtime_key, mtime);
                        save_synced_index(&idx);
                    }
                    uploaded += 1;
                }
            }
        }
    }

    if uploads.is_empty() {
        return Ok((uploaded, days_status));
    }

    on_backing_up(days_status.clone());

    for item in uploads {
        let token = ensure_access_token(&mut auth)?;
        let day_folder_id = match remote_days.get(&item.day) {
            Some(id) => id.clone(),
            None => {
                if dry_run {
                    String::new()
                } else {
                    let id = create_folder(&token, &root_id, &item.day)?;
                    remote_days.insert(item.day.clone(), id.clone());
                    id
                }
            }
        };
        let rel = format!("{}/{}", item.day, item.name);
        if item.existing_id.is_some() {
            println!("    gdrive replace {rel}");
        } else {
            println!("    gdrive {rel}");
        }
        if !dry_run {
            let file_id = upload_resumable(
                &token,
                &day_folder_id,
                &item.name,
                &item.path,
                item.size,
                item.existing_id.as_deref(),
            )?;
            remote_files_by_day
                .entry(item.day.clone())
                .or_default()
                .insert(item.name.clone(), (file_id, item.size));
            idx.files.insert(rel, item.size);
            save_synced_index(&idx);
        }
        uploaded += 1;
        if let Some(d) = days_status.iter_mut().find(|d| d.day == item.day) {
            d.waiting = d.waiting.saturating_sub(1);
        }
    }

    Ok((uploaded, days_status))
}

/// Upload a single diagnostic `.zip` bundle into `<target_path>/_diagnostics/<filename>`.
pub fn upload_diagnostic_file(
    local_path: &Path,
    filename: &str,
    target_path: &str,
    folder_id_override: Option<&str>,
) -> std::result::Result<String, SyncError> {
    let mut auth = load_auth()
        .ok_or_else(|| SyncError::AuthExpired("Not signed in to Google Drive".into()))?;
    let token = ensure_access_token(&mut auth)?;
    let root_id = resolve_root_folder(&mut auth, &token, target_path, folder_id_override)?;
    let diag_id = find_or_create_folder(&token, &root_id, "_diagnostics")?;
    let size = local_path
        .metadata()
        .map_err(|e| SyncError::Other(format!("stat {}: {e}", local_path.display())))?
        .len();
    upload_resumable(&token, &diag_id, filename, local_path, size, None)
}

fn resolve_root_folder(
    auth: &mut StoredAuth,
    token: &str,
    target_path: &str,
    folder_id_override: Option<&str>,
) -> std::result::Result<String, SyncError> {
    if let Some(id) = folder_id_override.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(id.to_string());
    }
    let clean_path = target_path.trim().trim_matches('/');
    let clean_path = if clean_path.is_empty() {
        DEFAULT_DRIVE_PATH
    } else {
        clean_path
    };
    if auth.cached_root_path.as_deref() == Some(clean_path) {
        if let Some(id) = &auth.cached_root_id {
            if !id.is_empty() {
                return Ok(id.clone());
            }
        }
    }
    let parts: Vec<&str> = clean_path
        .split(['/', '\\'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        return Err(SyncError::Other("Google Drive target path is empty".into()));
    }
    let drive_id = find_shared_drive(token, parts[0])?;
    let mut parent = drive_id;
    for part in &parts[1..] {
        parent = find_or_create_folder(token, &parent, part)?;
    }
    auth.cached_root_path = Some(clean_path.to_string());
    auth.cached_root_id = Some(parent.clone());
    let _ = save_auth(auth);
    Ok(parent)
}

fn drive_get_json(token: &str, url: &str) -> std::result::Result<serde_json::Value, SyncError> {
    let mut resp = http_agent(API_TIMEOUT, false)
        .get(url)
        .header("Authorization", &format!("Bearer {token}"))
        .call()
        .map_err(|e| {
            if is_network_error(&e) {
                SyncError::Offline(format!("offline: {e}"))
            } else {
                SyncError::Other(format!("Drive request failed: {e}"))
            }
        })?;
    let status = resp.status().as_u16();
    let text = resp.body_mut().read_to_string().unwrap_or_default();
    if status == 401 {
        return Err(SyncError::AuthExpired(
            "Google Drive auth rejected — sign in again in Settings".into(),
        ));
    }
    if status != 200 {
        return Err(SyncError::Other(format!(
            "Google Drive API error ({status}): {text}"
        )));
    }
    serde_json::from_str(&text).map_err(|e| SyncError::Other(format!("invalid Drive JSON: {e}")))
}

fn find_shared_drive(token: &str, name: &str) -> std::result::Result<String, SyncError> {
    let q = format!("name='{}'", escape_query(name));
    let url = format!(
        "{DRIVE_API}/drives?q={}&pageSize=10&fields=drives(id,name)",
        url_encode(&q)
    );
    let val = drive_get_json(token, &url)?;
    if let Some(id) = val["drives"]
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(|d| d["id"].as_str())
    {
        return Ok(id.to_string());
    }
    Err(SyncError::Other(format!(
        "Shared Drive '{name}' not found — check that this Google account has access to it"
    )))
}

fn find_or_create_folder(
    token: &str,
    parent_id: &str,
    name: &str,
) -> std::result::Result<String, SyncError> {
    let q = format!(
        "name='{}' and '{}' in parents and mimeType='{FOLDER_MIME}' and trashed=false",
        escape_query(name),
        escape_query(parent_id),
    );
    let url = format!(
        "{DRIVE_API}/files?q={}&supportsAllDrives=true&includeItemsFromAllDrives=true&fields=files(id,name)&pageSize=5",
        url_encode(&q)
    );
    let val = drive_get_json(token, &url)?;
    if let Some(id) = val["files"]
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(|f| f["id"].as_str())
    {
        return Ok(id.to_string());
    }
    create_folder(token, parent_id, name)
}

fn create_folder(
    token: &str,
    parent_id: &str,
    name: &str,
) -> std::result::Result<String, SyncError> {
    let body = serde_json::json!({
        "name": name,
        "mimeType": FOLDER_MIME,
        "parents": [parent_id],
    });
    let mut resp = http_agent(API_TIMEOUT, false)
        .post(&format!(
            "{DRIVE_API}/files?supportsAllDrives=true&fields=id"
        ))
        .header("Authorization", &format!("Bearer {token}"))
        .header("Content-Type", "application/json; charset=utf-8")
        .send(body.to_string().as_bytes())
        .map_err(|e| {
            if is_network_error(&e) {
                SyncError::Offline(format!("offline: {e}"))
            } else {
                SyncError::Other(format!("creating folder '{name}': {e}"))
            }
        })?;
    let status = resp.status().as_u16();
    let text = resp.body_mut().read_to_string().unwrap_or_default();
    if status != 200 && status != 201 {
        return Err(SyncError::Other(format!(
            "creating folder '{name}' failed ({status}): {text}"
        )));
    }
    let val: serde_json::Value = serde_json::from_str(&text)
        .map_err(|e| SyncError::Other(format!("parsing create_folder JSON: {e}")))?;
    val["id"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| SyncError::Other("create_folder returned no id".into()))
}

fn list_child_folders(
    token: &str,
    parent_id: &str,
) -> std::result::Result<HashMap<String, String>, SyncError> {
    let q = format!(
        "'{}' in parents and mimeType='{FOLDER_MIME}' and trashed=false",
        escape_query(parent_id),
    );
    let mut out = HashMap::new();
    let mut page_token: Option<String> = None;
    loop {
        let mut url = format!(
            "{DRIVE_API}/files?q={}&supportsAllDrives=true&includeItemsFromAllDrives=true&pageSize=1000&fields=nextPageToken,files(id,name)",
            url_encode(&q)
        );
        if let Some(pt) = &page_token {
            url.push_str("&pageToken=");
            url.push_str(&url_encode(pt));
        }
        let val = drive_get_json(token, &url)?;
        if let Some(files) = val["files"].as_array() {
            for f in files {
                if let (Some(id), Some(name)) = (f["id"].as_str(), f["name"].as_str()) {
                    out.insert(name.to_string(), id.to_string());
                }
            }
        }
        match val["nextPageToken"].as_str().filter(|s| !s.is_empty()) {
            Some(next) => page_token = Some(next.to_string()),
            None => break,
        }
    }
    Ok(out)
}

fn list_child_files(
    token: &str,
    parent_id: &str,
) -> std::result::Result<HashMap<String, (String, u64)>, SyncError> {
    let q = format!(
        "'{}' in parents and mimeType!='{FOLDER_MIME}' and trashed=false",
        escape_query(parent_id),
    );
    let mut out = HashMap::new();
    let mut page_token: Option<String> = None;
    loop {
        let mut url = format!(
            "{DRIVE_API}/files?q={}&supportsAllDrives=true&includeItemsFromAllDrives=true&pageSize=1000&fields=nextPageToken,files(id,name,size)",
            url_encode(&q)
        );
        if let Some(pt) = &page_token {
            url.push_str("&pageToken=");
            url.push_str(&url_encode(pt));
        }
        let val = drive_get_json(token, &url)?;
        if let Some(files) = val["files"].as_array() {
            for f in files {
                if let (Some(id), Some(name)) = (f["id"].as_str(), f["name"].as_str()) {
                    let size = f["size"]
                        .as_str()
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(0);
                    out.insert(name.to_string(), (id.to_string(), size));
                }
            }
        }
        match val["nextPageToken"].as_str().filter(|s| !s.is_empty()) {
            Some(next) => page_token = Some(next.to_string()),
            None => break,
        }
    }
    Ok(out)
}

/// Chunked resumable upload (8 MiB chunks) to create or replace a file on Google Drive.
fn upload_resumable(
    token: &str,
    parent_id: &str,
    name: &str,
    path: &Path,
    total_size: u64,
    existing_id: Option<&str>,
) -> std::result::Result<String, SyncError> {
    let agent = http_agent(UPLOAD_TIMEOUT, false);
    let init_resp = if let Some(id) = existing_id {
        let url = format!(
            "{DRIVE_UPLOAD_API}/files/{id}?uploadType=resumable&supportsAllDrives=true&fields=id"
        );
        agent
            .patch(&url)
            .header("Authorization", &format!("Bearer {token}"))
            .header("Content-Type", "application/json; charset=utf-8")
            .header("X-Upload-Content-Length", &total_size.to_string())
            .send(b"{}")
    } else {
        let url = format!(
            "{DRIVE_UPLOAD_API}/files?uploadType=resumable&supportsAllDrives=true&fields=id"
        );
        let meta = serde_json::json!({
            "name": name,
            "parents": [parent_id],
        });
        agent
            .post(&url)
            .header("Authorization", &format!("Bearer {token}"))
            .header("Content-Type", "application/json; charset=utf-8")
            .header("X-Upload-Content-Length", &total_size.to_string())
            .send(meta.to_string().as_bytes())
    }
    .map_err(|e| {
        if is_network_error(&e) {
            SyncError::Offline(format!("offline starting upload of {name}: {e}"))
        } else {
            SyncError::Other(format!("starting upload of {name}: {e}"))
        }
    })?;

    let init_status = init_resp.status().as_u16();
    let session_url = init_resp
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    if init_status != 200 || session_url.is_none() {
        return Err(SyncError::Other(format!(
            "Drive resumable init for {name} returned {init_status}"
        )));
    }
    let session_url = session_url.unwrap();

    let mut file = fs::File::open(path)
        .map_err(|e| SyncError::Other(format!("opening {}: {e}", path.display())))?;
    let mut buf = vec![0u8; CHUNK_BYTES.min(total_size as usize).max(1)];
    let mut offset = 0u64;

    loop {
        let remaining = (total_size - offset) as usize;
        let to_read = remaining.min(buf.len());
        let mut filled = 0usize;
        while filled < to_read {
            let n = file
                .read(&mut buf[filled..to_read])
                .map_err(|e| SyncError::Other(format!("reading {}: {e}", path.display())))?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        if filled == 0 {
            return Err(SyncError::Other(format!(
                "unexpected EOF uploading {name} at {offset}/{total_size}"
            )));
        }
        let end = offset + filled as u64 - 1;
        let range = format!("bytes {offset}-{end}/{total_size}");
        let mut resp = agent
            .put(&session_url)
            .header("Content-Range", &range)
            .header("Content-Type", "application/octet-stream")
            .send(&buf[..filled])
            .map_err(|e| {
                if is_network_error(&e) {
                    SyncError::Offline(format!("offline uploading {name}: {e}"))
                } else {
                    SyncError::Other(format!("uploading {name}: {e}"))
                }
            })?;
        let status = resp.status().as_u16();
        offset += filled as u64;
        if status == 200 || status == 201 {
            let text = resp.body_mut().read_to_string().unwrap_or_default();
            let id = serde_json::from_str::<serde_json::Value>(&text)
                .ok()
                .and_then(|v| v["id"].as_str().map(str::to_string))
                .or_else(|| existing_id.map(str::to_string))
                .unwrap_or_default();
            return Ok(id);
        }
        if status == 308 {
            if offset >= total_size {
                return Err(SyncError::Other(format!(
                    "upload of {name} ended with 308 at {offset}/{total_size}"
                )));
            }
            continue;
        }
        let text = resp.body_mut().read_to_string().unwrap_or_default();
        return Err(SyncError::Other(format!(
            "uploading {name} failed ({status}): {text}"
        )));
    }
}

// --- Encoding & crypto helpers (zero extra crates) -----------------------------------------

fn escape_query(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\'', "\\'")
}

fn pkce_challenge(verifier: &str) -> String {
    let hash = Sha256::digest(verifier.as_bytes());
    base64url(&hash)
}

fn base64url(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((bytes.len() * 4).div_ceil(3));
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        }
    }
    out
}

fn random_token(nbytes: usize) -> Result<String> {
    let mut buf = vec![0u8; nbytes];
    fill_os_random(&mut buf)?;
    Ok(base64url(&buf))
}

#[cfg(windows)]
fn fill_os_random(buf: &mut [u8]) -> Result<()> {
    #[link(name = "advapi32")]
    extern "system" {
        fn SystemFunction036(buf: *mut u8, len: u32) -> u8;
    }
    // SAFETY: `SystemFunction036` (RtlGenRandom) writes `buf.len()` cryptographically random bytes.
    let ok = unsafe { SystemFunction036(buf.as_mut_ptr(), buf.len() as u32) };
    if ok == 0 {
        return Err("OS random generator failed".into());
    }
    Ok(())
}

#[cfg(not(windows))]
fn fill_os_random(buf: &mut [u8]) -> Result<()> {
    let mut f = fs::File::open("/dev/urandom")?;
    f.read_exact(buf)?;
    Ok(())
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => {
                out.push('%');
                out.push(hex_nibble(b >> 4));
                out.push(hex_nibble(b & 0xf));
            }
        }
    }
    out
}

fn hex_nibble(n: u8) -> char {
    match n {
        0..=9 => (b'0' + n) as char,
        _ => (b'A' + (n - 10)) as char,
    }
}

fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (from_hex(bytes[i + 1]), from_hex(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                    continue;
                }
                out.push(bytes[i]);
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn from_hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn parse_oauth_callback(request: &str) -> std::result::Result<(String, String), String> {
    let line = request.lines().next().unwrap_or("");
    let target = line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| "Malformed OAuth callback".to_string())?;
    let query = target.split_once('?').map(|(_, q)| q).unwrap_or("");
    let mut code = None;
    let mut state = None;
    let mut error = None;
    for pair in query.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        match k {
            "code" => code = Some(url_decode(v)),
            "state" => state = Some(url_decode(v)),
            "error" => error = Some(url_decode(v)),
            _ => {}
        }
    }
    if let Some(err) = error {
        return Err(format!("Google sign-in returned error: {err}"));
    }
    match (code, state) {
        (Some(c), Some(s)) if !c.is_empty() && !s.is_empty() => Ok((c, s)),
        _ => Err("Google sign-in callback did not include an authorization code".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_challenge_matches_rfc7636_vector() {
        // RFC 7636 Appendix B test vector.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(
            pkce_challenge(verifier),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn oauth_callback_parses_encoded_code_and_errors() {
        let req = "GET /callback?state=abc_123&code=4%2F0AfJohXl%2Btest&scope=email HTTP/1.1\r\n";
        let (code, state) = parse_oauth_callback(req).unwrap();
        assert_eq!(code, "4/0AfJohXl+test");
        assert_eq!(state, "abc_123");

        let denied = "GET /callback?error=access_denied HTTP/1.1\r\n";
        assert!(parse_oauth_callback(denied)
            .unwrap_err()
            .contains("access_denied"));
    }

    #[test]
    fn drive_query_escapes_quotes_and_backslashes() {
        assert_eq!(escape_query("Team's \\Logs"), r"Team\'s \\Logs");
    }

    #[test]
    fn file_needs_upload_handles_growth_dirty_and_timeline() {
        assert!(file_needs_upload("akit.wpilog", 100, None, false));
        assert!(file_needs_upload("akit.wpilog", 200, Some(100), false));
        assert!(!file_needs_upload("akit.wpilog", 200, Some(200), false));
        assert!(file_needs_upload("2026.hoot", 200, Some(200), true));
        assert!(file_needs_upload("timeline.json", 150, Some(180), false));
        assert!(!file_needs_upload("timeline.json", 150, Some(150), false));
    }
}
