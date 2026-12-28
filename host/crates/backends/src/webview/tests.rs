//! The translator, on what the DevTools of WebView 91 and 151 said of the same page: recorded on
//! two emulators, from its first request on (`testdata/`; the server is on the device). The page
//! has the parts of any other: a document, a style, a script and an image, `fetch` of each kind,
//! a redirect, a 404, a port that Chrome refuses, an upload, a worker and a WebSocket.

use serde_json::{Value, json};
use traffic_police_core::SessionStore;
use traffic_police_core::model::{BodyState, SourceId, Transaction};
use traffic_police_core::normalize::Normalizer;
use traffic_police_proto::frame::Frame;
use traffic_police_proto::msg::CaptureConfig;

use super::network::{Ask, Translator};
use crate::clock::{DeviceClock, Timeline};

const WEBVIEW_91: &str = include_str!("testdata/webview-91.jsonl");
const WEBVIEW_151: &str = include_str!("testdata/webview-151.jsonl");

/// The wall clock of the tests' own messages, in seconds, when the page's own clock is 0.
const WALL: f64 = 1_790_000_000.0;

/// A translator whose device booted at `boot` (wall clock, in seconds), and what came out of it.
struct Page {
    t: Translator,
    normalizer: Normalizer,
    store: SessionStore,
    asked: Vec<Ask>,
}

impl Page {
    fn new(boot: f64, capture: CaptureConfig) -> Page {
        let boot = (boot * 1e9) as i128;
        let clock = Timeline::new(&DeviceClock { offset: boot, wall: boot });
        let mut t = Translator::new(clock, capture, true, None);
        t.version = Some("151.0.7922.199".into());
        Page { t, normalizer: Normalizer::new(SourceId::default()), store: SessionStore::new(), asked: Vec::new() }
    }

    /// One with a page attached to, whose session is `s`.
    fn open() -> Page {
        let mut p = Page::new(WALL, CaptureConfig::default());
        assert!(p.t.attached("s", &json!({ "targetId": "page", "type": "page" })));
        p
    }

    fn take(&mut self, frames: Vec<Frame>) {
        let mut events = Vec::new();
        for f in frames {
            self.normalizer.frame(f, &mut events).expect("a message of the protocol");
        }
        self.store.apply_all(events);
    }

    fn event(&mut self, session: &str, method: &str, params: Value) -> Option<Ask> {
        let mut out = Vec::new();
        let ask = self.t.event(session, method, &params, &mut out);
        self.take(out);
        ask
    }

    fn say(&mut self, method: &str, params: Value) -> Option<Ask> {
        self.event("s", &format!("Network.{method}"), params)
    }

    fn body(&mut self, key: &str, reply: Result<Value, String>) {
        let mut out = Vec::new();
        self.t.response_body(&key.to_string(), &reply, &mut out);
        self.take(out);
    }

    /// A GET by a script, not sent yet.
    fn asks_for(&mut self, id: &str, at: f64, url: &str) {
        let p = json!({ "requestId": id, "timestamp": at, "wallTime": WALL + at, "type": "Fetch",
            "request": { "url": url, "method": "GET", "headers": { "Accept": "*/*" } }, "initiator": { "type": "script" } });
        assert_eq!(self.say("requestWillBeSent", p), None);
    }

    /// Plays a recording: each of its lines is an event, or the answer to what we would ask for.
    fn play(recording: &str) -> Page {
        let rows: Vec<Value> = recording.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let first = rows.iter().find(|r| r["method"] == "Network.requestWillBeSent").expect("a request");
        let mut p = Page::new(first["params"]["wallTime"].as_f64().unwrap(), CaptureConfig::default());
        for r in &rows {
            if let Some(what) = r["for"].as_str() {
                let (what, id) = what.split_once(' ').unwrap();
                let i = p.asked.iter().position(|a| match a {
                    Ask::ResponseBody(k) => what == "body" && k == id,
                    Ask::RequestBody(k, _) => what == "post" && k == id,
                });
                let Some(ask) = i.map(|i| p.asked.remove(i)) else { continue };
                let reply = match &r["error"] {
                    Value::Null => Ok(r["result"].clone()),
                    e => Err(e["message"].to_string()),
                };
                let mut out = Vec::new();
                match ask {
                    Ask::ResponseBody(k) => p.t.response_body(&k, &reply, &mut out),
                    Ask::RequestBody(k, txn) => p.t.request_body(&k, txn, &reply, &mut out),
                }
                p.take(out);
                continue;
            }
            let (session, method) = (r["sessionId"].as_str().unwrap_or_default(), r["method"].as_str().unwrap());
            if method == "Target.attachedToTarget" {
                let new = r["params"]["sessionId"].as_str().unwrap();
                assert!(p.t.attached(new, &r["params"]["targetInfo"]));
            } else {
                let ask = p.event(session, method, r["params"].clone());
                p.asked.extend(ask);
            }
        }
        assert!(p.asked.is_empty(), "asked for and not answered: {:?}", p.asked);
        p
    }

