use super::*;
use crate::{nt, phoenix, versions};
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use std::{
    error::Error,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};
use tokio::{
    sync::{mpsc, Notify},
    time::sleep,
};
use tokio_tungstenite::tungstenite::Message;

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const CONTROL: &str = "/FMSInfo/FMSControlData";
const DS_CONTROL_WORD: &str = "/DriverStation/ControlWord";
const ATTACHED: &str = "/DriverStation/FMSAttached";
const AK_ATTACHED: &str = "/AdvantageKit/DriverStation/FMSAttached";
const DS_ATTACHED: &str = "/DriverStation/DSAttached";
const AK_DS_ATTACHED: &str = "/AdvantageKit/DriverStation/DSAttached";
const ENABLED: &str = "/DriverStation/Enabled";
const AK_ENABLED: &str = "/AdvantageKit/DriverStation/Enabled";
const BUILD_DATE: &str = "/AdvantageKit/RealMetadata/BuildDate";
const UTILITY_MODE: &str = crate::report::UTILITY_MODE_FIELD;
const AK_UTILITY_MODE: &str = "/AdvantageKit/RealOutputs/PenguinQuality/UtilityMode";
const UTILITY_STEP: &str = "/PenguinQuality/Step";
const AK_UTILITY_STEP: &str = "/AdvantageKit/RealOutputs/PenguinQuality/Step";
const GAME_PIECE_PROMPT: &str = nt::GAME_PIECE_PROMPT_FIELD;

/// Unpack WPILib 2027 `struct:ControlWord`:
/// `uint64 opModeHash:56; enum robotMode:2; bool enabled:1; bool eStop:1; bool fmsAttached:1; bool dsAttached:1;`
fn parse_ds_control_word(raw: &[u8]) -> Option<(bool, bool, bool)> {
    let bytes: [u8; 8] = raw.try_into().ok()?;
    let word = u64::from_le_bytes(bytes);
    Some((
        (word >> 58) & 1 != 0,
        (word >> 60) & 1 != 0,
        (word >> 61) & 1 != 0,
    ))
}

#[derive(Clone, Default)]
pub struct ClearHandle {
    gen: Arc<AtomicU64>,
    notify: Arc<Notify>,
}

impl ClearHandle {
    pub fn request(&self) -> u64 {
        let next = self.gen.fetch_add(1, Ordering::AcqRel) + 1;
        self.notify.notify_one();
        next
    }

    pub fn generation(&self) -> u64 {
        self.gen.load(Ordering::Acquire)
    }
}

/// Callback runs at most ten times a second. Return false to stop and drop all sockets.
/// Uses built-in default Live Watch rules.
pub fn watch(address: &str, diag_port: u16, mut emit: impl FnMut(&Snapshot) -> bool) {
    watch_with_rules(
        address,
        diag_port,
        LiveRulesConfig::builtin(),
        ClearHandle::default(),
        |_, state| emit(state),
    );
}

/// Like [`watch`], also wakes immediately when [`ClearHandle::request`] is called.
pub fn watch_with_clear(
    address: &str,
    diag_port: u16,
    clear: ClearHandle,
    emit: impl FnMut(u64, &Snapshot) -> bool,
) {
    watch_with_rules(address, diag_port, LiveRulesConfig::builtin(), clear, emit);
}

/// Run Live Watch using rules compiled from `rules.yaml` (or built-in defaults).
///
/// SAFETY: `diag_port` MUST be `0` unless the user explicitly opted into `settings.live_watch_diag`
/// (or loopback `pq-matchsim` sandbox). Never poll Phoenix `:1250` by default.
pub fn watch_with_rules(
    address: &str,
    diag_port: u16,
    rules: LiveRulesConfig,
    clear: ClearHandle,
    mut emit: impl FnMut(u64, &Snapshot) -> bool,
) {
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return;
    };
    rt.block_on(async {
        let mut d = Detector::new(rules);
        let mut seen_gen = clear.generation();
        // Emit initial configured check list even before connecting so UI knows the rules.
        if !emit(seen_gen, &d.state) {
            return;
        }
        loop {
            if session(address, diag_port, &mut d, &clear, &mut seen_gen, &mut emit)
                .await
                .is_ok()
            {
                break;
            }
            d.disconnect();
            let cur = clear.generation();
            if cur != seen_gen {
                seen_gen = cur;
                d.clear(Instant::now());
            }
            if !emit(seen_gen, &d.state) {
                break;
            }
            tokio::select! {
                _ = sleep(Duration::from_secs(1)) => {}
                _ = clear.notify.notified() => {
                    let cur = clear.generation();
                    if cur != seen_gen {
                        seen_gen = cur;
                        d.clear(Instant::now());
                        if !emit(seen_gen, &d.state) {
                            break;
                        }
                    }
                }
            }
        }
    });
}

