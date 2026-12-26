//! NetworkTables 4 (NT4) helpers: read FMS / Utility Mode state and publish
//! retained Verdicts back to the robot for LEDs.

use std::collections::HashMap;
use std::error::Error;
use std::process::ExitCode;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use rmpv::Value as MpValue;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;

use crate::report::{self, SavedReport, UTILITY_MODE_FIELD};
use crate::sync;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const NT4_PORT: u16 = 5810;
const NT4_SUBPROTOCOL: &str = "networktables.first.wpi.edu";
const ENABLED_BIT: i64 = 1 << 0;
const FMS_ATTACHED_BIT: i64 = 1 << 4;

const NT4_TYPE_BOOLEAN: i64 = 0;
const NT4_TYPE_INT: i64 = 2;
const NT4_TYPE_STRING: i64 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FmsState {
    Attached,
    Clear,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RobotNtState {
    pub fms: FmsState,
    pub utility_mode: Option<String>,
    /// What a Game Piece Utility Mode wants loaded; set while the robot waits for the crew.
    pub game_piece_prompt: Option<String>,
    /// The FMS event name, when the Driver Station has one.
    pub event_name: Option<String>,
    pub utility_known: bool,
}

/// The event name the Driver Station got from FMS.
pub const EVENT_NAME_FIELD: &str = "/FMSInfo/EventName";

/// The robot asks the crew to load a Game Piece by publishing what to load here (empty = not asking).
pub const GAME_PIECE_PROMPT_FIELD: &str = "/PenguinQuality/GamePiecePrompt";
/// Penguin Quality answers `true` here when the crew presses "Game Piece loaded". The robot
/// resets it to `false` each time it asks.
pub const GAME_PIECE_LOADED_FIELD: &str = "/PenguinQuality/GamePieceLoaded";

#[derive(Debug, Clone)]
pub struct VerdictPayload {
    pub verdict: String,
    pub kind: String,
    pub label: String,
    pub failure_count: i64,
    pub failure_summary: String,
}

impl VerdictPayload {
    pub fn from_saved(saved: &SavedReport) -> Self {
        let label = match (&saved.event, &saved.match_number, &saved.utility_mode) {
            (Some(e), Some(n), _) => format!("{e} {n}"),
            (None, Some(n), _) => n.clone(),
            (_, _, Some(mode)) => mode.clone(),
            (Some(e), None, None) => e.clone(),
            (None, None, None) => saved.kind.clone(),
        };
        let failure_summary = saved
            .failures
            .iter()
            .map(|f| format!("{}: {}", f.title, f.detail))
            .collect::<Vec<_>>()
            .join("; ");
        Self {
            verdict: if saved.is_red() {
                "red".into()
            } else {
                "green".into()
            },
            kind: saved.kind.clone(),
            label,
            failure_count: saved.failures.len() as i64,
            failure_summary,
        }
    }

    pub fn is_red(&self) -> bool {
        self.verdict.eq_ignore_ascii_case("red")
    }
}

pub fn enabled_from_control_word(word: i64) -> bool {
    word & ENABLED_BIT != 0
}

pub fn fms_from_control_word(word: i64) -> bool {
    word & FMS_ATTACHED_BIT != 0
}

pub(crate) type Nt4Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

pub(crate) async fn connect_nt4(host: &str, client_name: &str) -> Result<Nt4Socket> {
    let (host, port) = split_host_port(host);
    connect_nt4_at(&host, port, &tagged_client_name(client_name)).await
}

/// NT4 client name. A sandboxed app (Match Simulator) says so, so the simulator can tell it
/// apart from a normal Penguin Quality that happens to be pointed at the same host.
pub fn tagged_client_name(base: &str) -> String {
    if crate::settings::is_sandboxed() {
        format!("{base}-Sandbox")
    } else {
        base.to_string()
    }
}

/// `10.62.38.2`, `localhost`, or `localhost:5811`.
pub fn split_host_port(address: &str) -> (String, u16) {
    let address = address.trim();
    if let Some((host, port)) = address.rsplit_once(':') {
        if let Ok(port) = port.parse() {
            return (host.to_string(), port);
        }
    }
    (address.to_string(), NT4_PORT)
}

async fn connect_nt4_at(host: &str, port: u16, client_name: &str) -> Result<Nt4Socket> {
    let url = format!("ws://{host}:{port}/nt/{client_name}");
    let mut req = url
        .as_str()
        .into_client_request()
        .map_err(|e| format!("nt4 request {url}: {e}"))?;
    req.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_static(NT4_SUBPROTOCOL),
    );
    let (ws, _) = tokio::time::timeout(
        Duration::from_secs(2),
        tokio_tungstenite::connect_async(req),
    )
    .await
    .map_err(|_| format!("timed out connecting to NT4 at {url}"))?
    .map_err(|e| format!("networktables {url}: {e}"))?;
    Ok(ws)
}

