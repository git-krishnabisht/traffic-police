//! Session files (PROTOCOL.md §10): `TPSESS\0` and a format version byte, then a gzip stream of
//! frames: the device frames exactly as captured, and host records that say which source they
//! belong to (17), when a source ended (18), the user's annotations (19), and the device's log
//! (20). Opening a file replays it through the same normalizer as a live connection.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::BytesMut;
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use serde::Deserialize;
use serde_json::{Value, json};
use traffic_police_proto::frame::{self, Frame, kind};
use traffic_police_proto::{Decoder, msg};

use crate::event::{MarkerKind, SessionEvent, moved};
use crate::fmt::Ts;
use crate::logdawg::{Level, Line, LogInfo, LogLine, LogStore};
use crate::model::{SourceId, SourceInfo, Transaction, TxnKey};
use crate::normalize::{Control, Normalizer};
use crate::store::spill::{PrivateDir, create_file};
use crate::store::{SessionStore, SourceIds};

pub const MAGIC: &[u8; 7] = b"TPSESS\0";
pub const VERSION: u8 = 1;
/// The most of a session file that is read, inflated. The frames are gzip, and gzip inflates a
/// thousand times: a file of a few MB could hold gigabytes. What comes after this is not read,
/// and [`Opened::too_large`] says so.
pub const MAX_INFLATED: u64 = 4 << 30;
/// A recording's gzip stream is flushed at least this often.
const FLUSH_EVERY: Duration = Duration::from_secs(5);
/// A kept session's is on the disk after this long: that is what is lost when traffic-police is
/// killed.
const KEPT_FLUSH_EVERY: Duration = Duration::from_secs(1);
/// The most that the stream of a kept session holds when it is gone on with. Past it the oldest
/// requests go, until half of that is left: it would be longer with each day, and so would the
/// start.
const KEPT_MAX: u64 = 512 << 20;
/// Lines of the device's log in one frame of a session file (type 20)...
const LOG_BATCH: usize = 2000;
/// ...and at most this many bytes of them, well under the 16 MiB frame limit: a message can be
/// long, and quotes and control characters take up to six times the room once escaped (up to
/// 0.5.1 only the count was kept, and a batch of such lines stopped the program while it saved).
const LOG_BATCH_BYTES: usize = 4 << 20;

/// The device a source ran on, as the file remembers it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceRecord {
    pub label: String,
    pub serial: Option<String>,
}

enum Sink {
    /// Plain frames in a file of `folder`, for exporting later. The folder is last, so that the
    /// file in it is closed when it goes.
    Plain {
        out: BufWriter<File>,
        path: PathBuf,
        /// The file's number: each time the session is cleared, the next one begins.
        n: u32,
        folder: Folder,
    },
    /// A session file being written as the capture happens.
    File(GzEncoder<BufWriter<File>>),
    Closed,
}

/// Where a log for exporting is.
enum Folder {
    /// A private temporary one, that goes with the log.
    Temp(PrivateDir),
    /// That of a session that is kept ([`crate::kept`]).
    Kept(PathBuf),
}

impl Folder {
    fn path(&self) -> &Path {
        match self {
            Folder::Temp(dir) => dir.path(),
            Folder::Kept(dir) => dir,
        }
    }
}

/// What the stream said of the app that was attached to last, or of a part of it: a stream that
/// begins again begins with it.
struct Head {
    source: SourceId,
    /// Its record, with the device and the hello.
    record: Value,
    /// The number of its last frame.
    seq: u64,
    /// The record of its end, when it has one.
    end: Option<Value>,
}

struct Inner {
    sink: Sink,
    /// The source following device frames belong to.
    current: Option<SourceId>,
    /// The last main source and its parts.
    heads: Vec<Head>,
    last_flush: Instant,
    buf: BytesMut,
    error: Option<String>,
}

/// Something that wants the captured stream as it arrives: backends hand it each source's hello,
/// every device frame with the source it came from, and when sources end.
pub trait StreamSink: Send + Sync {
    /// A source starts (or, `resumed`, reconnects): its device and the `hello` as received. The
    /// times in it, in the frames and of the end are the device's; `ts_offset` is what they are
    /// moved by on the session's line ([`crate::event::moved`]).
    fn source(&self, source: SourceId, device: &DeviceRecord, hello: &[u8], resumed: bool, ts_offset: i64);
    /// A device frame from `source`.
    fn frame(&self, source: SourceId, f: &Frame);
    fn source_end(&self, source: SourceId, at: Ts, reason: &str);
}

/// Keeps the captured stream: backends hand it every frame, with the source it came from.
pub struct SessionLog {
    inner: Mutex<Inner>,
    /// The lock of a session that is kept: the folder is this traffic-police's until the last one
    /// that can write here is gone.
    pub(crate) lock: Option<File>,
}

fn session_record(created_wall_ms: i64) -> Value {
    json!({
        "t": "session",
        "format": VERSION,
        "created_wall_ms": created_wall_ms,
        "host": { "name": "traffic-police", "version": env!("CARGO_PKG_VERSION") },
        "filter": null,
    })
}

fn now_wall_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

/// The user's annotations: pins, and markers not tied to a source (pause, resume).
pub(crate) fn annotations(store: &SessionStore) -> Value {
    let pins: Vec<Value> = store.pinned().map(|t| json!({ "source": t.key.source, "txn": t.key.txn })).collect();
    let markers: Vec<Value> = store
        .markers()
        .iter()
        .filter(|m| m.source.is_none())
        .map(|m| json!({ "at": m.at, "kind": format!("{:?}", m.kind).to_lowercase(), "label": m.label }))
        .collect();
    json!({ "t": "annotations", "pins": pins, "markers": markers, "notes": {} })
}

impl SessionLog {
    /// A log in a private temporary directory, for exporting on request. The directory goes with
    /// the log: when an app is detached, or at exit.
    pub fn temporary() -> io::Result<SessionLog> {
        let dir = PrivateDir::create()?;
        let path = dir.path().join(stream_name(0));
        let out = BufWriter::new(create_file(&path)?);
        Ok(SessionLog::with(Sink::Plain { out, path, n: 0, folder: Folder::Temp(dir) }))
    }

    /// The log of a session that is kept in `folder`: it goes on after what is there, which
    /// `store` gets as it is read. Its sources have ended when this returns; those that capture
    /// can go on with are given, the app that was attached to last before what was read beside it.
    pub(crate) fn kept(folder: &Path, store: &mut SessionStore) -> io::Result<(SessionLog, Vec<Past>)> {
        Self::kept_within(folder, store, KEPT_MAX)
    }

    fn kept_within(folder: &Path, store: &mut SessionStore, max: u64) -> io::Result<(SessionLog, Vec<Past>)> {
        let mut streams = streams_in(folder)?;
        // (two are there when it was stopped in the moment that it began the next one, which has
        // all that is wanted of it by then: it is written first, and named after)
        let Some(mut n) = streams.pop() else {
            let path = folder.join(stream_name(0));
            let out = BufWriter::new(create_file(&path)?);
            let log = SessionLog::with(Sink::Plain { out, path, n: 0, folder: Folder::Kept(folder.into()) });
            log.record(kind::SESSION, &session_record(now_wall_ms()));
            return Ok((log, Vec::new()));
        };
        for old in streams {
            let _ = std::fs::remove_file(folder.join(stream_name(old)));
        }
        let mut path = folder.join(stream_name(n));
        let mut file = File::options().read(true).write(true).open(&path)?;
        let mut read = read_own(&mut file, store)?;
        if read.whole > max {
            let next = folder.join(stream_name(n + 1));
            let unfinished = next.with_extension("new");
            file.rewind()?;
            shorten(&mut file, read.whole, store, &read, max / 2, &unfinished)?;
            std::fs::rename(&unfinished, &next)?;
            let _ = std::fs::remove_file(std::mem::replace(&mut path, next));
            n += 1;
            *store = store.restarted();
            file = File::options().read(true).write(true).open(&path)?;
            read = read_own(&mut file, store)?;
        }
        // the end of a stream that was cut short: what comes next has to begin at a frame
        file.set_len(read.whole)?;
        file.seek(SeekFrom::End(0))?;
        let out = BufWriter::new(file);
        let log = SessionLog::with(Sink::Plain { out, path, n, folder: Folder::Kept(folder.into()) });
        log.inner.lock().unwrap_or_else(|e| e.into_inner()).heads = read.heads;
        // traffic-police was stopped before it could write how they ended
        for (source, at) in read.open {
            log.record_source_end(source, at, STOPPED);
        }
        log.flush()?;
        Ok((log, read.past))
    }

    /// A session file written as the capture happens (`traffic-police record`).
    pub fn file(path: &Path) -> io::Result<SessionLog> {
        let mut out = BufWriter::new(File::create(path)?);
        out.write_all(MAGIC)?;
        out.write_all(&[VERSION])?;
        let log = SessionLog::with(Sink::File(GzEncoder::new(out, Compression::default())));
        log.record(kind::SESSION, &session_record(now_wall_ms()));
        Ok(log)
    }

    fn with(sink: Sink) -> SessionLog {
        SessionLog {
            inner: Mutex::new(Inner {
                sink,
                current: None,
                heads: Vec::new(),
                last_flush: Instant::now(),
                buf: BytesMut::new(),
                error: None,
            }),
            lock: None,
        }
    }

