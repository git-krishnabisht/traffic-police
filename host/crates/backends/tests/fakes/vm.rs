//! A fake Dart VM service with dart:io's HTTP profile, for the tests.

#![allow(dead_code)] // (each test program uses a part of it)

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::BytesMut;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::time::Instant;
use traffic_police_backends::ws;

pub const PID: u32 = 4321;
pub const TOKEN: &str = "Wq9tyH3o9fo=";
pub const MAIN: &str = "isolates/77";

/// What the fake VM service answers, and what it was asked.
pub struct VmState {
    pub token: String,
    /// Answers the upgrade with a redirect there (DDS owns this VM service).
    pub redirect: Option<String>,
    pub dart_io_major: u64,
    /// The profile's requests; every poll returns them all (`updatedSince` is inclusive, so a
    /// client sees entries again and must not repeat itself), but one with `updated` only to
    /// those who ask since then.
    pub requests: Vec<Value>,
    /// Its clock, the device's: since when it runs, and how far it was set, in seconds.
    pub started: Instant,
    pub clock_set: i64,
    /// `getHttpProfileRequest` answers, by id.
    pub full: HashMap<String, Value>,
    pub calls: Vec<(String, Value)>,
    /// HTTP logging by isolate (off until a client turns it on, as in dart:io).
    pub logging: HashMap<String, bool>,
    /// Id and name of the app's isolates.
    pub isolates: Vec<(&'static str, &'static str)>,
    /// Isolates a debugger paused: what they are asked is answered once they go on.
    pub paused: HashSet<&'static str>,
    /// Bodies are asked for and do not come.
    pub keep_bodies: bool,
    /// What Android counts for the app of all this: received, and sent.
    pub counted: (u64, u64),
}

impl VmState {
    /// The wall clock now, in µs.
    fn now(&self) -> i64 {
        (1_790_000_000 + self.clock_set) * 1_000_000 + self.started.elapsed().as_micros() as i64
    }

    /// Packets of 64 KB that the app received or sent, their headers, and an empty one for each
    /// that says it arrived.
    fn count(&mut self, received: usize, sent: usize) {
        let headers = |bytes: usize| bytes.div_ceil(65_484) as u64 * 52;
        let both = headers(received) + headers(sent);
        self.counted.0 += received as u64 + both;
        self.counted.1 += sent as u64 + both;
    }

    fn waits(&self, req: &Value) -> bool {
        req["params"]["isolateId"].as_str().is_some_and(|i| self.paused.contains(i))
            || (self.keep_bodies && req["method"] == "ext.dart.io.getHttpProfileRequest")
    }
}

pub struct FakeVm {
    pub addr: SocketAddr,
    pub state: Arc<Mutex<VmState>>,
    /// Drops every connection; for good when true (the app exited).
    pub stop: watch::Sender<bool>,
    /// Bumped for what waited to be looked at again.
    pub changed: watch::Sender<u64>,
}

