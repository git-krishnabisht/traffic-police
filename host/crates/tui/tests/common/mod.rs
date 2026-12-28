//! Shared helpers: a demo session replayed in virtual time into an [`App`].

#![allow(dead_code)]

use serde_json::{Value, json};
use traffic_police_backends::demo::{DemoConfig, DemoSession, demo_rules};
use traffic_police_core::SessionEvent;
use traffic_police_core::backend::Capabilities;
use traffic_police_core::fmt::{NS_PER_MS, NS_PER_SEC};
use traffic_police_core::model::{SourceId, SourceInfo, Transaction};
use traffic_police_core::normalize::Normalizer;
use traffic_police_core::store::SessionStore;
use traffic_police_tui::{App, Theme, parse_keys, render_keys, render_text};

pub const SMALL: (u16, u16) = (100, 30);
pub const MEDIUM: (u16, u16) = (140, 40);
pub const LARGE: (u16, u16) = (200, 50);

/// The demo after `secs` of simulated time, fed in 25 ms steps as the live runner does.
pub fn app_with(secs: f64, cfg: DemoConfig, theme: Theme) -> App {
    let mut app = App::new(SessionStore::new(), theme);
    app.caps = Capabilities { pause: true, rules: false, live: true };
    app.rules = Some(demo_rules());
    // never touch the real clipboard from tests
    app.clipboard = traffic_police_tui::share::ClipboardMode::Off;
    let mut session = DemoSession::new(cfg, app.store.source_ids());
    let end = (secs * NS_PER_SEC as f64) as u64;
    let mut t = 0;
    while t < end {
        t = (t + 25 * NS_PER_MS).min(end);
        app.ingest(session.advance(t));
    }
    app.now_override = Some(DemoSession::clock_at(end));
    app
}

pub fn app_at(secs: f64) -> App {
    app_with(secs, DemoConfig::default(), Theme::default())
}

/// An app that nothing was captured of, 10 s after its device was started.
pub fn empty_app() -> App {
    let mut app = App::new(SessionStore::new(), Theme::default());
    app.caps = Capabilities { pause: true, rules: true, live: true };
    app.clipboard = traffic_police_tui::share::ClipboardMode::Off;
    app.now_override = Some(10 * NS_PER_SEC);
    app
}

/// A capture's messages (PROTOCOL.md §7), as its backend makes events of them: the `hello` of an
/// app that is captured by `mode`, as a part of the capture of the instance `part_of`, then
/// `messages`.
pub fn feed(app: &mut App, mode: &str, part_of: Option<&str>, messages: Vec<Value>) -> SourceId {
    let source = app.store.source_ids().next();
    let hello = json!({ "t": "hello", "protocol": 1, "runtime": { "version": "0.5.3", "mode": mode },
        "instance": format!("the-{mode}"), "part_of": part_of,
        "app": { "package": "com.example.app", "process": "com.example.app", "pid": 4242 },
        "device": { "api": 35, "model": "Pixel 8" }, "clock": { "ts": NS_PER_SEC, "wall_ms": 1_790_000_000_000_i64 },
        "capabilities": [], "clients": {} });
    let hello = serde_json::from_value(hello).expect("a hello");
    let info = SourceInfo::from_hello(source, &hello, "Pixel 8 [emulator-5554]".into(), Some("emulator-5554".into()));
    let mut events = vec![SessionEvent::SourceUp(Box::new(info))];
    let mut normalizer = Normalizer::new(source);
    for (i, mut m) in messages.into_iter().enumerate() {
        m["seq"] = json!(i + 1);
        normalizer.message(serde_json::from_value(m).expect("a message"), &mut events);
    }
    app.ingest(events);
    source
}

/// More of a capture that [`feed`] started.
pub fn feed_more(app: &mut App, source: SourceId, messages: Vec<Value>) {
    let mut events = Vec::new();
    let mut normalizer = Normalizer::new(source);
    for (i, mut m) in messages.into_iter().enumerate() {
        m["seq"] = json!(1_000 + i);
        normalizer.message(serde_json::from_value(m).expect("a message"), &mut events);
    }
    app.ingest(events);
}

