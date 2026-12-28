//! A fake WebView's DevTools socket, for the tests: pages that are held as they start until a
//! client lets them run, and say what their network does to the clients that asked for it.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::BytesMut;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use traffic_police_backends::ws;

#[derive(Default)]
struct State {
    /// The WebView's version, where it is another than [`VERSION`]. `""`: it knows none of the
    /// browser's commands, like WebView 58.
    version: Option<&'static str>,
    /// The pages, in the order they were opened.
    pages: Vec<Page>,
    /// `Network.getResponseBody` answers, by request.
    bodies: HashMap<String, String>,
    /// What was asked: of which page (`""`: of the browser), and how.
    calls: Vec<(String, String, Value)>,
    connections: usize,
    /// The pages whose network somebody listens to now.
    heard: HashSet<String>,
}

/// The WebView's version.
pub const VERSION: &str = "151.0.7922.199";

struct Page {
    target: String,
    /// It waits for its first client to let it run.
    held: bool,
    closed: bool,
    /// What its network did since it runs.
    events: Vec<(String, Value)>,
}

pub struct FakePages {
    pub addr: SocketAddr,
    state: Arc<Mutex<State>>,
    changed: watch::Sender<u64>,
    /// Bumped to drop every connection.
    cut: watch::Sender<u64>,
    /// When the device's clocks were at 8283.09 s after its boot, and 1790000000 s.
    clocks: Instant,
}

