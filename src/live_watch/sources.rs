use super::*;
use crate::{nt, phoenix};
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use std::error::Error;
use tokio::{sync::mpsc, time::sleep};
use tokio_tungstenite::tungstenite::Message;

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const CONTROL: &str = "/FMSInfo/FMSControlData";
const ATTACHED: &str = "/DriverStation/FMSAttached";
const AK_ATTACHED: &str = "/AdvantageKit/DriverStation/FMSAttached";

/// Callback runs at most ten times a second. Return false to stop and drop all sockets.
pub fn watch(address: &str, diag_port: u16, mut emit: impl FnMut(&Snapshot) -> bool) {
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return;
    };
    rt.block_on(async {
        let mut d = Detector::default();
        loop {
            if session(address, diag_port, &mut d, &mut emit).await.is_ok() {
                break;
            }
            d.disconnect();
            if !emit(&d.state) {
                break;
            }
            sleep(Duration::from_secs(1)).await;
        }
    });
}

fn wanted(name: &str) -> bool {
    matches!(
        name,
        CONTROL | ATTACHED | AK_ATTACHED | "/AdvantageKit/Timestamp"
    ) || name.ends_with("Connected")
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
    let mut topics = HashMap::new();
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
    emit: &mut impl FnMut(&Snapshot) -> bool,
) -> Result<()> {
    let mut ws = nt::connect_nt4(address, "PenguinQualityLive").await?;
    subscribe(&mut ws, 1, &["/"], true).await?;
    d.state.connected = true;
    let mut topics = HashMap::new();
    let mut subscribed = HashSet::new();
    let mut fms = HashMap::new();
    let mut timer = tokio::time::interval(Duration::from_millis(100));
    let mut readers = None;
    let (_, mut rx) = mpsc::channel(64);
    loop {
        tokio::select! {
            _=timer.tick()=>{
                d.tick(Instant::now());
                if !emit(&d.state){return Ok(());}
            }
            _ = async { if let Some(task) = &mut readers { task.await } }, if readers.is_some() => {}
            Some(event)=rx.recv(),if readers.is_some()=>match event {
                Pit::Console(text, source)=>d.console(&text,source),
                Pit::Scan(Some(devices))=>d.inventory(devices),
                Pit::Scan(None)=>{d.devices.clear();d.state.observed.remove(MIXED);}
            },
            msg=ws.next()=>match msg.ok_or("closed")?? {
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
                            if fms.remove(&name).is_some() {
                                return Err("FMS signal removed".into());
                            }
                        }
                    }
                    let mut announced=HashMap::new();
                    nt::parse_announcements(&s,&mut announced);
                    let new:Vec<_>=announced.values().filter(|n|wanted(n)&&subscribed.insert((*n).clone())).map(String::as_str).collect();
                    if !new.is_empty(){subscribe(&mut ws,1+subscribed.len(),&new,false).await?;}
                    topics.extend(announced);
                },
                Message::Binary(buf)=>{
                    for (id,_,v) in nt::decode_nt4_frames(&buf) {
                        let Some(name)=topics.get(&id).map(String::as_str) else{continue};
                        if matches!(name,CONTROL|ATTACHED|AK_ATTACHED) {
                            let flag=if name==CONTROL {v.as_i64().map(nt::fms_from_control_word)}else{v.as_bool()};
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
                                if !emit(&d.state) { return Ok(()); }
                            }
                        } else if name.ends_with("/RealOutputs/Console"){
                            if let Some(s)=v.as_str(){d.console(s,0);}
                        } else if let Some(b)=v.as_bool(){d.boolean(name,b,Instant::now());}
                        else if let Some(n)=v.as_f64().or_else(||v.as_i64().map(|x|x as f64)){d.number(name,n);}
                    }
                },
                _=>{}
            }
        }
    }
}
