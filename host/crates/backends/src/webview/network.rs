//! What a WebView's DevTools say of its pages' network (the Network domain of the DevTools
//! protocol, as WebView 91 and 151 speak it: `testdata/`) as device protocol frames, so a page's
//! requests reach the store, the session log and `tail` the way the capture runtime's do
//! (PROTOCOL.md §7.1; ARCHITECTURE.md §5.18).
//!
//! A page asks for much that never goes over the network: `data:` images, copies in its cache,
//! what its service worker or the app itself (`shouldInterceptRequest`) answers. Those are not
//! listed. `requestWillBeSent` does not say which it will be, so a request is listed once its
//! headers have gone out (`requestWillBeSentExtraInfo`: they are the ones on the wire, cookies
//! included), it was answered from the network, it failed, or it has waited for a second.
//!
//! A redirect keeps its `requestId`: every hop is a transaction, and those of one request share a
//! `call`. The two `…ExtraInfo` events come from another process than the rest, in their own
//! time, and name only the `requestId`: the first one is the first hop's, and so on. For a
//! worker's request they come in the session of its page; and a worker's own script is asked for
//! in the page's session and answered in the worker's. So a request is known by its id alone,
//! which no other page or worker of the app has.

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use base64::Engine;
use serde_json::Value;
use tokio::time::Instant;
use traffic_police_core::Ts;
use traffic_police_core::model::TxnState;
use traffic_police_core::session::Past;
use traffic_police_proto::BodyDir;
use traffic_police_proto::frame::Frame;
use traffic_police_proto::msg::{
    self, Addr, CaptureConfig, Cert, ClientInfo, Conn, DeviceMsg, ErrorInfo, Headers, ReqBodyInfo, StackFrame,
    ThreadInfo, Tls,
};

use crate::clock::Timeline;
use crate::made::Writer;

/// A request that is still held up in the page after this long is listed as it is.
pub(super) const HELD_UP: Duration = Duration::from_secs(1);
/// How many requests are remembered: those that are over, for what still comes of them.
const REMEMBERED: usize = 2_000;
/// The size of a body that is on its way is told this often, or after so many more bytes.
const PROGRESS: (Duration, u64) = (Duration::from_millis(500), 256 * 1024);

/// A request's `requestId`.
pub(super) type Key = String;

/// What is to be asked for, of the session the event came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Ask {
    /// `Network.getResponseBody`, to end the request with [`Translator::response_body`].
    ResponseBody(Key),
    /// `Network.getRequestPostData`, for [`Translator::request_body`] and the hop with this
    /// number.
    RequestBody(Key, u64),
}

/// A page or a worker.
struct Target {
    id: i64,
    target: String,
    thread: &'static str,
}

/// Whether an `…ExtraInfo` event of a hop comes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Extra {
    Expected,
    Came,
    /// It does not: the hop never went over the network.
    Never,
}

enum State {
    /// Not listed so far: the page has asked for it, which may be all.
    Waiting(Box<msg::Req>),
    Listed,
    /// Not listed, for good.
    Left,
}

/// A request's own body.
enum Sent {
    None,
    /// The bytes that DevTools gave with it, and how many it has.
    Bytes(Vec<u8>, u64),
    /// To be asked for.
    Unknown,
    /// It was sent on, or asked for.
    Told,
}

/// One exchange with a server.
struct Hop {
    txn: u64,
    since: Instant,
    state: State,
    body: Sent,
    request_extra: Extra,
    response_extra: Extra,
    /// The response as it was on the wire, when that came first.
    wire: Option<(Option<u16>, Headers)>,
    responded: bool,
    /// The page has the answer from its cache: the server said that it is still good (304).
    not_modified: bool,
    /// What its headers say its own body has.
    length: Option<u64>,
    /// When it was sent, and answered.
    at: Ts,
}

/// How far a request is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Life {
    Open,
    /// It ended then, and its body was asked for.
    Ending(Ts),
    Over,
}

struct Request {
    call: u64,
    /// The page or worker that made it.
    target: i64,
    hops: Vec<Hop>,
    /// `…ExtraInfo` events that came before their hop.
    early: (VecDeque<Headers>, VecDeque<(Option<u16>, Headers)>),
    /// The wall clock minus the page's own, in seconds.
    wall: f64,
    cached: bool,
    /// How many bytes of the response's body came, and what was last told of that.
    bytes: u64,
    told: (Instant, u64),
    life: Life,
}

struct Socket {
    txn: u64,
    /// Its page or worker; 0 while that is not known: it was open when we came (again).
    target: i64,
    url: String,
    stack: (Vec<StackFrame>, bool),
    /// The wall clock minus the page's own, in seconds, once that is known.
    wall: Option<f64>,
    listed: bool,
}

/// What a socket is listed with that was opened when nobody listened: where it goes is not told
/// again.
const NOT_SEEN: &str = "(start not captured)";
/// A message that comes this much later than its page's clock says has slept on the way: that
/// clock stands still while the device does.
const ASLEEP: u64 = 2_000_000_000;

/// Turns the events into frames.
pub(super) struct Translator {
    pub clock: Timeline,
    /// New requests are listed.
    pub recording: bool,
    w: Writer,
    /// The WebView's version, for each transaction's `client`.
    pub version: Option<String>,
    /// By session.
    targets: HashMap<String, Target>,
    last_target: i64,
    requests: HashMap<Key, Request>,
    /// The requests in the order they came.
    order: VecDeque<Key>,
    sockets: HashMap<Key, Socket>,
    last_txn: u64,
    last_call: u64,
    /// The wall clock minus the pages' own, as the last request had it.
    wall: Option<f64>,
}

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