fn wanted_with_rules(name: &str, extra: &HashSet<String>, want_versions: bool) -> bool {
    if extra.contains(name) {
        return true;
    }
    if want_versions
        && (versions::parse_version_topic(name).is_some()
            || versions::parse_firmware_topic(name).is_some()
            || versions::parse_phoenix_version_signal(name).is_some()
            || versions::is_photonvision_version_topic(name))
    {
        return true;
    }
    matches!(
        name,
        CONTROL
            | DS_CONTROL_WORD
            | ATTACHED
            | AK_ATTACHED
            | DS_ATTACHED
            | AK_DS_ATTACHED
            | ENABLED
            | AK_ENABLED
            | BUILD_DATE
            | UTILITY_MODE
            | AK_UTILITY_MODE
            | UTILITY_STEP
            | AK_UTILITY_STEP
            | GAME_PIECE_PROMPT
            | "/AdvantageKit/Timestamp"
    ) || (name.ends_with("Connected") && !name.contains("/SystemStats/NTClients/"))
        || name.ends_with("/RealOutputs/Console")
        || matches!(
            name.rsplit_once("/SystemStats/"),
            Some((
                _,
                "BrownedOut"
                    | "FaultCounts/Brownout"
                    | "FaultCounts/CANBusDown"
                    | "CANBus/OffCount"
                    | "CommsDisableCount"
            ))
        )
}

#[cfg(test)]
fn wanted(name: &str) -> bool {
    wanted_with_rules(name, &HashSet::new(), true)
}

async fn subscribe(
    ws: &mut nt::Nt4Socket,
    id: usize,
    names: &[&str],
    discovery: bool,
) -> Result<()> {
    let options = if discovery {
        json!({"prefix":true,"topicsonly":true})
    } else {
        json!({"periodic":0.05,"all":true})
    };
    let sub =
        json!([{"method":"subscribe","params":{"topics":names,"subuid":id,"options":options}}]);
    ws.send(Message::Text(sub.to_string())).await?;
    Ok(())
}

enum Pit {
    Console(String, usize),
    Scan(Option<Vec<PhoenixDevice>>),
}

