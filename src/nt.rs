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
}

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

pub fn fms_from_control_word(word: i64) -> bool {
    word & FMS_ATTACHED_BIT != 0
}

async fn connect_nt4(
    host: &str,
    client_name: &str,
) -> Result<
    tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
> {
    let url = format!("ws://{host}:{NT4_PORT}/nt/{client_name}");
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
        },
    }
}

async fn read_robot_state_inner(host: &str, utility_field: &str) -> Result<RobotNtState> {
    let mut ws = connect_nt4(host, "PenguinQualitySync").await?;
    let sub = serde_json::json!([{
        "method": "subscribe",
        "params": {
            "topics": ["/FMSInfo/FMSControlData", "/DriverStation/FMSAttached", utility_field],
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

    let deadline = tokio::time::Instant::now() + Duration::from_millis(900);
    while tokio::time::Instant::now() < deadline {
        if fms != FmsState::Unknown && saw_utility {
            break;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let next = tokio::time::timeout(remaining, ws.next())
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
                for (id, ty, val) in decode_nt4_frames(&data) {
                    let topic = topic_names.get(&id).map(String::as_str);
                    match (topic, ty) {
                        (Some("/FMSInfo/FMSControlData"), NT4_TYPE_INT)
                        | (None, NT4_TYPE_INT) => {
                            if let Some(word) = mp_as_i64(&val) {
                                fms = if fms_from_control_word(word) {
                                    FmsState::Attached
                                } else {
                                    FmsState::Clear
                                };
                            }
                        }
                        (Some("/DriverStation/FMSAttached"), NT4_TYPE_BOOLEAN)
                        | (None, NT4_TYPE_BOOLEAN) => {
                            if let Some(attached) = val.as_bool() {
                                fms = if attached {
                                    FmsState::Attached
                                } else {
                                    FmsState::Clear
                                };
                            }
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
    Ok(RobotNtState { fms, utility_mode })
}

fn clean_utility_mode(raw: Option<&str>) -> Option<String> {
    let s = raw?.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("none") || s.eq_ignore_ascii_case("false") {
        None
    } else {
        Some(s.to_string())
    }
}

fn parse_announcements(text: &str, out: &mut HashMap<i64, String>) {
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

fn decode_nt4_frames(bytes: &[u8]) -> Vec<(i64, i64, MpValue)> {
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
                let v = args.get(i).ok_or("--verdict needs green or red")?.to_ascii_lowercase();
                if v != "green" && v != "red" {
                    return Err("--verdict must be 'green' or 'red'".into());
                }
                verdict = Some(v);
            }
            "--kind" => {
                i += 1;
                kind = args.get(i).ok_or("--kind needs prematch or postmatch")?.clone();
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
            failure_count: if v == "red" && !summary.is_empty() { 1 } else { 0 },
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
            .ok_or("no Report in Library to publish (pass --verdict green|red for bench testing)")?;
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
}