/// A map of headers as pairs. The values of one name are in one string, a line each; the lines
/// that HTTP/2 has instead of a request line (`:path`) are left out.
fn pairs(headers: &Value) -> Headers {
    let map = headers.as_object().into_iter().flatten().filter(|(name, _)| !name.starts_with(':'));
    map.flat_map(|(name, v)| text(v).split('\n').map(|v| (name.clone(), v.to_string()))).collect()
}

/// The headers of a response as they were on the wire: from their text, which has every one as it
/// was sent, where there is one (HTTP/1.1).
fn wire(p: &Value) -> (Option<u16>, Headers) {
    let lines: Vec<&str> = text(&p["headersText"]).split("\r\n").collect();
    let status = p["statusCode"].as_u64().or_else(|| lines[0].split(' ').nth(1)?.parse().ok());
    let headers: Headers = (lines.iter().skip(1))
        .filter_map(|l| l.split_once(':'))
        .map(|(n, v)| (n.trim().to_string(), v.trim().to_string()))
        .collect();
    let headers = if headers.is_empty() { pairs(&p["headers"]) } else { headers };
    (status.and_then(|s| u16::try_from(s).ok()), headers)
}

fn header<'a>(headers: &'a Headers, name: &str) -> Option<&'a str> {
    headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
}

fn length(headers: &Headers) -> Option<u64> {
    header(headers, "content-length")?.trim().parse().ok()
}

/// Over the network, if anywhere.
fn is_http(url: &str) -> bool {
    ["http:", "https:"].iter().any(|s| url.get(..s.len()).is_some_and(|u| u.eq_ignore_ascii_case(s)))
}

/// A script's name in a stack: the last part of its address.
fn script(url: &str) -> Option<String> {
    let path = url.split(['?', '#']).next().unwrap_or(url).trim_end_matches('/');
    let name = path.rsplit('/').next().unwrap_or(path);
    (!name.is_empty()).then(|| name.to_string())
}

/// Where in the page's scripts the request was made, innermost first: the calls, then those that
/// led there earlier (before an `await`).
fn stack(initiator: &Value, depth: usize) -> (Vec<StackFrame>, bool) {
    let mut frames = Vec::new();
    let mut part = &initiator["stack"];
    while part.is_object() {
        for f in part["callFrames"].as_array().into_iter().flatten() {
            if frames.len() == depth {
                return (frames, true);
            }
            let function = text(&f["functionName"]);
            frames.push(StackFrame {
                c: String::new(),
                m: if function.is_empty() { "(anonymous)" } else { function }.to_string(),
                f: script(text(&f["url"])),
                l: f["lineNumber"].as_i64().and_then(|l| i32::try_from(l + 1).ok()),
            });
        }
        part = &part["parent"];
    }
    if frames.is_empty() && initiator["type"] == "parser" && depth > 0 {
        let l = initiator["lineNumber"].as_f64().map(|l| l as i32 + 1);
        frames.push(StackFrame {
            c: String::new(),
            m: "(the page's HTML)".into(),
            f: script(text(&initiator["url"])),
            l,
        });
    }
    (frames, false)
}

/// The connection a response came over.
fn conn(r: &Value) -> Conn {
    let s = &r["securityDetails"];
    let secs = |v: &Value| v.as_f64().map(|s| (s * 1000.0) as i64);
    let name = |v: &Value| v.as_str().filter(|n| !n.is_empty()).map(|n| format!("CN={n}"));
    Conn {
        id: r["connectionId"].as_f64().filter(|id| *id > 0.0).map(|id| format!("webview:{id}")),
        reused: r["connectionReused"].as_bool(),
        protocol: r["protocol"].as_str().map(|p| if p.starts_with("h3") { "h3" } else { p }.to_string()),
        remote: r["remoteIPAddress"].as_str().filter(|ip| !ip.is_empty()).map(|ip| Addr {
            ip: ip.trim_matches(['[', ']']).to_string(),
            port: r["remotePort"].as_u64().and_then(|p| u16::try_from(p).ok()).unwrap_or(0),
        }),
        proxy: None,
        tls: s.is_object().then(|| Tls {
            version: s["protocol"].as_str().map(|v| v.replace("TLS ", "TLSv")),
            cipher: s["cipher"].as_str().map(str::to_string),
            peer: vec![Cert {
                subject: name(&s["subjectName"]),
                issuer: name(&s["issuer"]),
                not_before_ms: secs(&s["validFrom"]),
                not_after_ms: secs(&s["validTo"]),
                sha256: None,
                san: s["sanList"].as_array().into_iter().flatten().map(|n| text(n).to_string()).collect(),
            }],
        }),
    }
}

/// Answered by something else than the network.
fn from_a_cache(r: &Value) -> bool {
    ["fromDiskCache", "fromServiceWorker", "fromPrefetchCache"].iter().any(|k| r[*k] == true)
}

/// The sockets that were open when an earlier traffic-police left.
fn open_sockets(past: &Past) -> HashMap<Key, Socket> {
    let open = past.txns.iter().filter(|t| t.is_websocket() && t.state == TxnState::Detached);
    let open: HashMap<u64, &str> = open.map(|t| (t.key.txn, t.url.raw.as_str())).collect();
    let socket = |(key, txn): (&String, &u64)| {
        let url = open.get(txn)?.to_string();
        Some((key.clone(), Socket { txn: *txn, target: 0, url, stack: (Vec::new(), false), wall: None, listed: true }))
    };
    past.refs.iter().filter_map(socket).collect()
}

impl Translator {
    /// `past` is what an earlier traffic-police read of the same process.
    pub fn new(clock: Timeline, capture: CaptureConfig, recording: bool, past: Option<&Past>) -> Translator {
        let (last_txn, last_call) = past.map(Past::last_numbers).unwrap_or_default();
        Translator {
            clock,
            recording,
            w: Writer::new(capture, past),
            version: None,
            targets: HashMap::new(),
            last_target: 0,
            requests: HashMap::new(),
            order: VecDeque::new(),
            sockets: past.map(open_sockets).unwrap_or_default(),
            last_txn,
            last_call,
            wall: None,
        }
    }

