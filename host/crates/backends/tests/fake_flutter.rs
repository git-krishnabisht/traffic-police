//! The Flutter backend (ARCHITECTURE.md §5.16) against a fake adb server and a fake Dart VM
//! service: the address found in logcat or given by the app itself, HTTP logging turned on in
//! the app's isolates, requests read from the profile with their bodies, a failure, pause, an
//! isolate paused in a debugger, connections that drop, a device clock that is set, DDS in front
//! of the VM service, an app too old, and the app's exit. No device or Flutter app is needed.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::BytesMut;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use traffic_police_adb::{AdbError, StaticString};
use traffic_police_backends::flutter::{self, ws};
use traffic_police_backends::{DeviceTarget, run_device};
use traffic_police_core::backend::{BackendCommand, ConnectionStatus};
use traffic_police_core::decode::decode_body;
use traffic_police_core::model::TxnState;
use traffic_police_core::store::SessionStore;
use traffic_police_fakeadb::FakeAdb;

const SERIAL: &str = "fake-1";
const PACKAGE: &str = "com.example.flutter_shop";
const PID: u32 = 4321;
const DEVICE_PORT: u16 = 41_000;
const TOKEN: &str = "Wq9tyH3o9fo=";
/// The address on the device, as the app logs it and as Flutter's engine keeps it.
const ADDRESS: &str = "http://127.0.0.1:41000/Wq9tyH3o9fo=/";
const ENGINE: &str = "io.flutter.embedding.engine.FlutterJNI";
const MAIN: &str = "isolates/77";
const WORKER: &str = "isolates/78";

/// What the fake VM service answers, and what it was asked.
struct VmState {
    token: String,
    /// Answers the upgrade with a redirect there (DDS owns this VM service).
    redirect: Option<String>,
    dart_io_major: u64,
    /// The profile's requests; every poll returns them all (`updatedSince` is inclusive, so a
    /// client sees entries again and must not repeat itself), but one with `updated` only to
    /// those who ask since then.
    requests: Vec<Value>,
    /// Its clock, the device's: since when it runs, and how far it was set, in seconds.
    started: Instant,
    clock_set: i64,
    /// `getHttpProfileRequest` answers, by id.
    full: HashMap<String, Value>,
    calls: Vec<(String, Value)>,
    /// HTTP logging by isolate (off until a client turns it on, as in dart:io).
    logging: HashMap<String, bool>,
    /// Id and name of the app's isolates.
    isolates: Vec<(&'static str, &'static str)>,
    /// Isolates a debugger paused: what they are asked is answered once they go on.
    paused: HashSet<&'static str>,
    /// Bodies are asked for and do not come.
    keep_bodies: bool,
}

impl VmState {
    /// The wall clock now, in µs.
    fn now(&self) -> i64 {
        (1_790_000_000 + self.clock_set) * 1_000_000 + self.started.elapsed().as_micros() as i64
    }

    fn waits(&self, req: &Value) -> bool {
        req["params"]["isolateId"].as_str().is_some_and(|i| self.paused.contains(i))
            || (self.keep_bodies && req["method"] == "ext.dart.io.getHttpProfileRequest")
    }
}

struct FakeVm {
    addr: SocketAddr,
    state: Arc<Mutex<VmState>>,
    /// Drops every connection; for good when true (the app exited).
    stop: watch::Sender<bool>,
    /// Bumped for what waited to be looked at again.
    changed: watch::Sender<u64>,
}