    fn txn(&self, i: usize) -> &Transaction {
        &self.store.txns()[i]
    }

    /// Each request in short: what it is, and what came of it.
    fn list(&self) -> Vec<String> {
        (self.store.txns().iter())
            .map(|t| {
                let status = t.status().map_or_else(|| "-".into(), |s| s.to_string());
                let bodies = format!("{}>{}", t.req_body.total, t.resp_body.total);
                let mut s = format!("{} {} {status} {bodies} {:?}", t.method, t.url.path, t.state);
                if t.hop > 0 {
                    s.push_str(&format!(" hop {}", t.hop));
                }
                if !t.ws.is_empty() {
                    s.push_str(&format!(" {} messages", t.ws.len()));
                }
                if let Some(f) = &t.failure {
                    s.push_str(&format!(" {}", f.class));
                }
                s
            })
            .collect()
    }
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Vec<&'a str> {
    headers.iter().filter(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str()).collect()
}

/// What both versions make of the page. (They differ in the order in which a page asks for its
/// parts, in how a worker's script comes, and in half of the messages.)
#[test]
fn a_page_is_listed_as_it_was_loaded() {
    for (version, recording) in [("91", WEBVIEW_91), ("151", WEBVIEW_151)] {
        let p = Page::play(recording);
        let mut list = p.list();
        list.sort();
        let want = [
            "GET /app.js 200 0>1253 Complete",
            "GET /closed - 0>0 Failed net::ERR_UNSAFE_PORT",
            "GET /favicon.ico 200 0>102 Complete",
            "GET /page 200 0>234 Complete",
            "GET /page/api/big 200 0>2000000 Complete",
            "GET /page/api/from-the-worker 200 0>115 Complete",
            "GET /page/api/items 200 0>116 Complete",
            "GET /page/api/items 200 0>116 Complete",
            "GET /page/api/items 200 0>121 Complete hop 1",
            "GET /page/api/missing 404 0>20 Complete",
            "GET /page/redirect 302 0>0 Complete",
            "GET /pixel.png 200 0>70 Complete",
            "GET /socket 101 0>0 Receiving 4 messages",
            "GET /style.css 200 0>32 Complete",
            "GET /worker.js 200 0>55 Complete",
            "POST /page/api/create 200 34>107 Complete",
            "POST /page/api/create 200 34>107 Complete",
            "POST /page/upload 200 6>102 Complete",
        ];
        assert_eq!(list, want, "WebView {version}");
    }
}