    /// How much of the bodies a page is to keep for us (`Network.enable`): of each response twice
    /// the cap, so that one that is longer is read and cut, and in all no more than desktop
    /// Chrome keeps. A request's own body comes with it when it is small, and twice at that (as a
    /// text and as bytes); a longer one is asked for. (0 would be any size.)
    pub fn sizes(&self) -> Value {
        let cap = self.w.cap(BodyDir::Response).min(50 << 20);
        serde_json::json!({
            "maxTotalBufferSize": (4 * cap).min(100 << 20),
            "maxResourceBufferSize": 2 * cap,
            "maxPostDataSize": self.w.cap(BodyDir::Request).clamp(1, 256 << 10),
        })
    }

    /// A page or a worker whose events come from now on; false when they do already.
    pub fn attached(&mut self, session: &str, info: &Value) -> bool {
        let target = text(&info["targetId"]);
        if self.targets.values().any(|t| t.target == target) {
            return false;
        }
        self.last_target += 1;
        let thread = match text(&info["type"]) {
            "service_worker" => "WebView service worker",
            "worker" | "shared_worker" => "WebView worker",
            _ => "WebView",
        };
        self.targets.insert(session.into(), Target { id: self.last_target, target: target.into(), thread });
        true
    }

    /// The page or worker is gone, and with it all it had open.
    pub fn detached(&mut self, session: &str, out: &mut Vec<Frame>) {
        let Some(t) = self.targets.remove(session) else { return };
        let at = self.clock.now();
        let mut sockets: Vec<Socket> = self.sockets.extract_if(|_, s| s.target == t.id).map(|(_, s)| s).collect();
        sockets.sort_by_key(|s| s.txn);
        for s in sockets.iter().filter(|s| s.listed) {
            self.done(s.txn, at, out);
        }
        let mut requests: Vec<Request> = self.requests.extract_if(|_, r| r.target == t.id).map(|(_, r)| r).collect();
        requests.sort_by_key(|r| r.call);
        for r in requests {
            self.over(r, at, out);
        }
        self.order.retain(|k| self.requests.contains_key(k));
    }

    fn over(&mut self, r: Request, at: Ts, out: &mut Vec<Frame>) {
        let Some(hop) = r.hops.last().filter(|h| matches!(h.state, State::Listed)) else { return };
        match r.life {
            Life::Over => {}
            Life::Ending(ended) => self.without_body(hop.txn, ended, r.bytes, out),
            Life::Open => {
                if hop.responded {
                    self.w.body_end(hop.txn, BodyDir::Response, at, r.bytes, 0, "closed_early", true, out);
                }
                let error = ErrorInfo { class: "page closed".into(), message: None, causes: Vec::new() };
                self.fail(hop.txn, at, hop.responded, true, error, out);
            }
        }
    }

    /// The requests that ended and whose bodies had not come end without them.
    pub fn give_up_bodies(&mut self, out: &mut Vec<Frame>) {
        let mut waiting: Vec<(u64, Ts, u64)> = Vec::new();
        for r in self.requests.values_mut() {
            if let (Life::Ending(at), Some(hop)) = (r.life, r.hops.last()) {
                waiting.push((hop.txn, at, r.bytes));
                r.life = Life::Over;
            }
        }
        waiting.sort_unstable();
        for (txn, at, bytes) in waiting {
            self.without_body(txn, at, bytes, out);
        }
    }

    /// A new connection numbers its sessions anew, and nothing more comes of what was open, but
    /// for a socket: that goes on with its next message. (Until 2026-12-29 all that a page's
    /// socket brought after the device was unplugged for a moment was lost.)
    pub fn forget(&mut self) {
        self.targets.clear();
        self.requests.clear();
        self.order.clear();
        self.sockets.retain(|_, s| s.listed);
        for s in self.sockets.values_mut() {
            (s.target, s.wall) = (0, None);
        }
    }

    fn at(&self, t: f64, wall: f64) -> Ts {
        self.clock.of(((t + wall) * 1e9) as i128)
    }

    fn new_txn(&mut self) -> u64 {
        self.last_txn += 1;
        self.last_txn
    }

    /// The request's entry, a new one when there is none.
    fn entry(&mut self, key: &Key, target: i64) -> &mut Request {
        if !self.requests.contains_key(key) {
            self.last_call += 1;
            let r = Request {
                call: self.last_call,
                target,
                hops: Vec::new(),
                early: Default::default(),
                wall: self.wall.unwrap_or_default(),
                cached: false,
                bytes: 0,
                told: (Instant::now(), 0),
                life: Life::Open,
            };
            self.requests.insert(key.clone(), r);
            self.order.push_back(key.clone());
            // the oldest that is over makes room
            if self.order.len() > REMEMBERED
                && let Some(old) = self.order.pop_front()
            {
                let open = |r: &Request| !r.hops.is_empty() && r.life != Life::Over;
                if self.requests.get(&old).is_some_and(open) {
                    self.order.push_back(old);
                } else {
                    self.requests.remove(&old);
                }
            }
        }
        self.requests.get_mut(key).expect("just added")
    }

    /// Lists the hop: with the headers that went out, when they are known.
    fn list(&mut self, key: &Key, hop: usize, headers: Option<Headers>, out: &mut Vec<Frame>) {
        let Some(h) = self.requests.get_mut(key).and_then(|r| r.hops.get_mut(hop)) else { return };
        match std::mem::replace(&mut h.state, State::Listed) {
            State::Waiting(mut req) => {
                req.seq = self.w.next_seq();
                if let Some(headers) = headers {
                    req.headers = headers;
                }
                out.push(self.w.json(DeviceMsg::Req(*req)));
            }
            State::Listed => {
                if let Some(headers) = headers {
                    let (txn, ts, seq) = (h.txn, h.at, self.w.next_seq());
                    let dir = BodyDir::Request;
                    out.push(self.w.json(DeviceMsg::Headers(msg::WireHeaders {
                        seq,
                        ts,
                        txn,
                        dir,
                        status: None,
                        headers,
                    })));
                }
            }
            State::Left => h.state = State::Left,
        }
    }

