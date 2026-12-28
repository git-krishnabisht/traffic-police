//! Sources whose messages traffic-police makes itself, from what an app's Dart VM service
//! (ARCHITECTURE.md §5.16) and the DevTools of its WebViews (§5.18) say. They are the device
//! protocol's messages (PROTOCOL.md §7), so the store, the session log and `tail` take them as
//! they take the capture runtime's.

use std::sync::Arc;

use bytes::Bytes;
use tokio::sync::mpsc;
use traffic_police_adb::Device;
use traffic_police_core::model::{SourceId, SourceInfo};
use traffic_police_core::normalize::Normalizer;
use traffic_police_core::session::{DeviceRecord, Past, StreamSink};
use traffic_police_core::store::SourceIds;
use traffic_police_core::{SessionEvent, Ts};
use traffic_police_proto::BodyDir;
use traffic_police_proto::frame::{BodyChunk, Frame, MAX_CHUNK_BYTES};
use traffic_police_proto::msg::{self, CaptureConfig, DeviceMsg};

use crate::clock::{SessionTime, Timeline};

/// Where a capture's results go: events for the store, and the captured stream for the session
/// log (when one is kept).
#[derive(Clone)]
pub(crate) struct Out {
    pub events: mpsc::Sender<Vec<SessionEvent>>,
    pub log: Option<Arc<dyn StreamSink>>,
    pub time: SessionTime,
}

/// A process to read, and what is known of the device it runs on.
#[derive(Debug, Clone)]
pub(crate) struct Process {
    pub device: Device,
    pub package: String,
    /// The process's own name.
    pub name: String,
    pub pid: u32,
    pub info: msg::DeviceInfo,
    /// The device's clocks on the session's line of time, and what its times are moved by to be
    /// there.
    pub clock: Timeline,
    pub by: i64,
    /// The capture it is read beside: its source, and its `instance`.
    pub beside: Option<(SourceId, String)>,
}

/// Numbers and writes the messages of one source, within what is to be captured.
#[derive(Debug)]
pub(crate) struct Writer {
    seq: u64,
    pub capture: CaptureConfig,
}

impl Writer {
    /// Numbers them from the first, or after those of the source that is gone on with.
    pub fn new(capture: CaptureConfig, past: Option<&Past>) -> Writer {
        Writer { seq: past.map_or(0, |p| p.last_seq), capture }
    }

    pub fn next_seq(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }

    pub fn json(&self, m: DeviceMsg) -> Frame {
        Frame::Json(Bytes::from(serde_json::to_vec(&m).expect("a device message serializes")))
    }

    pub fn mark(&mut self, txn: u64, ts: Ts, name: &str, out: &mut Vec<Frame>) {
        let seq = self.next_seq();
        out.push(self.json(DeviceMsg::Mark(msg::Mark { seq, ts, txn, m: name.into() })));
    }

    /// A diagnostic, as the runtime would send it.
    pub fn diag(&mut self, ts: Ts, level: &str, code: &str, message: &str) -> Frame {
        let seq = self.next_seq();
        self.json(DeviceMsg::Diag(msg::Diag {
            seq,
            ts,
            level: level.into(),
            code: code.into(),
            message: message.into(),
            data: None,
        }))
    }

    fn captures(&self, dir: BodyDir) -> bool {
        match dir {
            BodyDir::Request => self.capture.capture_request_bodies,
            BodyDir::Response | BodyDir::Delivered => self.capture.capture_response_bodies,
        }
    }

    /// How many bytes of such a body are kept: up to the capture cap, or none when bodies that go
    /// this way are not captured (their size is still counted).
    pub fn cap(&self, dir: BodyDir) -> usize {
        if self.captures(dir) { usize::try_from(self.capture.body_cap).unwrap_or(usize::MAX) } else { 0 }
    }