    fn write(inner: &mut Inner) {
        let bytes = inner.buf.split();
        let result = match &mut inner.sink {
            Sink::Plain { out, folder, .. } => out.write_all(&bytes).and_then(|_| {
                if matches!(folder, Folder::Kept(_)) && inner.last_flush.elapsed() >= KEPT_FLUSH_EVERY {
                    inner.last_flush = Instant::now();
                    out.flush()
                } else {
                    Ok(())
                }
            }),
            Sink::File(gz) => gz.write_all(&bytes).and_then(|_| {
                if inner.last_flush.elapsed() >= FLUSH_EVERY {
                    inner.last_flush = Instant::now();
                    gz.flush()
                } else {
                    Ok(())
                }
            }),
            Sink::Closed => Ok(()),
        };
        if let Err(e) = result {
            Self::failed(inner, e.to_string());
        }
    }

    /// Something could not be recorded: logged, the first such problem kept.
    fn failed(inner: &mut Inner, e: String) {
        if inner.error.is_none() {
            tracing::warn!("session log: {e}");
            inner.error = Some(e);
        }
    }

    fn record(&self, kind: u8, v: &Value) {
        self.record_raw(kind, &serde_json::to_vec(v).expect("serializable"));
    }

    /// A host record whose JSON is `payload`; one over the frame limit is left out.
    fn record_raw(&self, kind: u8, payload: &[u8]) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match frame::encode_raw(kind, payload, &mut inner.buf) {
            Ok(()) => Self::write(&mut inner),
            Err(e) => Self::failed(&mut inner, format!("a record left out: {e}")),
        }
    }

    /// A source starts (or, `resumed`, reconnects): its device, the `hello` as received, and what
    /// its times are moved by.
    pub fn record_source(&self, source: SourceId, device: &DeviceRecord, hello: &[u8], resumed: bool, ts_offset: i64) {
        let hello: Value = serde_json::from_slice(hello).unwrap_or(Value::Null);
        let mut v = json!({
            "t": "source",
            "source": source,
            "device": { "label": device.label, "serial": device.serial },
            "hello": hello,
            "resumed": resumed,
        });
        if ts_offset != 0 {
            v["ts_offset"] = json!(ts_offset);
        }
        self.record(kind::SOURCE, &v);
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.current = Some(source);
        head_of(&mut inner.heads, source, v);
    }

    /// A device frame from `source`.
    pub fn record_frame(&self, source: SourceId, f: &Frame) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.current != Some(source) {
            // a short source record switches without repeating the hello
            let json = serde_json::to_vec(&json!({ "t": "source", "source": source })).expect("serializable");
            if frame::encode_raw(kind::SOURCE, &json, &mut inner.buf).is_ok() {
                inner.current = Some(source);
            }
        }
        if let Some(seq) = seq_of(f)
            && let Some(head) = inner.heads.iter_mut().find(|h| h.source == source)
        {
            head.seq = head.seq.max(seq);
        }
        // a device frame was decoded within the limit; a backend's own (Flutter) might not be
        if let Err(e) = frame::encode(f, &mut inner.buf) {
            Self::failed(&mut inner, format!("a frame left out: {e}"));
        }
        Self::write(&mut inner);
    }

    pub fn record_source_end(&self, source: SourceId, at: Ts, reason: &str) {
        let end = json!({ "t": "source_end", "source": source, "ts": at, "reason": reason });
        self.record(kind::SOURCE_END, &end);
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(head) = inner.heads.iter_mut().find(|h| h.source == source) {
            head.end = Some(end);
        }
    }

    /// What was recorded is in the file after this.
    pub fn flush(&self) -> io::Result<()> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.last_flush = Instant::now();
        match &mut inner.sink {
            Sink::Plain { out, .. } => out.flush(),
            Sink::File(gz) => gz.flush(),
            Sink::Closed => Ok(()),
        }
    }

    /// The session was cleared at `at` (on its own line of time): what was recorded goes, from
    /// the disk too, and the stream begins again with the app that is attached to. (Until
    /// 2026-12-29 the file of a session that was saved after it still held all of that.) A session
    /// file that is written as the capture happens stays as it is.
    pub fn clear(&self, at: Ts) -> io::Result<()> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Inner { sink: Sink::Plain { out, path, n, folder }, current, heads, .. } = &mut *inner else {
            return Ok(());
        };
        let mut buf = BytesMut::new();
        let mut put = |kind, v: &Value| -> io::Result<()> {
            frame::encode_raw(kind, &serde_json::to_vec(v)?, &mut buf).map_err(io::Error::other)
        };
        put(kind::SESSION, &session_record(now_wall_ms()))?;
        for h in heads {
            h.record["cleared"] = json!({ "seq": h.seq, "ts": at });
            put(kind::SOURCE, &h.record)?;
            if let Some(end) = &h.end {
                put(kind::SOURCE_END, end)?;
            }
        }
        // whole before it has its name, so that one that has it can be gone on with
        let next = folder.path().join(stream_name(*n + 1));
        let unfinished = next.with_extension("new");
        let mut file = create_file(&unfinished)?;
        file.write_all(&buf)?;
        std::fs::rename(&unfinished, &next)?;
        *out = BufWriter::new(file);
        *n += 1;
        *current = None;
        let _ = std::fs::remove_file(std::mem::replace(path, next));
        Ok(())
    }

    /// Ends a recording: the device's log (when it was read), the annotations, then the end of
    /// the gzip stream.
    pub fn finish(&self, store: &SessionStore) -> io::Result<()> {
        log_records(store, None, |record| {
            self.record_raw(kind::LOG, record);
            Ok(())
        })?;
        self.record(kind::ANNOTATIONS, &annotations(store));
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match std::mem::replace(&mut inner.sink, Sink::Closed) {
            Sink::File(gz) => gz.finish()?.flush(),
            Sink::Plain { mut out, .. } => out.flush(),
            Sink::Closed => Ok(()),
        }
    }

    /// Writes a session file from a temporary log: the stream so far (only the frames of `keep`
    /// when given, plus those that belong to no request), then the store's annotations. Returns
    /// how many requests it holds.
    pub fn export(&self, store: &SessionStore, out: &Path, keep: Option<&HashSet<TxnKey>>) -> io::Result<usize> {
        self.export_until(store, out, keep, &|| false)
    }

    /// [`SessionLog::export`], asking `stop` as it goes (between two pieces of the stream, and
    /// two records of the log); when it says so the export ends with an error of kind
    /// `Interrupted`, and the file is left unfinished.
    pub fn export_until(
        &self,
        store: &SessionStore,
        out: &Path,
        keep: Option<&HashSet<TxnKey>>,
        stop: &dyn Fn() -> bool,
    ) -> io::Result<usize> {
        // the device's log: all of it, or with some requests the lines from the first's start to
        // the last's end
        let span = keep.map(|keep| {
            let kept = store.txns().iter().filter(|t| keep.contains(&t.key));
            kept.fold((Ts::MAX, 0), |(a, b), t| (a.min(t.start), b.max(t.end.unwrap_or(t.start))))
        });
        self.export_spanning(store, out, keep, span, stop)
    }

    /// [`SessionLog::export_until`], given the time the requests of `keep` span (`record
    /// --filter` lets requests go as it writes them, so the store no longer has them all).
    pub fn export_spanning(
        &self,
        store: &SessionStore,
        out: &Path,
        keep: Option<&HashSet<TxnKey>>,
        span: Option<(Ts, Ts)>,
        stop: &dyn Fn() -> bool,
    ) -> io::Result<usize> {
        let stopped = || io::Error::new(io::ErrorKind::Interrupted, "stopped");
        // (opened before anything else can happen to it: the session may be cleared meanwhile)
        let stream = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            match &mut inner.sink {
                Sink::Plain { out, path, .. } => {
                    out.flush()?;
                    File::open(path)?
                }
                _ => return Err(io::Error::other("only a temporary log can be exported")),
            }
        };
        let mut w = BufWriter::new(File::create(out)?);
        w.write_all(MAGIC)?;
        w.write_all(&[VERSION])?;
        let mut gz = GzEncoder::new(w, Compression::default());
        let mut buf = BytesMut::new();
        frame::encode_raw(kind::SESSION, &serde_json::to_vec(&session_record(now_wall_ms()))?, &mut buf)
            .map_err(io::Error::other)?;
        gz.write_all(&buf)?;
        copy_stream(stream, keep, &mut gz, stop)?;
        log_records(store, span, |record| {
            if stop() {
                return Err(stopped());
            }
            buf.clear();
            frame::encode_raw(kind::LOG, record, &mut buf).map_err(io::Error::other)?;
            gz.write_all(&buf)
        })?;
        buf.clear();
        frame::encode_raw(kind::ANNOTATIONS, &serde_json::to_vec(&annotations(store))?, &mut buf)
            .map_err(io::Error::other)?;
        gz.write_all(&buf)?;
        gz.finish()?.flush()?;
        Ok(keep.map_or(store.len(), HashSet::len))
    }
}

/// Copies the frames of a stream: all of them, or with `keep` only those of its requests, and
/// those that belong to no request. The stream's own first record is left out.
fn copy_stream(
    stream: impl Read,
    keep: Option<&HashSet<TxnKey>>,
    out: &mut impl Write,
    stop: &dyn Fn() -> bool,
) -> io::Result<()> {
    copy_frames(stream, out, stop, |f, source| match (keep, source, txn_of(f)) {
        (Some(keep), Some(source), Some(txn)) => keep.contains(&TxnKey { source, txn }),
        _ => !matches!(f, Frame::Other { kind: kind::SESSION, .. }),
    })
}