    /// The hop's request has gone out: its body, which is told once.
    fn sent(&mut self, key: &Key, hop: usize, out: &mut Vec<Frame>) -> Option<Ask> {
        let h = self.requests.get_mut(key)?.hops.get_mut(hop)?;
        if !matches!(h.state, State::Listed) {
            return None;
        }
        let (txn, at, length) = (h.txn, h.at, h.length.unwrap_or(0));
        let dir = BodyDir::Request;
        match std::mem::replace(&mut h.body, Sent::Told) {
            Sent::Told => {}
            Sent::None => self.w.body(txn, dir, at, &[], 0, false, out),
            Sent::Bytes(bytes, len) => self.w.body(txn, dir, at, &bytes, len, false, out),
            Sent::Unknown if self.w.cap(dir) == 0 => {
                self.w.body_end(txn, dir, at, length, 0, "not_captured", false, out);
            }
            Sent::Unknown => return Some(Ask::RequestBody(key.clone(), txn)),
        }
        None
    }

    /// The answer to [`Ask::RequestBody`].
    pub fn request_body(&mut self, key: &Key, txn: u64, reply: &Result<Value, String>, out: &mut Vec<Frame>) {
        let hops = self.requests.get(key).map(|r| r.hops.as_slice()).unwrap_or_default();
        let Some(h) = hops.iter().find(|h| h.txn == txn) else { return };
        let (at, length) = (h.at, h.length);
        match reply {
            Ok(v) => {
                let mut bytes = decoded(&v["postData"], v["base64Encoded"] == true);
                // older WebViews give bytes that are no text as one all the same, a character
                // each: then only the characters are as many as the request said
                let chars: Option<Vec<u8>> = text(&v["postData"]).chars().map(|c| u8::try_from(c).ok()).collect();
                if v["base64Encoded"] != true
                    && let Some(chars) = chars.filter(|c| Some(c.len() as u64) == length && c.len() != bytes.len())
                {
                    bytes = chars;
                }
                self.w.body(txn, BodyDir::Request, at, &bytes, bytes.len() as u64, false, out);
            }
            Err(_) => self.w.body_end(txn, BodyDir::Request, at, length.unwrap_or(0), 0, "gone", false, out),
        }
    }

    fn done(&mut self, txn: u64, ts: Ts, out: &mut Vec<Frame>) {
        let seq = self.w.next_seq();
        out.push(self.w.json(DeviceMsg::Done(msg::Done { seq, ts, txn, trailers: Vec::new(), grpc: None })));
    }

    fn fail(&mut self, txn: u64, ts: Ts, responded: bool, canceled: bool, error: ErrorInfo, out: &mut Vec<Frame>) {
        let seq = self.w.next_seq();
        out.push(self.w.json(DeviceMsg::Fail(msg::Fail {
            seq,
            ts,
            txn,
            phase: Some(if responded { "response_body" } else { "request" }.into()),
            canceled,
            simulated: false,
            error,
            conn: None,
            trailers: Vec::new(),
            grpc: None,
        })));
    }

    fn without_body(&mut self, txn: u64, at: Ts, bytes: u64, out: &mut Vec<Frame>) {
        let state = if bytes == 0 { "none" } else { "gone" };
        self.w.body_end(txn, BodyDir::Response, at, bytes, 0, state, true, out);
        self.done(txn, at, out);
    }

    /// An event of a page's or worker's session; what is to be asked for then.
    pub fn event(&mut self, session: &str, method: &str, p: &Value, out: &mut Vec<Frame>) -> Option<Ask> {
        let target = self.targets.get(session)?.id;
        let key = p["requestId"].as_str()?.to_string();
        let t = p["timestamp"].as_f64();
        match method {
            "Network.requestWillBeSent" => self.will_be_sent(&key, target, p, out),
            // (a WebSocket's handshake says it all itself)
            "Network.requestWillBeSentExtraInfo" | "Network.responseReceivedExtraInfo"
                if self.sockets.contains_key(&key) =>
            {
                None
            }
            "Network.requestWillBeSentExtraInfo" => self.went_out(&key, target, pairs(&p["headers"]), out),
            "Network.responseReceivedExtraInfo" => self.answered(&key, target, wire(p), out),
            "Network.requestServedFromCache" => {
                self.entry(&key, target).cached = true;
                None
            }
            "Network.responseReceived" => self.received(&key, target, p, out),
            "Network.dataReceived" => {
                let r = self.requests.get_mut(&key)?;
                r.bytes += p["dataLength"].as_u64().unwrap_or(0);
                let open = |h: &&Hop| matches!(h.state, State::Listed) && h.responded && !h.not_modified;
                let hop = r.hops.last().filter(open)?;
                if r.told.0.elapsed() >= PROGRESS.0 || r.bytes - r.told.1 >= PROGRESS.1 {
                    r.told = (Instant::now(), r.bytes);
                    let (txn, bytes, wall) = (hop.txn, r.bytes, r.wall);
                    let (seq, ts) = (self.w.next_seq(), self.at(t?, wall));
                    let dir = BodyDir::Response;
                    out.push(self.w.json(DeviceMsg::Prog(msg::Prog { seq, ts, txn, dir, bytes })));
                }
                None
            }
            "Network.loadingFinished" => self.finished(&key, t?, out),
            "Network.loadingFailed" => self.failed(&key, t?, p, out),
            m if m.starts_with("Network.webSocket") => {
                self.socket(&key, target, m, p, out);
                None
            }
            _ => None,
        }
    }

