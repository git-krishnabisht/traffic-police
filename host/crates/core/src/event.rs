//! Normalized events: what every backend produces and the store applies (ARCHITECTURE.md §5.3).

use bytes::Bytes;
use traffic_police_proto::msg::{self, Change, Conn, DeliveredResponse, ErrorInfo, RuleRef};
use traffic_police_proto::{BodyDir, Headers};

use crate::fmt::Ts;
use crate::model::{SourceId, SourceInfo, TxnKey};

#[derive(Debug, Clone, PartialEq)]
pub enum SessionEvent {
    /// A process segment starts.
    SourceUp(Box<SourceInfo>),
    /// A process segment ended (detach, crash, unplug, replaced, protocol error).
    SourceDown {
        source: SourceId,
        at: Ts,
        reason: String,
    },
    /// Fresh wall-clock pair for a source (from `pong`).
    Clock {
        source: SourceId,
        ts: Ts,
        wall_ms: i64,
    },
    Request(Box<RequestStarted>),
    Response(Box<ResponseStarted>),
    /// A WebSocket message on a transaction's socket (PROTOCOL.md §7.1 `ws`).
    WsMessage {
        key: TxnKey,
        at: Ts,
        /// Sent by the app (else received).
        out: bool,
        /// `text`, `binary` or `close`.
        op: String,
        /// The payload's whole size.
        size: u64,
        /// The payload as captured (at most the capture cap).
        data: Bytes,
        truncated: bool,
        /// A close's status code and reason.
        code: Option<u16>,
        reason: Option<String>,
    },
    Body {
        key: TxnKey,
        dir: BodyDir,
        at: Ts,
        offset: u64,
        bytes: Bytes,
    },
    BodyProgress {
        key: TxnKey,
        dir: BodyDir,
        at: Ts,
        total: u64,
    },
    BodyEnd {
        key: TxnKey,
        dir: BodyDir,
        at: Ts,
        total: u64,
        captured: u64,
        state: String,
        /// The bytes are already Content-Encoding-decoded (PROTOCOL.md §7.1 `body_end`).
        decoded: bool,
    },
    Mark {
        key: TxnKey,
        at: Ts,
        name: String,
    },
    /// The headers as they went over the wire, known only after the request or the response was
    /// there: they replace those (PROTOCOL.md §7.1 `headers`).
    Headers {
        key: TxnKey,
        dir: BodyDir,
        at: Ts,
        status: Option<u16>,
        headers: Headers,
    },
    /// Trailers and a gRPC status, just before the transaction completes or fails.
    Trailers {
        key: TxnKey,
        at: Ts,
        trailers: Headers,
        grpc: Option<crate::model::Grpc>,
    },
    Completed {
        key: TxnKey,
        at: Ts,
    },
    Failed(Box<Failed>),
    RuleApplied(Box<RuleApplied>),
    Traffic {
        source: SourceId,
        at: Ts,
        since: Option<Ts>,
        rx: u64,
        tx: u64,
    },
    /// Bytes of traffic-police itself that the app's samples ([`SessionEvent::Traffic`]) have too,
    /// in so many messages.
    OwnTraffic {
        source: SourceId,
        at: Ts,
        since: Ts,
        rx: u64,
        tx: u64,
        messages: u64,
    },
    Dropped {
        source: SourceId,
        at: Ts,
        events: u64,
        bytes: u64,
        txns: Vec<u64>,
    },
    Diagnostic {
        source: SourceId,
        at: Ts,
        level: String,
        code: String,
        message: String,
    },
    /// The app's answer to a rule set: how many rules are active, and each rule's error.
    RulesAck {
        source: SourceId,
        ack: msg::RulesAck,
    },
    /// Lines of the device's log (Logdawg), in the order the device wrote them.
    Logs(Vec<crate::logdawg::LogLine>),
    /// What the log's reader learned: the app's uid, process names, what it is doing.
    LogInfo(Box<crate::logdawg::LogInfo>),
    /// Host-side markers (pause, resume, notes).
    Marker {
        source: Option<SourceId>,
        at: Ts,
        kind: MarkerKind,
        label: String,
    },
}