/// Copies the first `len` bytes of a kept session's stream to a new file, without the oldest
/// requests: the newest stay, about `room` bytes of them, and those that are pinned. What belongs
/// to no request (samples for the graph) goes with those of its time.
fn shorten(stream: &mut File, len: u64, store: &SessionStore, read: &Own, room: u64, to: &Path) -> io::Result<()> {
    let size = |t: &Transaction| {
        let bodies = t.req_body.captured + t.resp_body.captured + t.delivered_body.as_ref().map_or(0, |b| b.captured);
        let messages: u64 = t.ws.messages.iter().map(|m| m.len + 200).sum();
        2_000 + bodies + messages
    };
    let mut keep = HashSet::new();
    let (mut used, mut from) = (0u64, Ts::MAX);
    for t in store.txns().iter().rev() {
        used = used.saturating_add(size(t));
        if used <= room {
            from = from.min(t.start);
        } else if !t.pinned {
            continue;
        }
        keep.insert(t.key);
    }
    let last = read.heads.iter().map(|h| h.source);
    let sources: HashSet<SourceId> = keep.iter().map(|k| k.source).chain(last).collect();
    let mut by: HashMap<SourceId, i64> = HashMap::new();
    let mut out = BufWriter::new(create_file(to)?);
    copy_frames(stream.take(len), &mut out, &|| false, |f, source| match f {
        Frame::Other { kind: kind::SESSION, .. } => true,
        Frame::Other { kind: kind::SOURCE, payload } => {
            if let (Some(id), Ok(SourceRecord { hello: Some(_), ts_offset, .. })) =
                (source, serde_json::from_slice(payload))
            {
                by.insert(id, ts_offset);
            }
            source.is_some_and(|s| sources.contains(&s))
        }
        Frame::Other { payload, .. } => {
            serde_json::from_slice::<SourceProbe>(payload).is_ok_and(|p| sources.contains(&p.source))
        }
        _ => {
            let Some(source) = source.filter(|s| sources.contains(s)) else { return false };
            match (txn_of(f), f) {
                (Some(txn), _) => keep.contains(&TxnKey { source, txn }),
                (None, Frame::Json(j)) => serde_json::from_slice::<TsProbe>(j)
                    .is_ok_and(|p| p.ts.saturating_add_signed(by.get(&source).copied().unwrap_or(0)) >= from),
                (None, _) => false,
            }
        }
    })?;
    out.flush()
}

/// Copies the frames of a stream that `wanted` says yes to, given the source each is of.
fn copy_frames(
    mut stream: impl Read,
    out: &mut impl Write,
    stop: &dyn Fn() -> bool,
    mut wanted: impl FnMut(&Frame, Option<SourceId>) -> bool,
) -> io::Result<()> {
    let mut decoder = Decoder::new();
    let mut chunk = vec![0u8; 256 * 1024];
    let mut buf = BytesMut::new();
    let mut current: Option<SourceId> = None;
    loop {
        if stop() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "stopped"));
        }
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Ok(());
        }
        decoder.push(&chunk[..n]);
        while let Some(f) = decoder.next_frame().map_err(io::Error::other)? {
            if let Frame::Other { kind: kind::SOURCE, payload } = &f
                && let Ok(v) = serde_json::from_slice::<SourceProbe>(payload)
            {
                current = Some(v.source);
            }
            if wanted(&f, current) {
                buf.clear();
                frame::encode(&f, &mut buf).map_err(io::Error::other)?;
                out.write_all(&buf)?;
            }
        }
    }
}

/// The device's log as session file records (type 20), each handed to `emit` as its JSON: what
/// the reader knew in the first, then the lines (in `span` when given) in batches of at most
/// [`LOG_BATCH`] lines and [`LOG_BATCH_BYTES`]. Nothing when the log was not read. A line that
/// alone is over the byte limit (only a file made elsewhere could have one) is left out.
fn log_records(
    store: &SessionStore,
    span: Option<(Ts, Ts)>,
    mut emit: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let logs = store.logs();
    if logs.is_empty() && logs.info().package.is_none() {
        return Ok(());
    }
    emit(&log_info(logs)?)?;
    let within = |l: &Line| span.is_none_or(|(a, b)| (a..=b).contains(&l.ts));
    log_lines(logs.iter_from(logs.first_id()).filter(within), emit)
}

/// What the reader of the log knew, as a record.
pub(crate) fn log_info(logs: &LogStore) -> io::Result<Vec<u8>> {
    let info = logs.info();
    let mut processes: Vec<(u32, &str)> = logs.processes().collect();
    processes.sort_unstable();
    let record = json!({
        "t": "log",
        "info": { "device": info.device, "package": info.package, "uid": info.uid, "processes": processes },
        "lines": [],
    });
    Ok(serde_json::to_vec(&record)?)
}

/// Lines of the log as records, in batches.
pub(crate) fn log_lines<'a>(
    all: impl Iterator<Item = Line<'a>>,
    mut emit: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    const HEAD: &[u8] = br#"{"t":"log","lines":["#;
    const TAIL: &[u8] = b"]}";
    let mut record = HEAD.to_vec();
    let mut lines = 0;
    for l in all {
        let line = json!([l.ts, l.wall_ms, l.pid, l.tid, l.uid, l.level.letter(), l.buffer, l.tag, l.message]);
        let line = serde_json::to_vec(&line)?;
        if HEAD.len() + line.len() + TAIL.len() > LOG_BATCH_BYTES {
            tracing::warn!("a log line of {} bytes left out of the session file", line.len());
            continue;
        }
        if lines == LOG_BATCH || record.len() + 1 + line.len() + TAIL.len() > LOG_BATCH_BYTES {
            record.extend_from_slice(TAIL);
            emit(&record)?;
            record.truncate(HEAD.len());
            lines = 0;
        }
        if lines > 0 {
            record.push(b',');
        }
        record.extend_from_slice(&line);
        lines += 1;
    }
    if lines > 0 {
        record.extend_from_slice(TAIL);
        emit(&record)?;
    }
    Ok(())
}

/// `[ts, wall_ms, pid, tid, uid, level, buffer, tag, message]`.
type LineRecord = (Ts, i64, u32, u32, Option<u32>, char, u8, String, String);

/// A log record of lines only, as this program writes them.
#[derive(Deserialize)]
struct LogRecord {
    #[serde(default)]
    info: Option<serde::de::IgnoredAny>,
    lines: Vec<LineRecord>,
}

/// The lines of such a record; none for one that is something else, or has something else in it.
/// (Three times as fast as looking at each of its values, and a log is long.)
fn log_lines_of(payload: &[u8]) -> Option<Vec<LogLine>> {
    let r: LogRecord = serde_json::from_slice(payload).ok()?;
    if r.info.is_some() {
        return None;
    }
    let line = |(ts, wall_ms, pid, tid, uid, level, buffer, tag, message): LineRecord| {
        let level = Level::parse(level.encode_utf8(&mut [0; 4]))?;
        Some(LogLine { ts, wall_ms, pid, tid, uid, level, buffer, tag, message })
    };
    r.lines.into_iter().map(line).collect()
}

/// A line of a log record, `[ts, wall_ms, pid, tid, uid, level, buffer, tag, message]`; `None`
/// for one that is not (a file from someone else may hold anything).
fn log_line(v: &Value) -> Option<LogLine> {
    let a = v.as_array().filter(|a| a.len() == 9)?;
    let num = |i: usize| a[i].as_u64();
    let small = |i: usize| num(i).and_then(|n| u32::try_from(n).ok());
    Some(LogLine {
        ts: num(0)?,
        wall_ms: a[1].as_i64()?,
        pid: small(2)?,
        tid: small(3)?,
        uid: if a[4].is_null() { None } else { Some(small(4)?) },
        level: Level::parse(a[5].as_str()?)?,
        buffer: u8::try_from(num(6)?).ok()?,
        tag: a[7].as_str()?.to_string(),
        message: a[8].as_str()?.to_string(),
    })
}

impl StreamSink for SessionLog {
    fn source(&self, source: SourceId, device: &DeviceRecord, hello: &[u8], resumed: bool, ts_offset: i64) {
        self.record_source(source, device, hello, resumed, ts_offset);
    }
    fn frame(&self, source: SourceId, f: &Frame) {
        self.record_frame(source, f);
    }
    fn source_end(&self, source: SourceId, at: Ts, reason: &str) {
        self.record_source_end(source, at, reason);
    }
}

#[derive(Deserialize)]
struct SourceProbe {
    source: SourceId,
}

#[derive(Deserialize)]
struct TxnProbe {
    #[serde(default)]
    txn: Option<u64>,
}

#[derive(Deserialize)]
struct SeqProbe {
    #[serde(default)]
    seq: Option<u64>,
}

#[derive(Deserialize)]
struct TsProbe {
    ts: Ts,
}

#[derive(Deserialize)]
struct RefProbe {
    txn: u64,
    #[serde(default, rename = "ref")]
    reference: Option<String>,
}

/// The number of a device frame, if it has one. What writes them, the app's side and this one,
/// puts it near the start, so that is where it is looked for: the frame is not parsed for it.
fn seq_of(f: &Frame) -> Option<u64> {
    const NAME: &[u8] = b"\"seq\":";
    match f {
        Frame::Body(c) => Some(c.seq),
        Frame::Json(j) => {
            let start = &j[..j.len().min(64)];
            if let Some(at) = start.windows(NAME.len()).position(|w| w == NAME) {
                let rest = &start[at + NAME.len()..];
                // (a number that goes on after what was looked at is not read from here)
                if let Some(n) = rest.iter().position(|b| !b.is_ascii_digit()).filter(|n| *n > 0) {
                    return std::str::from_utf8(&rest[..n]).ok()?.parse().ok();
                }
            }
            serde_json::from_slice::<SeqProbe>(j).ok()?.seq
        }
        Frame::Other { .. } => None,
    }
}