    fn will_be_sent(&mut self, key: &Key, target: i64, p: &Value, out: &mut Vec<Frame>) -> Option<Ask> {
        let t = p["timestamp"].as_f64()?;
        let wall = p["wallTime"].as_f64().map(|w| w - t).or(self.wall)?;
        self.wall = Some(wall);
        let at = self.at(t, wall);
        let mut ask = None;
        if p["redirectResponse"].is_object() {
            ask = self.redirected(key, p, at, out);
        } else if self.requests.get(key).is_some_and(|r| !r.hops.is_empty()) {
            // another one: the pages' process was started anew, and got the same number
            let r = self.requests.remove(key).expect("just seen");
            self.order.retain(|k| k != key);
            self.over(r, at, out);
        }
        let request = &p["request"];
        let url = text(&request["url"]);
        let headers = pairs(&request["headers"]);
        let entries = request["postDataEntries"].as_array().map(Vec::as_slice).unwrap_or_default();
        let has_body = request["hasPostData"] == true || !entries.is_empty();
        let body = match entries.iter().map(|e| e["bytes"].as_str()).collect::<Option<Vec<_>>>() {
            _ if !has_body => Sent::None,
            Some(parts) if !parts.is_empty() => {
                let bytes: Vec<u8> = parts.iter().flat_map(|b| decode64(b)).collect();
                let len = bytes.len() as u64;
                Sent::Bytes(bytes, len)
            }
            _ => Sent::Unknown,
        };
        let info = has_body.then(|| ReqBodyInfo {
            length: match &body {
                Sent::Bytes(_, len) => *len as i64,
                _ => length(&headers).map_or(-1, |l| l as i64),
            },
            content_type: header(&headers, "content-type").map(str::to_string),
            one_shot: false,
            duplex: false,
        });
        let (stack, stack_truncated) = stack(&p["initiator"], self.w.capture.stack_depth as usize);
        let over_the_network = is_http(url);
        let leave = !self.recording || !over_the_network;
        let length = length(&headers);
        let (txn, client, thread) = (self.new_txn(), self.client(), self.thread(target));
        let r = self.entry(key, target);
        (r.target, r.wall, r.bytes) = (target, wall, 0);
        let req = msg::Req {
            seq: 0,
            ts: at,
            txn,
            call: Some(r.call),
            hop: r.hops.len() as u32,
            method: text(&request["method"]).to_string(),
            url: url.to_string(),
            headers,
            client,
            thread,
            stack,
            stack_truncated,
            body: info,
            marks: vec![("call_start".into(), at)],
            conn: None,
            reference: None,
        };
        let expected = if over_the_network { Extra::Expected } else { Extra::Never };
        r.hops.push(Hop {
            txn,
            since: Instant::now(),
            state: if leave { State::Left } else { State::Waiting(Box::new(req)) },
            body,
            request_extra: expected,
            response_extra: expected,
            wire: None,
            responded: false,
            not_modified: false,
            length,
            at,
        });
        // what came before it
        if over_the_network {
            let early = (r.early.0.pop_front(), r.early.1.pop_front());
            if let Some(headers) = early.0 {
                ask = self.went_out(key, target, headers, out).or(ask);
            }
            if let Some(wire) = early.1 {
                ask = self.answered(key, target, wire, out).or(ask);
            }
        }
        ask
    }

    fn client(&self) -> Option<ClientInfo> {
        Some(ClientInfo { kind: "webview".into(), version: self.version.clone() })
    }

    fn thread(&self, id: i64) -> Option<ThreadInfo> {
        let name = self.targets.values().find(|t| t.id == id)?.thread.to_string();
        Some(ThreadInfo { name, id, tid: None, origin: Some("page".into()) })
    }

    /// The next hop's headers have gone out: these.
    fn went_out(&mut self, key: &Key, target: i64, headers: Headers, out: &mut Vec<Frame>) -> Option<Ask> {
        let r = self.entry(key, target);
        let Some(i) = r.hops.iter().position(|h| h.request_extra == Extra::Expected) else {
            r.early.0.push_back(headers);
            return None;
        };
        r.hops[i].request_extra = Extra::Came;
        r.hops[i].length = length(&headers).or(r.hops[i].length);
        self.list(key, i, Some(headers), out);
        self.sent(key, i, out)
    }

    /// The next hop was answered, with this status and these headers.
    fn answered(&mut self, key: &Key, target: i64, wire: (Option<u16>, Headers), out: &mut Vec<Frame>) -> Option<Ask> {
        let r = self.entry(key, target);
        let Some(i) = r.hops.iter().position(|h| h.response_extra == Extra::Expected) else {
            r.early.1.push_back(wire);
            return None;
        };
        let h = &mut r.hops[i];
        h.response_extra = Extra::Came;
        if !h.responded {
            // it went over the network, whatever comes next
            h.wire = Some(wire);
            if matches!(h.state, State::Waiting(_)) {
                self.list(key, i, None, out);
            }
            return self.sent(key, i, out);
        }
        if matches!(h.state, State::Listed) {
            let (txn, ts, (status, headers)) = (h.txn, h.at, wire);
            let seq = self.w.next_seq();
            let dir = BodyDir::Response;
            out.push(self.w.json(DeviceMsg::Headers(msg::WireHeaders { seq, ts, txn, dir, status, headers })));
        }
        None
    }

