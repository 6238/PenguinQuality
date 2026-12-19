//! A small NT4 server so the Match Simulator can stand in for SystemCore's NetworkTables.
//!
//! Enough of NT4.0 for Penguin Quality: `subscribe` (exact or prefix), `publish`, value frames
//! both ways, and the time-sync ping. Topics the simulator sets are announced to matching
//! subscribers; values clients publish (the Verdict topics) are stored so the simulator can show
//! the "robot LED". Taking the robot offline closes the listener so the port refuses connections,
//! the same thing Penguin Quality sees when SystemCore is unplugged.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use rmpv::Value as Mp;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, watch};
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;

const SUBPROTOCOL: &str = "networktables.first.wpi.edu";

#[derive(Debug, Clone, PartialEq)]
pub enum Val {
    Bool(bool),
    Int(i64),
    Double(f64),
    Str(String),
}

impl Val {
    fn type_name(&self) -> &'static str {
        match self {
            Val::Bool(_) => "boolean",
            Val::Int(_) => "int",
            Val::Double(_) => "double",
            Val::Str(_) => "string",
        }
    }

    fn to_mp(&self) -> Mp {
        match self {
            Val::Bool(b) => Mp::from(*b),
            Val::Int(i) => Mp::from(*i),
            Val::Double(d) => Mp::from(*d),
            Val::Str(s) => Mp::from(s.as_str()),
        }
    }
}

#[derive(Debug, Clone)]
struct Topic {
    id: i64,
    ty: String,
    value: Mp,
    /// Set by a client (e.g. Penguin Quality's Verdict), not by the simulator.
    from_client: bool,
}

#[derive(Default)]
struct State {
    topics: BTreeMap<String, Topic>,
    next_id: i64,
    clients: Vec<String>,
    /// When each client name last connected. Penguin Quality polls with connections that last
    /// milliseconds, so "connected right now" almost never catches it.
    seen: HashMap<String, Instant>,
    status: String,
}

impl State {
    fn upsert(&mut self, name: &str, ty: &str, value: Mp, from_client: bool) {
        if let Some(t) = self.topics.get_mut(name) {
            t.value = value;
            t.ty = ty.to_string();
            t.from_client |= from_client;
            return;
        }
        self.next_id += 1;
        self.topics.insert(
            name.to_string(),
            Topic {
                id: self.next_id,
                ty: ty.to_string(),
                value,
                from_client,
            },
        );
    }
}

/// Handle to the running server. Cheap to clone.
#[derive(Clone)]
pub struct NtServer {
    state: Arc<Mutex<State>>,
    updates: broadcast::Sender<String>,
    online: Arc<watch::Sender<bool>>,
    port: u16,
    started: Instant,
}