/// `record` is the newest that says which app `source` is, or which part of it.
fn head_of(heads: &mut Vec<Head>, source: SourceId, record: Value) {
    if let Some(head) = heads.iter_mut().find(|h| h.source == source) {
        (head.record, head.end) = (record, None);
        return;
    }
    // Another app, or its next process: what was before it is over. (The same process may be read in
    // another mode than last time, which comes to what is there of it.)
    let mode = |r: &Value| r["hello"]["runtime"]["mode"].clone();
    let pid = |r: &Value| r["hello"]["app"]["pid"].clone();
    if record["hello"]["part_of"].is_null()
        && heads.iter().any(|h| pid(&h.record) != pid(&record) || mode(&h.record) == mode(&record))
    {
        heads.clear();
    }
    heads.retain(|h| mode(&h.record) != mode(&record));
    heads.push(Head { source, record, seq: 0, end: None });
}

/// The request a device frame belongs to, if any.
fn txn_of(f: &Frame) -> Option<u64> {
    match f {
        Frame::Body(c) => Some(c.txn),
        Frame::Json(j) => serde_json::from_slice::<TxnProbe>(j).ok()?.txn,
        Frame::Other { .. } => None,
    }
}

/// A session file, read back.
#[derive(Debug, Default)]
pub struct Opened {
    /// What a live connection would have produced, in order.
    pub events: Vec<SessionEvent>,
    /// Pinned requests, with source ids as assigned while reading.
    pub pins: Vec<TxnKey>,
    pub created_wall_ms: Option<i64>,
    /// The file ended mid-stream (a recording that did not finish); everything before is kept.
    pub truncated: bool,
    /// The file holds more than [`MAX_INFLATED`] once inflated: what comes before is kept, the
    /// rest was not read.
    pub too_large: bool,
    /// What could not be read (HAR entries without a date or URL), for a note.
    pub skipped: Vec<String>,
}

#[derive(Deserialize)]
struct SourceRecord {
    source: SourceId,
    #[serde(default)]
    device: Option<DeviceJson>,
    #[serde(default)]
    hello: Option<msg::Hello>,
    #[serde(default)]
    resumed: bool,
    /// What the source's times are moved by: the device was started again before it.
    #[serde(default)]
    ts_offset: i64,
    /// The session was cleared, and what is here comes after that.
    #[serde(default)]
    cleared: Option<Cleared>,
}

/// Where a source was when its session was cleared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct Cleared {
    /// The number of its last frame before that.
    #[serde(default)]
    pub seq: u64,
    /// When it was, on the session's line of time.
    #[serde(default)]
    pub ts: Ts,
}

#[derive(Deserialize)]
struct DeviceJson {
    label: String,
    #[serde(default)]
    serial: Option<String>,
}

#[derive(Deserialize)]
struct EndRecord {
    source: SourceId,
    ts: Ts,
    #[serde(default)]
    reason: String,
}

#[derive(Deserialize)]
struct Annotations {
    #[serde(default)]
    pins: Vec<PinRecord>,
    #[serde(default)]
    markers: Vec<MarkerRecord>,
}

#[derive(Deserialize)]
struct PinRecord {
    source: SourceId,
    txn: u64,
}

#[derive(Deserialize)]
struct MarkerRecord {
    at: Ts,
    kind: String,
    #[serde(default)]
    label: String,
}

impl MarkerRecord {
    fn event(self) -> SessionEvent {
        let kind = match self.kind.as_str() {
            "pause" => MarkerKind::Pause,
            "resume" => MarkerKind::Resume,
            _ => MarkerKind::Note,
        };
        SessionEvent::Marker { source: None, at: self.at, kind, label: self.label }
    }
}

/// Whether `path` starts like a session file.
pub fn is_session_file(path: &Path) -> bool {
    let mut head = [0u8; 7];
    File::open(path).and_then(|mut f| f.read_exact(&mut head)).is_ok() && &head == MAGIC
}

/// Reads a session file into events; sources get fresh ids from `ids`.
pub fn open(path: &Path, ids: &SourceIds) -> io::Result<Opened> {
    read(BufReader::new(File::open(path)?), ids)
}

/// Reads a session file, handing its events to `sink` a batch at a time as they are read (see
/// [`read_into`]).
pub fn open_into(path: &Path, ids: &SourceIds, sink: &mut dyn FnMut(Vec<SessionEvent>)) -> io::Result<Opened> {
    read_into(BufReader::new(File::open(path)?), ids, sink)
}

/// Reads a session file's bytes into events (see [`open`]). Nothing in them is trusted: a file
/// from someone else may be damaged or made up (the fuzz target `session_file` feeds it noise).
pub fn read(file: impl Read, ids: &SourceIds) -> io::Result<Opened> {
    let mut events = Vec::new();
    let mut opened = read_into(file, ids, &mut |batch| events.extend(batch))?;
    opened.events = events;
    Ok(opened)
}

/// Reads a session file's bytes as [`read`] does, handing the events to `sink` a batch at a time
/// as the file is inflated, so that a store can take them (and spill their bodies) as they come:
/// the file is never in memory whole, inflated or as events (up to 0.5.1 it was inflated into
/// one buffer, with no limit). The returned [`Opened`] has no events.
pub fn read_into(file: impl Read, ids: &SourceIds, sink: &mut dyn FnMut(Vec<SessionEvent>)) -> io::Result<Opened> {
    read_within(file, ids, sink, MAX_INFLATED)
}

/// [`read_into`], reading at most `max` bytes of the inflated stream.
fn read_within(
    mut file: impl Read,
    ids: &SourceIds,
    sink: &mut dyn FnMut(Vec<SessionEvent>),
    max: u64,
) -> io::Result<Opened> {
    let mut head = [0u8; 8];
    file.read_exact(&mut head).map_err(|_| io::Error::other("not a traffic-police session file"))?;
    if &head[..7] != MAGIC {
        return Err(io::Error::other("not a traffic-police session file"));
    }
    if head[7] != VERSION {
        return Err(io::Error::other(format!(
            "session file format {} (this traffic-police reads format {VERSION}; update it)",
            head[7]
        )));
    }
    let mut gz = GzDecoder::new(file);
    let mut decoder = Decoder::new();
    let mut piece = vec![0u8; 256 * 1024];
    let mut reader = Reader::new(ids);
    let mut inflated = 0u64;
    loop {
        let n = match gz.read(&mut piece) {
            Ok(0) => break,
            Ok(n) => n,
            // a recording cut short ends without the gzip trailer: keep what decodes
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof || e.kind() == io::ErrorKind::InvalidInput => {
                reader.out.truncated = true;
                break;
            }
            Err(e) => {
                if inflated == 0 {
                    return Err(e);
                }
                reader.out.truncated = true;
                break;
            }
        };
        let room = usize::try_from(max - inflated).unwrap_or(usize::MAX);
        decoder.push(&piece[..n.min(room)]);
        inflated += n.min(room) as u64;
        if !reader.frames(&mut decoder) {
            break;
        }
        if !reader.events.is_empty() {
            sink(std::mem::take(&mut reader.events));
        }
        if n > room {
            reader.out.too_large = true;
            break;
        }
    }
    // the annotations come last in a file (the last ones win): their markers, then
    reader.events.append(&mut reader.markers);
    if !reader.events.is_empty() {
        sink(std::mem::take(&mut reader.events));
    }
    Ok(reader.out)
}

/// A source of a session that is kept, as capture goes on with it.
#[derive(Debug, Clone)]
pub struct Past {
    pub source: SourceId,
    pub device: DeviceRecord,
    /// What its app said of itself last.
    pub hello: msg::Hello,
    /// What its times are moved by ([`crate::event::moved`]).
    pub ts_offset: i64,
    /// The number of the last frame that is here.
    pub last_seq: u64,
    /// The last time that is known of the device, by its own clock then.
    pub clock: Ts,
    /// The last time that its app's capture gave as now. (`clock` may be of a log line or a web
    /// page, whose times are converted and can be a little ahead of the device.)
    pub said: Ts,
    pub cleared: Option<Cleared>,
    /// Its requests, in their order.
    pub txns: Vec<Arc<Transaction>>,
    /// Their numbers by what the app's VM service or its web page calls them (only of a source
    /// that was made from what these say).
    pub refs: HashMap<String, u64>,
}

impl Past {
    /// The highest number of a request, and of a call.
    pub fn last_numbers(&self) -> (u64, u64) {
        let last = |n: fn(&Transaction) -> u64| self.txns.iter().map(|t| n(t)).max().unwrap_or(0);
        (last(|t| t.key.txn), last(|t| t.call.unwrap_or(0)))
    }
}

/// How a source ended that has no end in its stream: traffic-police was stopped.
const STOPPED: &str = "traffic-police was stopped";

/// A stream's file by its number.
fn stream_name(n: u32) -> String {
    format!("stream-{n}.bin")
}

/// The numbers of the streams in a kept session's folder, in their order.
fn streams_in(folder: &Path) -> io::Result<Vec<u32>> {
    let number = |name: &str| name.strip_prefix("stream-")?.strip_suffix(".bin")?.parse::<u32>().ok();
    let mut all: Vec<u32> = Vec::new();
    for e in std::fs::read_dir(folder)?.flatten() {
        let name = e.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with("stream-") && name.ends_with(".new") {
            let _ = std::fs::remove_file(e.path());
        }
        all.extend(number(name));
    }
    all.sort_unstable();
    Ok(all)
}

/// Reads frames that were appended to a file of a kept session's own, its log lines, into
/// `store`; how many bytes of it are whole frames.
pub(crate) fn read_lines(file: &mut File, store: &mut SessionStore) -> io::Result<u64> {
    Ok(read_own(file, store)?.whole)
}