    /// The last hop was answered: it is listed if the network did.
    fn settle(&mut self, key: &Key, r: &Value, extra: Option<bool>, out: &mut Vec<Frame>) -> Option<Ask> {
        let e = self.requests.get_mut(key)?;
        let i = e.hops.len().checked_sub(1)?;
        let cached = e.cached || from_a_cache(r);
        let h = &mut e.hops[i];
        let came = h.request_extra == Extra::Came || h.response_extra == Extra::Came;
        if extra == Some(false) || (cached && !came) {
            for x in [&mut h.request_extra, &mut h.response_extra] {
                if *x == Extra::Expected {
                    *x = Extra::Never;
                }
            }
        }
        if matches!(h.state, State::Waiting(_)) {
            let network = !text(&r["remoteIPAddress"]).is_empty() || extra == Some(true);
            if !came && (cached || !network) {
                h.state = State::Left;
                return None;
            }
            self.list(key, i, None, out);
        }
        self.sent(key, i, out)
    }

    /// The marks of the hop's timing, and its response.
    fn respond(&mut self, key: &Key, r: &Value, t: f64, out: &mut Vec<Frame>) {
        let Some(e) = self.requests.get_mut(key) else { return };
        let wall = e.wall;
        let Some(h) = e.hops.last_mut().filter(|h| matches!(h.state, State::Listed) && !h.responded) else { return };
        h.responded = true;
        let (txn, wire) = (h.txn, h.wire.take());
        // milliseconds after `requestTime`, -1 for what there was not
        let timing = &r["timing"];
        let mark = |name: &str| {
            let after = timing[name].as_f64().filter(|ms| *ms >= 0.0)?;
            Some(timing["requestTime"].as_f64()? + after / 1000.0)
        };
        let acquired = mark("connectEnd").is_none().then(|| mark("sendStart")).flatten();
        for (name, t) in [
            ("dns_start", mark("dnsStart")),
            ("dns_end", mark("dnsEnd")),
            ("connect_start", mark("connectStart")),
            ("tls_start", mark("sslStart")),
            ("tls_end", mark("sslEnd")),
            ("connect_end", mark("connectEnd")),
            ("conn_acquired", acquired),
            ("req_headers_start", mark("sendStart")),
            ("req_headers_end", mark("sendEnd")),
            ("resp_headers_start", mark("receiveHeadersStart")),
        ] {
            if let Some(t) = t {
                let at = self.at(t, wall);
                self.w.mark(txn, at, name, out);
            }
        }
        let at = self.at(mark("receiveHeadersEnd").unwrap_or(t), wall);
        let (status, headers) = match wire {
            Some((status, headers)) => (status, headers),
            None => (None, pairs(&r["headers"])),
        };
        let status = status.or_else(|| r["status"].as_u64().and_then(|s| u16::try_from(s).ok())).unwrap_or(0);
        let conn = conn(r);
        let seq = self.w.next_seq();
        out.push(self.w.json(DeviceMsg::Resp(msg::Resp {
            seq,
            ts: at,
            txn,
            status,
            message: text(&r["statusText"]).to_string(),
            protocol: conn.protocol.clone(),
            headers,
            conn: Some(conn),
        })));
        self.w.mark(txn, at, "resp_headers_end", out);
        if let Some(h) = self.requests.get_mut(key).and_then(|e| e.hops.last_mut()) {
            (h.at, h.not_modified) = (at, status == 304);
        }
    }

    /// The next hop is on its way: the last one was a redirect.
    fn redirected(&mut self, key: &Key, p: &Value, at: Ts, out: &mut Vec<Frame>) -> Option<Ask> {
        let r = &p["redirectResponse"];
        // (a page's `http:` address that is to be `https:` is made so in the browser, as a 307)
        let ask = self.settle(key, r, p["redirectHasExtraInfo"].as_bool(), out);
        self.respond(key, r, p["timestamp"].as_f64()?, out);
        let h = self.requests.get(key)?.hops.last()?;
        if matches!(h.state, State::Listed) {
            let txn = h.txn;
            // (nobody reads what a redirect says besides)
            let empty = length(&pairs(&r["headers"])).unwrap_or(0) == 0;
            let state = if empty { "none" } else { "closed_early" };
            self.w.body_end(txn, BodyDir::Response, at, 0, 0, state, false, out);
            self.done(txn, at, out);
        }
        ask
    }

    fn received(&mut self, key: &Key, target: i64, p: &Value, out: &mut Vec<Frame>) -> Option<Ask> {
        let (r, t) = (&p["response"], p["timestamp"].as_f64()?);
        if self.requests.get(key).is_none_or(|e| e.hops.is_empty()) {
            self.came_before_us(key, target, p)?;
        }
        let ask = self.settle(key, r, p["hasExtraInfo"].as_bool(), out);
        self.respond(key, r, t, out);
        ask
    }

    /// A response to a request made before we were there. What the page loads by itself is a GET;
    /// of what a script asked for the method is not known, and it is left out.
    fn came_before_us(&mut self, key: &Key, target: i64, p: &Value) -> Option<()> {
        const LOADED: [&str; 7] = ["Document", "Stylesheet", "Script", "Image", "Font", "Media", "Manifest"];
        let r = &p["response"];
        let url = text(&r["url"]);
        if !self.recording || !is_http(url) || !LOADED.contains(&text(&p["type"])) {
            return None;
        }
        let timing = &r["timing"];
        let began = timing["requestTime"].as_f64().or(p["timestamp"].as_f64())?;
        let answered = began + timing["receiveHeadersEnd"].as_f64().unwrap_or(0.0) / 1000.0;
        let wall = self.wall.or_else(|| Some(r["responseTime"].as_f64()? / 1000.0 - answered))?;
        let at = self.at(began, wall);
        let (txn, client, thread) = (self.new_txn(), self.client(), self.thread(target));
        let e = self.entry(key, target);
        e.wall = wall;
        let (request, wire) = (e.early.0.pop_front(), e.early.1.pop_front());
        let req = msg::Req {
            seq: 0,
            ts: at,
            txn,
            call: Some(e.call),
            hop: 0,
            method: "GET".into(),
            url: url.to_string(),
            headers: request.unwrap_or_else(|| pairs(&r["requestHeaders"])),
            client,
            thread,
            stack: Vec::new(),
            stack_truncated: false,
            body: None,
            marks: vec![("call_start".into(), at)],
            conn: None,
            reference: None,
        };
        e.hops.push(Hop {
            txn,
            since: Instant::now(),
            state: State::Waiting(Box::new(req)),
            body: Sent::None,
            request_extra: Extra::Never,
            response_extra: Extra::Never,
            wire,
            responded: false,
            not_modified: false,
            length: None,
            at,
        });
        Some(())
    }