/// Read FMS attached state and active Utility Mode name from robot NT4.
pub async fn read_robot_state(host: &str, utility_field: &str) -> RobotNtState {
    match tokio::time::timeout(
        Duration::from_secs(2),
        read_robot_state_inner(host, utility_field),
    )
    .await
    {
        Ok(Ok(state)) => state,
        _ => RobotNtState {
            fms: FmsState::Unknown,
            utility_mode: None,
            game_piece_prompt: None,
            event_name: None,
            utility_known: false,
        },
    }
}

async fn read_robot_state_inner(host: &str, utility_field: &str) -> Result<RobotNtState> {
    let mut ws = connect_nt4(host, "PenguinQualitySync").await?;
    let sub = serde_json::json!([{
        "method": "subscribe",
        "params": {
            "topics": [
                "/FMSInfo/FMSControlData",
                "/DriverStation/FMSAttached",
                "/AdvantageKit/DriverStation/FMSAttached",
                utility_field,
                GAME_PIECE_PROMPT_FIELD,
                EVENT_NAME_FIELD,
                "/AdvantageKit/DriverStation/EventName"
            ],
            "subuid": 1,
            "options": { "periodic": 0.05 }
        }
    }]);
    ws.send(Message::Text(sub.to_string()))
        .await
        .map_err(|e| format!("networktables subscribe: {e}"))?;

    let mut topic_names: HashMap<i64, String> = HashMap::new();
    let mut fms = FmsState::Unknown;
    let mut utility_mode: Option<String> = None;
    let mut saw_utility = false;
    let mut game_piece_prompt: Option<String> = None;
    let mut saw_prompt = false;
    let mut event_name: Option<String> = None;
    let mut saw_event = false;

    let deadline = tokio::time::Instant::now() + Duration::from_millis(900);
    let mut got_binary = false;
    while tokio::time::Instant::now() < deadline {
        // The prompt only matters while a Utility Mode runs; don't wait for it otherwise.
        if fms != FmsState::Unknown
            && saw_event
            && saw_utility
            && (utility_mode.is_none() || saw_prompt)
        {
            break;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        // Once the server's initial burst has delivered FMS state, drain briefly for any
        // remaining announced topics rather than sitting until the full 900 ms deadline when
        // optional topics like EventName or GamePiecePrompt aren't published.
        let wait = if got_binary && fms != FmsState::Unknown {
            let drain = if saw_utility { 40 } else { 80 };
            remaining.min(Duration::from_millis(drain))
        } else {
            remaining
        };
        let next = tokio::time::timeout(wait, ws.next())
            .await
            .ok()
            .and_then(|m| m);
        let Some(Ok(msg)) = next else {
            break;
        };
        match msg {
            Message::Text(text) => {
                parse_announcements(&text, &mut topic_names);
            }
            Message::Binary(data) => {
                got_binary = true;
                for (id, ty, val) in decode_nt4_frames(&data) {
                    let topic = topic_names.get(&id).map(String::as_str);
                    match (topic, ty) {
                        (Some("/FMSInfo/FMSControlData"), NT4_TYPE_INT) | (None, NT4_TYPE_INT) => {
                            if let Some(word) = mp_as_i64(&val) {
                                if fms_from_control_word(word) {
                                    fms = FmsState::Attached;
                                } else if fms != FmsState::Attached {
                                    fms = FmsState::Clear;
                                }
                            }
                        }
                        (
                            Some(
                                "/DriverStation/FMSAttached"
                                | "/AdvantageKit/DriverStation/FMSAttached",
                            ),
                            NT4_TYPE_BOOLEAN,
                        )
                        | (None, NT4_TYPE_BOOLEAN) => {
                            if let Some(attached) = val.as_bool() {
                                if attached {
                                    fms = FmsState::Attached;
                                } else if fms != FmsState::Attached {
                                    fms = FmsState::Clear;
                                }
                            }
                        }
                        (
                            Some(EVENT_NAME_FIELD | "/AdvantageKit/DriverStation/EventName"),
                            NT4_TYPE_STRING,
                        ) => {
                            saw_event = true;
                            event_name = event_name.or_else(|| {
                                val.as_str()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_string)
                            });
                        }
                        (Some(GAME_PIECE_PROMPT_FIELD), NT4_TYPE_STRING) => {
                            saw_prompt = true;
                            game_piece_prompt = clean_utility_mode(val.as_str());
                        }
                        (Some(t), NT4_TYPE_STRING) if t == utility_field => {
                            saw_utility = true;
                            utility_mode = clean_utility_mode(val.as_str());
                        }
                        (None, NT4_TYPE_STRING) if utility_field == UTILITY_MODE_FIELD => {
                            saw_utility = true;
                            utility_mode = clean_utility_mode(val.as_str());
                        }
                        _ => {}
                    }
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
    let _ = ws.close(None).await;
    Ok(RobotNtState {
        fms,
        utility_mode,
        game_piece_prompt,
        event_name,
        utility_known: saw_utility,
    })
}

fn clean_utility_mode(raw: Option<&str>) -> Option<String> {
    let s = raw?.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("none") || s.eq_ignore_ascii_case("false") {
        None
    } else {
        Some(s.to_string())
    }
}

pub(crate) fn parse_announcements(text: &str, out: &mut HashMap<i64, String>) {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(text) else {
        return;
    };
    let Some(arr) = val.as_array() else {
        return;
    };
    for msg in arr {
        if msg.get("method").and_then(|m| m.as_str()) != Some("announce") {
            continue;
        }
        let Some(params) = msg.get("params") else {
            continue;
        };
        if let (Some(id), Some(name)) = (
            params.get("id").and_then(|v| v.as_i64()),
            params.get("name").and_then(|v| v.as_str()),
        ) {
            out.insert(id, name.to_string());
        }
    }
}

pub(crate) fn decode_nt4_frames(bytes: &[u8]) -> Vec<(i64, i64, MpValue)> {
    let mut out = Vec::new();
    let mut cursor = bytes;
    while !cursor.is_empty() {
        let Ok(value) = rmpv::decode::read_value(&mut cursor) else {
            break;
        };
        let Some(arr) = value.as_array() else {
            continue;
        };
        if arr.len() < 4 {
            continue;
        }
        let Some(id) = mp_as_i64(&arr[0]) else {
            continue;
        };
        let Some(ty) = mp_as_i64(&arr[2]) else {
            continue;
        };
        out.push((id, ty, arr[3].clone()));
    }
    out
}

fn mp_as_i64(v: &MpValue) -> Option<i64> {
    v.as_i64().or_else(|| v.as_u64().map(|n| n as i64))
}

fn encode_publish_requests() -> String {
    let props = serde_json::json!({ "retained": true });
    serde_json::json!([
        { "method": "publish", "params": { "name": "/PenguinQuality/Verdict", "pubuid": 1, "type": "string", "properties": props } },
        { "method": "publish", "params": { "name": "/PenguinQuality/VerdictKind", "pubuid": 2, "type": "string", "properties": props } },
        { "method": "publish", "params": { "name": "/PenguinQuality/VerdictRed", "pubuid": 3, "type": "boolean", "properties": props } },
        { "method": "publish", "params": { "name": "/PenguinQuality/VerdictGreen", "pubuid": 4, "type": "boolean", "properties": props } },
        { "method": "publish", "params": { "name": "/PenguinQuality/VerdictLabel", "pubuid": 5, "type": "string", "properties": props } },
        { "method": "publish", "params": { "name": "/PenguinQuality/FailureCount", "pubuid": 6, "type": "int", "properties": props } },
        { "method": "publish", "params": { "name": "/PenguinQuality/FailureSummary", "pubuid": 7, "type": "string", "properties": props } }
    ])
    .to_string()
}

fn encode_verdict_binary(payload: &VerdictPayload) -> Result<Vec<u8>> {
    let is_red = payload.is_red();
    let frames: [(i64, i64, MpValue); 7] = [
        (1, NT4_TYPE_STRING, MpValue::from(payload.verdict.as_str())),
        (2, NT4_TYPE_STRING, MpValue::from(payload.kind.as_str())),
        (3, NT4_TYPE_BOOLEAN, MpValue::from(is_red)),
        (4, NT4_TYPE_BOOLEAN, MpValue::from(!is_red)),
        (5, NT4_TYPE_STRING, MpValue::from(payload.label.as_str())),
        (6, NT4_TYPE_INT, MpValue::from(payload.failure_count)),
        (
            7,
            NT4_TYPE_STRING,
            MpValue::from(payload.failure_summary.as_str()),
        ),
    ];
    let mut buf = Vec::with_capacity(256);
    for (pubuid, ty, val) in frames {
        let arr = MpValue::Array(vec![
            MpValue::from(pubuid),
            MpValue::from(0i64),
            MpValue::from(ty),
            val,
        ]);
        rmpv::encode::write_value(&mut buf, &arr)?;
    }
    Ok(buf)
}

/// Publish a retained Verdict to the robot over NT4 so LEDs can display Green/Red.
pub async fn publish_verdict(host: &str, payload: &VerdictPayload) -> Result<()> {
    let mut ws = connect_nt4(host, "PenguinQualityVerdict").await?;
    ws.send(Message::Text(encode_publish_requests()))
        .await
        .map_err(|e| format!("nt4 publish declare: {e}"))?;
    let bin = encode_verdict_binary(payload)?;
    ws.send(Message::Binary(bin))
        .await
        .map_err(|e| format!("nt4 publish data: {e}"))?;
    ws.flush().await.map_err(|e| format!("nt4 flush: {e}"))?;
    // Give NT4 server a moment to ingest retained updates before closing.
    tokio::time::sleep(Duration::from_millis(80)).await;
    let _ = ws.close(None).await;
    Ok(())
}

/// Tell the robot the crew loaded the Game Piece it asked for.
pub async fn publish_game_piece_loaded(host: &str) -> Result<()> {
    let mut ws = connect_nt4(host, "PenguinQualityGamePiece").await?;
    let decl = serde_json::json!([{
        "method": "publish",
        "params": {
            "name": GAME_PIECE_LOADED_FIELD,
            "pubuid": 1,
            "type": "boolean",
            "properties": { "retained": true }
        }
    }]);
    ws.send(Message::Text(decl.to_string()))
        .await
        .map_err(|e| format!("nt4 publish declare: {e}"))?;
    let mut buf = Vec::with_capacity(16);
    let frame = MpValue::Array(vec![
        MpValue::from(1i64),
        MpValue::from(0i64),
        MpValue::from(NT4_TYPE_BOOLEAN),
        MpValue::from(true),
    ]);
    rmpv::encode::write_value(&mut buf, &frame)?;
    ws.send(Message::Binary(buf))
        .await
        .map_err(|e| format!("nt4 publish data: {e}"))?;
    ws.flush().await.map_err(|e| format!("nt4 flush: {e}"))?;
    tokio::time::sleep(Duration::from_millis(80)).await;
    let _ = ws.close(None).await;
    Ok(())
}

pub fn publish_game_piece_loaded_blocking(host: &str) -> Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(publish_game_piece_loaded(host))
}

pub fn publish_saved_blocking(host: &str, saved: &SavedReport) -> Result<()> {
    let payload = VerdictPayload::from_saved(saved);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(publish_verdict(host, &payload))
}

/// CLI `penguin-quality publish [--robot HOST] [--verdict green|red] [--kind prematch|postmatch] [--label TEXT] [--summary TEXT]`
pub fn run_cli(args: &[String]) -> Result<ExitCode> {
    let mut host = std::env::var("PENGUIN_QUALITY_ROBOT").unwrap_or_else(|_| "robot.local".into());
    let mut verdict: Option<String> = None;
    let mut kind = "prematch".to_string();
    let mut label = String::new();
    let mut summary = String::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                eprintln!(
                    "Penguin Quality — Publish Verdict to robot NT4 (/PenguinQuality/Verdict*)\n\n\
                     usage: penguin-quality publish [--robot HOST] [--verdict green|red] [--kind prematch|postmatch] [--label TEXT] [--summary TEXT]\n\n\
                     Without --verdict, publishes the latest Report from the Library."
                );
                return Ok(ExitCode::SUCCESS);
            }
            "--robot" => {
                i += 1;
                host = args.get(i).ok_or("--robot needs a host")?.clone();
            }
            "--verdict" => {
                i += 1;
                let v = args
                    .get(i)
                    .ok_or("--verdict needs green or red")?
                    .to_ascii_lowercase();
                if v != "green" && v != "red" {
                    return Err("--verdict must be 'green' or 'red'".into());
                }
                verdict = Some(v);
            }
            "--kind" => {
                i += 1;
                kind = args
                    .get(i)
                    .ok_or("--kind needs prematch or postmatch")?
                    .clone();
            }
            "--label" => {
                i += 1;
                label = args.get(i).ok_or("--label needs text")?.clone();
            }
            "--summary" => {
                i += 1;
                summary = args.get(i).ok_or("--summary needs text")?.clone();
            }
            other => return Err(format!("unknown argument {other}").into()),
        }
        i += 1;
    }

    let payload = if let Some(v) = verdict {
        VerdictPayload {
            failure_count: if v == "red" && !summary.is_empty() {
                1
            } else {
                0
            },
            verdict: v,
            kind,
            label,
            failure_summary: summary,
        }
    } else {
        let lib = sync::library_dir();
        let latest = report::scan_library(&lib)
            .into_iter()
            .find_map(|s| s.latest_report().cloned())
            .ok_or(
                "no Report in Library to publish (pass --verdict green|red for bench testing)",
            )?;
        VerdictPayload::from_saved(&latest)
    };

    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(publish_verdict(&host, &payload))?;
    println!(
        "published {} ({}) to {host} (/PenguinQuality/Verdict)",
        payload.verdict.to_ascii_uppercase(),
        payload.kind
    );
    Ok(ExitCode::SUCCESS)
}

