//! The session store: the single owner of captured state (ARCHITECTURE.md §5.6).
//!
//! Backends never touch it; the UI task (or a headless command) applies [`SessionEvent`]s in
//! order. Transactions are `Arc`s updated copy-on-write, so a frozen view can keep an old
//! snapshot cheaply.

pub mod body;
pub mod spill;
pub mod traffic;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use bytes::Bytes;
use traffic_police_proto::msg::DeliveredResponse;

use crate::event::{MarkerKind, SessionEvent};
use crate::fmt::Ts;
use crate::model::{
    BodyDir, BodyMeta, BodyState, ClientInfo, Failure, ResponseInfo, RuleHit, SourceId, SourceInfo, ThreadInfo,
    Transaction, TxnIdx, TxnKey, TxnState, Url, WsMessage,
};

pub use body::{BodyPieces, BodyStore, DEFAULT_MEMORY_BUDGET, set_default_budget};
pub use traffic::{Buckets, GraphSource, TrafficSeries};

/// Hands out source ids; clone it into every backend.
#[derive(Debug, Clone, Default)]
pub struct SourceIds(Arc<AtomicU32>);

impl SourceIds {
    pub fn next(&self) -> SourceId {
        self.0.fetch_add(1, Ordering::Relaxed)
    }

    /// `id` is taken (a session that goes on has its sources already): the next ones come after it.
    pub fn past(&self, id: SourceId) {
        self.0.fetch_max(id.saturating_add(1), Ordering::Relaxed);
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Marker {
    pub at: Ts,
    pub source: Option<SourceId>,
    pub kind: MarkerKind,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub at: Ts,
    pub source: SourceId,
    pub level: String,
    pub code: String,
    pub message: String,
}

impl Diagnostic {
    /// It says why requests of the app are not listed (PROTOCOL.md §7.1, `diag`).
    pub fn hides_requests(&self) -> bool {
        const CODES: [&str; 6] = [
            "okhttp_unsupported_version",
            "hook_failed",
            "webview_not_debuggable",
            "webview_too_old",
            "flutter_not_read",
            "flutter_logging_off",
        ];
        CODES.contains(&self.code.as_str())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stats {
    pub requests: u64,
    pub failed: u64,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub dropped_events: u64,
    pub rule_modified: u64,
}

/// One lane of the Thread View.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lane {
    pub thread: ThreadInfo,
    pub txns: Vec<TxnIdx>,
}

#[derive(Debug, Clone, Default)]
pub struct SessionStore {
    ids: SourceIds,
    origin: Option<Ts>,
    latest: Ts,
    sources: BTreeMap<SourceId, SourceInfo>,
    txns: Vec<Arc<Transaction>>,
    index: HashMap<TxnKey, TxnIdx>,
    bodies: BodyStore,
    traffic: TrafficSeries,
    lanes: Vec<Lane>,
    lane_index: HashMap<(SourceId, i64, String), u32>,
    markers: Vec<Marker>,
    diagnostics: Vec<Diagnostic>,
    /// The latest `rules_ack` of each source.
    rules_acks: HashMap<SourceId, traffic_police_proto::msg::RulesAck>,
    stats: Stats,
    generation: u64,
    /// The device's log (Logdawg): its own change count, so log lines do not make the request
    /// list look again.
    logs: crate::logdawg::LogStore,
    /// What the slot of a request let go holds ([`SessionStore::forget`]), one for all of them.
    gone: Option<Arc<Transaction>>,
    pins: BTreeSet<TxnIdx>,
}

/// Approximate size of a header block on the wire (for the captured-traffic series).
fn header_bytes(headers: &[(String, String)]) -> u64 {
    headers.iter().map(|(n, v)| (n.len() + v.len() + 4) as u64).sum::<u64>() + 2
}

impl SessionStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// An empty store that keeps handing out ids from `ids` (so a cleared session never reuses
    /// the id of a source that is still connected).
    pub fn with_source_ids(ids: SourceIds) -> Self {
        SessionStore { ids, ..Self::default() }
    }

    /// An empty store for the session to go on with once it is cleared: what is connected stays,
    /// with what its app said of itself (the rules it runs, its warnings) and what the log's
    /// reader learned (the app's uid, process names). The requests, the traffic, the marks and
    /// the log's lines go.
    pub fn restarted(&self) -> SessionStore {
        let mut out = Self::with_source_ids(self.source_ids());
        for s in self.sources.values().filter(|s| s.ended.is_none()) {
            out.apply(SessionEvent::SourceUp(Box::new(s.clone())));
        }
        let live = |id: SourceId| out.sources.contains_key(&id);
        let acks = self.rules_acks.iter().filter(|(id, _)| live(**id)).map(|(id, a)| (*id, a.clone())).collect();
        let diagnostics = self.diagnostics.iter().filter(|d| live(d.source)).cloned().collect();
        (out.rules_acks, out.diagnostics) = (acks, diagnostics);
        out.bodies.set_budget(self.bodies.budget());
        out.logs = self.logs.emptied();
        out
    }

    /// The allocator backends use for source ids.
    pub fn source_ids(&self) -> SourceIds {
        self.ids.clone()
    }

    /// Session time zero (earliest event seen).
    pub fn origin(&self) -> Ts {
        self.origin.unwrap_or(0)
    }

    /// Latest event time seen.
    pub fn latest(&self) -> Ts {
        self.latest
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn len(&self) -> usize {
        self.txns.len()
    }

    pub fn is_empty(&self) -> bool {
        self.txns.is_empty()
    }

    pub fn txn(&self, idx: TxnIdx) -> &Transaction {
        &self.txns[idx as usize]
    }

    pub fn txns(&self) -> &[Arc<Transaction>] {
        &self.txns
    }

    pub fn find(&self, key: TxnKey) -> Option<TxnIdx> {
        self.index.get(&key).copied()
    }

    pub fn sources(&self) -> impl Iterator<Item = &SourceInfo> {
        self.sources.values()
    }

    pub fn source(&self, id: SourceId) -> Option<&SourceInfo> {
        self.sources.get(&id)
    }

    /// The source that is captured now, or that came last, not counting those that are a part of
    /// another ([`SessionStore::parts`]). (Until 0.5.3 the one that started last by its device's clock,
    /// which begins again when the device is started again: an app that was captured from then on
    /// was said to be detached.)
    pub fn current_source(&self) -> Option<&SourceInfo> {
        let apps = || self.sources.values().rev().filter(|s| s.part_of.is_none());
        apps().find(|s| s.ended.is_none()).or_else(|| apps().next()).or_else(|| self.sources.values().next_back())
    }

    /// What is read of the source's process beside it now: its Dart side, its web pages.
    pub fn parts<'a>(&'a self, of: &'a SourceInfo) -> impl Iterator<Item = &'a SourceInfo> {
        self.sources.values().filter(|s| s.ended.is_none() && s.part_of.as_ref() == Some(&of.instance))
    }

    pub fn lanes(&self) -> &[Lane] {
        &self.lanes
    }

    pub fn markers(&self) -> &[Marker] {
        &self.markers
    }

    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }

    /// Why requests of the apps that run now are not listed: the newest word of each kind.
    pub fn hidden_because(&self) -> Vec<&Diagnostic> {
        let runs = |d: &Diagnostic| self.source(d.source).is_some_and(|s| s.ended.is_none());
        let mut why: Vec<&Diagnostic> = Vec::new();
        for d in self.diagnostics.iter().rev().filter(|d| d.hides_requests() && runs(d)) {
            if !why.iter().any(|w| w.code == d.code) {
                why.push(d);
            }
        }
        why
    }

    pub fn stats(&self) -> &Stats {
        &self.stats
    }

    pub fn traffic(&self) -> &TrafficSeries {
        &self.traffic
    }

    pub fn bodies(&self) -> &BodyStore {
        &self.bodies
    }

    /// How much of the memory the bodies may use ([`BodyStore::set_budget`]).
    pub fn set_body_memory(&mut self, bytes: u64) {
        self.bodies.set_budget(bytes);
    }

    /// Captured bytes of a body.
    pub fn body_bytes(&self, meta: &BodyMeta) -> Bytes {
        meta.id.map(|id| self.bodies.bytes(id)).unwrap_or_default()
    }

    /// The first bytes of a body as captured, at most `max` of them.
    pub fn body_start(&self, meta: &BodyMeta, max: u64) -> Bytes {
        meta.id.map(|id| self.bodies.slice(id, 0, max)).unwrap_or_default()
    }

    /// A body's captured bytes to read later, off the UI task ([`BodyPieces`]).
    pub fn body_pieces(&self, meta: &BodyMeta) -> BodyPieces {
        meta.id.map(|id| self.bodies.pieces(id)).unwrap_or_default()
    }

    /// A WebSocket message's payload as captured (from memory or the spill file).
    pub fn ws_payload(&self, t: &Transaction, m: &WsMessage) -> Bytes {
        t.ws.body.map(|id| self.bodies.slice(id, m.offset, m.len)).unwrap_or_default()
    }

    /// The start of a WebSocket message's payload, at most `max` bytes (for a preview).
    pub fn ws_payload_start(&self, t: &Transaction, m: &WsMessage, max: u64) -> Bytes {
        t.ws.body.map(|id| self.bodies.slice(id, m.offset, m.len.min(max))).unwrap_or_default()
    }

    /// Wall-clock milliseconds for a timestamp, using the closest source's clock pair.
    pub fn wall_ms(&self, ts: Ts) -> Option<i64> {
        self.sources.values().filter(|s| s.clock.is_some()).min_by_key(|s| s.started.abs_diff(ts))?.wall_ms(ts)
    }

    pub fn apply_all(&mut self, events: impl IntoIterator<Item = SessionEvent>) {
        for e in events {
            self.apply(e);
        }
    }

    fn see(&mut self, at: Ts) {
        if at > self.latest {
            self.latest = at;
        }
        if self.origin.is_none_or(|o| at < o) {
            self.origin = Some(at);
        }
    }

    fn idx_or_placeholder(&mut self, key: TxnKey, at: Ts) -> TxnIdx {
        if let Some(&i) = self.index.get(&key) {
            return i;
        }
        let idx = self.txns.len() as TxnIdx;
        self.txns.push(Arc::new(Transaction::new_placeholder(key, at)));
        self.index.insert(key, idx);
        idx
    }

    /// Lets a finished request go, for good: `tail` and `record` keep none they have printed or
    /// written, so a day-long run does not grow with every request (up to 0.5.1 each kept
    /// every one, a few KB each besides its bodies). Its bodies are released, its slot holds an
    /// empty transaction shared by all such slots, and later events for it are dropped; what
    /// stays is its key, for those events (about 40 bytes). Not for a store a view reads.
    pub fn forget(&mut self, idx: TxnIdx) {
        let gone = self
            .gone
            .get_or_insert_with(|| {
                let mut t = Transaction::new_placeholder(TxnKey { source: SourceId::MAX, txn: u64::MAX }, 0);
                t.state = TxnState::Complete;
                Arc::new(t)
            })
            .clone();
        let t = std::mem::replace(&mut self.txns[idx as usize], gone);
        let bodies = [t.req_body.id, t.resp_body.id, t.delivered_body.as_ref().and_then(|b| b.id), t.ws.body];
        for id in bodies.into_iter().flatten() {
            self.bodies.release(id);
        }
    }

    /// Whether a request was let go ([`SessionStore::forget`]).
    pub fn is_forgotten(&self, idx: TxnIdx) -> bool {
        self.gone.as_ref().is_some_and(|g| Arc::ptr_eq(g, &self.txns[idx as usize]))
    }

    /// Pin or unpin a transaction (a user annotation, not an event from the device).
    pub fn set_pinned(&mut self, idx: TxnIdx, on: bool) {
        self.generation += 1;
        self.touch(idx).pinned = on;
        match on {
            true => self.pins.insert(idx),
            false => self.pins.remove(&idx),
        };
    }

    /// The requests that are pinned. (Asked for every few seconds, so not looked for among all.)
    pub fn pinned(&self) -> impl Iterator<Item = &Arc<Transaction>> {
        self.pins.iter().map(|i| &self.txns[*i as usize]).filter(|t| t.pinned)
    }

    fn touch(&mut self, idx: TxnIdx) -> &mut Transaction {
        let t = Arc::make_mut(&mut self.txns[idx as usize]);
        t.rev = self.generation;
        t
    }

    /// A request that was open when its app went out of reach is open again: the app is back.
    fn reopen(&mut self, idx: TxnIdx) {
        let t = self.touch(idx);
        t.end = None;
        t.state = if t.resp.is_some() {
            TxnState::Receiving
        } else if !t.placeholder && matches!(t.req_body.state, BodyState::Pending | BodyState::Streaming) {
            TxnState::Sending
        } else {
            TxnState::Waiting
        };
    }

    fn lane_for(&mut self, thread: &ThreadInfo) -> u32 {
        let k = (thread.source, thread.id, thread.name.clone());
        if let Some(&l) = self.lane_index.get(&k) {
            return l;
        }
        let l = self.lanes.len() as u32;
        self.lanes.push(Lane { thread: thread.clone(), txns: Vec::new() });
        self.lane_index.insert(k, l);
        l
    }

    fn body_meta(t: &mut Transaction, dir: BodyDir) -> &mut BodyMeta {
        match dir {
            BodyDir::Request => &mut t.req_body,
            BodyDir::Response => &mut t.resp_body,
            BodyDir::Delivered => t.delivered_body.get_or_insert_with(BodyMeta::default),
        }
    }

    /// Account bytes the body passed through, for the captured-traffic series and totals.
    fn account(&mut self, dir: BodyDir, at: Ts, delta: u64) {
        match dir {
            BodyDir::Request => {
                self.traffic.add_captured(at, 0, delta);
                self.stats.bytes_out = self.stats.bytes_out.saturating_add(delta);
            }
            BodyDir::Response => {
                self.traffic.add_captured(at, delta, 0);
                self.stats.bytes_in = self.stats.bytes_in.saturating_add(delta);
            }
            BodyDir::Delivered => {}
        }
    }

    /// The device's log.
    pub fn logs(&self) -> &crate::logdawg::LogStore {
        &self.logs
    }

    pub fn logs_mut(&mut self) -> &mut crate::logdawg::LogStore {
        &mut self.logs
    }

    pub fn set_logs(&mut self, logs: crate::logdawg::LogStore) {
        self.logs = logs;
    }

    pub fn apply(&mut self, event: SessionEvent) {
        match event {
            // the log's lines move the clock (they are device time that has passed) but not the
            // session's start, and leave the requests' change count alone
            SessionEvent::Logs(lines) => {
                for l in lines {
                    self.latest = self.latest.max(l.ts);
                    self.logs.push(l);
                }
            }
            SessionEvent::LogInfo(info) => self.logs.apply_info(*info),
            other => self.apply_network(other),
        }
    }

    fn apply_network(&mut self, event: SessionEvent) {
        // a request let go: what comes for it later (a socket's messages) is dropped
        if self.gone.is_some()
            && let Some(&i) = event.txn_key().and_then(|k| self.index.get(&k))
            && self.is_forgotten(i)
        {
            return;
        }
        self.generation += 1;
        // what was open when the app went out of reach, and goes on now that it is back: a web
        // page's socket with its next message
        if let Some(key) = event.txn_key()
            && let Some(&i) = self.index.get(&key)
            && self.txns[i as usize].state == TxnState::Detached
            && self.sources.get(&key.source).is_some_and(|s| s.ended.is_none())
        {
            self.reopen(i);
        }
        match event {
            // `apply` gives these to the log
            SessionEvent::Logs(_) | SessionEvent::LogInfo(_) => {}
            SessionEvent::SourceUp(info) => {
                // The same process again, after the device was unplugged or traffic-police was
                // closed: what ended with the connection is still open, and the app says next how
                // it went on. (Not what a page loads: nobody tells what became of that.)
                if let Some((down, _)) = self.sources.get(&info.id).and_then(|s| s.ended.as_ref())
                    && info.mode != "webview"
                {
                    let cut = |t: &Transaction| {
                        t.key.source == info.id && t.state == TxnState::Detached && t.end == Some(*down)
                    };
                    let open: Vec<usize> = (0..self.txns.len()).filter(|&i| cut(&self.txns[i])).collect();
                    for i in open {
                        self.reopen(i as TxnIdx);
                    }
                }
                self.see(info.started);
                // the device's clock at the handshake is device time that has certainly passed
                if let Some((ts, _)) = info.clock {
                    self.see(ts);
                }
                // (the timeline marks when the app was attached to; what is read of it besides
                // comes and goes with its pages)
                if info.part_of.is_none() {
                    self.markers.push(Marker {
                        at: info.started,
                        source: Some(info.id),
                        kind: if self.sources.is_empty() { MarkerKind::Attach } else { MarkerKind::Reattach },
                        label: format!("{} pid {}", info.process, info.pid),
                    });
                }
                self.sources.insert(info.id, *info);
            }
            SessionEvent::SourceDown { source, at, reason } => {
                self.see(at);
                let mut part = false;
                if let Some(s) = self.sources.get_mut(&source) {
                    s.ended = Some((at, reason.clone()));
                    part = s.part_of.is_some();
                }
                let open: Vec<TxnIdx> = self
                    .txns
                    .iter()
                    .enumerate()
                    .filter(|(_, t)| t.key.source == source && t.state.is_open())
                    .map(|(i, _)| i as TxnIdx)
                    .collect();
                for i in open {
                    let t = self.touch(i);
                    t.state = TxnState::Detached;
                    t.end = Some(at);
                }
                if !part {
                    self.markers.push(Marker { at, source: Some(source), kind: MarkerKind::Detach, label: reason });
                }
            }
            SessionEvent::Clock { source, ts, wall_ms } => {
                if let Some(s) = self.sources.get_mut(&source) {
                    s.clock = Some((ts, wall_ms));
                    // a live app's clock keeps time moving even when it sends nothing else
                    if s.ended.is_none() {
                        self.see(ts);
                    }
                }
            }
            SessionEvent::Request(r) => {
                self.see(r.at);
                let r = *r;
                let idx = self.idx_or_placeholder(r.key, r.at);
                let lane = r.thread.as_ref().map(|t| {
                    let info = ThreadInfo {
                        source: r.key.source,
                        id: t.id,
                        name: t.name.clone(),
                        tid: t.tid,
                        origin: t.origin.clone(),
                    };
                    (self.lane_for(&info), info)
                });
                let req_hdr = header_bytes(&r.headers) + (r.method.len() + r.url.len() + 12) as u64;
                self.traffic.add_captured(r.at, 0, req_hdr);
                self.stats.bytes_out += req_hdr;
                self.stats.requests += 1;
                let start = r.marks.iter().map(|&(_, t)| t).chain([r.at]).min().unwrap_or(r.at);
                let t = self.touch(idx);
                t.placeholder = false;
                t.call = r.call;
                t.hop = r.hop;
                t.client = r.client.map(|c| ClientInfo { kind: c.kind, version: c.version });
                t.method = r.method;
                t.url = Url::parse(&r.url);
                t.req_headers = r.headers;
                t.req_body.state = if r.body.is_some() { BodyState::Pending } else { BodyState::None };
                t.stack = Arc::from(r.stack);
                t.stack_truncated = r.stack_truncated;
                let mut marks = r.marks;
                marks.append(&mut t.marks);
                marks.sort_by_key(|&(_, ts)| ts);
                t.marks = marks;
                t.req_at = r.at;
                t.start = start.min(t.start);
                if t.state == TxnState::Waiting && t.resp.is_none() {
                    t.state = TxnState::Sending;
                }
                if r.conn.is_some() {
                    t.conn = r.conn;
                }
                if let Some((l, info)) = lane {
                    t.lane = Some(l);
                    t.thread = Some(info);
                    self.lanes[l as usize].txns.push(idx);
                }
            }
            SessionEvent::Response(r) => {
                self.see(r.at);
                let r = *r;
                let idx = self.idx_or_placeholder(r.key, r.at);
                let resp_hdr = header_bytes(&r.headers) + 16;
                self.traffic.add_captured(r.at, resp_hdr, 0);
                self.stats.bytes_in += resp_hdr;
                let t = self.touch(idx);
                if t.state.is_open() {
                    t.state = TxnState::Receiving;
                }
                if r.conn.is_some() {
                    t.conn = r.conn;
                }
                t.resp = Some(ResponseInfo {
                    at: r.at,
                    status: r.status,
                    message: r.message,
                    protocol: r.protocol,
                    headers: r.headers,
                });
            }
            SessionEvent::WsMessage { key, at, out, op, size, data, truncated, code, reason } => {
                self.see(at);
                let idx = self.idx_or_placeholder(key, at);
                // the payload goes into the body store after the socket's others, under its budget
                let id = self.txns[idx as usize].ws.body.unwrap_or_else(|| self.bodies.alloc());
                let offset = self.bodies.held(id);
                let len = self.bodies.append(id, offset, data).added;
                let ws = Arc::make_mut(&mut self.touch(idx).ws);
                ws.body = Some(id);
                if out {
                    ws.sent += 1;
                    ws.sent_bytes = ws.sent_bytes.saturating_add(size);
                } else {
                    ws.received += 1;
                    ws.received_bytes = ws.received_bytes.saturating_add(size);
                }
                ws.messages.push(WsMessage { at, out, op, size, offset, len, truncated, code, reason });
                // what a socket carries is captured traffic, as bodies are
                self.account(if out { BodyDir::Request } else { BodyDir::Response }, at, size);
            }
            SessionEvent::Body { key, dir, at, offset, bytes } => {
                let len = bytes.len() as u64;
                // an offset no body reaches comes only from a broken stream (found by fuzzing)
                let Some(end) = offset.checked_add(len) else { return };
                self.see(at);
                let idx = self.idx_or_placeholder(key, at);
                let id = {
                    let t = self.touch(idx);
                    let meta = Self::body_meta(t, dir);
                    meta.id
                };
                let id = id.unwrap_or_else(|| self.bodies.alloc());
                let appended = self.bodies.append(id, offset, bytes);
                let prev_total;
                {
                    let t = self.touch(idx);
                    let meta = Self::body_meta(t, dir);
                    meta.id = Some(id);
                    meta.captured += appended.added;
                    meta.gap |= appended.gap;
                    prev_total = meta.total;
                    meta.total = meta.total.max(end);
                    if !meta.state.is_final() {
                        meta.state = BodyState::Streaming;
                    }
                }
                let delta = end.saturating_sub(prev_total);
                self.account(dir, at, delta);
            }
            SessionEvent::BodyProgress { key, dir, at, total } => {
                self.see(at);
                let idx = self.idx_or_placeholder(key, at);
                let t = self.touch(idx);
                let meta = Self::body_meta(t, dir);
                let delta = total.saturating_sub(meta.total);
                meta.total = meta.total.max(total);
                if !meta.state.is_final() {
                    meta.state = BodyState::Streaming;
                }
                self.account(dir, at, delta);
            }
            SessionEvent::BodyEnd { key, dir, at, total, captured, state, decoded } => {
                self.see(at);
                let idx = self.idx_or_placeholder(key, at);
                let t = self.touch(idx);
                let meta = Self::body_meta(t, dir);
                meta.decoded = decoded;
                let delta = total.saturating_sub(meta.total);
                meta.total = meta.total.max(total);
                meta.state = BodyState::from_wire(&state);
                // `captured` counts what we hold; the device sending more means chunks were lost
                if captured > meta.captured && meta.state != BodyState::NotCaptured {
                    meta.gap = true;
                }
                meta.ended = Some(at);
                if dir == BodyDir::Request && t.state == TxnState::Sending {
                    t.state = TxnState::Waiting;
                }
                self.account(dir, at, delta);
            }
            SessionEvent::Mark { key, at, name } => {
                self.see(at);
                let idx = self.idx_or_placeholder(key, at);
                let t = self.touch(idx);
                if matches!(name.as_str(), "req_body_end" | "req_headers_end") && t.state == TxnState::Sending {
                    t.state = TxnState::Waiting;
                }
                let pos = t.marks.partition_point(|&(_, ts)| ts <= at);
                t.marks.insert(pos, (name, at));
            }
            SessionEvent::Headers { key, dir, at, status, headers } => {
                self.see(at);
                let idx = self.idx_or_placeholder(key, at);
                let t = self.touch(idx);
                let before = match dir {
                    BodyDir::Request => std::mem::replace(&mut t.req_headers, headers.clone()),
                    // (a rule's changes are told by their own message)
                    BodyDir::Delivered => return,
                    BodyDir::Response => {
                        let Some(resp) = &mut t.resp else { return };
                        resp.status = status.unwrap_or(resp.status);
                        std::mem::replace(&mut resp.headers, headers.clone())
                    }
                };
                self.account(dir, at, header_bytes(&headers).saturating_sub(header_bytes(&before)));
            }
            SessionEvent::Trailers { key, at, trailers, grpc } => {
                self.see(at);
                let idx = self.idx_or_placeholder(key, at);
                let t = self.touch(idx);
                t.trailers = trailers;
                t.grpc = grpc;
            }
            SessionEvent::Completed { key, at } => {
                self.see(at);
                let idx = self.idx_or_placeholder(key, at);
                let t = self.touch(idx);
                if t.state != TxnState::Failed {
                    t.state = TxnState::Complete;
                }
                t.end = Some(t.end.map_or(at, |e| e.max(at)));
            }
            SessionEvent::Failed(f) => {
                self.see(f.at);
                let f = *f;
                let idx = self.idx_or_placeholder(f.key, f.at);
                self.stats.failed += 1;
                let t = self.touch(idx);
                t.state = TxnState::Failed;
                t.end = Some(f.at);
                if f.conn.is_some() {
                    t.conn = f.conn;
                }
                for meta in [&mut t.req_body, &mut t.resp_body] {
                    if !meta.state.is_final() && meta.id.is_some() {
                        meta.state = BodyState::Error;
                    }
                }
                t.failure = Some(Failure {
                    at: f.at,
                    class: f.error.class,
                    message: f.error.message,
                    causes: f.error.causes.into_iter().map(|c| (c.class, c.message)).collect(),
                    phase: f.phase,
                    canceled: f.canceled,
                    simulated: f.simulated,
                });
            }
            SessionEvent::RuleApplied(r) => {
                self.see(r.at);
                let r = *r;
                let idx = self.idx_or_placeholder(r.key, r.at);
                let first = self.txns[idx as usize].rules.is_empty();
                if first {
                    self.stats.rule_modified += 1;
                }
                let t = self.touch(idx);
                t.rules.push(RuleHit { at: r.at, rules: r.rules, changes: r.changes });
                if let Some(d) = r.delivered {
                    t.delivered = Some(DeliveredResponse { status: d.status, message: d.message, headers: d.headers });
                }
            }
            SessionEvent::Traffic { source, at, since, rx, tx } => {
                self.see(at);
                self.traffic.add_app_sample(source, at, since, rx, tx);
            }
            SessionEvent::OwnTraffic { source: _, at, since, rx, tx, messages } => {
                self.see(at);
                self.traffic.add_own(since, at, rx, tx, messages);
            }
            SessionEvent::Dropped { source, at, events, bytes: _, txns } => {
                self.see(at);
                self.stats.dropped_events = self.stats.dropped_events.saturating_add(events);
                for txn in txns {
                    if let Some(&i) = self.index.get(&TxnKey { source, txn })
                        && !self.is_forgotten(i)
                    {
                        self.touch(i).lossy = true;
                    }
                }
                self.markers.push(Marker {
                    at,
                    source: Some(source),
                    kind: MarkerKind::Note,
                    label: format!("{events} events dropped"),
                });
            }
            SessionEvent::Diagnostic { source, at, level, code, message } => {
                self.see(at);
                self.diagnostics.push(Diagnostic { at, source, level, code, message });
            }
            SessionEvent::Marker { source, at, kind, label } => {
                self.see(at);
                self.markers.push(Marker { at, source, kind, label });
            }
            SessionEvent::RulesAck { source, ack } => {
                self.rules_acks.insert(source, ack);
            }
        }
    }

    /// What the current source's app said about the rules it was last sent.
    pub fn rules_ack(&self) -> Option<&traffic_police_proto::msg::RulesAck> {
        self.rules_acks.get(&self.current_source()?.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(id: SourceId, started: Ts, clock: Ts) -> SourceInfo {
        SourceInfo {
            id,
            device_label: "Pixel [emulator-5554]".into(),
            serial: Some("emulator-5554".into()),
            package: "com.example".into(),
            process: "com.example".into(),
            pid: 4242,
            instance: "i".into(),
            part_of: None,
            mode: "library".into(),
            api: Some(37),
            runtime_version: None,
            capabilities: Vec::new(),
            hooks: Vec::new(),
            okhttp_version: None,
            clock: Some((clock, 1_000)),
            started,
            ended: None,
        }
    }

    /// What comes last is what the header speaks of, whatever its clock says. (Until 0.5.3 an app
    /// on a device that was started again was said to be detached while it was captured.)
    #[test]
    fn the_current_source_is_the_one_that_came_last() {
        let mut s = SessionStore::new();
        s.apply(SessionEvent::SourceUp(Box::new(source(1, 9_000, 9_000))));
        s.apply(SessionEvent::SourceDown { source: 1, at: 9_500, reason: "the app exited".into() });
        s.apply(SessionEvent::SourceUp(Box::new(source(2, 20, 20))));
        assert_eq!(s.current_source().map(|s| (s.id, s.ended.is_none())), Some((2, true)));
        assert_eq!(s.restarted().current_source().map(|s| s.id), Some(2));
    }

    /// The Dart side and the web pages of an app are sources of their own, whose requests are the
    /// app's. What the header, the rules and the timeline speak of is the capture they are beside.
    #[test]
    fn a_part_of_a_source_is_not_the_app() {
        let part = |id, mode: &str| SourceInfo {
            instance: format!("{mode}-{id}"),
            part_of: Some("i".into()),
            mode: mode.into(),
            ..source(id, 1_500, 1_500)
        };
        let mut s = SessionStore::new();
        s.apply(SessionEvent::SourceUp(Box::new(source(1, 1_000, 1_000))));
        s.apply(SessionEvent::SourceUp(Box::new(part(2, "flutter"))));
        s.apply(SessionEvent::SourceUp(Box::new(part(3, "webview"))));
        let parts = |s: &SessionStore| -> Vec<String> {
            s.current_source().map(|c| s.parts(c).map(|p| p.mode.clone()).collect()).unwrap_or_default()
        };
        assert_eq!(s.current_source().map(|s| s.id), Some(1));
        assert_eq!(parts(&s), ["flutter", "webview"]);
        // its pages closed: only what is read now counts, and a request it had open ends with it
        s.apply(SessionEvent::Mark { key: TxnKey { source: 3, txn: 1 }, at: 1_600, name: "call_start".into() });
        s.apply(SessionEvent::SourceDown { source: 3, at: 2_000, reason: "gone".into() });
        assert_eq!(parts(&s), ["flutter"]);
        assert_eq!((s.txn(0).state, s.markers().len()), (TxnState::Detached, 1));
        // cleared: what is connected stays, and the app is still what it was
        let new = s.restarted();
        assert_eq!((new.current_source().map(|s| s.id), parts(&new)), (Some(1), vec!["flutter".to_string()]));
        // the file of a part alone (its capture was cut out of it) still has a source to name
        let mut alone = SessionStore::new();
        alone.apply(SessionEvent::SourceUp(Box::new(part(2, "flutter"))));
        assert_eq!(alone.current_source().map(|s| s.id), Some(2));
    }

    /// The device was unplugged, or traffic-police was closed, and the app is attached to again: a
    /// request that was open then is open again, and gets its end when it has one. (Until
    /// 2026-12-29 it stayed detached, whatever came for it.)
    #[test]
    fn what_was_open_goes_on_when_its_app_is_back() {
        let key = |source, txn| TxnKey { source, txn };
        let mark = |source, txn, at| SessionEvent::Mark { key: key(source, txn), at, name: "call_start".into() };
        let down = |source, at| SessionEvent::SourceDown { source, at, reason: "the device was unplugged".into() };
        let web =
            |started| SourceInfo { mode: "webview".into(), part_of: Some("i".into()), ..source(2, started, started) };
        let mut s = SessionStore::new();
        s.apply(SessionEvent::SourceUp(Box::new(source(1, 1_000, 1_000))));
        s.apply(SessionEvent::SourceUp(Box::new(web(1_000))));
        s.apply_all([mark(1, 1, 1_100), mark(1, 2, 1_200), mark(2, 1, 1_300), mark(2, 2, 1_300)]);
        s.apply(SessionEvent::Completed { key: key(1, 2), at: 1_250 });
        s.apply_all([down(2, 2_000), down(1, 2_000)]);
        let states = |s: &SessionStore| s.txns().iter().map(|t| (t.state, t.end)).collect::<Vec<_>>();
        let cut = (TxnState::Detached, Some(2_000));
        assert_eq!(states(&s), [cut, (TxnState::Complete, Some(1_250)), cut, cut]);

        s.apply(SessionEvent::SourceUp(Box::new(source(1, 3_000, 3_000))));
        s.apply(SessionEvent::SourceUp(Box::new(web(3_000))));
        assert_eq!(states(&s)[0], (TxnState::Waiting, None), "the app says how it went on");
        assert_eq!(states(&s)[1], (TxnState::Complete, Some(1_250)));
        assert_eq!(states(&s)[2..], [cut, cut], "nobody says what became of a page's request");
        let message = SessionEvent::WsMessage {
            key: key(2, 2),
            at: 3_500,
            out: false,
            op: "text".into(),
            size: 2,
            data: Bytes::from_static(b"hi"),
            truncated: false,
            code: None,
            reason: None,
        };
        s.apply(message.clone());
        assert_eq!(states(&s)[2..], [cut, (TxnState::Waiting, None)], "but a socket that still talks is open");
        s.apply(SessionEvent::Completed { key: key(1, 1), at: 3_600 });
        assert_eq!(states(&s)[0], (TxnState::Complete, Some(3_600)));
        // what comes late, for a source that is not back, changes nothing about its end
        s.apply(down(2, 4_000));
        s.apply(message);
        assert_eq!(states(&s)[3], (TxnState::Detached, Some(4_000)));
    }

    /// A session that goes on has its sources already, and the next ones do not take their ids.
    #[test]
    fn ids_go_on_after_those_that_are_taken() {
        let ids = SourceIds::default();
        ids.past(4);
        ids.past(2);
        assert_eq!((ids.next(), ids.next()), (5, 6));
    }

    /// A web page's request is listed when it starts; what the network stack added to it (its
    /// cookies) is told later. Only what is more is counted.
    #[test]
    fn headers_that_come_later_replace_those_of_the_request() {
        let mut s = SessionStore::new();
        let key = TxnKey { source: 1, txn: 1 };
        let headers = |h: &[(&str, &str)]| h.iter().map(|(n, v)| (n.to_string(), v.to_string())).collect::<Vec<_>>();
        let mut n = crate::normalize::Normalizer::new(1);
        let mut out = Vec::new();
        for m in [
            r#"{"t":"req","seq":1,"ts":10,"txn":1,"method":"GET","url":"https://a.example/","headers":[["Accept","*/*"]]}"#,
            r#"{"t":"headers","seq":2,"ts":12,"txn":1,"dir":"request","headers":[["Accept","*/*"],["Cookie","a=1"]]}"#,
            // before there is a response there is nothing of it to replace
            r#"{"t":"headers","seq":3,"ts":13,"txn":1,"dir":"response","status":500,"headers":[["x","y"]]}"#,
            r#"{"t":"resp","seq":4,"ts":20,"txn":1,"status":200,"headers":[]}"#,
            r#"{"t":"headers","seq":5,"ts":21,"txn":1,"dir":"response","status":304,"headers":[["etag","1"]]}"#,
        ] {
            let m = traffic_police_proto::msg::parse_device(m.as_bytes()).unwrap();
            n.message(m, &mut out);
            s.apply_all(out.drain(..));
        }
        let t = s.txn(s.find(key).unwrap());
        assert_eq!(t.req_headers, headers(&[("Accept", "*/*"), ("Cookie", "a=1")]));
        let resp = t.resp.as_ref().unwrap();
        assert_eq!((resp.status, &resp.headers), (304, &headers(&[("etag", "1")])));
        let sent = header_bytes(&t.req_headers) + ("GET".len() + "https://a.example/".len() + 12) as u64;
        assert_eq!((s.stats().bytes_out, s.stats().bytes_in), (sent, header_bytes(&resp.headers) + 16));
    }

    /// `x` clears what was captured. The app is still connected, still runs its rules and still
    /// has what it warned about; until 0.5.2 the Rules view then said they had not been sent.
    #[test]
    fn a_cleared_session_still_knows_what_is_connected() {
        let mut s = SessionStore::new();
        s.apply(SessionEvent::SourceUp(Box::new(source(1, 1_000, 1_000))));
        s.apply(SessionEvent::SourceDown { source: 1, at: 2_000, reason: "the app exited".into() });
        s.apply(SessionEvent::SourceUp(Box::new(source(2, 3_000, 3_000))));
        for id in [1, 2] {
            let ack = serde_json::from_value(serde_json::json!({ "id": 1, "version": "v", "active": id })).unwrap();
            s.apply(SessionEvent::RulesAck { source: id, ack });
            let (level, code) = ("warn".to_string(), format!("code_{id}"));
            s.apply(SessionEvent::Diagnostic { source: id, at: 3_000, level, code, message: String::new() });
        }
        let key = TxnKey { source: 2, txn: 1 };
        s.apply(SessionEvent::Completed { key, at: 4_000 });
        let new = s.restarted();
        assert!(new.is_empty() && new.markers().len() == 1);
        assert_eq!(new.sources().map(|s| s.id).collect::<Vec<_>>(), [2]);
        assert_eq!(new.rules_ack().and_then(|a| a.active), Some(2));
        assert_eq!(new.diagnostics().iter().map(|d| d.code.as_str()).collect::<Vec<_>>(), ["code_2"]);
        // what the app sends next is taken as before
        assert_eq!(new.source_ids().next(), s.source_ids().next() - 1, "ids go on");
    }

    /// A WebSocket's payloads are kept in the body store, under its budget: a busy socket spills
    /// them to disk as bodies are, and each reads back. What went each way is counted as the
    /// messages come (the Size column and the detail pane read the counts).
    #[test]
    fn websocket_payloads_spill_like_bodies_and_the_totals_are_kept() {
        let mut s = SessionStore::new();
        s.bodies = BodyStore::with_budget(64 << 10);
        let key = TxnKey { source: 1, txn: 1 };
        let message = |i: u64| SessionEvent::WsMessage {
            key,
            at: 1000 + i,
            out: i.is_multiple_of(4),
            op: if i == 999 { "close".into() } else { "text".into() },
            size: if i == 999 { 0 } else { 100 + i % 3 },
            data: if i == 999 { Bytes::new() } else { Bytes::from(format!("{i:0100}")) },
            truncated: false,
            code: (i == 999).then_some(1000),
            reason: None,
        };
        s.apply_all((0..1000).map(message));
        let t = s.txn(0);
        assert_eq!((t.ws.len(), t.ws.sent, t.ws.received), (1000, 250, 750));
        let received: u64 = (0..999).filter(|i: &u64| !i.is_multiple_of(4)).map(|i| 100 + i % 3).sum();
        assert_eq!(t.ws.received_bytes, received);
        assert_eq!(t.response_size(), received);
        assert_eq!(t.ws.sent_bytes, (0..1000).filter(|i: &u64| i.is_multiple_of(4)).map(|i| 100 + i % 3).sum::<u64>());
        // 100 KB of payloads, over the 64 KB budget
        assert!(s.bodies().spilled_bytes() > 0 && s.bodies().mem_bytes() <= 64 << 10);
        for (i, m) in t.ws.messages.iter().enumerate().take(999) {
            assert_eq!(&s.ws_payload(t, m)[..], format!("{i:0100}").as_bytes());
        }
        assert!(s.ws_payload(t, &t.ws.messages[999]).is_empty(), "a close has no payload");
        assert_eq!(&s.ws_payload_start(t, &t.ws.messages[7], 3)[..], b"000");
    }

    /// `tail` and `record` let a request go once it is printed or written: its bodies' memory is
    /// freed, its slot shares one empty transaction, and what comes for it later is dropped.
    #[test]
    fn a_request_let_go_frees_its_bodies_and_drops_what_comes_later() {
        let mut s = SessionStore::new();
        let key = |txn| TxnKey { source: 1, txn };
        let request = |txn: u64, at: Ts| {
            SessionEvent::Request(Box::new(crate::event::RequestStarted {
                key: key(txn),
                at,
                call: None,
                hop: 0,
                method: "GET".into(),
                url: format!("https://api.example.app/{txn}"),
                headers: vec![("Accept".into(), "*/*".into())],
                client: None,
                thread: None,
                stack: Vec::new(),
                stack_truncated: false,
                body: None,
                marks: Vec::new(),
                conn: None,
            }))
        };
        let body = |txn: u64, n: usize| SessionEvent::Body {
            key: key(txn),
            dir: BodyDir::Response,
            at: 20,
            offset: 0,
            bytes: Bytes::from(vec![b'x'; n]),
        };
        s.apply_all([request(1, 10), body(1, 1000), SessionEvent::Completed { key: key(1), at: 30 }]);
        s.apply_all([request(2, 11), body(2, 500)]);
        assert_eq!(s.bodies().mem_bytes(), 1500);
        s.forget(0);
        assert!(s.is_forgotten(0) && !s.is_forgotten(1));
        assert_eq!(s.bodies().mem_bytes(), 500);
        // later events for it are dropped, a socket's messages too, and nothing wakes it
        let generation = s.generation();
        s.apply(SessionEvent::Body {
            key: key(1),
            dir: BodyDir::Response,
            at: 40,
            offset: 1000,
            bytes: Bytes::from("y"),
        });
        s.apply(SessionEvent::WsMessage {
            key: key(1),
            at: 41,
            out: false,
            op: "text".into(),
            size: 1,
            data: Bytes::from("z"),
            truncated: false,
            code: None,
            reason: None,
        });
        s.apply(SessionEvent::Dropped { source: 1, at: 42, events: 1, bytes: 0, txns: vec![1] });
        assert_eq!(s.bodies().mem_bytes(), 500);
        assert!(s.is_forgotten(0));
        assert_eq!(s.generation(), generation + 1, "only the drop note counts");
        // the other request is as it was, and later let go as well
        assert_eq!(&s.body_bytes(&s.txn(1).resp_body)[..], &[b'x'; 500][..]);
        s.forget(1);
        assert!(Arc::ptr_eq(&s.txns()[0], &s.txns()[1]), "one transaction for both slots");
        assert_eq!((s.len(), s.bodies().mem_bytes()), (2, 0));
        s.apply(SessionEvent::SourceDown { source: 1, at: 50, reason: "the app exited".into() });
        assert!(s.is_forgotten(0) && s.is_forgotten(1));
        // a new request after them is a request as any
        s.apply_all([request(3, 60), body(3, 10)]);
        assert_eq!((s.len(), s.txn(2).url.path.as_str(), s.bodies().mem_bytes()), (3, "/3", 10));
    }

    #[test]
    fn a_quiet_live_app_still_moves_time_forward() {
        let mut s = SessionStore::new();
        // the process started at 1 s; we attached at 60 s
        s.apply(SessionEvent::SourceUp(Box::new(source(1, 1_000_000_000, 60_000_000_000))));
        assert_eq!(s.latest(), 60_000_000_000);
        // a pong 5 s later, with no traffic in between
        s.apply(SessionEvent::Clock { source: 1, ts: 65_000_000_000, wall_ms: 6_000 });
        assert_eq!(s.latest(), 65_000_000_000);
        // after the app is gone, late clock readings do not move time
        s.apply(SessionEvent::SourceDown { source: 1, at: 66_000_000_000, reason: "the app exited".into() });
        s.apply(SessionEvent::Clock { source: 1, ts: 90_000_000_000, wall_ms: 31_000 });
        assert_eq!(s.latest(), 66_000_000_000);
    }
}