impl NtServer {
    /// Start listening on `127.0.0.1:port` in a background thread.
    pub fn start(port: u16) -> Self {
        let (updates, _) = broadcast::channel(1024);
        let (online, _) = watch::channel(true);
        let server = Self {
            state: Arc::new(Mutex::new(State {
                status: "starting".into(),
                ..State::default()
            })),
            updates,
            online: Arc::new(online),
            port,
            started: Instant::now(),
        };
        let bg = server.clone();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("tokio runtime");
            rt.block_on(bg.accept_loop());
        });
        server
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn set(&self, name: &str, value: Val) {
        let changed = {
            let mut st = self.state.lock().unwrap();
            let mp = value.to_mp();
            let same = st.topics.get(name).is_some_and(|t| t.value == mp);
            st.upsert(name, value.type_name(), mp, false);
            !same
        };
        if changed {
            let _ = self.updates.send(name.to_string());
        }
    }

    pub fn set_online(&self, on: bool) {
        self.online.send_replace(on);
    }

    pub fn online(&self) -> bool {
        *self.online.borrow()
    }

    pub fn status(&self) -> String {
        self.state.lock().unwrap().status.clone()
    }

    pub fn clients(&self) -> Vec<String> {
        self.state.lock().unwrap().clients.clone()
    }

    /// Client names that connected within `within` (including ones connected now).
    pub fn recent_clients(&self, within: Duration) -> Vec<String> {
        let st = self.state.lock().unwrap();
        let mut out: Vec<String> = st
            .seen
            .iter()
            .filter(|(_, t)| t.elapsed() <= within)
            .map(|(n, _)| n.clone())
            .collect();
        for c in &st.clients {
            if !out.contains(c) {
                out.push(c.clone());
            }
        }
        out.sort();
        out
    }

    /// A string or bool value a client published (e.g. `/PenguinQuality/Verdict`).
    pub fn client_value(&self, name: &str) -> Option<String> {
        let st = self.state.lock().unwrap();
        let t = st.topics.get(name).filter(|t| t.from_client)?;
        Some(display(&t.value))
    }

    /// Forget values clients published (e.g. clear the robot LED between test runs).
    pub fn clear_client_values(&self) {
        let mut st = self.state.lock().unwrap();
        st.topics.retain(|_, t| !t.from_client);
    }

    fn set_status(&self, s: impl Into<String>) {
        self.state.lock().unwrap().status = s.into();
    }

    fn now_us(&self) -> u64 {
        self.started.elapsed().as_micros() as u64
    }

    async fn accept_loop(self) {
        let mut online = self.online.subscribe();
        loop {
            if !*online.borrow_and_update() {
                self.set_status("offline (robot unplugged)");
                if online.changed().await.is_err() {
                    return;
                }
                continue;
            }
            let listener = match TcpListener::bind(("127.0.0.1", self.port)).await {
                Ok(l) => l,
                Err(e) => {
                    self.set_status(format!(
                        "port {} busy ({e}) — close the WPILib sim or other NT4 server",
                        self.port
                    ));
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                }
            };
            self.set_status(format!("listening on 127.0.0.1:{}", self.port));
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        if let Ok((stream, _)) = accepted {
                            let me = self.clone();
                            tokio::spawn(async move { me.serve(stream).await });
                        }
                    }
                    changed = online.changed() => {
                        if changed.is_err() {
                            return;
                        }
                        if !*online.borrow() {
                            break; // drop the listener: connections are refused while offline
                        }
                    }
                }
            }
        }
    }

    async fn serve(self, stream: TcpStream) {
        let mut client_name = String::from("client");
        let ws =
            tokio_tungstenite::accept_hdr_async(stream, |req: &Request, mut resp: Response| {
                if let Some(name) = req.uri().path().strip_prefix("/nt/") {
                    client_name = name.to_string();
                }
                let offered = req
                    .headers()
                    .get("Sec-WebSocket-Protocol")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                let pick = offered
                    .split(',')
                    .map(str::trim)
                    .find(|p| *p == SUBPROTOCOL)
                    .or_else(|| offered.split(',').map(str::trim).find(|p| !p.is_empty()));
                if let Some(p) = pick {
                    if let Ok(v) = HeaderValue::from_str(p) {
                        resp.headers_mut().insert("Sec-WebSocket-Protocol", v);
                    }
                }
                Ok(resp)
            })
            .await;
        let Ok(mut ws) = ws else {
            return;
        };
        let label = client_name.clone();
        {
            let mut st = self.state.lock().unwrap();
            st.clients.push(label.clone());
            st.seen.insert(label.clone(), Instant::now());
        }

        let mut updates = self.updates.subscribe();
        let mut online = self.online.subscribe();
        let mut conn = Conn::default();

        loop {
            tokio::select! {
                msg = ws.next() => {
                    let Some(Ok(msg)) = msg else { break };
                    let out = match msg {
                        Message::Text(text) => self.on_text(&mut conn, &text),
                        Message::Binary(data) => self.on_binary(&mut conn, &data),
                        Message::Ping(p) => vec![Message::Pong(p)],
                        Message::Close(_) => break,
                        _ => Vec::new(),
                    };
                    if send_all(&mut ws, out).await.is_err() {
                        break;
                    }
                }
                name = updates.recv() => {
                    let names = match name {
                        Ok(n) => vec![n],
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            self.state.lock().unwrap().topics.keys().cloned().collect()
                        }
                        Err(_) => break,
                    };
                    let out = self.push(&mut conn, &names);
                    if send_all(&mut ws, out).await.is_err() {
                        break;
                    }
                }
                changed = online.changed() => {
                    if changed.is_err() || !*online.borrow() {
                        let _ = ws.close(None).await;
                        break;
                    }
                }
            }
        }
        let mut st = self.state.lock().unwrap();
        if let Some(i) = st.clients.iter().position(|c| *c == label) {
            st.clients.remove(i);
        }
    }

    fn on_text(&self, conn: &mut Conn, text: &str) -> Vec<Message> {
        let Ok(serde_json::Value::Array(msgs)) = serde_json::from_str::<serde_json::Value>(text)
        else {
            return Vec::new();
        };
        let mut newly_subscribed = false;
        for msg in msgs {
            let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
            let params = msg.get("params").cloned().unwrap_or_default();
            match method {
                "subscribe" => {
                    let topics = params
                        .get("topics")
                        .and_then(|t| t.as_array())
                        .map(|a| {
                            a.iter()
                                .filter_map(|t| t.as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default();
                    let prefix = params
                        .get("options")
                        .and_then(|o| o.get("prefix"))
                        .and_then(|p| p.as_bool())
                        .unwrap_or(false);
                    let subuid = params.get("subuid").and_then(|s| s.as_i64()).unwrap_or(0);
                    let names_only = params
                        .pointer("/options/topicsonly")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    conn.subs.insert(
                        subuid,
                        Sub {
                            topics,
                            prefix,
                            names_only,
                        },
                    );
                    newly_subscribed = true;
                }
                "unsubscribe" => {
                    if let Some(subuid) = params.get("subuid").and_then(|s| s.as_i64()) {
                        conn.subs.remove(&subuid);
                    }
                }
                "publish" => {
                    if let (Some(name), Some(pubuid)) = (
                        params.get("name").and_then(|n| n.as_str()),
                        params.get("pubuid").and_then(|p| p.as_i64()),
                    ) {
                        let ty = params.get("type").and_then(|t| t.as_str()).unwrap_or("raw");
                        conn.pubs.insert(pubuid, (name.to_string(), ty.to_string()));
                    }
                }
                "unpublish" => {
                    if let Some(pubuid) = params.get("pubuid").and_then(|p| p.as_i64()) {
                        conn.pubs.remove(&pubuid);
                    }
                }
                _ => {}
            }
        }
        if newly_subscribed {
            let names: Vec<String> = self.state.lock().unwrap().topics.keys().cloned().collect();
            return self.push(conn, &names);
        }
        Vec::new()
    }

    fn on_binary(&self, conn: &mut Conn, data: &[u8]) -> Vec<Message> {
        let mut cursor = data;
        let mut replies = Vec::new();
        let mut changed = Vec::new();
        while !cursor.is_empty() {
            let Ok(Mp::Array(frame)) = rmpv::decode::read_value(&mut cursor) else {
                break;
            };
            if frame.len() < 4 {
                continue;
            }
            let id = frame[0].as_i64().unwrap_or(i64::MIN);
            if id == -1 {
                // time sync: answer with our time and echo the client's
                let arr = Mp::Array(vec![
                    Mp::from(-1),
                    Mp::from(self.now_us()),
                    frame[2].clone(),
                    frame[3].clone(),
                ]);
                let mut buf = Vec::new();
                if rmpv::encode::write_value(&mut buf, &arr).is_ok() {
                    replies.push(Message::Binary(buf));
                }
                continue;
            }
            if let Some((name, ty)) = conn.pubs.get(&id) {
                self.state
                    .lock()
                    .unwrap()
                    .upsert(name, ty, frame[3].clone(), true);
                changed.push(name.clone());
            }
        }
        for name in changed {
            let _ = self.updates.send(name);
        }
        replies
    }

    /// Announce (if new to this client) and send the current value of each subscribed topic.
    fn push(&self, conn: &mut Conn, names: &[String]) -> Vec<Message> {
        let st = self.state.lock().unwrap();
        let mut announces = Vec::new();
        let mut buf = Vec::new();
        for name in names {
            if !conn.wants(name, false) {
                continue;
            }
            let Some(t) = st.topics.get(name) else {
                continue;
            };
            if conn.announced.insert(t.id) {
                announces.push(serde_json::json!({
                    "method": "announce",
                    "params": { "name": name, "id": t.id, "type": t.ty, "properties": {} }
                }));
            }
            if !conn.wants(name, true) {
                continue;
            }
            let arr = Mp::Array(vec![
                Mp::from(t.id),
                Mp::from(self.now_us()),
                Mp::from(type_code(&t.ty)),
                t.value.clone(),
            ]);
            let _ = rmpv::encode::write_value(&mut buf, &arr);
        }
        let mut out = Vec::new();
        if !announces.is_empty() {
            out.push(Message::Text(
                serde_json::Value::Array(announces).to_string(),
            ));
        }
        if !buf.is_empty() {
            out.push(Message::Binary(buf));
        }
        out
    }
}

async fn send_all<S>(ws: &mut S, msgs: Vec<Message>) -> Result<(), ()>
where
    S: SinkExt<Message> + Unpin,
{
    for m in msgs {
        ws.send(m).await.map_err(|_| ())?;
    }
    Ok(())
}

#[derive(Default)]
struct Conn {
    subs: HashMap<i64, Sub>,
    pubs: HashMap<i64, (String, String)>,
    announced: HashSet<i64>,
}

impl Conn {
    fn wants(&self, name: &str, values: bool) -> bool {
        self.subs.values().any(|s| {
            if values && s.names_only {
                return false;
            }
            s.topics.iter().any(|t| {
                if s.prefix {
                    name.starts_with(t.as_str())
                } else {
                    name == t
                }
            })
        })
    }
}

struct Sub {
    names_only: bool,
    topics: Vec<String>,
    prefix: bool,
}

fn type_code(ty: &str) -> i64 {
    match ty {
        "boolean" => 0,
        "double" => 1,
        "int" => 2,
        "float" => 3,
        "string" | "json" => 4,
        "boolean[]" => 16,
        "double[]" => 17,
        "int[]" => 18,
        "float[]" => 19,
        "string[]" => 20,
        _ => 5,
    }
}

fn display(v: &Mp) -> String {
    match v {
        Mp::String(s) => s.as_str().unwrap_or("").to_string(),
        Mp::Boolean(b) => b.to_string(),
        Mp::Integer(i) => i.to_string(),
        Mp::F32(f) => f.to_string(),
        Mp::F64(f) => f.to_string(),
        other => other.to_string(),
    }
}