impl FakePages {
    /// Beside a device whose clocks began to run now.
    pub async fn start() -> FakePages {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(State::default()));
        let (changed, changed_rx) = watch::channel(0);
        let (cut, cut_rx) = watch::channel(0);
        let st = state.clone();
        tokio::spawn(async move {
            while let Ok((s, _)) = listener.accept().await {
                let (st, mut changed, mut cut) = (st.clone(), changed_rx.clone(), cut_rx.clone());
                changed.mark_unchanged();
                cut.mark_unchanged();
                tokio::spawn(async move {
                    let _ = serve(s, st, &mut changed, &mut cut).await;
                });
            }
        });
        FakePages { addr, state, changed, cut, clocks: Instant::now() }
    }

    /// It is this WebView from now on.
    pub fn is_version(&self, version: &'static str) {
        self.set(|st| st.version = Some(version));
    }

    fn set(&self, f: impl FnOnce(&mut State)) {
        f(&mut self.state.lock().unwrap());
        self.changed.send_modify(|n| *n += 1);
    }

    /// A page opens. It loads nothing before a client that is there lets it.
    pub fn open(&self, target: &str) {
        self.set(|st| {
            let held = st.connections > 0;
            st.pages.push(Page { target: target.into(), held, closed: false, events: Vec::new() });
        });
    }

    pub fn close(&self, target: &str) {
        self.set(|st| st.pages.iter_mut().filter(|p| p.target == target).for_each(|p| p.closed = true));
    }

    pub fn event(&self, target: &str, method: &str, params: Value) {
        self.set(|st| {
            let page = st.pages.iter_mut().find(|p| p.target == target).expect("an open page");
            page.events.push((format!("Network.{method}"), params));
        });
    }

    /// The page asks for `url`.
    pub fn asks_for(&self, target: &str, id: &str, url: &str) {
        let passed = self.clocks.elapsed().as_secs_f64();
        let (t, wall) = (8_283.09 + passed, 1_790_000_000.0 + passed);
        self.event(
            target,
            "requestWillBeSent",
            json!({ "requestId": id, "timestamp": t, "wallTime": wall, "type": "Fetch",
            "request": { "url": url, "method": "GET", "headers": {} }, "initiator": { "type": "script" } }),
        );
        self.event(
            target,
            "requestWillBeSentExtraInfo",
            json!({ "requestId": id, "headers": { "Host": "page.example" } }),
        );
    }

    /// It is answered, with a text.
    pub fn answer(&self, target: &str, id: &str, body: &str) {
        let t = 8_283.09 + self.clocks.elapsed().as_secs_f64();
        self.set(|st| drop(st.bodies.insert(id.into(), body.into())));
        let response = json!({ "status": 200, "statusText": "OK", "headers": { "content-type": "text/plain" },
            "remoteIPAddress": "203.0.113.20", "remotePort": 443, "protocol": "h2" });
        self.event(
            target,
            "responseReceived",
            json!({ "requestId": id, "timestamp": t, "type": "Fetch", "response": response }),
        );
        self.event(target, "dataReceived", json!({ "requestId": id, "timestamp": t, "dataLength": body.len() }));
        self.event(target, "loadingFinished", json!({ "requestId": id, "timestamp": t }));
    }

    /// Its connections drop, and it goes on.
    pub fn hang_up(&self) {
        self.cut.send_modify(|n| *n += 1);
    }

    /// What was asked of the page, in order.
    pub fn calls(&self, target: &str) -> Vec<String> {
        self.state.lock().unwrap().calls.iter().filter(|(t, ..)| t == target).map(|(_, m, _)| m.clone()).collect()
    }

    /// Waits until somebody listens to the page's network. (What it does before is not told.)
    pub async fn listened(&self, target: &str) {
        self.wait(&format!("somebody listens to {target}"), |st| st.heard.contains(target)).await;
    }

    /// Waits until nobody is connected any more.
    pub async fn left_alone(&self) {
        self.wait("every client has gone", |st| st.connections == 0).await;
    }

    async fn wait(&self, what: &str, done: impl Fn(&State) -> bool) {
        let began = Instant::now();
        while !done(&self.state.lock().unwrap()) {
            assert!(began.elapsed() < Duration::from_secs(5), "timed out: {what}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

async fn serve(
    mut s: TcpStream,
    state: Arc<Mutex<State>>,
    changed: &mut watch::Receiver<u64>,
    cut: &mut watch::Receiver<u64>,
) -> std::io::Result<()> {
    let mut buf = BytesMut::new();
    let end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        if s.read_buf(&mut buf).await? == 0 {
            return Ok(());
        }
    };
    let head = String::from_utf8_lossy(&buf.split_to(end)).to_lowercase();
    // as Chrome has it: a Host that is no name but localhost, and no Origin
    if !head.starts_with("get /devtools/browser http/1.1\r\n")
        || !head.contains("host: localhost")
        || head.contains("origin:")
    {
        return s.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n").await;
    }
    s.write_all(b"HTTP/1.1 101 WebSocket Protocol Handshake\r\nUpgrade: WebSocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: x\r\n\r\n")
        .await?;
    state.lock().unwrap().connections += 1;
    let r = talk(&mut s, buf, &state, changed, cut).await;
    let mut st = state.lock().unwrap();
    st.connections -= 1;
    st.heard.clear();
    // a page does not wait for a client that went
    st.pages.iter_mut().for_each(|p| p.held = false);
    r
}

async fn talk(
    s: &mut TcpStream,
    mut buf: BytesMut,
    state: &Mutex<State>,
    changed: &mut watch::Receiver<u64>,
    cut: &mut watch::Receiver<u64>,
) -> std::io::Result<()> {
    let session = |target: &str| format!("session-of-{target}");
    let (mut attach, mut attached, mut network) = (false, HashSet::new(), HashSet::new());
    // how many of each page's events were looked at
    let mut had: HashMap<String, usize> = HashMap::new();
    loop {
        let mut say: Vec<Value> = Vec::new();
        while let Some(f) = ws::decode(&mut buf)? {
            if f.opcode == ws::OP_CLOSE {
                return Ok(());
            }
            let m: Value = serde_json::from_slice(&f.payload).expect("a command");
            let method = m["method"].as_str().unwrap().to_string();
            let target = m["sessionId"].as_str().map_or("", |s| s.strip_prefix("session-of-").unwrap()).to_string();
            let mut st = state.lock().unwrap();
            st.calls.push((target.clone(), method.clone(), m["params"].clone()));
            if st.version == Some("") {
                let error = json!({ "code": -32601, "message": format!("'{method}' wasn't found") });
                say.push(json!({ "id": m["id"], "error": error }));
                continue;
            }
            let result = match method.as_str() {
                "Browser.getVersion" => {
                    json!({ "protocolVersion": "1.3", "product": format!("Chrome/{}", st.version.unwrap_or(VERSION)) })
                }
                "Network.getResponseBody" => {
                    let body = st.bodies.get(m["params"]["requestId"].as_str().unwrap());
                    json!({ "body": body.expect("a body that was sent"), "base64Encoded": false })
                }
                "Target.setAutoAttach" => {
                    attach |= target.is_empty();
                    json!({})
                }
                "Network.enable" => {
                    network.insert(target.clone());
                    st.heard.insert(target.clone());
                    json!({})
                }
                "Runtime.runIfWaitingForDebugger" => {
                    st.pages.iter_mut().filter(|p| p.target == target).for_each(|p| p.held = false);
                    json!({})
                }
                other => panic!("the fake pages do not know {other}"),
            };
            let mut reply = json!({ "id": m["id"], "result": result });
            if !target.is_empty() {
                reply["sessionId"] = json!(session(&target));
            }
            say.push(reply);
        }
        {
            let st = state.lock().unwrap();
            for p in st.pages.iter().filter(|_| attach) {
                if !p.closed && attached.insert(p.target.clone()) {
                    // what ran before is not told of
                    had.insert(p.target.clone(), if p.held { 0 } else { p.events.len() });
                    let info =
                        json!({ "targetId": p.target, "type": "page", "title": "", "url": "", "attached": true });
                    say.push(json!({ "method": "Target.attachedToTarget",
                        "params": { "sessionId": session(&p.target), "targetInfo": info, "waitingForDebugger": p.held } }));
                }
                let Some(n) = had.get_mut(&p.target).filter(|_| !p.held) else { continue };
                for (method, params) in &p.events[*n..] {
                    if network.contains(&p.target) {
                        say.push(json!({ "method": method, "params": params, "sessionId": session(&p.target) }));
                    }
                }
                *n = p.events.len();
                if p.closed && attached.contains(&p.target) {
                    had.remove(&p.target);
                    say.push(json!({ "method": "Target.detachedFromTarget",
                        "params": { "sessionId": session(&p.target), "targetId": p.target } }));
                }
            }
        }
        for m in say {
            s.write_all(&ws::encode(ws::OP_TEXT, m.to_string().as_bytes(), None)).await?;
        }
        tokio::select! {
            n = s.read_buf(&mut buf) => if n? == 0 { return Ok(()) },
            _ = changed.changed() => {}
            _ = cut.changed() => return Ok(()),
        }
    }
}