/// The handshake of a WebSocket that `client` opened at the app's first second, answered with
/// `status`: its messages.
pub fn socket(txn: u64, url: &str, client: &str, status: u16) -> Vec<Value> {
    let upgrade = json!([["Upgrade", "websocket"], ["Connection", "Upgrade"]]);
    vec![
        json!({ "t": "req", "ts": NS_PER_SEC, "txn": txn, "method": "GET", "url": url, "headers": upgrade,
            "client": { "kind": client } }),
        json!({ "t": "resp", "ts": NS_PER_SEC + 20 * NS_PER_MS, "txn": txn, "status": status, "message": "",
            "protocol": "http/1.1", "headers": if status == 101 { upgrade } else { json!([]) } }),
    ]
}

/// A GET that was answered `ms` after the app's first second, by `client`: its messages.
pub fn answered(txn: u64, ms: u64, url: &str, client: &str, thread: Value) -> Vec<Value> {
    let ts = |more: u64| json!(NS_PER_SEC + (ms + more) * NS_PER_MS);
    vec![
        json!({ "t": "req", "ts": ts(0), "txn": txn, "method": "GET", "url": url, "headers": [],
            "client": { "kind": client }, "thread": thread }),
        json!({ "t": "resp", "ts": ts(80), "txn": txn, "status": 200, "message": "OK", "protocol": "h2",
            "headers": [["content-type", "application/json"]] }),
        json!({ "t": "body_end", "ts": ts(90), "txn": txn, "dir": "response", "bytes": 5120, "captured": 0,
            "state": if client == "webview" { "gone" } else { "not_captured" } }),
        json!({ "t": "done", "ts": ts(90), "txn": txn }),
    ]
}

/// An app whose Java code, Flutter code and web pages were captured, with a request of each.
pub fn app_with_sides() -> App {
    let mut app = empty_app();
    let okhttp = json!({ "name": "OkHttp https://api.example.com/...", "id": 57, "origin": "call" });
    feed(&mut app, "attach", None, answered(1, 0, "https://api.example.com/config", "okhttp", okhttp));
    let dart = json!({ "name": "isolate main", "id": 77, "origin": "isolate" });
    feed(
        &mut app,
        "flutter",
        Some("the-attach"),
        answered(1, 700, "https://api.example.com/v1/items", "dart:io", dart),
    );
    let page = json!({ "name": "page", "id": 1, "origin": "page" });
    feed(
        &mut app,
        "webview",
        Some("the-attach"),
        answered(1, 1500, "https://pay.example.com/session", "webview", page),
    );
    app
}

/// Keys that move the list cursor to the first row matching `pred`.
pub fn goto(app: &mut App, size: (u16, u16), pred: impl Fn(&Transaction) -> bool) -> String {
    render_text(app, size.0, size.1);
    let store = app.view_store();
    let pos = app.view_rows().rows().iter().position(|r| pred(store.txn(r.txn()))).expect("no row matches");
    format!("g{}", "j".repeat(pos))
}

pub fn press(app: &mut App, size: (u16, u16), keys: &str) -> String {
    render_keys(app, size.0, size.1, &parse_keys(keys).expect("key script"))
}

/// Frame after `secs`, pressing `keys`.
pub fn frame(secs: f64, size: (u16, u16), keys: &str) -> String {
    let mut app = app_at(secs);
    press(&mut app, size, keys)
}

/// Frame after `secs` with the detail pane open on the first request matching `pred`, then
/// pressing `keys`.
pub fn detail(secs: f64, size: (u16, u16), pred: impl Fn(&Transaction) -> bool, keys: &str) -> String {
    let mut app = app_at(secs);
    let to = goto(&mut app, size, pred);
    press(&mut app, size, &format!("{to}<Enter>{keys}"))
}

pub fn path_is(p: &'static str) -> impl Fn(&Transaction) -> bool {
    move |t| t.url.path == p
}

pub fn path_ends(p: &'static str) -> impl Fn(&Transaction) -> bool {
    move |t| t.url.path.ends_with(p)
}