impl FakeVm {
    async fn start(token: &str) -> FakeVm {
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

    fn set(&self, f: impl FnOnce(&mut VmState)) {
        f(&mut self.state.lock().unwrap());
        self.changed.send_modify(|n| *n += 1);
    }

    /// Its connections drop, and it goes on.
    fn hang_up(&self) {
        self.stop.send_replace(false);
    }

    fn calls(&self, method: &str) -> Vec<Value> {
        self.state.lock().unwrap().calls.iter().filter(|(m, _)| m == method).map(|(_, p)| p.clone()).collect()
    }

    async fn until_called(&self, what: &str, done: impl Fn(&FakeVm) -> bool) {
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
        if s.read_buf(&mut buf).await? == 0 {
            return Ok(());
        }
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
    s.write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: x\r\n\r\n")
        .await?;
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
            s.write_all(&first).await?;
            s.write_all(&ws::encode(ws::OP_CONTINUATION, b.as_bytes(), None)).await?;
        }
        tokio::select! {
            n = s.read_buf(&mut buf) => if n? == 0 { return Ok(()) },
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
fn get_entry() -> Value {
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
fn post_entry() -> Value {
    json!({ "type": "@HttpProfileRequest", "id": "17", "isolateId": "isolates/77", "method": "POST",
        "uri": "http://10.0.2.2:9/v1/events", "startTime": 1_790_000_060_000_000i64, "events": [] })
}

fn serve_get(vm: &FakeVm) {
    serve_get_of(vm, MAIN, "-8392571130443811");
    vm.state.lock().unwrap().requests.push(post_entry());
}

/// The GET, as `isolate` made it.
fn serve_get_of(vm: &FakeVm, isolate: &str, id: &str) {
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
fn serve_get_now(vm: &FakeVm, isolate: &str, id: &str) {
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

struct Harness {
    store: SessionStore,
    events: mpsc::Receiver<Vec<traffic_police_core::SessionEvent>>,
    status: watch::Receiver<ConnectionStatus>,
    commands: Option<mpsc::UnboundedSender<BackendCommand>>,
    task: tokio::task::JoinHandle<()>,
}

fn target() -> DeviceTarget {
    DeviceTarget { serial: Some(SERIAL.into()), package: PACKAGE.into(), flutter: true, ..DeviceTarget::default() }
}

impl Harness {
    fn start(fake: &FakeAdb) -> Harness {
        let store = SessionStore::new();
        let (event_tx, events) = mpsc::channel(256);
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (status_tx, status) = watch::channel(ConnectionStatus::Waiting(String::new()));
        let task =
            tokio::spawn(run_device(fake.client(), target(), store.source_ids(), event_tx, cmd_rx, status_tx, None));
        Harness { store, events, status, commands: Some(cmd_tx), task }
    }

    async fn until(&mut self, what: &str, done: impl Fn(&SessionStore, &ConnectionStatus) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if done(&self.store, &self.status.borrow()) {
                return;
            }
            tokio::select! {
                batch = self.events.recv() => match batch {
                    Some(batch) => batch.into_iter().for_each(|e| self.store.apply(e)),
                    None => {
                        assert!(done(&self.store, &self.status.borrow()), "the backend ended before {what}: {:?}", *self.status.borrow());
                        return;
                    }
                },
                _ = self.status.changed() => {}
                _ = tokio::time::sleep_until(deadline) => {
                    panic!("timed out waiting for {what}; status {:?}; {} requests", *self.status.borrow(), self.store.len());
                }
            }
        }
    }

    fn send(&self, cmd: BackendCommand) {
        self.commands.as_ref().expect("running").send(cmd).unwrap();
    }

    async fn quit(mut self) -> SessionStore {
        if let Some(c) = self.commands.take() {
            let _ = c.send(BackendCommand::Shutdown);
        }
        tokio::time::timeout(Duration::from_secs(5), &mut self.task).await.expect("the backend did not stop").unwrap();
        while let Ok(batch) = self.events.try_recv() {
            batch.into_iter().for_each(|e| self.store.apply(e));
        }
        self.store
    }
}

fn the_app(fake: &FakeAdb, vm: &FakeVm) {
    the_app_without_a_line(fake, vm);
    fake.log(SERIAL, PID, &format!("I/flutter ( 4321): The Dart VM service is listening on {ADDRESS}"));
}

/// The app after its log line has left the device's log.
fn the_app_without_a_line(fake: &FakeAdb, vm: &FakeVm) {
    fake.add_device(SERIAL, 36);
    fake.start_process(SERIAL, PID, PACKAGE);
    fake.listen_tcp(SERIAL, DEVICE_PORT, vm.addr);
    fake.run_clocks(SERIAL);
    vm.set(|st| st.started = Instant::now());
}

/// The first `n` requests have ended, with their bodies.
fn ended(s: &SessionStore, n: usize) -> bool {
    s.len() == n && s.txns().iter().all(|t| !t.state.is_open())
}

fn live(s: &ConnectionStatus) -> bool {
    matches!(s, ConnectionStatus::Live(_))
}

#[tokio::test(flavor = "multi_thread")]
async fn reads_requests_with_their_bodies_and_follows_pause_and_exit() {
    let fake = FakeAdb::start().await;
    let vm = FakeVm::start(TOKEN).await;
    the_app(&fake, &vm);
    serve_get(&vm);
    let mut h = Harness::start(&fake);
    h.until("the GET", |s, st| live(st) && s.len() == 1 && !s.txn(0).state.is_open()).await;

    // HTTP logging is on in the app's isolate (asked first, then turned on)
    assert_eq!(vm.state.lock().unwrap().logging.get("isolates/77"), Some(&true));

    let src = h.store.sources().next().expect("a source");
    assert_eq!((src.mode.as_str(), src.package.as_str(), src.pid), ("flutter", PACKAGE, PID));
    let t = h.store.txn(0);
    assert_eq!((t.method.as_str(), t.url.raw.as_str()), ("GET", "https://api.example.com/v1/items?page=2"));
    assert_eq!(t.status(), Some(200));
    assert_eq!(t.client.as_ref().map(|c| c.label()).as_deref(), Some("dart:io 3.13.5"));
    assert_eq!(t.thread.as_ref().unwrap().name, "isolate main");
    assert_eq!(t.conn.as_ref().unwrap().remote.as_ref().unwrap().ip, "203.0.113.10");
    // the body as the app read it, decompressed, while the header still says gzip
    assert!(t.resp_body.decoded);
    let headers = t.resp.as_ref().map(|r| &r.headers);
    assert!(headers.unwrap().iter().any(|(n, v)| n == "content-encoding" && v == "gzip"));
    let d = decode_body(h.store.body_bytes(&t.resp_body), h.store.decoding_headers(t, headers).as_deref(), 1 << 20);
    assert_eq!((d.error, &d.bytes[..]), (None, &br#"{"items":[1,2]}"#[..]));
    // its timing, from dart:io's events (device time: the clocks the fake device reported):
    // connected 10 ms after the start, sent at 20 ms, headers at 200 ms, the body at 230 ms
    let p = t.phases(h.store.latest());
    assert_eq!(p.connect.map(|(a, b)| b - a), Some(10_000_000), "{p:?}");
    assert_eq!(p.wait.map(|(a, b)| b - a), Some(180_000_000), "{p:?}");
    assert_eq!(p.receive.map(|(a, b)| b - a), Some(30_000_000), "{p:?}");
    assert_eq!(t.start, 8_283_095_000_000 + 50_000_000_000, "wall-clock µs to device ns");
    // the POST is not shown before dart:io has its request
    assert_eq!(h.store.len(), 1);

    // the POST fails
    {
        let mut st = vm.state.lock().unwrap();
        let mut failed = post_entry();
        failed["endTime"] = json!(1_790_000_060_005_000i64);
        failed["request"] = json!({ "error": "SocketException: Connection refused (OS Error: Connection refused, errno = 111), address = 10.0.2.2, port = 9" });
        st.full.insert("17".into(), failed.clone());
        st.requests = vec![get_entry(), failed];
    }
    h.until("the failure", |s, _| s.len() == 2 && s.txn(1).state == TxnState::Failed).await;
    let f = h.store.txn(1).failure.clone().unwrap();
    assert_eq!((f.class.as_str(), f.phase.as_deref()), ("SocketException", Some("connect")));
    assert_eq!(h.store.len(), 2, "each request once, however often it is polled");
    assert_eq!(vm.calls("ext.dart.io.getHttpProfileRequest").len(), 2, "each body fetched once");

    // pause: dart:io stops recording new requests
    h.send(BackendCommand::SetRecording(false));
    vm.until_called("to stop logging", |vm| {
        vm.calls("ext.dart.io.httpEnableTimelineLogging").last().is_some_and(|p| p["enabled"] == false)
    })
    .await;

    // the app exits
    fake.kill_process(SERIAL, PID);
    let _ = vm.stop.send(true);
    h.until("the end", |_, st| matches!(st, ConnectionStatus::Detached(_))).await;
    let store = h.quit().await;
    assert!(store.sources().next().unwrap().ended.is_some(), "the source ended");
    assert!(fake.forwards().is_empty(), "none is made: {:?}", fake.forwards());
}

#[tokio::test(flavor = "multi_thread")]
async fn waits_for_the_address_and_goes_through_dds() {
    let fake = FakeAdb::start().await;
    // a Flutter tool's DDS on this computer owns the VM service: the upgrade is redirected there
    let dds = FakeVm::start("dds=").await;
    serve_get(&dds);
    let vm = FakeVm::start(TOKEN).await;
    vm.state.lock().unwrap().redirect = Some(format!("http://127.0.0.1:{}/dds=/", dds.addr.port()));
    fake.add_device(SERIAL, 36);
    fake.start_process(SERIAL, PID, PACKAGE);
    fake.listen_tcp(SERIAL, DEVICE_PORT, vm.addr);
    // the app starts: Flutter is loaded, and no address is known or logged yet
    fake.set_static(SERIAL, PID, ENGINE, "vmServiceUri", None);
    let mut h = Harness::start(&fake);
    h.until(
        "waiting for the address",
        |_, st| matches!(st, ConnectionStatus::Waiting(m) if m.contains("Dart VM service")),
    )
    .await;
    fake.log(
        SERIAL,
        PID,
        "I/flutter ( 4321): The Dart VM service is listening on http://127.0.0.1:41000/Wq9tyH3o9fo=/",
    );
    h.until("the GET through DDS", |s, st| live(st) && s.len() == 1 && !s.txn(0).state.is_open()).await;
    assert!(vm.calls("getVM").is_empty(), "the VM service itself was not used");
    assert!(!dds.calls("getVM").is_empty());
    assert_eq!(dds.state.lock().unwrap().logging.get("isolates/77"), Some(&true));
    h.quit().await;
    // the app is left as it was found: logging off
    assert_eq!(dds.state.lock().unwrap().logging.get("isolates/77"), Some(&false));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dart_too_old_is_refused_with_its_version() {
    let fake = FakeAdb::start().await;
    let vm = FakeVm::start(TOKEN).await;
    vm.state.lock().unwrap().dart_io_major = 3;
    the_app(&fake, &vm);
    let mut h = Harness::start(&fake);
    h.until("the refusal", |_, st| matches!(st, ConnectionStatus::Failed(_))).await;
    let ConnectionStatus::Failed(m) = h.status.borrow().clone() else { unreachable!() };
    assert!(m.contains("version 3") && m.contains("Flutter 3.22"), "{m}");
    h.quit().await;
    assert!(fake.forwards().is_empty());
}

/// Flutter's engine keeps the address in the app, and a debuggable app tells it a debugger. A
/// busy phone's log loses the line within a minute, and until 0.5.2 the app was then not found.
#[tokio::test(flavor = "multi_thread")]
async fn an_app_whose_log_line_is_gone_tells_its_address_itself() {
    let fake = FakeAdb::start().await;
    let vm = FakeVm::start(TOKEN).await;
    the_app_without_a_line(&fake, &vm);
    fake.set_static(SERIAL, PID, ENGINE, "vmServiceUri", Some(ADDRESS));
    serve_get(&vm);
    let mut h = Harness::start(&fake);
    h.until("the GET", |s, st| live(st) && ended(s, 1)).await;
    h.quit().await;
    assert!(fake.forwards().is_empty(), "none is made: {:?}", fake.forwards());
}

/// While a Flutter tool runs the app, the address in the app is the tool's DDS on this computer.
#[tokio::test(flavor = "multi_thread")]
async fn the_address_an_app_tells_may_be_a_tools_on_this_computer() {
    let fake = FakeAdb::start().await;
    let vm = FakeVm::start(TOKEN).await;
    let dds = FakeVm::start("dds=").await;
    the_app_without_a_line(&fake, &vm);
    fake.set_static(SERIAL, PID, ENGINE, "vmServiceUri", Some(&format!("http://127.0.0.1:{}/dds=/", dds.addr.port())));
    serve_get(&dds);
    let mut h = Harness::start(&fake);
    h.until("the GET through DDS", |s, st| live(st) && ended(s, 1)).await;
    // the tool lets go of the app, which has the VM service to itself again
    fake.set_static(SERIAL, PID, ENGINE, "vmServiceUri", Some(ADDRESS));
    serve_get_of(&vm, MAIN, "-7");
    dds.stop.send_replace(true);
    h.until("the GET after the tool", |s, st| live(st) && ended(s, 2)).await;
    assert_eq!(h.store.sources().count(), 1, "one process, one segment");
    h.quit().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_line_of_an_older_process_with_the_same_pid_does_not_hold_it_up() {
    let fake = FakeAdb::start().await;
    let vm = FakeVm::start(TOKEN).await;
    the_app_without_a_line(&fake, &vm);
    fake.log(SERIAL, PID, "I/flutter ( 4321): The Dart VM service is listening on http://127.0.0.1:40999/older=/");
    fake.set_static(SERIAL, PID, ENGINE, "vmServiceUri", Some(ADDRESS));
    serve_get(&vm);
    let mut h = Harness::start(&fake);
    h.until("the GET", |s, st| live(st) && ended(s, 1)).await;
    h.quit().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn it_says_why_an_app_has_no_address() {
    type Set = fn(&FakeAdb);
    let cases: [(&str, Set); 4] = [
        ("has not loaded Flutter", |_| {}),
        ("without a Dart VM service", |f| f.set_static(SERIAL, PID, ENGINE, "vmServiceUri", None)),
        ("a debugger attached to it", |f| f.hold_debugger(SERIAL, PID, true)),
        // the service of a process that is not debuggable is refused, like a missing one's
        ("is not debuggable", |f| f.refuse_debuggers(SERIAL)),
    ];
    for (says, set) in cases {
        let fake = FakeAdb::start().await;
        let vm = FakeVm::start(TOKEN).await;
        the_app_without_a_line(&fake, &vm);
        set(&fake);
        let mut h = Harness::start(&fake);
        h.until(says, |_, st| matches!(st, ConnectionStatus::Waiting(m) if m.contains(says) && m.contains(PACKAGE)))
            .await;
        h.quit().await;
    }
}

/// What `doctor --mode flutter` reports. Until 0.5.2 it looked for the capture library in the app,
/// and said that a Flutter app needs it.
#[tokio::test(flavor = "multi_thread")]
async fn doctor_finds_the_vm_service_and_changes_nothing() {
    let fake = FakeAdb::start().await;
    let vm = FakeVm::start(TOKEN).await;
    fake.add_device(SERIAL, 36);
    let adb = fake.client();
    let device = adb.devices().await.unwrap().remove(0);
    let check = || async { flutter::check(&adb, &device, &target()).await };
    assert_eq!(check().await, Ok(None), "the app does not run");
    fake.start_process(SERIAL, PID, PACKAGE);
    fake.listen_tcp(SERIAL, DEVICE_PORT, vm.addr);
    let trouble = check().await.unwrap_err();
    assert_eq!(trouble.what, format!("{PACKAGE} (pid {PID}) has not loaded Flutter"));
    // an older process's line is there, and the app tells its own address: found at once
    fake.log(SERIAL, PID, "I/flutter ( 4321): The Dart VM service is listening on http://127.0.0.1:40999/older=/");
    fake.set_static(SERIAL, PID, ENGINE, "vmServiceUri", Some(ADDRESS));
    let found = check().await.unwrap().expect("the app runs");
    assert_eq!((found.dart.as_str(), found.through_a_tool, &found.trouble), ("3.13.5", false, &None));
    // one isolate that answers is enough; none is said
    vm.set(|st| {
        st.isolates = vec![(MAIN, "main"), (WORKER, "worker")];
        st.paused = HashSet::from([MAIN]);
    });
    assert_eq!(check().await.unwrap().unwrap().trouble, None);
    vm.set(|st| st.paused = HashSet::from([MAIN, WORKER]));
    let trouble = check().await.unwrap().unwrap().trouble.expect("nothing answers");
    assert!(trouble.what.contains("paused in a debugger"), "{trouble}");
    vm.set(|st| {
        st.paused.clear();
        st.dart_io_major = 3;
    });
    let trouble = check().await.unwrap().unwrap().trouble.expect("too old");
    assert!(trouble.what.contains("version 3") && trouble.fix.contains("Flutter 3.22"), "{trouble}");
    // it only asked
    let asked: HashSet<String> = vm.state.lock().unwrap().calls.iter().map(|(m, _)| m.clone()).collect();
    assert_eq!(asked, HashSet::from(["getVM".to_string(), "ext.dart.io.getVersion".to_string()]));
    assert!(fake.forwards().is_empty());
}

/// The address that worked is kept: the line may be gone by the time the connection drops, and a
/// debugger may keep the app from telling.
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_connection_comes_back_without_the_log_line() {
    let fake = FakeAdb::start().await;
    let vm = FakeVm::start(TOKEN).await;
    the_app(&fake, &vm);
    serve_get(&vm);
    let mut h = Harness::start(&fake);
    h.until("the GET", |s, st| live(st) && ended(s, 1)).await;
    fake.clear_log(SERIAL);
    fake.hold_debugger(SERIAL, PID, true);
    vm.hang_up();
    h.until("the lost connection", |_, st| !live(st)).await;
    serve_get_of(&vm, MAIN, "-7");
    h.until("the GET after it", |s, st| live(st) && ended(s, 2)).await;
    assert_eq!(h.store.sources().count(), 1, "one process, one segment");
    h.quit().await;
    // logging was off before the first connection, and is again
    assert_eq!(vm.state.lock().unwrap().logging.get(MAIN), Some(&false));
}

/// Until 0.5.2 an adb command that failed after the connection dropped was "the app exited".
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_adb_loses_is_not_the_apps_exit() {
    let fake = FakeAdb::start().await;
    let vm = FakeVm::start(TOKEN).await;
    the_app(&fake, &vm);
    serve_get(&vm);
    let mut h = Harness::start(&fake);
    h.until("the GET", |s, st| live(st) && ended(s, 1)).await;
    let next = fake.commands(SERIAL).len();
    fake.cut_commands(SERIAL, next..next + 1);
    vm.hang_up();
    h.until("the lost connection", |_, st| !live(st)).await;
    serve_get_of(&vm, MAIN, "-7");
    h.until("the GET after it", |s, st| live(st) && ended(s, 2)).await;
    assert_eq!(fake.commands(SERIAL)[next], format!("pidof '{PACKAGE}'"), "whose answer was lost");
    h.quit().await;
}

/// An isolate that does not answer (paused in a debugger, or busy as the app starts) is read
/// once it does, and holds nothing up until then: not the other isolates, and not quitting.
#[tokio::test(flavor = "multi_thread")]
async fn a_paused_isolate_holds_nothing_up_and_is_read_when_it_goes_on() {
    let fake = FakeAdb::start().await;
    let vm = FakeVm::start(TOKEN).await;
    the_app(&fake, &vm);
    vm.set(|st| {
        st.isolates.push((WORKER, "worker"));
        st.paused.insert(MAIN);
    });
    serve_get_of(&vm, MAIN, "1");
    serve_get_of(&vm, WORKER, "2");
    let mut h = Harness::start(&fake);
    let start = Instant::now();
    h.until("the worker's GET", |s, st| live(st) && ended(s, 1)).await;
    assert!(start.elapsed() < Duration::from_secs(2), "after {:?}", start.elapsed());
    assert_eq!(h.store.txn(0).thread.as_ref().unwrap().name, "isolate worker");
    // it goes on after longer than any call used to wait
    tokio::time::sleep(Duration::from_millis(4_500)).await;
    vm.set(|st| st.paused.clear());
    h.until("the main isolate's GET", |s, _| ended(s, 2)).await;
    assert_eq!(h.store.txn(1).thread.as_ref().unwrap().name, "isolate main");
    // paused again, while its profile is asked for
    vm.set(|st| st.paused.extend([MAIN, WORKER]));
    let asked = vm.calls("ext.dart.io.getHttpProfile").len();
    vm.until_called("for a profile", |vm| vm.calls("ext.dart.io.getHttpProfile").len() > asked).await;
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    let profiles = |vm: &FakeVm| {
        let of = |i: &str| vm.calls("ext.dart.io.getHttpProfile").iter().filter(|p| p["isolateId"] == i).count();
        (of(MAIN), of(WORKER))
    };
    let waiting = profiles(&vm);
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    assert_eq!(profiles(&vm), waiting, "a paused isolate is asked once, not once a second");
    let start = Instant::now();
    h.quit().await;
    assert!(start.elapsed() < Duration::from_secs(2), "quitting took {:?}", start.elapsed());
}

/// A body on its way when the connection drops is fetched over the next one. Until 0.5.2 the
/// request stayed open for good: its entry had been read, and the profile does not repeat it.
#[tokio::test(flavor = "multi_thread")]
async fn a_body_cut_off_is_fetched_again_and_given_up_the_second_time() {
    let fake = FakeAdb::start().await;
    let vm = FakeVm::start(TOKEN).await;
    the_app(&fake, &vm);
    vm.set(|st| st.keep_bodies = true);
    serve_get_of(&vm, MAIN, "1");
    let mut h = Harness::start(&fake);
    let fetched = |vm: &FakeVm| vm.calls("ext.dart.io.getHttpProfileRequest").len();
    vm.until_called("for the body", |vm| fetched(vm) == 1).await;
    // the profile lists what changed since the last read: not this one again
    vm.set(|st| st.requests.clear());
    vm.hang_up();
    vm.until_called("for the body again", |vm| fetched(vm) == 2).await;
    assert!(h.store.txns().iter().all(|t| t.state.is_open()));
    vm.set(|st| st.keep_bodies = false);
    h.until("the GET with its body", |s, _| ended(s, 1)).await;
    let body = |h: &Harness, i: u32| h.store.body_bytes(&h.store.txn(i).resp_body).len();
    assert_eq!(body(&h, 0), br#"{"items":[1,2]}"#.len());

    // one that ends the connection each time (too large for one message, say)
    vm.set(|st| st.keep_bodies = true);
    serve_get_of(&vm, MAIN, "2");
    vm.until_called("for the second body", |vm| fetched(vm) == 3).await;
    vm.set(|st| st.requests.clear());
    vm.hang_up();
    vm.until_called("for it again", |vm| fetched(vm) == 4).await;
    vm.hang_up();
    h.until("the second GET, without its body", |s, _| ended(s, 2)).await;
    assert_eq!((h.store.txn(1).status(), body(&h, 1)), (Some(200), 0));
    assert_eq!(fetched(&vm), 4, "not asked for a third time");
    h.quit().await;
}

/// A request that ended just before the app did is not left open for want of its body.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_that_ended_before_the_app_did_is_not_left_open() {
    let fake = FakeAdb::start().await;
    let vm = FakeVm::start(TOKEN).await;
    the_app(&fake, &vm);
    vm.set(|st| st.keep_bodies = true);
    serve_get_of(&vm, MAIN, "1");
    serve_get_of(&vm, MAIN, "2");
    let mut h = Harness::start(&fake);
    vm.until_called("for a body", |vm| !vm.calls("ext.dart.io.getHttpProfileRequest").is_empty()).await;
    fake.kill_process(SERIAL, PID);
    vm.stop.send_replace(true);
    h.until("the end", |_, st| matches!(st, ConnectionStatus::Detached(_))).await;
    let store = h.quit().await;
    let states: Vec<TxnState> = store.txns().iter().map(|t| t.state).collect();
    assert_eq!(states, [TxnState::Complete, TxnState::Complete]);
    assert_eq!(store.txn(0).status(), Some(200));
}

/// The app's times are the device's wall clock. Until 0.5.2 its requests moved on the timeline
/// when that was set, some were lost when it was set back, and the app's exit went where this
/// computer's clock said: hours away when the two did not agree.
#[tokio::test(flavor = "multi_thread")]
async fn a_clock_set_meanwhile_loses_no_request_and_moves_none() {
    let fake = FakeAdb::start().await;
    let vm = FakeVm::start(TOKEN).await;
    the_app(&fake, &vm);
    vm.set(|st| st.isolates.push((WORKER, "worker")));
    serve_get_now(&vm, MAIN, "main 1");
    serve_get_now(&vm, WORKER, "worker 1");
    let mut h = Harness::start(&fake);
    h.until("the GETs", |s, st| live(st) && ended(s, 2)).await;
    for (n, seconds) in [(2, -3_600), (3, 86_400), (4, 0)] {
        fake.set_clock(SERIAL, seconds);
        vm.set(|st| st.clock_set = seconds);
        // one of the two is read after the change was noticed
        serve_get_now(&vm, MAIN, &format!("main {n}"));
        serve_get_now(&vm, WORKER, &format!("worker {n}"));
        h.until(&format!("the GETs at {seconds} s"), |s, _| ended(s, 2 * n)).await;
    }
    fake.kill_process(SERIAL, PID);
    vm.stop.send_replace(true);
    h.until("the end", |_, st| matches!(st, ConnectionStatus::Detached(_))).await;
    let store = h.quit().await;
    let mut times: Vec<u64> = store.txns().iter().map(|t| t.start).collect();
    times.sort_unstable();
    times.push(store.sources().next().unwrap().ended.as_ref().unwrap().0);
    let seconds: Vec<f64> = times.windows(2).map(|w| (w[1] as f64 - w[0] as f64) / 1e9).collect();
    assert!(seconds.iter().all(|s| (0.0..10.0).contains(s)), "one after another: {seconds:?} s");
}

/// Android froze the app: it answers when it runs again, and the status says so meanwhile.
#[tokio::test(flavor = "multi_thread")]
async fn a_frozen_app_is_said_to_be_frozen() {
    let fake = FakeAdb::start().await;
    let vm = FakeVm::start(TOKEN).await;
    the_app(&fake, &vm);
    serve_get(&vm);
    let mut h = Harness::start(&fake);
    h.until("the GET", |s, st| live(st) && ended(s, 1)).await;
    fake.freeze(SERIAL, PID, true);
    vm.set(|st| _ = st.paused.insert(MAIN));
    h.until("frozen", |_, st| matches!(st, ConnectionStatus::Waiting(m) if m.contains("froze"))).await;
    fake.freeze(SERIAL, PID, false);
    serve_get_of(&vm, MAIN, "-7");
    vm.set(|st| st.paused.clear());
    h.until("the GET after it", |s, st| live(st) && ended(s, 2)).await;
    h.quit().await;
}

#[tokio::test]
async fn a_static_string_is_read_as_a_debugger_reads_it() {
    let fake = FakeAdb::start().await;
    for (serial, api) in [("android-8", 26), ("android-16", 36)] {
        fake.add_device(serial, api);
        fake.start_process(serial, PID, PACKAGE);
        fake.set_static(serial, PID, ENGINE, "observatoryUri", Some("older"));
        fake.set_static(serial, PID, ENGINE, "vmServiceUri", None);
        fake.set_static(serial, PID, "com.example.Other", "vmServiceUri", Some("another class's"));
        let adb = fake.client();
        let id = adb.devices().await.unwrap().into_iter().find(|d| d.serial == serial).unwrap().transport_id;
        let ask = async |class: &str, fields: &[&str]| adb.static_string(id, PID, class, fields).await.unwrap();
        // the first that is set, in the order asked for
        assert_eq!(ask(ENGINE, &["vmServiceUri", "observatoryUri"]).await, StaticString::Value("older".into()));
        fake.set_static(serial, PID, ENGINE, "vmServiceUri", Some("http://[::1]:8181/ü=/"));
        let both = ask(ENGINE, &["vmServiceUri", "observatoryUri"]).await;
        assert_eq!(both, StaticString::Value("http://[::1]:8181/ü=/".into()));
        assert_eq!(ask(ENGINE, &["count", "nothing"]).await, StaticString::Unset, "an int and a field it lacks");
        assert_eq!(ask("com.example.Missing", &["vmServiceUri"]).await, StaticString::NoClass);
        // another debugger has it: Android 8 hangs up, later versions let one wait
        fake.hold_debugger(serial, PID, true);
        assert_eq!(ask(ENGINE, &["vmServiceUri"]).await, StaticString::Busy);
        let e = adb.static_string(id, 1, ENGINE, &["vmServiceUri"]).await.unwrap_err();
        assert!(matches!(e, AdbError::Fail(_)), "no such process: {e}");
    }
}