impl FakeVm {
    pub async fn start(token: &str) -> FakeVm {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(VmState {
            token: token.into(),
            redirect: None,
            dart_io_major: 4,
            requests: Vec::new(),
            started: Instant::now(),
            clock_set: 0,
            full: HashMap::new(),
            calls: Vec::new(),
            logging: HashMap::new(),
            isolates: vec![(MAIN, "main")],
            paused: HashSet::new(),
            keep_bodies: false,
            counted: (0, 0),
        }));
        let (stop, stop_rx) = watch::channel(false);
        let (changed, changed_rx) = watch::channel(0);
        let st = state.clone();
        tokio::spawn(async move {
            loop {
                let Ok((s, _)) = listener.accept().await else { return };
                let (st, mut stop, mut changed) = (st.clone(), stop_rx.clone(), changed_rx.clone());
                if *stop.borrow_and_update() {
                    continue;
                }
                tokio::spawn(async move {
                    let _ = serve(s, st, &mut stop, &mut changed).await;
                });
            }
        });
        FakeVm { addr, state, stop, changed }
    }

    pub fn set(&self, f: impl FnOnce(&mut VmState)) {
        f(&mut self.state.lock().unwrap());
        self.changed.send_modify(|n| *n += 1);
    }

    /// Its connections drop, and it goes on.
    pub fn hang_up(&self) {
        self.stop.send_replace(false);
    }

    pub fn calls(&self, method: &str) -> Vec<Value> {
        self.state.lock().unwrap().calls.iter().filter(|(m, _)| m == method).map(|(_, p)| p.clone()).collect()
    }

    pub async fn until_called(&self, what: &str, done: impl Fn(&FakeVm) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done(self) {
            assert!(
                Instant::now() < deadline,
                "the VM service was not asked {what}: {:?}",
                self.state.lock().unwrap().calls
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

async fn serve(
    mut s: TcpStream,
    state: Arc<Mutex<VmState>>,
    stop: &mut watch::Receiver<bool>,
    changed: &mut watch::Receiver<u64>,
) -> std::io::Result<()> {
    let mut buf = BytesMut::new();
    let end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        let n = s.read_buf(&mut buf).await?;
        if n == 0 {
            return Ok(());
        }
        state.lock().unwrap().count(n, 0);
    };
    let head = String::from_utf8_lossy(&buf[..end]).into_owned();
    let _ = buf.split_to(end);
    let (token, redirect) = {
        let st = state.lock().unwrap();
        (st.token.clone(), st.redirect.clone())
    };
    if let Some(to) = redirect {
        let r = format!("HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\n\r\n");
        return s.write_all(r.as_bytes()).await;
    }
    // the VM service checks the auth code and the Host
    let host_ok = head.lines().any(|l| l.to_ascii_lowercase().starts_with("host: 127.0.0.1:"));
    if !head.starts_with(&format!("GET /{token}/ws HTTP/1.1")) || !host_ok {
        return s.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n").await;
    }
    let up = b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: x\r\n\r\n";
    state.lock().unwrap().count(0, up.len());
    s.write_all(up).await?;
    let mut asked: Vec<Value> = Vec::new();
    loop {
        while let Some(f) = ws::decode(&mut buf)? {
            if f.opcode == ws::OP_CLOSE {
                return Ok(());
            }
            if f.opcode != ws::OP_TEXT {
                continue;
            }
            let req: Value = serde_json::from_slice(&f.payload).expect("JSON-RPC");
            let method = req["method"].as_str().unwrap_or_default().to_string();
            state.lock().unwrap().calls.push((method, req["params"].clone()));
            asked.push(req);
        }
        let (wait, now): (Vec<Value>, Vec<Value>) = {
            let st = state.lock().unwrap();
            asked.into_iter().partition(|req| st.waits(req))
        };
        asked = wait;
        for req in now {
            let reply = answer(&state, &req);
            // a long answer goes in two fragments, as servers may send it
            let text = reply.to_string();
            let (a, b) = text.split_at(text.len() / 2);
            let mut first = ws::encode(ws::OP_TEXT, a.as_bytes(), None);
            first[0] &= 0x7f; // not the last fragment
            first.extend(ws::encode(ws::OP_CONTINUATION, b.as_bytes(), None));
            state.lock().unwrap().count(0, first.len());
            s.write_all(&first).await?;
        }
        tokio::select! {
            n = s.read_buf(&mut buf) => match n? {
                0 => return Ok(()),
                n => state.lock().unwrap().count(n, 0),
            },
            _ = changed.changed() => {}
            _ = stop.changed() => return Ok(()),
        }
    }
}

fn answer(state: &Mutex<VmState>, req: &Value) -> Value {
    let mut st = state.lock().unwrap();
    let result = match req["method"].as_str().unwrap_or_default() {
        "getVM" => {
            let isolates: Vec<Value> = st
                .isolates
                .iter()
                .map(|(id, name)| {
                    let number = id.trim_start_matches("isolates/");
                    json!({ "type": "@Isolate", "id": id, "number": number, "name": name, "isSystemIsolate": false })
                })
                .collect();
            json!({ "type": "VM", "version": "3.13.5 (stable) (Tue Sep 30 12:00:00 2026 +0000) on \"android_arm64\"",
            "pid": PID, "isolates": isolates })
        }
        "streamListen" => json!({ "type": "Success" }),
        "ext.dart.io.getVersion" => json!({ "type": "Version", "major": st.dart_io_major, "minor": 0 }),
        "ext.dart.io.httpEnableTimelineLogging" => {
            let iso = req["params"]["isolateId"].as_str().unwrap_or_default().to_string();
            if let Some(on) = req["params"]["enabled"].as_bool() {
                st.logging.insert(iso.clone(), on);
            }
            json!({ "type": "HttpTimelineLoggingState", "enabled": st.logging.get(&iso).copied().unwrap_or(false) })
        }
        "ext.dart.io.getHttpProfile" => {
            let since = req["params"]["updatedSince"].as_i64();
            let updated = |r: &Value| since.is_none_or(|t| r["updated"].as_i64().is_none_or(|u| u >= t));
            let of_it: Vec<&Value> =
                st.requests.iter().filter(|r| r["isolateId"] == req["params"]["isolateId"] && updated(r)).collect();
            json!({ "type": "HttpProfile", "timestamp": st.now(), "requests": of_it })
        }
        "ext.dart.io.getHttpProfileRequest" => match st.full.get(req["params"]["id"].as_str().unwrap_or_default()) {
            Some(f) => f.clone(),
            None => {
                return json!({ "jsonrpc": "2.0", "id": req["id"], "error": { "code": -32602, "message": "Invalid params",
                    "data": { "details": "Unable to find request" } } });
            }
        },
        _ => {
            return json!({ "jsonrpc": "2.0", "id": req["id"], "error": { "code": -32601, "message": "Method not found" } });
        }
    };
    json!({ "jsonrpc": "2.0", "id": req["id"], "result": result })
}

/// A GET as dart:io profiles it once it is done: gzip on the wire, decompressed for the app.
pub fn get_entry() -> Value {
    json!({ "type": "@HttpProfileRequest", "id": "-8392571130443811", "isolateId": "isolates/77", "method": "GET",
        "uri": "https://api.example.com/v1/items?page=2", "startTime": 1_790_000_050_000_000i64,
        "endTime": 1_790_000_050_020_000i64,
        "events": [{ "timestamp": 1_790_000_050_010_000i64, "event": "Connection established" },
                   { "timestamp": 1_790_000_050_010_050i64, "event": "Request sent" },
                   { "timestamp": 1_790_000_050_200_000i64, "event": "Waiting (TTFB)" },
                   { "timestamp": 1_790_000_050_230_000i64, "event": "Content Download" }],
        "request": { "headers": { "user-agent": ["Dart/3.13 (dart:io)"], "accept-encoding": ["gzip"], "host": ["api.example.com"] },
                     "connectionInfo": { "localPort": 40512, "remoteAddress": "203.0.113.10", "remotePort": 443 },
                     "contentLength": 0, "method": "GET", "uri": "https://api.example.com/v1/items?page=2" },
        "response": { "startTime": 1_790_000_050_200_100i64, "statusCode": 200, "reasonPhrase": "OK",
                      "headers": { "content-type": ["application/json; charset=utf-8"], "content-encoding": ["gzip"] },
                      "compressionState": "HttpClientResponseCompressionState.decompressed",
                      "connectionInfo": { "localPort": 40512, "remoteAddress": "203.0.113.10", "remotePort": 443 },
                      "contentLength": -1, "redirects": [], "endTime": 1_790_000_050_230_000i64 } })
}

/// A POST still being sent: dart:io has no `request` for it yet.
pub fn post_entry() -> Value {
    json!({ "type": "@HttpProfileRequest", "id": "17", "isolateId": "isolates/77", "method": "POST",
        "uri": "http://10.0.2.2:9/v1/events", "startTime": 1_790_000_060_000_000i64, "events": [] })
}

pub fn serve_get(vm: &FakeVm) {
    serve_get_of(vm, MAIN, "-8392571130443811");
    vm.state.lock().unwrap().requests.push(post_entry());
}

/// The GET, as `isolate` made it.
pub fn serve_get_of(vm: &FakeVm, isolate: &str, id: &str) {
    let mut entry = get_entry();
    entry["isolateId"] = json!(isolate);
    entry["id"] = json!(id);
    let mut full = entry.clone();
    full["type"] = json!("HttpProfileRequest");
    full["requestBody"] = json!([]);
    full["responseBody"] = json!(br#"{"items":[1,2]}"#.to_vec());
    let mut st = vm.state.lock().unwrap();
    st.full.insert(id.into(), full);
    st.requests.push(entry);
}

/// The GET as `isolate` made it, which ended just now by the app's clock.
pub fn serve_get_now(vm: &FakeVm, isolate: &str, id: &str) {
    fn shift(v: &mut Value, us: i64) {
        match v {
            Value::Object(o) => {
                for (key, v) in o {
                    match (key.as_str(), v.as_i64()) {
                        ("startTime" | "endTime" | "timestamp", Some(t)) => *v = json!(t + us),
                        _ => shift(v, us),
                    }
                }
            }
            Value::Array(a) => a.iter_mut().for_each(|v| shift(v, us)),
            _ => {}
        }
    }
    serve_get_of(vm, isolate, id);
    let mut st = vm.state.lock().unwrap();
    let now = st.now();
    let ended = get_entry()["response"]["endTime"].as_i64().unwrap();
    let mut entry = st.requests.pop().unwrap();
    shift(&mut entry, now - ended);
    entry["updated"] = json!(now);
    shift(st.full.get_mut(id).unwrap(), now - ended);
    st.requests.push(entry);
}