/// Gives a kept session its annotations back.
pub(crate) fn annotate(store: &mut SessionStore, annotations: &Value) {
    let Ok(a) = serde_json::from_value::<Annotations>(annotations.clone()) else { return };
    for p in &a.pins {
        if let Some(i) = store.find(TxnKey { source: p.source, txn: p.txn }) {
            store.set_pinned(i, true);
        }
    }
    store.apply_all(a.markers.into_iter().map(MarkerRecord::event));
}

/// What was read of a stream of this computer's own.
struct Own {
    /// How many of its bytes are whole frames.
    whole: u64,
    heads: Vec<Head>,
    past: Vec<Past>,
    /// The sources whose end was missing, and when the last thing was heard of each, by its own
    /// device's clock.
    open: Vec<(SourceId, Ts)>,
}

/// Reads the plain frames of a kept session into `store`. The numbers of the sources in it are
/// the session's own, and stay.
fn read_own(file: &mut File, store: &mut SessionStore) -> io::Result<Own> {
    let ids = store.source_ids();
    let mut reader = Reader::new(&ids);
    reader.own = true;
    let mut decoder = Decoder::new();
    let mut piece = vec![0u8; 256 * 1024];
    let (mut read, mut whole) = (0u64, 0u64);
    loop {
        let n = file.read(&mut piece)?;
        if n == 0 {
            break;
        }
        decoder.push(&piece[..n]);
        read += n as u64;
        let more = reader.frames(&mut decoder);
        // (the last frame's beginning waits in the decoder for the rest; one that cannot be read
        // on has nothing left)
        whole = if more { read - decoder.buffered() as u64 } else { whole + reader.taken };
        reader.taken = 0;
        store.apply_all(reader.events.drain(..));
        if !more {
            break;
        }
    }
    let Reader { normalizers, heads, last, mut refs, .. } = reader;
    let latest = store.latest();
    let mut open = Vec::new();
    let ends: Vec<SourceId> = store.sources().filter(|s| s.ended.is_none()).map(|s| s.id).collect();
    // (parts first, as when a connection is closed)
    for id in ends.into_iter().rev() {
        store.apply(SessionEvent::SourceDown { source: id, at: latest, reason: STOPPED.into() });
        let by = last.get(&id).map_or(0, |(_, _, by, _)| *by);
        open.push((id, latest.saturating_add_signed(-by)));
    }
    let mut past = Vec::new();
    for h in &heads {
        let (Some((hello, device, ts_offset, cleared)), Some(n)) = (last.get(&h.source), normalizers.get(&h.source))
        else {
            continue;
        };
        past.push(Past {
            source: h.source,
            device: device.clone(),
            hello: hello.clone(),
            ts_offset: *ts_offset,
            last_seq: n.last_seq(),
            clock: latest.saturating_add_signed(-ts_offset),
            said: store.source(h.source).and_then(|s| s.clock).map_or(0, |(ts, _)| moved(ts, -ts_offset)),
            cleared: *cleared,
            txns: store.txns().iter().filter(|t| t.key.source == h.source).cloned().collect(),
            refs: refs.remove(&h.source).unwrap_or_default(),
        });
    }
    Ok(Own { whole, heads, past, open })
}

/// What reading a session file has found so far.
struct Reader<'a> {
    ids: &'a SourceIds,
    /// The stream is one that this computer kept for itself: its sources keep their numbers.
    own: bool,
    /// The bytes of the frames that were taken from the decoder.
    taken: u64,
    /// What the last records said of the app that was attached to last (only of an own stream).
    heads: Vec<Head>,
    last: HashMap<SourceId, (msg::Hello, DeviceRecord, i64, Option<Cleared>)>,
    refs: HashMap<SourceId, HashMap<String, u64>>,
    out: Opened,
    /// Events not handed on yet.
    events: Vec<SessionEvent>,
    /// The markers of the last annotations record.
    markers: Vec<SessionEvent>,
    map: HashMap<SourceId, SourceId>,
    normalizers: HashMap<SourceId, Normalizer>,
    current: Option<SourceId>,
}

impl<'a> Reader<'a> {
    fn new(ids: &'a SourceIds) -> Self {
        Reader {
            ids,
            own: false,
            taken: 0,
            heads: Vec::new(),
            last: HashMap::new(),
            refs: HashMap::new(),
            out: Opened::default(),
            events: Vec::new(),
            markers: Vec::new(),
            map: HashMap::new(),
            normalizers: HashMap::new(),
            current: None,
        }
    }

    /// The frames `decoder` holds; false when the stream can no longer be read.
    fn frames(&mut self, decoder: &mut Decoder) -> bool {
        loop {
            let held = decoder.buffered();
            let next = decoder.next_frame();
            if next.as_ref().is_ok_and(Option::is_some) || next.as_ref().is_err_and(|e| !e.is_fatal()) {
                self.taken += (held - decoder.buffered()) as u64;
            }
            match next {
                Ok(Some(f)) => self.frame(f),
                Ok(None) => return true,
                Err(e) if e.is_fatal() => {
                    self.out.truncated = true;
                    return false;
                }
                Err(_) => continue,
            }
        }
    }

    fn frame(&mut self, f: Frame) {
        match f {
            Frame::Other { kind: kind::SESSION, payload } => {
                self.out.created_wall_ms =
                    serde_json::from_slice::<Value>(&payload).ok().and_then(|v| v["created_wall_ms"].as_i64());
            }
            Frame::Other { kind: kind::SOURCE, payload } => {
                let Ok(r) = serde_json::from_slice::<SourceRecord>(&payload) else { return };
                self.current = Some(r.source);
                if let Some(hello) = r.hello {
                    let id = match (r.resumed, self.map.get(&r.source)) {
                        (true, Some(&id)) => id,
                        _ => {
                            let id = if self.own { r.source } else { self.ids.next() };
                            self.map.insert(r.source, id);
                            let seq = r.cleared.filter(|_| self.own).map_or(0, |c| c.seq);
                            self.normalizers.insert(r.source, Normalizer::resume_after(id, seq));
                            id
                        }
                    };
                    let (label, serial) =
                        r.device.map_or((String::from("recorded device"), None), |d| (d.label, d.serial));
                    if self.own {
                        self.ids.past(id);
                        let device = DeviceRecord { label: label.clone(), serial: serial.clone() };
                        self.last.insert(id, (hello.clone(), device, r.ts_offset, r.cleared));
                        if let Ok(record) = serde_json::from_slice(&payload) {
                            head_of(&mut self.heads, id, record);
                        }
                    }
                    let mut info = SourceInfo::from_hello(id, &hello, label, serial);
                    if r.resumed {
                        info.started = info.clock.map_or(info.started, |(ts, _)| ts);
                    }
                    info.move_by(r.ts_offset);
                    if let Some(n) = self.normalizers.get_mut(&r.source) {
                        n.move_by(r.ts_offset);
                    }
                    self.events.push(SessionEvent::SourceUp(Box::new(info)));
                }
            }
            Frame::Other { kind: kind::SOURCE_END, payload } => {
                if let Ok(r) = serde_json::from_slice::<EndRecord>(&payload)
                    && let Some(n) = self.normalizers.get(&r.source)
                {
                    let at = n.moved(r.ts);
                    self.events.push(SessionEvent::SourceDown { source: n.source(), at, reason: r.reason });
                    if let Some(head) = self.heads.iter_mut().find(|h| h.source == r.source) {
                        head.end = serde_json::from_slice(&payload).ok();
                    }
                }
            }
            Frame::Other { kind: kind::ANNOTATIONS, payload } => {
                // the last one wins: its pins, and its markers (a file made up of the same
                // record many times would otherwise add them each time)
                if let Ok(a) = serde_json::from_slice::<Annotations>(&payload) {
                    self.out.pins = a
                        .pins
                        .iter()
                        .filter_map(|p| self.map.get(&p.source).map(|&source| TxnKey { source, txn: p.txn }))
                        .collect();
                    self.markers = a.markers.into_iter().map(MarkerRecord::event).collect();
                }
            }
            Frame::Other { kind: kind::LOG, payload } => {
                if let Some(lines) = log_lines_of(&payload) {
                    if !lines.is_empty() {
                        self.events.push(SessionEvent::Logs(lines));
                    }
                    return;
                }
                let Ok(v) = serde_json::from_slice::<Value>(&payload) else { return };
                if let Some(info) = v.get("info").filter(|i| i.is_object()) {
                    let text = |k: &str| info[k].as_str().map(str::to_string);
                    let processes = info["processes"]
                        .as_array()
                        .map(|ps| {
                            ps.iter()
                                .filter_map(|p| Some((u32::try_from(p[0].as_u64()?).ok()?, p[1].as_str()?.to_string())))
                                .collect()
                        })
                        .unwrap_or_default();
                    self.events.push(SessionEvent::LogInfo(Box::new(LogInfo {
                        device: text("device"),
                        package: text("package"),
                        uid: info["uid"].as_u64().and_then(|u| u32::try_from(u).ok()),
                        processes,
                        status: None,
                    })));
                }
                let lines: Vec<LogLine> =
                    v["lines"].as_array().map(|ls| ls.iter().filter_map(log_line).collect()).unwrap_or_default();
                if !lines.is_empty() {
                    self.events.push(SessionEvent::Logs(lines));
                }
            }
            Frame::Other { .. } => {}
            device => {
                let Some(n) = self.current.and_then(|c| self.normalizers.get_mut(&c)) else { return };
                if self.own
                    && let Frame::Json(j) = &device
                    && j.starts_with(b"{\"t\":\"req\"")
                    && let Ok(RefProbe { txn, reference: Some(r) }) = serde_json::from_slice(j)
                {
                    self.refs.entry(n.source()).or_default().insert(r, txn);
                }
                match n.frame(device, &mut self.events) {
                    Ok(Some(Control::Hello(_))) | Ok(_) => {}
                    Err(e) => tracing::debug!("session file: {e}"),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use traffic_police_proto::{BodyChunk, BodyDir};

    use crate::model::TxnState;

    fn hello(pid: u32, ts: u64) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "t": "hello", "protocol": 1, "runtime": { "version": "0.1.0", "mode": "library" },
            "instance": format!("inst-{pid}"),
            "app": { "package": "com.example", "process": "com.example", "pid": pid },
            "device": { "api": 36 }, "clock": { "ts": ts, "wall_ms": 1_790_000_000_000i64 },
        }))
        .unwrap()
    }