impl SessionEvent {
    /// The request the event is about, if any.
    pub fn txn_key(&self) -> Option<TxnKey> {
        match self {
            SessionEvent::Request(r) => Some(r.key),
            SessionEvent::Response(r) => Some(r.key),
            SessionEvent::Failed(f) => Some(f.key),
            SessionEvent::RuleApplied(r) => Some(r.key),
            SessionEvent::WsMessage { key, .. }
            | SessionEvent::Body { key, .. }
            | SessionEvent::BodyProgress { key, .. }
            | SessionEvent::BodyEnd { key, .. }
            | SessionEvent::Mark { key, .. }
            | SessionEvent::Headers { key, .. }
            | SessionEvent::Trailers { key, .. }
            | SessionEvent::Completed { key, .. } => Some(*key),
            _ => None,
        }
    }

    /// Moves every device time in it by `by` ([`moved`]).
    pub fn move_by(&mut self, by: i64) {
        let m = |t: &mut Ts| *t = moved(*t, by);
        match self {
            SessionEvent::SourceUp(s) => s.move_by(by),
            SessionEvent::Request(r) => {
                m(&mut r.at);
                r.marks.iter_mut().for_each(|(_, t)| m(t));
            }
            SessionEvent::Response(r) => m(&mut r.at),
            SessionEvent::Failed(f) => m(&mut f.at),
            SessionEvent::RuleApplied(r) => m(&mut r.at),
            SessionEvent::Traffic { at, since, .. } => {
                m(at);
                since.iter_mut().for_each(m);
            }
            SessionEvent::OwnTraffic { at, since, .. } => {
                m(at);
                m(since);
            }
            SessionEvent::Logs(lines) => lines.iter_mut().for_each(|l| m(&mut l.ts)),
            SessionEvent::Clock { ts: at, .. }
            | SessionEvent::SourceDown { at, .. }
            | SessionEvent::WsMessage { at, .. }
            | SessionEvent::Body { at, .. }
            | SessionEvent::BodyProgress { at, .. }
            | SessionEvent::BodyEnd { at, .. }
            | SessionEvent::Mark { at, .. }
            | SessionEvent::Headers { at, .. }
            | SessionEvent::Trailers { at, .. }
            | SessionEvent::Completed { at, .. }
            | SessionEvent::Dropped { at, .. }
            | SessionEvent::Diagnostic { at, .. }
            | SessionEvent::Marker { at, .. } => m(at),
            SessionEvent::RulesAck { .. } | SessionEvent::LogInfo(_) => {}
        }
    }
}

/// A device time on its session's line, which goes on when the device is started again: its boot
/// clock then begins again, and `by` is what the times it gives are moved by (ARCHITECTURE.md
/// §5.5).
pub fn moved(ts: Ts, by: i64) -> Ts {
    ts.saturating_add_signed(by).min(msg::MAX_DEVICE_TS)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkerKind {
    Attach,
    Detach,
    Reattach,
    Pause,
    Resume,
    Note,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RequestStarted {
    pub key: TxnKey,
    pub at: Ts,
    pub call: Option<u64>,
    pub hop: u32,
    pub method: String,
    pub url: String,
    pub headers: Headers,
    pub client: Option<msg::ClientInfo>,
    pub thread: Option<msg::ThreadInfo>,
    pub stack: Vec<msg::StackFrame>,
    pub stack_truncated: bool,
    pub body: Option<msg::ReqBodyInfo>,
    pub marks: Vec<(String, Ts)>,
    pub conn: Option<Conn>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResponseStarted {
    pub key: TxnKey,
    pub at: Ts,
    pub status: u16,
    pub message: String,
    pub protocol: Option<String>,
    pub headers: Headers,
    pub conn: Option<Conn>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Failed {
    pub key: TxnKey,
    pub at: Ts,
    pub phase: Option<String>,
    pub canceled: bool,
    pub simulated: bool,
    pub error: ErrorInfo,
    pub conn: Option<Conn>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RuleApplied {
    pub key: TxnKey,
    pub at: Ts,
    pub rules: Vec<RuleRef>,
    pub changes: Vec<Change>,
    pub delivered: Option<DeliveredResponse>,
}