    fn finished(&mut self, key: &Key, t: f64, out: &mut Vec<Frame>) -> Option<Ask> {
        let r = self.requests.get_mut(key)?;
        let at = (t, r.wall);
        let hop = r.hops.last()?;
        if !matches!(hop.state, State::Listed) || r.life != Life::Open {
            r.life = Life::Over;
            return None;
        }
        let (txn, answered, not_modified) = (hop.txn, hop.at, hop.not_modified);
        let bytes = if not_modified { 0 } else { r.bytes };
        let at = self.at(at.0, at.1).max(answered);
        self.w.mark(txn, at, "resp_body_end", out);
        let capture = self.w.cap(BodyDir::Response) > 0 && !not_modified;
        self.requests.get_mut(key)?.life = if capture { Life::Ending(at) } else { Life::Over };
        if capture {
            return Some(Ask::ResponseBody(key.clone()));
        }
        self.w.body(txn, BodyDir::Response, at, &[], bytes, true, out);
        self.done(txn, at, out);
        None
    }

    /// The answer to [`Ask::ResponseBody`]: the request is over.
    pub fn response_body(&mut self, key: &Key, reply: &Result<Value, String>, out: &mut Vec<Frame>) {
        let Some(r) = self.requests.get_mut(key) else { return };
        let (Some(hop), Life::Ending(at)) = (r.hops.last(), r.life) else { return };
        r.life = Life::Over;
        let (txn, came) = (hop.txn, r.bytes);
        match reply {
            Ok(v) => {
                let base64 = v["base64Encoded"] == true;
                let bytes = decoded(&v["body"], base64);
                // a text is decoded from what the page got, and may have another length
                let len = bytes.len() as u64;
                self.w.body(txn, BodyDir::Response, at, &bytes, if base64 { len.max(came) } else { len }, true, out);
                self.done(txn, at, out);
            }
            Err(_) => self.without_body(txn, at, came, out),
        }
    }

    fn failed(&mut self, key: &Key, t: f64, p: &Value, out: &mut Vec<Frame>) -> Option<Ask> {
        let e = self.requests.get_mut(key)?;
        let (i, wall) = (e.hops.len().checked_sub(1)?, e.wall);
        let before = std::mem::replace(&mut e.life, Life::Over);
        if before != Life::Open || matches!(e.hops[i].state, State::Left) {
            return None;
        }
        let bytes = e.bytes;
        let at = self.at(t, wall);
        self.list(key, i, None, out);
        let ask = self.sent(key, i, out);
        // answered, but the page may not read it (CORS): what the answer was
        if self.requests.get(key)?.hops[i].wire.as_ref().is_some_and(|(status, _)| status.is_some()) {
            self.respond(key, &Value::Null, t, out);
        }
        let h = &self.requests.get(key)?.hops[i];
        let (txn, responded) = (h.txn, h.responded);
        let canceled = p["canceled"] == true;
        if responded {
            let state = if canceled { "closed_early" } else { "error" };
            self.w.body_end(txn, BodyDir::Response, at, bytes, 0, state, true, out);
        }
        let why = [
            p["blockedReason"].as_str().map(|r| format!("blocked: {r}")),
            p["corsErrorStatus"]["corsError"].as_str().map(|r| format!("CORS: {r}")),
        ];
        let class = Some(text(&p["errorText"])).filter(|c| !c.is_empty()).unwrap_or("net::ERR_FAILED").to_string();
        let error = ErrorInfo { class, message: why.into_iter().flatten().next(), causes: Vec::new() };
        self.fail(txn, at, responded, canceled, error, out);
        ask
    }

    /// Lists what the page has held up for a while; true while there is more that waits.
    pub fn tick(&mut self, out: &mut Vec<Frame>) -> bool {
        let (mut late, mut waits) = (Vec::new(), false);
        for (key, r) in &self.requests {
            let Some(h) = r.hops.last().filter(|h| matches!(h.state, State::Waiting(_)) && !r.cached) else { continue };
            if h.since.elapsed() >= HELD_UP {
                late.push((h.txn, key.clone(), r.hops.len() - 1));
            } else {
                waits = true;
            }
        }
        late.sort_unstable();
        for (_, key, hop) in late {
            self.list(&key, hop, None, out);
        }
        waits
    }

    /// Lists a socket. The next traffic-police goes on with it by its key.
    fn list_socket(&mut self, key: &Key, ts: Ts, headers: Headers, out: &mut Vec<Frame>) {
        let Some(s) = self.sockets.get_mut(key) else { return };
        let (txn, target, url) = (s.txn, s.target, s.url.clone());
        let (stack, stack_truncated) = std::mem::take(&mut s.stack);
        self.last_call += 1;
        let req = msg::Req {
            seq: self.w.next_seq(),
            ts,
            txn,
            call: Some(self.last_call),
            hop: 0,
            method: "GET".into(),
            url,
            headers,
            client: self.client(),
            thread: self.thread(target),
            stack,
            stack_truncated,
            body: None,
            marks: vec![("call_start".into(), ts)],
            conn: None,
            reference: Some(key.clone()),
        };
        out.push(self.w.json(DeviceMsg::Req(req)));
    }