async fn console_session(host: &str, tx: &mpsc::Sender<Pit>) -> Result<()> {
    let mut ws = nt::connect_nt4(&format!("{host}:6810"), "PenguinQualityConsole").await?;
    subscribe(
        &mut ws,
        1,
        &["/Netcomm/Console/ConsoleLine", "/Netcomm/Console/ErrorInfo"],
        false,
    )
    .await?;
    let mut topics: HashMap<i64, String> = HashMap::new();
    while let Some(msg) = ws.next().await {
        match msg? {
            Message::Text(s) => nt::parse_announcements(&s, &mut topics),
            Message::Binary(buf) => {
                for (id, _, v) in nt::decode_nt4_frames(&buf) {
                    let Some(name) = topics.get(&id) else {
                        continue;
                    };
                    let text = match v {
                        rmpv::Value::Binary(raw) => {
                            crate::ds_log::console_text(&raw, name.ends_with("/ErrorInfo"))
                        }
                        _ => v.as_str().map(str::to_owned),
                    };
                    if let Some(s) = text {
                        tx.send(Pit::Console(s, 2)).await?;
                    }
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
    Ok(())
}

// WPILib vscode-wpilib/src/riolog/{rioconsole,shared/message}.ts.
// The two-byte length includes the tag. A print carries time and sequence
// before its text. Errors add an occurrence count, error code and flags.
fn rio_text(frame: &[u8]) -> Option<String> {
    let (&tag, body) = frame.split_first()?;
    match tag {
        12 => Some(String::from_utf8_lossy(body.get(6..)?).into_owned()),
        11 if body.get(12)? & 1 != 0 => {
            let mut rest = body.get(13..)?;
            let mut field = || {
                let len = u16::from_be_bytes(rest.get(..2)?.try_into().ok()?) as usize;
                let s = std::str::from_utf8(rest.get(2..2 + len)?).ok()?;
                rest = &rest[2 + len..];
                Some(s)
            };
            let details = field()?;
            Some(format!("Error at {}: {details}\n", field()?))
        }
        _ => None,
    }
}

async fn rio_session(host: &str, tx: &mpsc::Sender<Pit>) -> Result<()> {
    use tokio::io::AsyncReadExt;
    let mut socket = tokio::net::TcpStream::connect((host, 1741)).await?;
    loop {
        let size = socket.read_u16().await?;
        let mut frame = vec![0; size as usize];
        socket.read_exact(&mut frame).await?;
        if let Some(text) = rio_text(&frame) {
            tx.send(Pit::Console(text, 1)).await?;
        }
    }
}

#[test]
fn rio_print_and_error_frames() {
    assert_eq!(rio_text(b"\x0c\0\0\0\0\0\0hello").as_deref(), Some("hello"));
    let mut frame = vec![11];
    frame.resize(14, 0);
    frame.extend(b"\0\x04oops\0\x05drive");
    assert!(rio_text(&frame).is_none());
    frame[13] = 1;
    assert_eq!(rio_text(&frame).as_deref(), Some("Error at drive: oops\n"));
    frame.pop();
    assert!(rio_text(&frame).is_none());
}

#[test]
fn wanted_ignores_transient_nt_clients() {
    assert!(!wanted(
        "/AdvantageKit/SystemStats/NTClients/PenguinQualitySync@3/Connected"
    ));
    assert!(wanted("/AdvantageKit/Pivot/Connected"));
    assert!(wanted("/AdvantageKit/Drive/Module0/DriveConnected"));
    assert!(wanted("/AdvantageKit/DriverStation/DSAttached"));
    assert!(wanted("/DriverStation/ControlWord"));
    assert!(wanted("/AdvantageKit/SystemStats/OS/Version"));
    assert!(wanted("/photonvision/version"));
    assert!(wanted("/PenguinQuality/Versions/wpilib"));
    assert!(wanted("/PenguinQuality/Firmware/TalonFX-54"));
    assert!(wanted("/AdvantageKit/Phoenix6/TalonFX-54/VersionMajor"));
}

#[test]
fn parses_systemcore_control_word_bits() {
    // Real captured SystemCore ControlWord with dsAttached=true, fmsAttached=false, enabled=false.
    let raw = [0xce, 0x84, 0xdb, 0xfb, 0xff, 0xff, 0xff, 0x23];
    assert_eq!(parse_ds_control_word(&raw), Some((false, false, true)));
    // enabled=true (bit 58), fmsAttached=true (bit 60), dsAttached=true (bit 61).
    let mut word: u64 = 0;
    word |= (1 << 58) | (1 << 60) | (1 << 61);
    assert_eq!(
        parse_ds_control_word(&word.to_le_bytes()),
        Some((true, true, true))
    );
}

// Dropping this future stops the readers. An already dispatched blocking GET can
// finish, but its result cannot cross into another run.
async fn pit(host: String, port: u16, tx: mpsc::Sender<Pit>) {
    // Allow the initial control word and any separate DS flags to arrive
    // before starting pit-only traffic. Any attached flag cancels this future.
    sleep(Duration::from_millis(400)).await;
    tokio::join!(
        async {
            loop {
                let _ = rio_session(&host, &tx).await;
                sleep(Duration::from_secs(5)).await;
            }
        },
        async {
            loop {
                let _ = console_session(&host, &tx).await;
                sleep(Duration::from_secs(5)).await;
            }
        },
        async {
            if port == 0 {
                std::future::pending::<()>().await;
                return;
            }
            loop {
                let h = host.clone();
                let result = tokio::task::spawn_blocking(move || phoenix::fetch_at(&h, port).ok())
                    .await
                    .ok()
                    .flatten();
                if tx.send(Pit::Scan(result)).await.is_err() {
                    break;
                }
                sleep(Duration::from_secs(2)).await;
            }
        }
    );
}

async fn session(
    address: &str,
    port: u16,
    d: &mut Detector,
    clear: &ClearHandle,
    seen_gen: &mut u64,
    emit: &mut impl FnMut(u64, &Snapshot) -> bool,
) -> Result<()> {
    let extra_topics = d.config.extra_topics();
    let want_versions = d.config.needs_versions();
    let mut ws = nt::connect_nt4(address, "PenguinQualityLive").await?;
    subscribe(&mut ws, 1, &["/"], true).await?;
    d.state.connected = true;
    let mut topics: HashMap<i64, String> = HashMap::new();
    let mut subscribed = HashSet::new();
    let mut fms = HashMap::new();
    let mut enabled_map = HashMap::new();
    let mut ds_attached_map = HashMap::new();
    let mut timer = tokio::time::interval(Duration::from_millis(100));
    let mut ping = tokio::time::interval(Duration::from_secs(2));
    ping.tick().await;
    let mut last_rx = Instant::now();
    let mut readers = None;
    let (_, mut rx) = mpsc::channel(64);
    loop {
        let cur = clear.generation();
        if cur != *seen_gen {
            *seen_gen = cur;
            d.clear(Instant::now());
            if !emit(*seen_gen, &d.state) {
                return Ok(());
            }
        }
        tokio::select! {
            _ = clear.notify.notified() => {
                let cur = clear.generation();
                if cur != *seen_gen {
                    *seen_gen = cur;
                    d.clear(Instant::now());
                    if !emit(*seen_gen, &d.state) { return Ok(()); }
                }
            }
            _=timer.tick()=>{
                d.tick(Instant::now());
                if !emit(*seen_gen, &d.state){return Ok(());}
            }
            _=ping.tick()=>{
                if last_rx.elapsed() >= Duration::from_secs(6) {
                    return Err("NT4 connection silent".into());
                }
                ws.send(Message::Ping(Vec::new().into())).await?;
            }
            _ = async { if let Some(task) = &mut readers { task.await } }, if readers.is_some() => {}
            Some(event)=rx.recv(),if readers.is_some()=>match event {
                Pit::Console(text, source)=>d.console(&text,source,Instant::now()),
                Pit::Scan(Some(devices))=>d.inventory(devices),
                Pit::Scan(None)=>{
                    d.devices.clear();
                    d.live_versions.phoenix_firmware.clear();
                    d.clear_phoenix_firmware_observed();
                }
            },
            msg=ws.next()=>{
                last_rx = Instant::now();
                match msg.ok_or("closed")?? {
                Message::Close(_)=>return Err("closed".into()),
                Message::Text(s)=>{
                    // An unpublished signal has no value. Never let a pending
                    // disconnect timer turn a removed topic into a failure.
                    if s.contains("unannounce") {
                        let messages: Vec<serde_json::Value> = serde_json::from_str(&s)?;
                        for msg in messages.iter().filter(|m|m["method"]=="unannounce") {
                            let Some(id)=msg["params"]["id"].as_i64() else { continue };
                            let Some(name)=topics.remove(&id) else { continue };
                            d.links.remove(&name);
                            d.counters.remove(&name);
                            enabled_map.remove(&name);
                            ds_attached_map.remove(&name);
                            if d.unannounce_utility_topic(&name) && !emit(*seen_gen, &d.state) {
                                return Ok(());
                            }
                            if fms.remove(&name).is_some() {
                                return Err("FMS signal removed".into());
                            }
                        }
                    }
                    let mut announced=HashMap::new();
                    nt::parse_announcements(&s,&mut announced);
                    let new:Vec<_>=announced
                        .values()
                        .filter(|n|wanted_with_rules(n, &extra_topics, want_versions)&&subscribed.insert((*n).clone()))
                        .map(String::as_str)
                        .collect();
                    if !new.is_empty(){subscribe(&mut ws,1+subscribed.len(),&new,false).await?;}
                    topics.extend(announced);
                },
                Message::Binary(buf)=>{
                    let now = Instant::now();
                    for (id,_,v) in nt::decode_nt4_frames(&buf) {
                        let Some(name)=topics.get(&id).map(String::as_str) else{continue};
                        if matches!(name, CONTROL | DS_CONTROL_WORD | ATTACHED | AK_ATTACHED) {
                            let cw = if name == DS_CONTROL_WORD {
                                match &v {
                                    rmpv::Value::Binary(raw) => parse_ds_control_word(raw),
                                    _ => None,
                                }
                            } else {
                                None
                            };
                            if let Some((en, _, _)) = cw {
                                enabled_map.insert(name.to_owned(), en);
                                d.enabled(enabled_map.values().any(|&b| b), now);
                            } else if name == CONTROL {
                                if let Some(en) = v.as_i64().map(nt::enabled_from_control_word) {
                                    enabled_map.insert(name.to_owned(), en);
                                    d.enabled(enabled_map.values().any(|&b| b), now);
                                }
                            }
                            if let Some((_, _, ds_ok)) = cw {
                                ds_attached_map.insert(name.to_owned(), ds_ok);
                                d.ds_attached(ds_attached_map.values().all(|&b| b), now);
                            }
                            let flag = if let Some((_, fms_flag, _)) = cw {
                                Some(fms_flag)
                            } else if name == CONTROL {
                                v.as_i64().map(nt::fms_from_control_word)
                            } else {
                                v.as_bool()
                            };
                            if let Some(flag)=flag {
                                fms.insert(name.to_owned(),flag);
                                let attached=fms.values().any(|&b|b);
                                d.fms(attached);
                                if attached {readers=None;}
                                else if readers.is_none(){
                                    let (tx,next)=mpsc::channel(64);
                                    rx=next;
                                    readers=Some(Box::pin(pit(nt::split_host_port(address).0,port,tx)));
                                }
                                // Cancel any optional app-side LED task immediately.
                                if !emit(*seen_gen, &d.state) { return Ok(()); }
                            }
                        } else if matches!(name, DS_ATTACHED | AK_DS_ATTACHED) {
                            if let Some(ds_ok) = v.as_bool() {
                                ds_attached_map.insert(name.to_owned(), ds_ok);
                                d.ds_attached(ds_attached_map.values().all(|&b| b), now);
                            }
                        } else if matches!(name, ENABLED | AK_ENABLED) {
                            if let Some(en) = v.as_bool() {
                                enabled_map.insert(name.to_owned(), en);
                                d.enabled(enabled_map.values().any(|&b| b), now);
                            }
                        } else if name == BUILD_DATE {
                            if let Some(s) = v.as_str() {
                                d.build_date(s, now);
                            }
                        } else if matches!(name, UTILITY_MODE | AK_UTILITY_MODE) {
                            if let Some(s) = v.as_str() {
                                if d.set_utility_mode(name, s) && !emit(*seen_gen, &d.state) {
                                    return Ok(());
                                }
                            }
                        } else if matches!(name, UTILITY_STEP | AK_UTILITY_STEP) {
                            if let Some(s) = v.as_str() {
                                if d.set_utility_step(name, s) && !emit(*seen_gen, &d.state) {
                                    return Ok(());
                                }
                            }
                        } else if name == GAME_PIECE_PROMPT {
                            if let Some(s) = v.as_str() {
                                if d.set_game_piece_prompt(s) && !emit(*seen_gen, &d.state) {
                                    return Ok(());
                                }
                            }
                        } else if name.ends_with("/RealOutputs/Console"){
                            if let Some(s)=v.as_str(){d.console(s,0,now);}
                        } else if let Some(s) = v.as_str() {
                            d.text(name, s);
                        } else if let Some(b)=v.as_bool(){
                            d.boolean(name,b,now);
                        } else if let Some(n)=v.as_f64().or_else(||v.as_i64().map(|x|x as f64)){
                            d.number(name,n,now);
                        }
                    }
                },
                _=>{}
                }
            }
        }
    }
}