    fn json_frame(v: Value) -> Frame {
        Frame::Json(Bytes::from(serde_json::to_vec(&v).unwrap()))
    }

    fn request(log: &SessionLog, source: SourceId, txn: u64, seq: u64) {
        let url = format!("https://api.example.app/{txn}");
        log.frame(
            source,
            &json_frame(json!({ "t": "req", "seq": seq, "ts": 10 + seq, "txn": txn, "method": "GET", "url": url })),
        );
        log.frame(
            source,
            &json_frame(json!({ "t": "resp", "seq": seq + 1, "ts": 20 + seq, "txn": txn, "status": 200 })),
        );
        let chunk = BodyChunk {
            seq: seq + 2,
            txn,
            dir: BodyDir::Response,
            ts: 21 + seq,
            offset: 0,
            data: Bytes::from_static(b"{\"ok\":true}"),
        };
        log.frame(source, &Frame::Body(chunk));
        log.frame(source, &json_frame(json!({ "t": "done", "seq": seq + 3, "ts": 30 + seq, "txn": txn })));
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("tp-session-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn store_of(opened: &Opened) -> SessionStore {
        let mut s = SessionStore::new();
        for e in &opened.events {
            s.apply(e.clone());
        }
        s
    }

    fn device() -> DeviceRecord {
        DeviceRecord { label: "Pixel 8 [emulator-5554]".into(), serial: Some("emulator-5554".into()) }
    }

    /// The hello of what is read beside the capture of `pid`.
    fn part_hello(mode: &str, pid: u32, ts: u64) -> Vec<u8> {
        let mut v: Value = serde_json::from_slice(&hello(pid, ts)).unwrap();
        v["part_of"] = v["instance"].clone();
        v["instance"] = json!(format!("{mode}-{pid}"));
        v["runtime"]["mode"] = json!(mode);
        serde_json::to_vec(&v).unwrap()
    }

    /// Opens the session that is kept in `dir`.
    fn kept(dir: &Path) -> (SessionLog, SessionStore, Vec<Past>) {
        let mut store = SessionStore::new();
        let (log, past) = SessionLog::kept(dir, &mut store).unwrap();
        (log, store, past)
    }

    fn files(dir: &Path) -> Vec<String> {
        let mut all: Vec<String> =
            std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        all.sort();
        all
    }

    /// Traffic-police was closed, and is opened again: what was captured is there, under the same
    /// numbers, and with what capture needs to go on. What comes then is added to it.
    #[test]
    fn a_kept_session_goes_on() {
        let dir = scratch("kept");
        let (log, store, past) = kept(&dir);
        assert!(store.is_empty() && past.is_empty());
        log.source(0, &device(), &hello(100, 5), false, 0);
        request(&log, 0, 1, 1);
        log.source_end(0, 60, "the app exited");
        // the device was started again, and the app: what comes after it is moved
        log.source(1, &device(), &hello(200, 7), false, 1_000);
        request(&log, 1, 7, 1);
        log.source(2, &device(), &part_hello("flutter", 200, 1_009), false, 0);
        log.frame(
            2,
            &json_frame(json!({ "t": "req", "seq": 1, "ts": 1_010, "txn": 4, "call": 9, "method": "GET",
                                "url": "https://api.example.app/dart", "ref": "isolates/1/3" })),
        );
        log.source_end(2, 1_020, "traffic-police quit");
        log.source_end(1, 55, "traffic-police quit");
        drop(log);

        let (log, store, past) = kept(&dir);
        let rows = |s: &SessionStore| s.txns().iter().map(|t| (t.key.source, t.key.txn, t.state)).collect::<Vec<_>>();
        let before = [(0, 1, TxnState::Complete), (1, 7, TxnState::Complete), (2, 4, TxnState::Detached)];
        assert_eq!(rows(&store), before);
        assert!(store.sources().all(|s| s.ended.is_some()), "nothing is attached to yet");
        assert_eq!(store.source_ids().next(), 3, "the next source comes after them");
        let known: Vec<_> = past.iter().map(|p| (p.source, p.last_seq, p.ts_offset, p.last_numbers())).collect();
        assert_eq!(known, [(1, 4, 1_000, (7, 0)), (2, 1, 0, (4, 9))], "the last process, and what is read beside it");
        assert_eq!((past[0].hello.instance.as_str(), past[0].device.clone()), ("inst-200", device()));
        assert_eq!((past[0].clock, past[0].said), (55, 7), "by the device's own clock");
        assert_eq!(past[1].refs, HashMap::from([("isolates/1/3".to_string(), 4)]));

        // the same process again: it goes on in its source
        log.source(1, &device(), &hello(200, 90), true, 1_000);
        request(&log, 1, 8, 5);
        drop(log);
        let (_, store, past) = kept(&dir);
        assert_eq!(rows(&store), [&before[..], &[(1, 8, TxnState::Complete)]].concat());
        assert_eq!((past[0].last_seq, past[1].last_seq), (8, 1));
        assert_eq!(files(&dir), ["stream-0.bin"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Traffic-police was killed, or the computer lost its power, in the middle of a frame: what
    /// is whole stays, what was attached gets the end that nobody wrote, and the stream goes on
    /// at the right place.
    #[test]
    fn a_kept_session_that_was_cut_short_goes_on_too() {
        let dir = scratch("cut");
        let (log, ..) = kept(&dir);
        log.source(0, &device(), &hello(100, 5), false, 300);
        request(&log, 0, 1, 1);
        request(&log, 0, 2, 5);
        drop(log);
        let path = dir.join("stream-0.bin");
        let whole = std::fs::read(&path).unwrap();
        for cut in [1, 3, 30, 70] {
            std::fs::write(&path, &whole[..whole.len() - cut]).unwrap();
            let (log, store, past) = kept(&dir);
            assert_eq!(store.len(), 2, "cut by {cut}");
            assert_eq!(store.txn(1).state, TxnState::Detached, "its end is what was lost");
            let ended = store.source(0).unwrap().ended.clone();
            assert_eq!(ended, Some((store.latest(), STOPPED.to_string())));
            assert_eq!(past[0].clock + 300, store.latest());
            request(&log, 0, 3, 9);
            drop(log);
            let (_, again, _) = kept(&dir);
            assert_eq!(again.len(), 3);
            assert_eq!(again.txn(2).state, TxnState::Complete);
            assert_eq!(again.source(0).unwrap().ended, ended, "the end is in the stream now");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A session that is gone on with day after day does not grow without end: past the limit the
    /// oldest requests go, but for those that are pinned, with what was read at their time.
    #[test]
    fn a_kept_session_that_is_too_long_loses_its_oldest() {
        let dir = scratch("long");
        let open = |max| {
            let mut store = SessionStore::new();
            let (log, past) = SessionLog::kept_within(&dir, &mut store, max).unwrap();
            (log, store, past)
        };
        let traffic =
            |seq: u64| json!({ "t": "traffic", "seq": seq, "ts": 10 + seq, "since": seq, "rx": seq, "tx": 1 });
        let (log, ..) = open(u64::MAX);
        for source in 0..3u32 {
            log.source(source, &device(), &hello(100 + source, 5), false, i64::from(source) * 10_000);
            for i in 0..20u64 {
                request(&log, source, i, 5 * i + 1);
                log.frame(source, &json_frame(traffic(5 * i + 5)));
            }
            log.source_end(source, 200, "the app exited");
        }
        drop(log);
        let len = |n: u32| std::fs::metadata(dir.join(format!("stream-{n}.bin"))).unwrap().len();
        let whole = len(0);
        assert_eq!((open(whole).1.len(), files(&dir)), (60, vec!["stream-0.bin".to_string()]), "not over it");

        // room for the last 25 (each counts for 2,000 bytes and its body)
        let keys = |s: &SessionStore| s.txns().iter().map(|t| (t.key.source, t.key.txn)).collect::<Vec<_>>();
        let mut store = SessionStore::new();
        let mut file = File::open(dir.join("stream-0.bin")).unwrap();
        let read = read_own(&mut file, &mut store).unwrap();
        store.set_pinned(2, true);
        file.rewind().unwrap();
        shorten(&mut file, read.whole, &store, &read, 25 * 2_011, &dir.join("short")).unwrap();
        let mut short = SessionStore::new();
        let read = read_own(&mut File::open(dir.join("short")).unwrap(), &mut short).unwrap();
        let newest = (15..20).map(|i| (1, i)).chain((0..20).map(|i| (2, i)));
        assert_eq!(keys(&short), [(0, 2)].into_iter().chain(newest).collect::<Vec<_>>());
        assert_eq!(short.sources().map(|s| s.id).collect::<Vec<_>>(), [0, 1, 2]);
        assert_eq!((read.past.len(), read.past[0].last_seq), (1, 100));
        std::fs::remove_file(dir.join("short")).unwrap();

        // as it is done when it is opened: in a file of its own, and with room for more after it
        let (log, store, past) = open(16_000);
        assert_eq!((files(&dir), past[0].source), (vec!["stream-1.bin".to_string()], 2));
        assert_eq!(keys(&store), (17..20).map(|i| (2, i)).collect::<Vec<_>>());
        assert_eq!(store.sources().map(|s| s.id).collect::<Vec<_>>(), [2]);
        assert!(len(1) < 4_000, "{}", len(1));
        request(&log, 2, 90, 101);
        drop(log);
        assert_eq!(open(16_000).1.len(), 4);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// `x` clears a session for good: its file begins again too, with the app that is attached to.
    /// What is saved after that has only what came since. (Until 2026-12-29 it had everything.)
    #[test]
    fn a_cleared_session_is_cleared_on_the_disk_too() {
        let dir = scratch("cleared");
        let saved = |log: &SessionLog, store: &SessionStore| {
            let path = dir.join("a.trafficpolice");
            log.export(store, &path, None).unwrap();
            let opened = open(&path, &SourceIds::default()).unwrap();
            let s = store_of(&opened);
            let urls: Vec<String> = s.txns().iter().map(|t| t.url.raw.clone()).collect();
            (urls, s.sources().map(|s| s.pid).collect::<Vec<_>>())
        };
        let folder = dir.join("kept");
        std::fs::create_dir_all(&folder).unwrap();
        for log in [kept(&folder).0, SessionLog::temporary().unwrap()] {
            log.source(0, &device(), &hello(100, 5), false, 0);
            request(&log, 0, 1, 1);
            log.source_end(0, 60, "the app exited");
            log.source(1, &device(), &hello(200, 70), false, 0);
            request(&log, 1, 1, 1);
            log.clear(110).unwrap();
            request(&log, 1, 2, 5);
            let store = SessionStore::new();
            assert_eq!(saved(&log, &store), (vec!["https://api.example.app/2".to_string()], vec![200]));
            log.clear(120).unwrap();
            assert_eq!(saved(&log, &store), (vec![], vec![200]));
        }
        assert_eq!(files(&folder), ["stream-2.bin"], "the files before it are gone");
        // what comes next is what was not here before it was cleared
        let (log, store, past) = kept(&folder);
        assert!(store.is_empty());
        assert_eq!((past.len(), past[0].last_seq), (1, 8));
        assert_eq!(past[0].cleared, Some(Cleared { seq: 8, ts: 120 }));
        // stopped in the moment that the next file began: that one is whole
        drop(log);
        std::fs::write(folder.join("stream-1.bin"), b"what was cleared").unwrap();
        std::fs::write(folder.join("stream-3.new"), b"half").unwrap();
        let (_, store, past) = kept(&folder);
        assert_eq!((store.len(), past.len(), files(&folder)), (0, 1, vec!["stream-2.bin".to_string()]));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The number of a frame is found without parsing it, where what writes them puts it; and
    /// where it is not there, all the same.
    #[test]
    fn the_number_of_a_frame() {
        let of = |s: &str| seq_of(&Frame::Json(Bytes::copy_from_slice(s.as_bytes())));
        assert_eq!(of(r#"{"t":"req","seq":12,"ts":5}"#), Some(12));
        assert_eq!(of(r#"{"seq":7}"#), Some(7));
        assert_eq!(of(r#"{"t":"diag","seq": 3,"ts":5}"#), Some(3));
        assert_eq!(of(r#"{"t":"pong","id":1}"#), None);
        assert_eq!(of(r#"{"t":"diag","message":"\"seq\":5","seq":9}"#), Some(9));
        let far = format!(r#"{{"t":"req","url":"{}","seq":41}}"#, "x".repeat(80));
        assert_eq!(of(&far), Some(41));
        // over the edge of what is looked at
        for n in 30..64 {
            let s = format!(r#"{{"t":"{}","seq":123456}}"#, "x".repeat(n));
            assert_eq!(of(&s), Some(123_456), "{n}");
        }
        assert_eq!(of(r#"{"t":"x","seq":99999999999999999999999}"#), None);
        assert_eq!(of("not json"), None);
    }

    /// The device was started again between two processes of the app, and its clock with it: the
    /// file says what the times after it are moved by, and they come after the ones before.
    #[test]
    fn times_from_after_a_restart_of_the_device_come_later() {
        let dir = scratch("restart");
        let path = dir.join("a.trafficpolice");
        let device = DeviceRecord { label: "Pixel 8 [emulator-5554]".into(), serial: Some("emulator-5554".into()) };
        let log = SessionLog::file(&path).unwrap();
        log.source(1, &device, &hello(4242, 500), false, 0);
        request(&log, 1, 1, 1);
        log.source_end(1, 600, "the device was disconnected");
        log.source(2, &device, &hello(2050, 7), false, 1_000);
        request(&log, 2, 1, 1);
        // the connection was lost for a moment
        log.source(2, &device, &hello(2050, 40), true, 1_000);
        request(&log, 2, 2, 5);
        log.source_end(2, 90, "the app exited");
        // not from us: no offset makes a time that cannot be
        log.source(3, &device, &hello(1, 7), false, i64::MIN);
        log.source(4, &device, &hello(2, 7), false, i64::MAX);
        log.finish(&SessionStore::new()).unwrap();

        let s = store_of(&open(&path, &SourceIds::default()).unwrap());
        let of = |pid: u32| s.sources().find(|x| x.pid == pid).unwrap();
        let (first, second) = (of(4242), of(2050));
        assert_eq!((first.started, first.ended.as_ref().unwrap().0), (500, 600));
        assert_eq!((second.started, second.clock.unwrap().0), (1_040, 1_040), "since it went on");
        assert_eq!(second.ended.as_ref().unwrap().0, 1_090);
        let times: Vec<(u64, u64)> =
            s.txns().iter().filter(|t| t.key.source == second.id).map(|t| (t.req_at, t.end.unwrap())).collect();
        assert!(times.len() == 2 && times.iter().all(|&(a, b)| 1_000 < a && a < b && b < 1_090), "{times:?}");
        assert_eq!((of(1).started, of(2).started), (0, msg::MAX_DEVICE_TS));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_recording_reopens_with_sources_requests_bodies_and_markers() {
        let dir = scratch("rec");
        let path = dir.join("a.trafficpolice");
        let device = DeviceRecord { label: "Pixel 8 [emulator-5554]".into(), serial: Some("emulator-5554".into()) };
        let log = SessionLog::file(&path).unwrap();
        log.source(1, &device, &hello(4242, 5), false, 0);
        request(&log, 1, 1, 1);
        log.source(2, &device, &hello(5151, 50), false, 0);
        request(&log, 2, 1, 1);
        request(&log, 1, 2, 5);
        // the app's counters, which have what traffic-police moved over one of its sockets
        let counters = |seq, ts, rx, tx| json!({ "t": "traffic", "seq": seq, "ts": ts, "rx": rx, "tx": tx });
        log.frame(1, &json_frame(counters(9, 60, 7_000, 3_000)));
        let own = json!({ "t": "own_traffic", "seq": 5, "ts": 70, "since": 65, "rx": 158, "tx": 106, "messages": 2 });
        log.frame(2, &json_frame(own));
        log.frame(1, &json_frame(counters(10, 90, 7_000 + 900 + 262, 3_000 + 210)));
        log.source_end(1, 100, "the app exited");
        // the recorder's own store, with a pin
        let mut live = SessionStore::new();
        live.apply(SessionEvent::Marker {
            source: None,
            at: 60,
            kind: MarkerKind::Pause,
            label: "recording paused".into(),
        });
        log.finish(&live).unwrap();

        let opened = open(&path, &SourceIds::default()).unwrap();
        assert!(!opened.truncated);
        let s = store_of(&opened);
        assert_eq!(s.len(), 3);
        assert_eq!(s.sources().count(), 2);
        let first = s.sources().find(|x| x.pid == 4242).unwrap();
        assert_eq!(first.ended.as_ref().map(|e| e.1.as_str()), Some("the app exited"));
        assert_eq!(first.device_label, "Pixel 8 [emulator-5554]");
        let t = s.txn(s.find(TxnKey { source: first.id, txn: 2 }).unwrap());
        assert_eq!(t.resp.as_ref().unwrap().status, 200);
        assert_eq!(&s.body_bytes(&t.resp_body)[..], b"{\"ok\":true}");
        assert!(s.markers().iter().any(|m| m.label == "recording paused"));
        assert_eq!(s.traffic().app_total(), (900, 0));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The recording of an app that is detached goes at once; a file that is being written from
    /// it holds it until then.
    #[test]
    fn a_temporary_recording_goes_with_its_log() {
        let log = std::sync::Arc::new(SessionLog::temporary().unwrap());
        let device = DeviceRecord { label: "demo".into(), serial: None };
        log.source(1, &device, &hello(7, 5), false, 0);
        let dir = match &log.inner.lock().unwrap().sink {
            Sink::Plain { path, .. } => path.parent().unwrap().to_path_buf(),
            _ => unreachable!(),
        };
        assert!(dir.join("stream-0.bin").exists());
        let export = log.clone();
        drop(log);
        assert!(dir.exists());
        drop(export);
        assert!(!dir.exists());
    }

    #[test]
    fn export_keeps_chosen_requests_and_pins_and_survives_truncation() {
        let dir = scratch("export");
        let device = DeviceRecord { label: "demo".into(), serial: None };
        let log = SessionLog::temporary().unwrap();
        // the UI's store and the log share source ids, as with a live backend
        let mut store = SessionStore::new();
        let src = store.source_ids().next();
        log.source(src, &device, &hello(7, 5), false, 0);
        request(&log, src, 1, 1);
        request(&log, src, 2, 5);
        let everything = dir.join("everything.trafficpolice");
        log.export(&store, &everything, None).unwrap();
        for e in open(&everything, &SourceIds::default()).unwrap().events {
            store.apply(e);
        }
        let two = store.find(TxnKey { source: src, txn: 2 }).unwrap();
        store.set_pinned(two, true);
        // only request 2, with its pin
        let path = dir.join("pinned.trafficpolice");
        let keep: HashSet<TxnKey> = [TxnKey { source: src, txn: 2 }].into_iter().collect();
        assert_eq!(log.export(&store, &path, Some(&keep)).unwrap(), 1);
        let opened = open(&path, &SourceIds::default()).unwrap();
        assert_eq!(store_of(&opened).len(), 1, "only the kept request");
        assert_eq!(opened.pins, vec![TxnKey { source: 0, txn: 2 }]);
        // cut a file short: what decodes is kept
        let bytes = std::fs::read(&everything).unwrap();
        let cut = dir.join("cut.trafficpolice");
        std::fs::write(&cut, &bytes[..bytes.len() - 20]).unwrap();
        let opened = open(&cut, &SourceIds::default()).unwrap();
        assert!(opened.truncated);
        assert!(!opened.events.is_empty());
        assert!(!is_session_file(&dir.join("missing")));
        assert!(is_session_file(&cut));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A long recording is read a piece at a time: its events come in batches as the file is
    /// inflated, so the store takes them as they come; cut short or past the limit, what came
    /// before is kept.
    #[test]
    fn a_file_is_read_in_pieces_up_to_the_limit() {
        let dir = scratch("pieces");
        let path = dir.join("long.trafficpolice");
        let device = DeviceRecord { label: "demo".into(), serial: None };
        let log = SessionLog::file(&path).unwrap();
        log.source(1, &device, &hello(7, 5), false, 0);
        for txn in 1..=2000 {
            request(&log, 1, txn, txn * 5);
            let chunk = BodyChunk {
                seq: txn * 5 + 4,
                txn,
                dir: BodyDir::Request,
                ts: 10 + txn * 5,
                offset: 0,
                data: Bytes::from(format!("{txn:01000}")),
            };
            log.frame(1, &Frame::Body(chunk));
        }
        log.finish(&SessionStore::new()).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let (mut batches, mut events) = (0, 0);
        let opened = read_into(&bytes[..], &SourceIds::default(), &mut |b| {
            batches += 1;
            events += b.len();
        })
        .unwrap();
        assert!(batches > 5 && events > 10_000, "{batches} batches, {events} events");
        assert!(!opened.truncated && !opened.too_large && opened.events.is_empty());
        // read up to 1 MB inflated: the requests in it, and the file is said to hold more
        let mut store = SessionStore::new();
        let ids = store.source_ids();
        let part = read_within(&bytes[..], &ids, &mut |b| store.apply_all(b), 1 << 20).unwrap();
        assert!(part.too_large && !part.truncated);
        assert!((100..2000).contains(&store.len()), "{}", store.len());
        let t = store.txn(5);
        assert_eq!(store.body_bytes(&t.req_body).len(), 1000);
        // cut in the middle: what decodes before the cut is kept
        let mut store = SessionStore::new();
        let ids = store.source_ids();
        let cut = read_into(&bytes[..bytes.len() / 2], &ids, &mut |b| store.apply_all(b)).unwrap();
        assert!(cut.truncated && !cut.too_large);
        assert!((100..2000).contains(&store.len()), "{}", store.len());
        assert_eq!(MAX_INFLATED, 4 << 30, "as the UI and the headless commands say");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A file of a few KB that inflates to megabytes (the same record over and over): reading
    /// stops at the limit, and the annotations' markers are the last record's only.
    #[test]
    fn a_gzip_bomb_stops_at_the_limit() {
        let record = json!({ "t": "annotations", "pins": [], "markers": [{ "at": 5, "kind": "note", "label": "x" }] });
        let record = serde_json::to_vec(&record).unwrap();
        let mut frames = BytesMut::new();
        for _ in 0..200_000 {
            frame::encode_raw(kind::ANNOTATIONS, &record, &mut frames).unwrap();
        }
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(&frames).unwrap();
        let file = [MAGIC.as_slice(), &[VERSION], &gz.finish().unwrap()].concat();
        assert!(file.len() * 100 < frames.len(), "{} of {}", file.len(), frames.len());
        let mut events = Vec::new();
        let opened = read_within(&file[..], &SourceIds::default(), &mut |b| events.extend(b), 1 << 20).unwrap();
        assert!(opened.too_large);
        assert_eq!(events.len(), 1, "one marker, the last record's: {events:?}");
        // read whole, the same one marker
        let opened = read(&file[..], &SourceIds::default()).unwrap();
        assert!(!opened.too_large);
        assert_eq!(opened.events.len(), 1);
    }

    #[test]
    fn the_devices_log_goes_into_the_file_and_comes_back() {
        let dir = scratch("log");
        let device = DeviceRecord { label: "demo".into(), serial: None };
        let log = SessionLog::temporary().unwrap();
        let mut store = SessionStore::new();
        let src = store.source_ids().next();
        log.source(src, &device, &hello(7, 5), false, 0);
        request(&log, src, 1, 1);
        let line = |ts: Ts, uid: Option<u32>, level: Level, tag: &str, message: &str| LogLine {
            ts,
            wall_ms: 1_790_000_000_000 + ts as i64,
            pid: 7,
            tid: 9,
            uid,
            level,
            buffer: 0,
            tag: tag.into(),
            message: message.into(),
        };
        let lines = vec![
            line(8, Some(10_234), Level::Debug, "OkHttp", "--> GET https://api.example.app/1"),
            line(15, None, Level::Error, "AndroidRuntime", "FATAL EXCEPTION: main\n\tat a.B(B.kt:1) \"quoted\" ✓"),
            line(90, Some(1000), Level::Warn, "ActivityManager", "after the request"),
        ];
        store.apply(SessionEvent::LogInfo(Box::new(LogInfo {
            device: Some("demo".into()),
            package: Some("com.example".into()),
            uid: Some(10_234),
            processes: vec![(7, "com.example".into())],
            status: Some("reading the log of demo".into()),
        })));
        store.apply(SessionEvent::Logs(lines.clone()));
        let path = dir.join("with-log.trafficpolice");
        log.export(&store, &path, None).unwrap();
        let back = store_of(&open(&path, &SourceIds::default()).unwrap());
        let logs = back.logs();
        let read: Vec<LogLine> = logs
            .iter_from(logs.first_id())
            .map(|l| LogLine {
                ts: l.ts,
                wall_ms: l.wall_ms,
                pid: l.pid,
                tid: l.tid,
                uid: l.uid,
                level: l.level,
                buffer: l.buffer,
                tag: l.tag.to_string(),
                message: l.message.to_string(),
            })
            .collect();
        assert_eq!(read, lines, "every field, the text as it was");
        assert_eq!(
            (logs.package(), logs.uid(), logs.process(7)),
            (Some("com.example"), Some(10_234), Some("com.example"))
        );
        assert_eq!(logs.info().status, None, "a file's log is not being read");
        // only some requests (from a store that has them): the lines from the first one's start
        // to the last one's end
        let keep: HashSet<TxnKey> = [TxnKey { source: src, txn: 1 }].into_iter().collect();
        let path = dir.join("some.trafficpolice");
        log.export(&back, &path, Some(&keep)).unwrap();
        let some = store_of(&open(&path, &SourceIds::default()).unwrap());
        let tags: Vec<String> = some.logs().iter_from(0).map(|l| l.tag.to_string()).collect();
        assert_eq!(tags, ["AndroidRuntime"], "the line at 15, within the request's 11..31");
        // a log line that is not one is left out; the rest of its batch stays
        assert!(log_line(&json!([1, 2, 3])).is_none());
        assert!(log_line(&json!([1, 2, 3, 4, null, "loud", 0, "t", "m"])).is_none());
        assert!(log_line(&json!([1, 2, 3, 4, null, "W", 0, "t", "m"])).is_some());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 2,000 lines whose escaped JSON is over the 16 MiB frame limit (up to 0.5.1 saving them
    /// stopped the program): the records stay under the byte limit, and every line comes back.
    #[test]
    fn long_escaped_log_lines_are_batched_by_bytes_too() {
        let dir = scratch("escaped");
        let device = DeviceRecord { label: "demo".into(), serial: None };
        let log = SessionLog::temporary().unwrap();
        let mut store = SessionStore::new();
        let src = store.source_ids().next();
        log.source(src, &device, &hello(7, 5), false, 0);
        // a control character is escaped as \u0001: 9 KB a line, 18 MB for the 2,000
        let message = "\u{1}".repeat(1500);
        let lines: Vec<LogLine> = (0..2000)
            .map(|i| LogLine {
                ts: 10 + i,
                wall_ms: 1_790_000_000_000,
                pid: 7,
                tid: 7,
                uid: None,
                level: Level::Info,
                buffer: 0,
                tag: "Escaped".into(),
                message: message.clone(),
            })
            .collect();
        store.apply(SessionEvent::Logs(lines));
        let mut sizes = Vec::new();
        log_records(&store, None, |r| {
            sizes.push(r.len());
            Ok(())
        })
        .unwrap();
        assert!(sizes.len() >= 6 && sizes.iter().all(|&n| n <= LOG_BATCH_BYTES), "{sizes:?}");
        let path = dir.join("escaped.trafficpolice");
        log.export(&store, &path, None).unwrap();
        let back = store_of(&open(&path, &SourceIds::default()).unwrap());
        assert_eq!(back.logs().len(), 2000);
        assert!(back.logs().iter_from(0).all(|l| l.message == message));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