    fn socket(&mut self, key: &Key, target: i64, method: &str, p: &Value, out: &mut Vec<Frame>) {
        if method == "Network.webSocketCreated" {
            let stack = stack(&p["initiator"], self.w.capture.stack_depth as usize);
            let (txn, url) = (self.new_txn(), text(&p["url"]).to_string());
            let wall = self.wall;
            self.sockets.insert(key.clone(), Socket { txn, target, url, stack, wall, listed: false });
            return;
        }
        let Some(t) = p["timestamp"].as_f64() else { return };
        // it says something now, so its page's clock shows `t` now
        let by_now = self.clock.sample().wall_ms as f64 / 1000.0 - t;
        if !self.sockets.contains_key(key) {
            // one that was opened when nobody listened: its messages come all the same
            let says = method.starts_with("Network.webSocketFrame") && opcode(p).is_some();
            if !says || !self.recording {
                return;
            }
            let (txn, url, wall) = (self.new_txn(), NOT_SEEN.to_string(), Some(by_now));
            let stack = (Vec::new(), false);
            self.sockets.insert(key.clone(), Socket { txn, target, url, stack, wall, listed: true });
            let ts = self.at(t, by_now);
            self.list_socket(key, ts, Headers::new(), out);
            self.w.body(txn, BodyDir::Request, ts, &[], 0, false, out);
            // (it has messages, so this is what its server had said)
            let seq = self.w.next_seq();
            let (status, protocol) = (101, Some("http/1.1".into()));
            let (message, headers) = ("Switching Protocols".into(), Headers::new());
            out.push(self.w.json(DeviceMsg::Resp(msg::Resp {
                seq,
                ts,
                txn,
                status,
                message,
                protocol,
                headers,
                conn: None,
            })));
        }
        let Some(s) = self.sockets.get_mut(key) else { return };
        let txn = s.txn;
        s.target = target;
        if method == "Network.webSocketWillSendHandshakeRequest" {
            if !self.recording || s.listed {
                return;
            }
            s.listed = true;
            let wall = p["wallTime"].as_f64().map(|w| w - t).or(s.wall).unwrap_or(by_now);
            (s.wall, self.wall) = (Some(wall), Some(wall));
            let ts = self.at(t, wall);
            self.list_socket(key, ts, pairs(&p["request"]["headers"]), out);
            self.w.body(txn, BodyDir::Request, ts, &[], 0, false, out);
            return;
        }
        if !s.listed {
            return;
        }
        let mut wall = *s.wall.get_or_insert(by_now);
        if self.clock.of(((t + wall) * 1e9) as i128).saturating_add(ASLEEP) < self.clock.now() {
            (wall, s.wall) = (by_now, Some(by_now));
        }
        let ts = self.at(t, wall);
        match method {
            "Network.webSocketHandshakeResponseReceived" => {
                let r = &p["response"];
                let sent = pairs(&r["requestHeaders"]);
                if !sent.is_empty() {
                    let (seq, dir) = (self.w.next_seq(), BodyDir::Request);
                    let m = msg::WireHeaders { seq, ts, txn, dir, status: None, headers: sent };
                    out.push(self.w.json(DeviceMsg::Headers(m)));
                }
                let (_, headers) = wire(r);
                let seq = self.w.next_seq();
                out.push(self.w.json(DeviceMsg::Resp(msg::Resp {
                    seq,
                    ts,
                    txn,
                    status: r["status"].as_u64().and_then(|s| u16::try_from(s).ok()).unwrap_or(0),
                    message: text(&r["statusText"]).to_string(),
                    protocol: Some("http/1.1".into()),
                    headers,
                    conn: None,
                })));
            }
            "Network.webSocketFrameSent" | "Network.webSocketFrameReceived" => {
                let Some(binary) = opcode(p).map(|o| o == 2) else { return };
                let data = text(&p["response"]["payloadData"]);
                let bytes = if binary { decode64(data) } else { data.as_bytes().to_vec() };
                let cap = usize::try_from(self.w.capture.body_cap).unwrap_or(usize::MAX);
                let mut keep = bytes.len().min(cap);
                while !binary && !data.is_char_boundary(keep) {
                    keep -= 1;
                }
                let kept = &bytes[..keep];
                let m = msg::Ws {
                    seq: self.w.next_seq(),
                    ts,
                    txn,
                    dir: if method.ends_with("Sent") { "out" } else { "in" }.into(),
                    op: if binary { "binary" } else { "text" }.into(),
                    size: bytes.len() as u64,
                    text: (!binary).then(|| data[..keep].to_string()),
                    base64: binary.then(|| base64::engine::general_purpose::STANDARD.encode(kept)),
                    truncated: keep < bytes.len(),
                    code: None,
                    reason: None,
                };
                out.push(self.w.json(DeviceMsg::Ws(m)));
            }
            "Network.webSocketFrameError" => {
                self.sockets.remove(key);
                let message = Some(text(&p["errorMessage"]).to_string()).filter(|m| !m.is_empty());
                let error = ErrorInfo { class: "WebSocket error".into(), message, causes: Vec::new() };
                self.fail(txn, ts, true, false, error, out);
            }
            "Network.webSocketClosed" => {
                self.sockets.remove(key);
                self.done(txn, ts, out);
            }
            _ => {}
        }
    }
}

/// What kind of message a WebSocket's frame has: a text (1) or bytes (2).
fn opcode(p: &Value) -> Option<i64> {
    p["response"]["opcode"].as_f64().map(|o| o as i64).filter(|o| matches!(o, 1 | 2))
}

fn decode64(s: &str) -> Vec<u8> {
    base64::engine::general_purpose::STANDARD.decode(s).unwrap_or_default()
}

/// A body as DevTools gives it: a text, or its bytes in base64.
fn decoded(body: &Value, base64: bool) -> Vec<u8> {
    if base64 { decode64(text(body)) } else { text(body).as_bytes().to_vec() }
}