    /// A whole body: its first bytes up to the cap, and its end. It has `total` bytes, of which
    /// `bytes` are at hand.
    #[allow(clippy::too_many_arguments)]
    pub fn body(
        &mut self,
        txn: u64,
        dir: BodyDir,
        ts: Ts,
        bytes: &[u8],
        total: u64,
        decoded: bool,
        out: &mut Vec<Frame>,
    ) {
        let keep = &bytes[..bytes.len().min(self.cap(dir))];
        for (i, piece) in keep.chunks(MAX_CHUNK_BYTES).enumerate() {
            let seq = self.next_seq();
            out.push(Frame::Body(BodyChunk {
                seq,
                txn,
                dir,
                ts,
                offset: (i * MAX_CHUNK_BYTES) as u64,
                data: Bytes::copy_from_slice(piece),
            }));
        }
        let captured = keep.len() as u64;
        let state = match () {
            _ if total == 0 => "none",
            _ if !self.captures(dir) => "not_captured",
            _ if captured < total => "truncated",
            _ => "complete",
        };
        self.body_end(txn, dir, ts, total, captured, state, decoded, out);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn body_end(
        &mut self,
        txn: u64,
        dir: BodyDir,
        ts: Ts,
        total: u64,
        captured: u64,
        state: &str,
        decoded: bool,
        out: &mut Vec<Frame>,
    ) {
        let seq = self.next_seq();
        out.push(self.json(DeviceMsg::BodyEnd(msg::BodyEnd {
            seq,
            ts,
            txn,
            dir,
            bytes: total,
            captured,
            state: state.into(),
            decoded: decoded && total > 0,
        })));
    }
}

/// A source made here: one process, read in one way, for as long as it runs. Its capture may end
/// and go on (it starts over, the device was unplugged and came back); then it goes on too, as
/// the same source.
pub(crate) struct Made {
    pub id: SourceId,
    hello: msg::Hello,
    device: DeviceRecord,
    normalizer: Normalizer,
    /// It is on the timeline.
    up: bool,
    /// It has been.
    was: bool,
}

impl Made {
    /// A source of `mode` (`flutter`, `webview`) that is not on the timeline yet.
    pub fn new(ids: &SourceIds, p: &Process, mode: &str, capture: &CaptureConfig) -> Made {
        let clock = p.clock.sample();
        let hello = msg::Hello {
            protocol: traffic_police_proto::PROTOCOL_VERSION,
            runtime: msg::RuntimeInfo { version: "?".into(), build: None, mode: mode.into() },
            instance: format!("{mode}-{}-{}", p.pid, clock.ts),
            app: msg::AppInfo {
                package: p.package.clone(),
                process: p.name.clone(),
                pid: p.pid,
                uid: None,
                debuggable: Some(true),
            },
            device: p.info.clone(),
            clock,
            started_ts: None,
            capabilities: Vec::new(),
            clients: Default::default(),
            hooks: Vec::new(),
            buffer: None,
            config: Some(capture.clone()),
            part_of: p.beside.as_ref().map(|(_, instance)| instance.clone()),
        };
        let id = ids.next();
        Made {
            id,
            hello,
            device: DeviceRecord { label: p.device.label(), serial: Some(p.device.serial.clone()) },
            normalizer: Normalizer::new(id),
            up: false,
            was: false,
        }
    }

    /// The source that an earlier traffic-police made of the same process: it goes on, beside what
    /// captures the process now.
    pub fn again(past: &Past, p: &Process, capture: &CaptureConfig) -> Made {
        Made {
            id: past.source,
            hello: msg::Hello {
                config: Some(capture.clone()),
                part_of: p.beside.as_ref().map(|(_, instance)| instance.clone()),
                ..past.hello.clone()
            },
            device: past.device.clone(),
            normalizer: Normalizer::resume_after(past.source, past.last_seq),
            up: false,
            was: true,
        }
    }

    /// What a reader beside this one needs to know of it ([`Process::beside`]).
    pub fn beside(&self) -> (SourceId, String) {
        (self.id, self.hello.instance.clone())
    }

    /// What answered: the app's HTTP client, and its version.
    pub fn reads(&mut self, client: &str, version: Option<&str>) {
        self.hello.runtime.version = version.unwrap_or("?").to_string();
        self.hello.clients = [(client.to_string(), version.map(str::to_string))].into_iter().collect();
    }

    pub fn is_up(&self) -> bool {
        self.up
    }

    /// Puts it on the timeline, unless it is there. (Its times, the `hello`'s too, are on the
    /// session's line as they are.)
    pub fn begin(&mut self, out: &Out, clock: &Timeline) -> Option<SessionEvent> {
        if std::mem::replace(&mut self.up, true) {
            return None;
        }
        let resumed = std::mem::replace(&mut self.was, true);
        self.hello.clock = clock.sample();
        let raw = serde_json::to_vec(&DeviceMsg::Hello(self.hello.clone())).expect("hello serializes");
        if let Some(log) = &out.log {
            log.source(self.id, &self.device, &raw, resumed, 0);
        }
        let device = self.device.clone();
        Some(SessionEvent::SourceUp(Box::new(SourceInfo::from_hello(
            self.id,
            &self.hello,
            device.label,
            device.serial,
        ))))
    }

    /// Its messages as events, and into the session's log.
    pub fn events(&mut self, out: &Out, frames: Vec<Frame>, events: &mut Vec<SessionEvent>) {
        for f in frames {
            if let Some(log) = &out.log {
                log.frame(self.id, &f);
            }
            if let Err(e) = self.normalizer.frame(f, events) {
                tracing::warn!("a message made here did not decode: {e}");
            }
        }
    }

    /// Its end on the timeline, unless it had one. What is open ends there.
    pub fn end(&mut self, out: &Out, at: Ts, reason: &str) -> Option<SessionEvent> {
        if !std::mem::take(&mut self.up) {
            return None;
        }
        if let Some(log) = &out.log {
            log.source_end(self.id, at, reason);
        }
        Some(SessionEvent::SourceDown { source: self.id, at, reason: reason.to_string() })
    }
}