/// What is known of a request besides, in both: the headers as they were on the wire, the bodies,
/// where in the page it was made, its connection and its times.
#[test]
fn a_request_has_its_wire_headers_bodies_stack_and_times() {
    for (version, recording) in [("91", WEBVIEW_91), ("151", WEBVIEW_151)] {
        let p = Page::play(recording);
        let find = |method: &str, path: &str| {
            let mut found = p.store.txns().iter().filter(|t| t.method == method && t.url.path == path);
            found.next().unwrap_or_else(|| panic!("WebView {version}: no {method} {path}"))
        };
        let page = find("GET", "/page");
        let host = format!("{}:{}", page.url.host, page.url.port.unwrap());
        assert_eq!(header(&page.req_headers, "host"), [host.as_str()], "{version}: only the wire has it");
        assert_eq!(header(&page.req_headers, "cookie"), ["session=abc123"]);
        let resp = page.resp.as_ref().unwrap();
        assert_eq!(header(&resp.headers, "set-cookie"), ["session=abc123; Path=/; HttpOnly"], "{version}");
        assert_eq!(resp.protocol.as_deref(), Some("http/1.1"));
        assert_eq!(page.client.as_ref().unwrap().label(), "WebView 151.0.7922.199");
        let thread = page.thread.as_ref().unwrap();
        assert_eq!((thread.name.as_str(), thread.origin.as_deref()), ("WebView", Some("page")));

        let post = find("POST", "/page/api/create");
        assert_eq!(&p.store.body_bytes(&post.req_body)[..], br#"{"round":1,"name":"from the page"}"#);
        assert_eq!(post.resp_body.state, BodyState::Complete);
        assert_eq!(post.stack[0].f.as_deref(), Some("app.js"), "{:?}", post.stack);
        assert!(post.stack[0].l.is_some_and(|l| l > 0));
        let conn = post.conn.as_ref().unwrap();
        assert_eq!(conn.remote.as_ref().unwrap().ip, "127.0.0.1");
        assert!(conn.id.as_ref().unwrap().starts_with("webview:"));

        // sent, answered and over in this order, and within the page's four seconds
        let mark = |name: &str| post.marks.iter().find(|(m, _)| m == name).map(|(_, ts)| *ts);
        let times =
            ["call_start", "req_headers_start", "req_headers_end", "resp_headers_end", "resp_body_end"].map(mark);
        assert!(times.iter().all(Option::is_some) && times.is_sorted(), "{version}: {:?}", post.marks);
        assert!(times[4].unwrap() < 5_000_000_000, "{version}: on the device's clock: {times:?}");

        // bytes that are no text, up and down
        let upload = find("POST", "/page/upload");
        assert_eq!(upload.req_body.captured, 6);
        let png = find("GET", "/pixel.png");
        assert_eq!(&p.store.body_bytes(&png.resp_body)[..4], b"\x89PNG");

        // a redirect's hops are one call
        let (from, to) = (find("GET", "/page/redirect"), p.store.txns().iter().find(|t| t.hop == 1).unwrap());
        assert_eq!((from.call, from.hop), (to.call, 0));
        assert!(header(&from.resp.as_ref().unwrap().headers, "location")[0].contains("redirected=1"));

        // the worker's own, whose headers came in its page's session
        let worker = find("GET", "/page/api/from-the-worker");
        assert_eq!(worker.thread.as_ref().unwrap().name, "WebView worker");
        assert_eq!(header(&worker.req_headers, "host").len(), 1, "{version}: {:?}", worker.req_headers);

        let socket = find("GET", "/socket");
        assert_eq!(socket.url.scheme, "ws");
        assert_eq!(header(&socket.resp.as_ref().unwrap().headers, "upgrade").len(), 1);
        let said: Vec<_> =
            (socket.ws.messages.iter()).map(|m| (m.out, m.size, p.store.ws_payload(socket, m).len() as u64)).collect();
        assert!(said.iter().all(|(_, size, kept)| size == kept), "{said:?}");
        assert_eq!(said.iter().map(|(out, ..)| *out).collect::<Vec<_>>(), [true, true, false, false]);
        let failed = find("GET", "/closed");
        assert!(failed.resp.is_none());
    }
}

fn answer(id: &str, at: f64, more: Value) -> Value {
    let mut response = json!({ "url": "https://example.com/", "status": 200, "statusText": "OK", "protocol": "h2",
        "headers": { "content-type": "text/plain" }, "remoteIPAddress": "192.0.2.7", "remotePort": 443 });
    for (k, v) in more.as_object().unwrap() {
        response[k] = v.clone();
    }
    json!({ "requestId": id, "timestamp": at, "type": "Fetch", "response": response })
}

/// What a page has from somewhere else than the network is not listed: its memory and disk caches,
/// its service worker, the app itself, and addresses that are none of a server's.
#[test]
fn what_never_went_over_the_network_is_left_out() {
    let mut p = Page::open();
    p.asks_for("1", 1.0, "https://example.com/in-memory.js");
    p.say("requestServedFromCache", json!({ "requestId": "1" }));
    p.say("responseReceived", answer("1", 1.1, json!({})));
    p.asks_for("2", 1.0, "https://example.com/on-disk.js");
    p.say("responseReceived", answer("2", 1.1, json!({ "fromDiskCache": true })));
    p.asks_for("3", 1.0, "https://example.com/by-the-service-worker");
    p.say("responseReceived", answer("3", 1.1, json!({ "fromServiceWorker": true })));
    // WebViewAssetLoader and the like: no server, and no headers on any wire
    p.asks_for("4", 1.0, "https://appassets.androidplatform.net/index.html");
    let mut by_the_app = answer("4", 1.1, json!({ "remoteIPAddress": "", "remotePort": 0 }));
    by_the_app["hasExtraInfo"] = json!(false);
    p.say("responseReceived", by_the_app);
    for (id, url) in [("5", "data:image/png;base64,AAAA"), ("6", "blob:https://example.com/1"), ("7", "file:///a.js")] {
        p.asks_for(id, 1.0, url);
        assert_eq!(p.say("loadingFinished", json!({ "requestId": id, "timestamp": 1.2 })), None);
    }
    for id in ["1", "2", "3", "4"] {
        p.say("dataReceived", json!({ "requestId": id, "timestamp": 1.2, "dataLength": 5 }));
        assert_eq!(p.say("loadingFinished", json!({ "requestId": id, "timestamp": 1.2 })), None, "{id}");
    }
    std::thread::sleep(super::network::HELD_UP);
    let mut out = Vec::new();
    assert!(!p.t.tick(&mut out), "nothing waits");
    p.take(out);
    assert_eq!(p.list(), [""; 0]);
}

/// A cached copy that the server says is still good did go over the network, without a body.
#[test]
fn a_304_is_listed_without_the_copy_that_the_page_got() {
    let mut p = Page::open();
    p.asks_for("1", 1.0, "https://example.com/app.js");
    let sent = json!({ "requestId": "1", "headers": { ":path": "/app.js", "if-none-match": "\"v1\"" } });
    p.say("requestWillBeSentExtraInfo", sent);
    let wire =
        json!({ "requestId": "1", "statusCode": 304, "headers": { "etag": "\"v1\"", "set-cookie": "a=1\nb=2" } });
    p.say("responseReceivedExtraInfo", wire);
    p.say("responseReceived", answer("1", 1.1, json!({})));
    p.say("dataReceived", json!({ "requestId": "1", "timestamp": 1.2, "dataLength": 4000 }));
    assert_eq!(p.say("loadingFinished", json!({ "requestId": "1", "timestamp": 1.2 })), None, "no body to ask for");
    assert_eq!(p.list(), ["GET /app.js 304 0>0 Complete"]);
    let t = p.txn(0);
    assert_eq!(t.req_headers, [("if-none-match".to_string(), "\"v1\"".to_string())], "no lines of HTTP/2's own");
    assert_eq!(header(&t.resp.as_ref().unwrap().headers, "set-cookie"), ["a=1", "b=2"]);
}

/// A body that the page no longer has, one that is not to be captured, and one over the cap.
#[test]
fn bodies_that_are_not_all_there() {
    let whole = |p: &mut Page, id: &str, path: &str| {
        p.asks_for(id, 1.0, &format!("https://example.com/{path}"));
        p.say("responseReceived", answer(id, 1.1, json!({})));
        p.say("dataReceived", json!({ "requestId": id, "timestamp": 1.2, "dataLength": 10 }));
        p.say("loadingFinished", json!({ "requestId": id, "timestamp": 1.2 }))
    };
    let mut p = Page::open();
    assert_eq!(whole(&mut p, "1", "evicted"), Some(Ask::ResponseBody("1".into())));
    p.body("1", Err("No resource with given identifier found".into()));
    // the connection ends before the answer
    whole(&mut p, "2", "unanswered");
    let mut out = Vec::new();
    p.t.give_up_bodies(&mut out);
    p.take(out);
    assert_eq!(p.list(), ["GET /evicted 200 0>10 Complete", "GET /unanswered 200 0>10 Complete"]);
    assert_eq!((p.txn(0).resp_body.state, p.txn(1).resp_body.state), (BodyState::Gone, BodyState::Gone));

    let off = CaptureConfig { capture_response_bodies: false, ..CaptureConfig::default() };
    let mut p = Page::new(WALL, off);
    p.t.attached("s", &json!({ "targetId": "page", "type": "page" }));
    assert_eq!(whole(&mut p, "1", "off"), None);
    assert_eq!((p.txn(0).resp_body.state, p.txn(0).resp_body.total), (BodyState::NotCaptured, 10));
    assert_eq!(p.t.sizes()["maxTotalBufferSize"], 0, "the page keeps none for us");

    let mut p = Page::new(WALL, CaptureConfig { body_cap: 4, ..CaptureConfig::default() });
    p.t.attached("s", &json!({ "targetId": "page", "type": "page" }));
    whole(&mut p, "1", "long");
    p.body("1", Ok(json!({ "body": "0123456789", "base64Encoded": false })));
    let b = &p.txn(0).resp_body;
    assert_eq!((b.state, b.captured, b.total), (BodyState::Truncated, 4, 10));
}

/// A large body of a request does not come with it: it is asked for, for the hop that has it.
#[test]
fn a_large_upload_is_asked_for() {
    let mut p = Page::open();
    let post = |id: &str, headers: Value| {
        json!({ "requestId": id, "timestamp": 1.0, "wallTime": WALL + 1.0, "initiator": { "type": "script" },
            "request": { "url": "https://example.com/upload", "method": "POST", "hasPostData": true, "headers": headers } })
    };
    assert_eq!(p.say("requestWillBeSent", post("1", json!({ "Content-Type": "text/plain" }))), None);
    let sent = json!({ "requestId": "1", "headers": { "content-length": "4", "content-type": "text/plain" } });
    let Some(Ask::RequestBody(key, txn)) = p.say("requestWillBeSentExtraInfo", sent.clone()) else { panic!() };
    // sent on to another address (307) before the answer comes
    let mut again = post("1", json!({}));
    again["redirectResponse"] = answer("1", 1.1, json!({ "status": 307 }))["response"].clone();
    p.say("requestWillBeSent", again);
    let mut out = Vec::new();
    // (bytes that are no text, as WebView 91 gives them: a character for each)
    p.t.request_body(&key, txn, &Ok(json!({ "postData": "\u{ff}\u{fe}\u{0}a", "base64Encoded": false })), &mut out);
    p.take(out);
    assert_eq!(p.list()[0], "POST /upload 307 4>0 Complete");
    assert_eq!(&p.store.body_bytes(&p.txn(0).req_body)[..], [0xff, 0xfe, 0, b'a']);
}

/// A request that the page holds up (six to a host at a time) is listed after a second, and its
/// headers follow when it goes out.
#[test]
fn a_request_that_is_held_up_is_listed_all_the_same() {
    let mut p = Page::open();
    p.asks_for("1", 1.0, "https://example.com/seventh");
    let mut out = Vec::new();
    assert!(p.t.tick(&mut out), "one waits");
    assert!(out.is_empty());
    std::thread::sleep(super::network::HELD_UP);
    assert!(!p.t.tick(&mut out));
    p.take(out);
    assert_eq!(p.list(), ["GET /seventh - 0>0 Sending"]);
    p.say("requestWillBeSentExtraInfo", json!({ "requestId": "1", "headers": { "Host": "example.com" } }));
    assert_eq!(header(&p.txn(0).req_headers, "host"), ["example.com"]);
    assert_eq!(p.store.len(), 1);
}

/// What the server answered to a request that the page may not read (CORS) is there, and so is
/// why; so is a request that never left.
#[test]
fn a_request_that_failed_says_why() {
    let mut p = Page::open();
    p.asks_for("1", 1.0, "https://other.example/api");
    p.say("requestWillBeSentExtraInfo", json!({ "requestId": "1", "headers": { "Host": "other.example" } }));
    p.say("responseReceivedExtraInfo", json!({ "requestId": "1", "statusCode": 200, "headers": { "server": "x" } }));
    let cors = json!({ "requestId": "1", "timestamp": 1.2, "errorText": "net::ERR_FAILED", "canceled": false,
        "corsErrorStatus": { "corsError": "MissingAllowOriginHeader", "failedParameter": "" } });
    p.say("loadingFailed", cors);
    p.asks_for("2", 1.0, "http://insecure.example/");
    p.say(
        "loadingFailed",
        json!({ "requestId": "2", "timestamp": 1.2, "errorText": "", "blockedReason": "mixed-content" }),
    );
    assert_eq!(p.list(), ["GET /api 200 0>0 Failed net::ERR_FAILED", "GET / - 0>0 Failed net::ERR_FAILED"]);
    let why = |i: usize| p.txn(i).failure.as_ref().unwrap().message.clone();
    assert_eq!(why(0).as_deref(), Some("CORS: MissingAllowOriginHeader"));
    assert_eq!(why(1).as_deref(), Some("blocked: mixed-content"));
}

/// A page that closes takes its open requests with it, and not those of another page.
#[test]
fn a_page_that_closes_ends_what_it_had_open() {
    let mut p = Page::open();
    assert!(p.t.attached("other", &json!({ "targetId": "other", "type": "page" })));
    assert!(!p.t.attached("twice", &json!({ "targetId": "other", "type": "page" })), "its events come once");
    p.asks_for("1", 1.0, "https://example.com/slow");
    p.say("requestWillBeSentExtraInfo", json!({ "requestId": "1", "headers": {} }));
    p.say("webSocketCreated", json!({ "requestId": "2", "url": "wss://example.com/live" }));
    let hands = json!({ "requestId": "2", "timestamp": 1.0, "wallTime": WALL + 1.0, "request": { "headers": {} } });
    p.say("webSocketWillSendHandshakeRequest", hands);
    let of_the_other = json!({ "requestId": "3", "timestamp": 1.0, "wallTime": WALL + 1.0, "initiator": {},
        "request": { "url": "https://example.com/other", "method": "GET", "headers": {} } });
    p.event("other", "Network.requestWillBeSent", of_the_other);
    p.event("other", "Network.requestWillBeSentExtraInfo", json!({ "requestId": "3", "headers": {} }));
    let mut out = Vec::new();
    p.t.detached("s", &mut out);
    p.take(out);
    let want = ["GET /slow - 0>0 Failed page closed", "GET /live - 0>0 Complete", "GET /other - 0>0 Waiting"];
    assert_eq!(p.list(), want);
    assert!(p.txn(0).failure.as_ref().unwrap().canceled);
    assert_eq!(p.say("loadingFinished", json!({ "requestId": "1", "timestamp": 2.0 })), None, "no session any more");
}

/// What a page asks for while the recording is paused is left out for good; what it had asked for
/// before goes on.
#[test]
fn a_pause_leaves_out_new_requests_only() {
    let mut p = Page::open();
    p.asks_for("1", 1.0, "https://example.com/before");
    p.say("requestWillBeSentExtraInfo", json!({ "requestId": "1", "headers": {} }));
    p.t.recording = false;
    p.asks_for("2", 1.5, "https://example.com/meanwhile");
    p.say("requestWillBeSentExtraInfo", json!({ "requestId": "2", "headers": {} }));
    p.t.recording = true;
    for id in ["1", "2"] {
        p.say("responseReceived", answer(id, 2.0, json!({})));
        p.say("loadingFinished", json!({ "requestId": id, "timestamp": 2.1 }));
    }
    p.body("1", Ok(json!({ "body": "ok", "base64Encoded": false })));
    assert_eq!(p.list(), ["GET /before 200 0>2 Complete"]);
}

/// The page was loading when traffic-police came: what it loads by itself is listed from its
/// answer on; of what a script asked for it is not known how (its method), and it is left out.
#[test]
fn requests_from_before_are_known_from_their_answers() {
    let mut p = Page::open();
    let mut image = answer(
        "1",
        3.0,
        json!({ "url": "https://example.com/logo.png", "responseTime": (WALL + 3.0) * 1e3,
        "timing": { "requestTime": 2.5, "sendStart": 1.0, "sendEnd": 2.0, "receiveHeadersEnd": 500.0 } }),
    );
    image["type"] = json!("Image");
    p.say("responseReceived", image);
    p.say("loadingFinished", json!({ "requestId": "1", "timestamp": 3.1 }));
    p.body("1", Err("No resource with given identifier found".into()));
    p.say("responseReceived", answer("2", 3.0, json!({ "url": "https://example.com/api" })));
    assert_eq!(p.say("loadingFinished", json!({ "requestId": "2", "timestamp": 3.1 })), None);
    assert_eq!(p.list(), ["GET /logo.png 200 0>0 Complete"]);
    let near = |ts: u64, want: f64| (ts as f64 / 1e9 - want).abs() < 0.001;
    assert!(near(p.txn(0).start, 2.5) && near(p.txn(0).end.unwrap(), 3.1), "{:?}", p.txn(0).marks);
}

/// The pages' process was started anew (it crashed): its numbers begin again.
#[test]
fn a_number_that_comes_again_is_another_request() {
    let mut p = Page::open();
    p.asks_for("9.1", 1.0, "https://example.com/first");
    p.say("requestWillBeSentExtraInfo", json!({ "requestId": "9.1", "headers": {} }));
    p.asks_for("9.1", 5.0, "https://example.com/second");
    p.say("requestWillBeSentExtraInfo", json!({ "requestId": "9.1", "headers": { "n": "2" } }));
    p.say("responseReceived", answer("9.1", 5.1, json!({})));
    assert_eq!(p.list(), ["GET /first - 0>0 Failed page closed", "GET /second 200 0>0 Receiving"]);
    assert_eq!(header(&p.txn(1).req_headers, "n"), ["2"]);
}