// --- live Wiring Map ---------------------------------------------------------

/// What the live wiring watcher reports.
#[derive(Debug, Clone, PartialEq)]
pub enum LiveEvent {
    Connecting(String),
    Connected(String),
    Disconnected(String),
    Bool(String, bool),
    Number(String, f64),
    /// About once a second while connected and quiet, so "ago" labels move.
    Idle,
}

/// Subscribe to `prefix` on the robot and report updates until `emit` returns
/// false or `alive` says stop. Read-only. Reconnects every second.
pub fn watch_prefix_blocking(
    address: &str,
    prefix: &str,
    mut emit: impl FnMut(LiveEvent) -> bool,
    alive: impl Fn() -> bool,
) {
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        emit(LiveEvent::Disconnected("could not start a runtime".into()));
        return;
    };
    rt.block_on(async {
        while alive() {
            if !emit(LiveEvent::Connecting(address.to_string())) {
                return;
            }
            match watch_session(address, prefix, &mut emit, &alive).await {
                Ok(()) => return,
                Err(reason) => {
                    if !emit(LiveEvent::Disconnected(reason.to_string())) {
                        return;
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    });
}

/// Ok(()) means the caller asked to stop. Err is a dropped connection.
async fn watch_session(
    address: &str,
    prefix: &str,
    emit: &mut impl FnMut(LiveEvent) -> bool,
    alive: &impl Fn() -> bool,
) -> Result<()> {
    let mut ws = connect_nt4(address, "PenguinQualityWiring").await?;
    let sub = serde_json::json!([{
        "method": "subscribe",
        "params": {
            "topics": [prefix],
            "subuid": 2,
            "options": { "prefix": true, "periodic": 0.1 }
        }
    }]);
    ws.send(Message::Text(sub.to_string()))
        .await
        .map_err(|e| format!("networktables subscribe: {e}"))?;
    if !emit(LiveEvent::Connected(address.to_string())) {
        let _ = ws.close(None).await;
        return Ok(());
    }
    let mut topics: HashMap<i64, String> = HashMap::new();
    let mut last_idle = tokio::time::Instant::now();
    loop {
        if !alive() {
            let _ = ws.close(None).await;
            return Ok(());
        }
        let next = tokio::time::timeout(Duration::from_millis(250), ws.next()).await;
        let msg = match next {
            Err(_) => {
                if last_idle.elapsed() >= Duration::from_secs(1) {
                    last_idle = tokio::time::Instant::now();
                    if !emit(LiveEvent::Idle) {
                        let _ = ws.close(None).await;
                        return Ok(());
                    }
                }
                continue;
            }
            Ok(None) => return Err("robot closed the connection".into()),
            Ok(Some(Err(e))) => return Err(format!("connection lost: {e}").into()),
            Ok(Some(Ok(msg))) => msg,
        };
        match msg {
            Message::Text(text) => parse_announcements(&text, &mut topics),
            Message::Binary(data) => {
                for (id, _ty, value) in decode_nt4_frames(&data) {
                    let Some(topic) = topics.get(&id) else {
                        continue;
                    };
                    let event = if let Some(b) = value.as_bool() {
                        LiveEvent::Bool(topic.clone(), b)
                    } else if let Some(n) = value
                        .as_f64()
                        .or_else(|| mp_as_i64(&value).map(|n| n as f64))
                    {
                        LiveEvent::Number(topic.clone(), n)
                    } else {
                        continue;
                    };
                    if !emit(event) {
                        let _ = ws.close(None).await;
                        return Ok(());
                    }
                }
            }
            Message::Close(_) => return Err("robot closed the connection".into()),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fms_bit_is_fourth() {
        assert!(!fms_from_control_word(0));
        assert!(!fms_from_control_word(0b001011));
        assert!(fms_from_control_word(FMS_ATTACHED_BIT));
        assert!(fms_from_control_word(0b110000));
    }

    #[test]
    fn encodes_retained_publish_and_roundtrips_binary_frames() {
        let decl = encode_publish_requests();
        assert!(decl.contains("/PenguinQuality/Verdict"));
        assert!(decl.contains("\"retained\":true"));
        assert!(decl.contains("/PenguinQuality/VerdictRed"));
        assert!(decl.contains("/PenguinQuality/VerdictGreen"));

        let payload = VerdictPayload {
            verdict: "red".into(),
            kind: "prematch".into(),
            label: "PrematchFull".into(),
            failure_count: 1,
            failure_summary: "Motor power path: FL steer 64 mΩ".into(),
        };
        let bin = encode_verdict_binary(&payload).unwrap();
        let decoded = decode_nt4_frames(&bin);
        assert_eq!(decoded.len(), 7);
        assert_eq!(decoded[0].0, 1);
        assert_eq!(decoded[0].2.as_str(), Some("red"));
        assert_eq!(decoded[2].0, 3);
        assert_eq!(decoded[2].2.as_bool(), Some(true));
        assert_eq!(decoded[3].0, 4);
        assert_eq!(decoded[3].2.as_bool(), Some(false));
        assert_eq!(decoded[5].0, 6);
        assert_eq!(mp_as_i64(&decoded[5].2), Some(1));
    }

    #[test]
    fn parses_nt4_announcements() {
        let json = r#"[{"method":"announce","params":{"id":42,"name":"/PenguinQuality/UtilityMode","type":"string"}}]"#;
        let mut map = HashMap::new();
        parse_announcements(json, &mut map);
        assert_eq!(
            map.get(&42).map(String::as_str),
            Some("/PenguinQuality/UtilityMode")
        );
    }
    #[test]
    fn address_defaults_to_nt4_port() {
        assert_eq!(
            split_host_port("10.62.38.2"),
            ("10.62.38.2".to_string(), 5810)
        );
        assert_eq!(
            split_host_port("localhost:5811"),
            ("localhost".to_string(), 5811)
        );
    }

    #[test]
    fn game_piece_prompt_is_read_and_answered() {
        use crate::matchsim::nt_server::{NtServer, Val};
        let server = NtServer::start(5817);
        server.set("/FMSInfo/FMSControlData", Val::Int(0));
        server.set(UTILITY_MODE_FIELD, Val::Str("GamePiece".into()));
        server.set(GAME_PIECE_PROMPT_FIELD, Val::Str("Load 1 Fuel".into()));
        server.set(GAME_PIECE_LOADED_FIELD, Val::Bool(false));
        let host = "127.0.0.1:5817";
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut state = rt.block_on(read_robot_state(host, UTILITY_MODE_FIELD));
        for _ in 0..20 {
            if state.fms != FmsState::Unknown {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
            state = rt.block_on(read_robot_state(host, UTILITY_MODE_FIELD));
        }
        assert_eq!(state.utility_mode.as_deref(), Some("GamePiece"));
        assert_eq!(state.game_piece_prompt.as_deref(), Some("Load 1 Fuel"));

        assert_eq!(server.client_value(GAME_PIECE_LOADED_FIELD), None);
        publish_game_piece_loaded_blocking(host).unwrap();
        assert_eq!(
            server.client_value(GAME_PIECE_LOADED_FIELD).as_deref(),
            Some("true")
        );

        server.set(GAME_PIECE_PROMPT_FIELD, Val::Str(String::new()));
        let state = rt.block_on(read_robot_state(host, UTILITY_MODE_FIELD));
        assert_eq!(state.game_piece_prompt, None);
    }

    #[test]
    #[allow(clippy::result_large_err)] // tungstenite handshake callback type
    fn watches_a_prefix_and_reports_values() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                listener.set_nonblocking(true).unwrap();
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                let (stream, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_hdr_async(
                    stream,
                    |_req: &tokio_tungstenite::tungstenite::handshake::server::Request,
                     mut resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
                        resp.headers_mut()
                            .insert("Sec-WebSocket-Protocol", HeaderValue::from_static(NT4_SUBPROTOCOL));
                        Ok(resp)
                    },
                )
                .await
                .unwrap();
                let Some(Ok(Message::Text(sub))) = ws.next().await else {
                    panic!("expected subscribe");
                };
                assert!(sub.contains("/PenguinQuality/Wiring/"));
                ws.send(Message::Text(
                    r#"[{"method":"announce","params":{"name":"/PenguinQuality/Wiring/rio/TalonFX-1/Connected","id":7,"type":"boolean","properties":{}}},
                       {"method":"announce","params":{"name":"/PenguinQuality/Wiring/rio/Status/OffCount","id":8,"type":"int","properties":{}}}]"#
                        .to_string(),
                ))
                .await
                .unwrap();
                let mut frame = Vec::new();
                for (id, ty, v) in [
                    (-1i64, NT4_TYPE_INT, MpValue::from(5)),
                    (7, NT4_TYPE_BOOLEAN, MpValue::from(false)),
                    (8, NT4_TYPE_INT, MpValue::from(3)),
                    (99, NT4_TYPE_BOOLEAN, MpValue::from(true)),
                ] {
                    let arr = MpValue::Array(vec![MpValue::from(id), MpValue::from(0), MpValue::from(ty), v]);
                    rmpv::encode::write_value(&mut frame, &arr).unwrap();
                }
                ws.send(Message::Binary(frame)).await.unwrap();
                while let Some(Ok(_)) = ws.next().await {}
            });
        });

        let mut values = Vec::new();
        watch_prefix_blocking(
            &format!("127.0.0.1:{port}"),
            "/PenguinQuality/Wiring/",
            |event| {
                if matches!(event, LiveEvent::Bool(..) | LiveEvent::Number(..)) {
                    values.push(event);
                }
                values.len() < 2
            },
            || true,
        );
        server.join().unwrap();
        assert_eq!(
            values,
            vec![
                LiveEvent::Bool(
                    "/PenguinQuality/Wiring/rio/TalonFX-1/Connected".into(),
                    false
                ),
                LiveEvent::Number("/PenguinQuality/Wiring/rio/Status/OffCount".into(), 3.0),
            ]
        );
    }
}
