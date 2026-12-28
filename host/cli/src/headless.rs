//! Commands without the terminal UI (ARCHITECTURE.md §5.12): `tail`, `record` and `export`.
//! Status goes to stderr; stdout carries only data.

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, bail};
use base64::Engine;
use serde_json::json;
use tokio::sync::{mpsc, watch};
use traffic_police_adb::Adb;
use traffic_police_backends::{DemoConfig, DeviceTarget, run_device};
use traffic_police_core::SessionEvent;
use traffic_police_core::backend::{BackendCommand, ConnectionStatus};
use traffic_police_core::export::har::write_har;
use traffic_police_core::export::tail::{finished, json_line, text_line};
use traffic_police_core::filter::{BodySearch, Filter};
use traffic_police_core::fmt::Ts;
use traffic_police_core::model::{SourceId, TxnIdx, TxnKey};
use traffic_police_core::rules::RulesFile;
use traffic_police_core::session::{DeviceRecord, SessionLog, StreamSink};
use traffic_police_core::store::SessionStore;
use traffic_police_proto::frame::Frame;
use traffic_police_proto::msg::{RuleSet, RulesAck};

/// Ctrl+C and the like, once [`stop_on_signals`] listens for them (a stored permit, so none is
/// missed).
static INTERRUPT: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// Makes Ctrl+C, SIGTERM and a closed terminal (SIGHUP; on Windows the console window) end the
/// command properly (the app is told goodbye, which removes the adb forward, and files are
/// finished) instead of killing it.
pub fn stop_on_signals() {
    tokio::spawn(async {
        if tokio::signal::ctrl_c().await.is_ok() {
            INTERRUPT.notify_one();
        }
    });
    #[cfg(unix)]
    for kind in [tokio::signal::unix::SignalKind::terminate(), tokio::signal::unix::SignalKind::hangup()] {
        if let Ok(mut signal) = tokio::signal::unix::signal(kind) {
            tokio::spawn(async move {
                if signal.recv().await.is_some() {
                    INTERRUPT.notify_one();
                }
            });
        }
    }
    #[cfg(windows)]
    if let Ok(mut close) = tokio::signal::windows::ctrl_close() {
        tokio::spawn(async move {
            if close.recv().await.is_some() {
                INTERRUPT.notify_one();
            }
        });
    }
}

/// A status line on stderr. Unlike `eprintln!` it never panics: once the terminal is closed
/// writing fails, and the command still has to say goodbye and finish its files. (Tests use
/// `eprintln!`, which the test harness captures.) What the app or the device said can be in it,
/// so it goes out as a terminal can show it.
pub fn note(text: impl std::fmt::Display) {
    let text = text.to_string();
    let text = traffic_police_core::decode::doc::shown(&text);
    #[cfg(not(test))]
    let _ = writeln!(std::io::stderr(), "traffic-police: {text}");
    #[cfg(test)]
    eprintln!("traffic-police: {text}");
}

/// `500ms`, `60s` (or `60`), `5m`, `1h`.
pub fn parse_duration(s: &str) -> Result<Duration, String> {
    let bad = || format!("{s:?} is not a duration (like 60s, 5m or 1h)");
    let t = s.trim();
    let split = t.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(t.len());
    let (n, unit) = t.split_at(split);
    let n: f64 = n.parse().map_err(|_| bad())?;
    let secs = match unit {
        "ms" => n / 1000.0,
        "" | "s" => n,
        "m" | "min" => n * 60.0,
        "h" => n * 3600.0,
        _ => return Err(bad()),
    };
    Duration::try_from_secs_f64(secs).ok().filter(|d| !d.is_zero()).ok_or_else(bad)
}

/// A filter from the command line, in the filter bar's language; errors point at the problem.
pub fn parse_filter(text: &str) -> anyhow::Result<Option<Filter>> {
    Filter::parse(text).map_err(|e| {
        let start = text[..e.span.start].chars().count();
        let width = text[e.span.clone()].chars().count().max(1);
        anyhow::anyhow!("filter: {}\n  {text}\n  {}{}", e.message, " ".repeat(start), "^".repeat(width))
    })
}

/// Whether request `i` passes the filter (body searches run here, in line).
fn passes(store: &SessionStore, i: TxnIdx, filter: Option<&Filter>, now: Ts) -> bool {
    let Some(f) = filter else { return true };
    let t = store.txn(i);
    f.matches(t, now, &mut |needle| {
        let text = f.needles().get(needle).cloned().unwrap_or_default();
        Some(BodySearch::new(store, t, text).run())
    })
}

/// Where a capture comes from.
pub enum Source {
    /// An app on a device. With the project's rules file, changes to it reach the app while the
    /// capture runs, as in the UI.
    Device(Box<DeviceTarget>, Adb, Option<PathBuf>),
    /// The pretend app of `traffic-police demo` (a hidden `--demo` flag, for trying the commands
    /// and for tests), at `speed`.
    Demo(DemoConfig, f64),
}

/// A capture feeding a store, without the UI.
struct Capture {
    store: SessionStore,
    events: mpsc::Receiver<Vec<SessionEvent>>,
    commands: Option<mpsc::UnboundedSender<BackendCommand>>,
    backend: tokio::task::JoinHandle<()>,
    status: watch::Receiver<ConnectionStatus>,
    rules: Option<RulesWatch>,
    /// Why requests are not listed, as far as it was said.
    hidden: HashSet<String>,
}

/// The project's rules file while a capture runs (ARCHITECTURE.md §5.11).
struct RulesWatch {
    files: mpsc::UnboundedReceiver<RulesFile>,
    task: tokio::task::JoinHandle<()>,
    /// What the app was last sent.
    active: RuleSet,
    /// The app's last answer, once reported.
    ack: Option<RulesAck>,
}

impl RulesWatch {
    fn start(path: PathBuf, active: RuleSet) -> RulesWatch {
        let (tx, files) = mpsc::unbounded_channel();
        let task = tokio::spawn(traffic_police_tui::rules::watch(path, tx));
        RulesWatch { files, task, active, ack: None }
    }
}

impl Drop for RulesWatch {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The file read again, or never when nothing is watched.
async fn next_rules(watch: &mut Option<RulesWatch>) -> Option<RulesFile> {
    match watch {
        Some(w) => w.files.recv().await,
        None => std::future::pending().await,
    }
}

/// What ended a capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    Interrupted,
    Elapsed,
    /// The app exited (without --follow), or the connection failed.
    Ended,
    /// `each` asked to stop.
    Done,
}

impl Stop {
    fn text(self) -> &'static str {
        match self {
            Stop::Interrupted => "stopped",
            Stop::Elapsed => "time is up",
            Stop::Ended => "the capture ended",
            Stop::Done => "done",
        }
    }
}

impl Capture {
    async fn start(source: Source, sink: Option<Arc<dyn StreamSink>>) -> anyhow::Result<Capture> {
        let store = SessionStore::new();
        let ids = store.source_ids();
        let (event_tx, events) = mpsc::channel(256);
        let (command_tx, command_rx) = mpsc::unbounded_channel();
        let (status_tx, status) = watch::channel(ConnectionStatus::Waiting("looking for the device…".into()));
        let mut rules = None;
        let backend = match source {
            Source::Device(target, adb, rules_file) => {
                adb.ensure_server().await.context("traffic-police talks to devices through the adb server")?;
                rules = rules_file.map(|path| RulesWatch::start(path, target.rules.clone()));
                tokio::spawn(run_device(adb, *target, ids, event_tx, command_rx, status_tx, sink))
            }
            Source::Demo(cfg, speed) => {
                let _ = status_tx.send(ConnectionStatus::Live("the demo app".into()));
                tokio::spawn(async move {
                    traffic_police_backends::run_demo(cfg, speed, ids, event_tx, command_rx, sink).await;
                    drop(status_tx);
                })
            }
        };
        Ok(Capture { store, events, commands: Some(command_tx), backend, status, rules, hidden: HashSet::new() })
    }

    /// Runs until Ctrl+C, the duration, the backend's end, or `each` returning false; `each`
    /// has the store after every batch (to let go of what it is done with). Connection changes
    /// are reported on stderr.
    async fn run(&mut self, duration: Option<Duration>, mut each: impl FnMut(&mut SessionStore) -> bool) -> Stop {
        let deadline = duration.map(|d| tokio::time::Instant::now() + d);
        let mut status_open = true;
        let mut last = String::new();
        let status_text = |st: &ConnectionStatus| match st {
            ConnectionStatus::Live(s) => format!("capturing {s} · Ctrl+C stops"),
            ConnectionStatus::Waiting(s) => s.clone(),
            ConnectionStatus::Detached(s) => format!("detached: {s}"),
            ConnectionStatus::Failed(s) => format!("failed: {s}"),
        };
        loop {
            tokio::select! {
                batch = self.events.recv() => match batch {
                    Some(b) => {
                        self.store.apply_all(b);
                        self.report_rules_ack();
                        for why in unsaid(&self.store, &mut self.hidden) {
                            note(why);
                        }
                        if !each(&mut self.store) {
                            return Stop::Done;
                        }
                    }
                    None => {
                        // the backend's last word (the app exited, or the connection failed)
                        let text = status_text(&self.status.borrow());
                        if text != last {
                            note(&text);
                        }
                        return Stop::Ended;
                    }
                },
                changed = self.status.changed(), if status_open => {
                    if changed.is_err() {
                        // the backend ended; its last events are still in the channel
                        status_open = false;
                        continue;
                    }
                    let text = status_text(&self.status.borrow());
                    if text != last {
                        note(&text);
                        last = text;
                    }
                }
                Some(f) = next_rules(&mut self.rules) => self.rules_changed(f),
                () = INTERRUPT.notified() => return Stop::Interrupted,
                () = sleep_until(deadline) => return Stop::Elapsed,
            }
        }
    }

    /// Whether the backend gave up (a protocol mismatch, an attach that cannot work); it said
    /// why on stderr already.
    fn failed(&self) -> bool {
        matches!(*self.status.borrow(), ConnectionStatus::Failed(_))
    }

    /// The rules file was read again: a valid change goes to the app; an invalid file is
    /// reported and the rules that were active stay active.
    fn rules_changed(&mut self, f: RulesFile) {
        let Some(w) = self.rules.as_mut() else { return };
        if !f.is_valid() {
            let list: Vec<String> = f.problems.iter().map(ToString::to_string).collect();
            note(format_args!(
                "{} has problems; the rules that were active stay active:\n  {}",
                f.path.display(),
                list.join("\n  ")
            ));
            return;
        }
        if f.set == w.active {
            return;
        }
        w.active = f.set.clone();
        if let Some(tx) = &self.commands {
            let _ = tx.send(BackendCommand::SetRules(f.set.clone()));
        }
        let on = f.set.rules.iter().filter(|r| r.enabled).count();
        note(format_args!("rules read again: {on} of {} on, from {}", f.entries.len(), f.path.display()));
    }

    /// Rules the app refused (it says so in each `rules_ack`), once per answer.
    fn report_rules_ack(&mut self) {
        let Some(w) = self.rules.as_mut() else { return };
        let Some(ack) = self.store.rules_ack() else { return };
        if w.ack.as_ref() == Some(ack) {
            return;
        }
        w.ack = Some(ack.clone());
        for e in &ack.errors {
            note(format_args!("the app refused rule {}: {}", e.rule, e.message));
        }
    }

    /// Ends the capture: the backend says goodbye to the app (which removes our forward, and
    /// records the end in a session), and the last events are applied. `each` sees them too.
    async fn stop(mut self, mut each: impl FnMut(&mut SessionStore) -> bool) -> SessionStore {
        self.commands = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while let Ok(Some(batch)) = tokio::time::timeout_at(deadline, self.events.recv()).await {
            self.store.apply_all(batch);
            each(&mut self.store);
        }
        let _ = tokio::time::timeout_at(deadline, &mut self.backend).await;
        self.store
    }
}

/// Why requests of the app are not listed, once each: nothing else says that some are missing.
fn unsaid(store: &SessionStore, said: &mut HashSet<String>) -> Vec<String> {
    let mut new: Vec<String> = store.hidden_because().iter().map(|d| d.message.clone()).collect();
    new.retain(|why| said.insert(why.clone()));
    new
}

/// The requests of a capture that finished since it last looked, in the order they came: `tail`
/// prints them and `record` judges them, and then the store lets them go
/// ([`SessionStore::forget`]), so a run of a day does not keep a day of requests.
#[derive(Default)]
struct Finishing {
    /// Requests seen so far.
    seen: usize,
    /// Those not finished yet.
    open: Vec<TxnIdx>,
}

impl Finishing {
    fn take(&mut self, store: &SessionStore) -> Vec<TxnIdx> {
        self.open.extend((self.seen..store.len()).map(|i| i as TxnIdx));
        self.seen = store.len();
        let mut done = Vec::new();
        self.open.retain(|&i| {
            let end = finished(store.txn(i));
            if end {
                done.push(i);
            }
            !end
        });
        done
    }
}

async fn sleep_until(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending().await,
    }
}

/// Writes lines (to stdout); notices when the reader went away (`| head`).
pub struct Lines {
    out: Mutex<Box<dyn Write + Send>>,
    closed: AtomicBool,
}

impl Lines {
    pub fn new(out: Box<dyn Write + Send>) -> Lines {
        Lines { out: Mutex::new(out), closed: AtomicBool::new(false) }
    }

    fn write(&self, line: &dyn std::fmt::Display) {
        if self.is_closed() {
            return;
        }
        let mut out = self.out.lock().unwrap_or_else(|e| e.into_inner());
        if writeln!(out, "{line}").and_then(|()| out.flush()).is_err() {
            self.closed.store(true, Ordering::Relaxed);
        }
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }
}

/// `tail --events`: each captured message as a line, as the app sent it.
struct EventLines {
    lines: Arc<Lines>,
    bodies: bool,
}

impl StreamSink for EventLines {
    fn source(&self, source: SourceId, device: &DeviceRecord, hello: &[u8], resumed: bool, ts_offset: i64) {
        let hello: serde_json::Value = serde_json::from_slice(hello).unwrap_or_default();
        let mut v = json!({
            "v": 1, "type": "source", "source": source,
            "device": { "label": device.label, "serial": device.serial },
            "resumed": resumed, "hello": hello,
        });
        if ts_offset != 0 {
            v["ts_offset"] = json!(ts_offset);
        }
        self.lines.write(&v);
    }

    fn frame(&self, source: SourceId, f: &Frame) {
        match f {
            Frame::Json(j) => {
                let msg: serde_json::Value = serde_json::from_slice(j).unwrap_or_default();
                self.lines.write(&json!({ "v": 1, "type": "event", "source": source, "msg": msg }));
            }
            Frame::Body(c) => {
                let mut v = json!({
                    "v": 1, "type": "body", "source": source, "txn": c.txn, "dir": c.dir.as_str(),
                    "seq": c.seq, "ts": c.ts, "offset": c.offset, "len": c.data.len(),
                });
                if self.bodies {
                    v["base64"] = json!(base64::engine::general_purpose::STANDARD.encode(&c.data));
                }
                self.lines.write(&v);
            }
            Frame::Other { .. } => {}
        }
    }

    fn source_end(&self, source: SourceId, at: Ts, reason: &str) {
        self.lines.write(&json!({ "v": 1, "type": "source_end", "source": source, "ts": at, "reason": reason }));
    }
}

/// What `tail` prints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TailFormat {
    Text,
    /// PROTOCOL.md Appendix B; `bodies` adds them.
    Json {
        bodies: bool,
    },
    /// Every captured message; `bodies` adds body chunks' bytes.
    Events {
        bodies: bool,
    },
}

/// `tail`: a line per finished request that passes the filter (or per captured message), until
/// Ctrl+C, the duration, or the app's exit.
pub async fn tail(
    source: Source,
    filter: Option<Filter>,
    format: TailFormat,
    duration: Option<Duration>,
    lines: Arc<Lines>,
) -> anyhow::Result<()> {
    if let TailFormat::Events { bodies } = format {
        let sink = Arc::new(EventLines { lines: lines.clone(), bodies });
        let mut cap = Capture::start(source, Some(sink)).await?;
        // the lines come from the frames: the store needs no request once it has finished
        let mut finishing = Finishing::default();
        let mut each = |store: &mut SessionStore| {
            for i in finishing.take(store) {
                store.forget(i);
            }
            !lines.is_closed()
        };
        cap.run(duration, &mut each).await;
        let failed = cap.failed();
        cap.stop(&mut each).await;
        if failed {
            bail!("the capture failed");
        }
        return Ok(());
    }
    let mut cap = Capture::start(source, None).await?;
    let mut finishing = Finishing::default();
    let mut print = |store: &mut SessionStore| {
        let now = store.latest();
        for i in finishing.take(store) {
            if passes(store, i, filter.as_ref(), now) {
                match format {
                    TailFormat::Json { bodies } => lines.write(&json_line(store, i, now, bodies)),
                    _ => lines.write(&text_line(store, i, now)),
                }
            }
            // printed, or left out: the store needs it no more
            store.forget(i);
        }
        !lines.is_closed()
    };
    cap.run(duration, &mut print).await;
    let failed = cap.failed();
    cap.stop(&mut print).await;
    if failed {
        bail!("the capture failed");
    }
    Ok(())
}

/// `record`: a session file, written as the capture happens (with a filter: at the end, with
/// the matching requests only).
pub async fn record(
    source: Source,
    out: &Path,
    duration: Option<Duration>,
    filter: Option<Filter>,
) -> anyhow::Result<()> {
    if out.exists() {
        bail!("{} exists; choose another name", out.display());
    }
    let log = Arc::new(match &filter {
        None => SessionLog::file(out).with_context(|| format!("cannot write {}", out.display()))?,
        Some(_) => SessionLog::temporary().context("cannot create a temporary recording")?,
    });
    let mut cap = Capture::start(source, Some(log.clone() as Arc<dyn StreamSink>)).await?;
    let mut reported = 0usize;
    // a request is let go once it has finished (the log has its frames already); with a filter,
    // first judged, and remembered when it matches, with when it ran (for the device's log)
    let mut finishing = Finishing::default();
    let mut keep: HashSet<TxnKey> = HashSet::new();
    let mut span: (Ts, Ts) = (Ts::MAX, 0);
    let mut judge = |store: &SessionStore, i: TxnIdx, f: &Filter, now: Ts| {
        if passes(store, i, Some(f), now) {
            let t = store.txn(i);
            keep.insert(t.key);
            span = (span.0.min(t.start), span.1.max(t.end.unwrap_or(t.start)));
        }
    };
    let mut each = |store: &mut SessionStore| {
        if store.len() >= reported + 50 {
            reported = store.len() / 50 * 50;
            note(format_args!("{} requests so far", store.len()));
        }
        let now = store.latest();
        for i in finishing.take(store) {
            if let Some(f) = &filter {
                judge(store, i, f, now);
            }
            store.forget(i);
        }
        true
    };
    let stop = cap.run(duration, &mut each).await;
    let failed = cap.failed();
    let store = cap.stop(&mut each).await;
    match &filter {
        None => {
            log.finish(&store).with_context(|| format!("cannot finish {}", out.display()))?;
            note(format_args!("{}; recorded {} requests to {}", stop.text(), store.len(), out.display()));
        }
        Some(f) => {
            // those still open at the end are judged as they are
            let now = store.latest();
            for &i in &finishing.open {
                judge(&store, i, f, now);
            }
            let n = log
                .export_spanning(&store, out, Some(&keep), Some(span), &|| false)
                .with_context(|| format!("cannot write {}", out.display()))?;
            note(format_args!(
                "{}; recorded {n} of {} requests (those matching {:?}) to {}",
                stop.text(),
                store.len(),
                f.source,
                out.display()
            ));
        }
    }
    if failed {
        bail!("the capture failed");
    }
    Ok(())
}

/// Where `export` takes requests from.
pub enum ExportInput<'a> {
    File(&'a Path),
    Live(Box<Source>, Duration),
}

/// `export --har`: the requests of a saved session, or of a live capture, as a HAR file.
pub async fn export_har(out: &Path, input: ExportInput<'_>, filter: Option<Filter>) -> anyhow::Result<()> {
    if out.exists() {
        bail!("{} exists; choose another name", out.display());
    }
    let store = match input {
        ExportInput::File(path) => open_file(path)?,
        ExportInput::Live(source, duration) => {
            let mut cap = Capture::start(*source, None).await?;
            let stop = cap.run(Some(duration), |_| true).await;
            if cap.failed() {
                cap.stop(|_| true).await;
                bail!("the capture failed; no HAR file was written");
            }
            note(stop.text());
            cap.stop(|_| true).await
        }
    };
    let now = store.latest();
    let mut txns: Vec<TxnIdx> =
        (0..store.len() as TxnIdx).filter(|&i| passes(&store, i, filter.as_ref(), now)).collect();
    txns.sort_by_key(|&i| store.txn(i).start);
    // an entry at a time, so a big session's document is never all in memory (until 2026-10-14
    // it was built whole first: 50,000 requests made 110 MB of text and a tree of values several
    // times that); a file that is there is not replaced, and one half written is removed
    let file = std::fs::File::create_new(out).with_context(|| format!("cannot write {}", out.display()))?;
    let mut w = std::io::BufWriter::new(file);
    if let Err(e) = write_har(&store, &txns, now, &mut w, &|| false).and_then(|()| w.flush()) {
        drop(w);
        let _ = std::fs::remove_file(out);
        return Err(e).with_context(|| format!("cannot write {}", out.display()));
    }
    note(format_args!("wrote {} of {} requests to {}", txns.len(), store.len(), out.display()));
    Ok(())
}

/// A saved session or HAR file, read into a store.
fn open_file(path: &Path) -> anyhow::Result<SessionStore> {
    let mut store = SessionStore::new();
    // the events go into the store as the file is read, so its bodies can spill to disk
    let ids = store.source_ids();
    let opened = traffic_police_core::import::open_into(path, &ids, &mut |batch| store.apply_all(batch))
        .map_err(|e| anyhow::anyhow!("cannot open {}: {e}", path.display()))?;
    for s in &opened.skipped {
        note(format_args!("{}: left out {s}", path.display()));
    }
    for key in opened.pins {
        if let Some(i) = store.find(key) {
            store.set_pinned(i, true);
        }
    }
    if opened.too_large {
        note(format_args!("{} holds more than 4 GB once inflated; exporting its first 4 GB", path.display()));
    } else if opened.truncated {
        note(format_args!("{} was cut short; exporting what it holds", path.display()));
    }
    Ok(store)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use traffic_police_core::model::SourceInfo;

    /// Lines written to memory.
    #[derive(Clone, Default)]
    struct Shared(Arc<Mutex<Vec<u8>>>);

    impl Write for Shared {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Shared {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    /// The demo app, 20 times faster than real time.
    fn demo() -> Source {
        Source::Demo(DemoConfig::default(), 20.0)
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("tp-headless-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[tokio::test]
    async fn tail_prints_a_json_line_per_finished_request_that_matches() {
        let buf = Shared::default();
        let lines = Arc::new(Lines::new(Box::new(buf.clone())));
        let filter = parse_filter("method:GET").unwrap();
        let format = TailFormat::Json { bodies: true };
        tail(demo(), filter, format, Some(Duration::from_millis(800)), lines).await.unwrap();
        let text = buf.text();
        let rows: Vec<Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert!(rows.len() >= 3, "{text}");
        for r in &rows {
            assert_eq!((&r["v"], &r["type"], &r["method"]), (&json!(1), &json!("txn"), &json!("GET")), "{r}");
            assert_ne!(r["state"], "waiting");
        }
        assert!(rows.iter().any(|r| r["response"]["body"].is_object()), "bodies are included");
    }

    #[test]
    fn it_is_said_once_why_requests_are_not_listed() {
        let (mut store, mut said) = (SessionStore::new(), HashSet::new());
        let diag = |source, code: &str, message: &str| SessionEvent::Diagnostic {
            source,
            at: 0,
            level: "warn".into(),
            code: code.into(),
            message: message.into(),
        };
        // the app starts twice, and the reason is the same
        for (source, why) in [(1, vec!["its web pages cannot be read"]), (2, vec![])] {
            store.apply(SessionEvent::SourceUp(Box::new(app(source))));
            store.apply(diag(source, "webview_too_old", "its web pages cannot be read"));
            store.apply(diag(source, "something_else", "nothing is missing"));
            assert_eq!(unsaid(&store, &mut said), why);
            assert_eq!(unsaid(&store, &mut said), [""; 0]);
            store.apply(SessionEvent::SourceDown { source, at: 0, reason: "the app exited".into() });
        }
    }

    /// An app that runs, as a source.
    fn app(id: SourceId) -> SourceInfo {
        SourceInfo {
            id,
            device_label: "Pixel".into(),
            serial: None,
            package: "com.example".into(),
            process: "com.example".into(),
            pid: 1,
            instance: id.to_string(),
            part_of: None,
            mode: "attach".into(),
            api: None,
            runtime_version: None,
            capabilities: Vec::new(),
            hooks: Vec::new(),
            okhttp_version: None,
            clock: None,
            started: 0,
            ended: None,
        }
    }

    #[tokio::test]
    async fn tail_events_prints_the_source_then_its_messages() {
        let buf = Shared::default();
        let lines = Arc::new(Lines::new(Box::new(buf.clone())));
        let format = TailFormat::Events { bodies: false };
        tail(demo(), None, format, Some(Duration::from_millis(400)), lines).await.unwrap();
        let text = buf.text();
        let rows: Vec<Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(rows[0]["type"], "source", "{text}");
        assert_eq!(rows[0]["hello"]["t"], "hello");
        assert!(rows.iter().any(|r| r["type"] == "event" && r["msg"]["t"] == "req"), "{text}");
        assert!(rows.iter().any(|r| r["type"] == "body" && r.get("base64").is_none()), "{text}");
    }

    /// What `tail` and `record` do with the store: each request is let go once it has finished,
    /// so the store keeps only the requests still open (and a slot each for the others).
    #[tokio::test]
    async fn finished_requests_are_let_go() {
        let mut cap = Capture::start(demo(), None).await.unwrap();
        let mut finishing = Finishing::default();
        let mut finished = 0;
        let mut each = |store: &mut SessionStore| {
            for i in finishing.take(store) {
                finished += 1;
                store.forget(i);
            }
            true
        };
        cap.run(Some(Duration::from_millis(800)), &mut each).await;
        let store = cap.stop(&mut each).await;
        let kept: Vec<TxnIdx> = (0..store.len() as TxnIdx).filter(|&i| !store.is_forgotten(i)).collect();
        assert!(finished >= 3 && finished + kept.len() == store.len(), "{finished} + {kept:?} of {}", store.len());
        assert!(kept.iter().all(|&i| store.txn(i).state.is_open()), "only open ones are kept");
        let held: u64 = kept
            .iter()
            .flat_map(|&i| [&store.txn(i).req_body, &store.txn(i).resp_body])
            .filter_map(|m| m.id)
            .map(|id| store.bodies().held(id))
            .sum();
        assert_eq!(store.bodies().mem_bytes(), held, "the bodies of the others went with them");
    }

    #[tokio::test]
    async fn record_writes_sessions_that_reopen_and_export() {
        let dir = scratch("record");
        let all = dir.join("all.trafficpolice");
        record(demo(), &all, Some(Duration::from_millis(600)), None).await.unwrap();
        let store = open_file(&all).unwrap();
        assert!(store.len() >= 3, "{} requests", store.len());
        assert!(record(demo(), &all, Some(Duration::from_millis(100)), None).await.is_err(), "never overwrites");

        let posts = dir.join("posts.trafficpolice");
        record(demo(), &posts, Some(Duration::from_millis(600)), parse_filter("method:POST").unwrap()).await.unwrap();
        let store = open_file(&posts).unwrap();
        assert!(!store.is_empty());
        assert!(store.txns().iter().all(|t| t.method == "POST"));

        let har_path = dir.join("ok.har");
        export_har(&har_path, ExportInput::File(&all), parse_filter("status:2xx").unwrap()).await.unwrap();
        let doc: Value = serde_json::from_slice(&std::fs::read(&har_path).unwrap()).unwrap();
        let entries = doc["log"]["entries"].as_array().unwrap();
        assert!(!entries.is_empty());
        assert!(entries.iter().all(|e| e["response"]["status"].as_u64().is_some_and(|s| (200..300).contains(&s))));
        // a HAR reads back too
        let again = dir.join("again.har");
        export_har(&again, ExportInput::File(&har_path), None).await.unwrap();
        let doc2: Value = serde_json::from_slice(&std::fs::read(&again).unwrap()).unwrap();
        let urls = |d: &Value| {
            d["log"]["entries"].as_array().unwrap().iter().map(|e| e["request"]["url"].clone()).collect::<Vec<_>>()
        };
        assert_eq!(urls(&doc2), urls(&doc));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_changed_rules_file_reaches_the_app_while_a_capture_runs() {
        let dir = scratch("rules");
        let path = dir.join("rules.toml");
        let file = |on: &str| {
            format!(
                "version = 1\n[[rule]]\nid = \"slow\"\nenabled = {on}\n  [[rule.action]]\n  type = \"delay\"\n  ms = 5\n"
            )
        };
        std::fs::write(&path, file("false")).unwrap();
        let first = traffic_police_core::rules::load(&path).set;
        // a backend that keeps every rule set it is sent, and wakes the capture after each
        let (event_tx, events) = mpsc::channel(8);
        let (command_tx, mut commands) = mpsc::unbounded_channel();
        let (_status_tx, status) = watch::channel(ConnectionStatus::Live("the test app".into()));
        let sent = Arc::new(Mutex::new(Vec::new()));
        let seen = sent.clone();
        let backend = tokio::spawn(async move {
            while let Some(c) = commands.recv().await {
                if let BackendCommand::SetRules(set) = c {
                    seen.lock().unwrap().push(set);
                    let _ = event_tx.send(Vec::new()).await;
                }
            }
        });
        let mut cap = Capture {
            store: SessionStore::new(),
            events,
            commands: Some(command_tx),
            backend,
            status,
            rules: Some(RulesWatch::start(path.clone(), first.clone())),
            hidden: HashSet::new(),
        };
        // a file with a mistake is not sent, and the same rules are not sent again
        let bad = dir.join("bad.toml");
        std::fs::write(&bad, "version = 2\n").unwrap();
        cap.rules_changed(traffic_police_core::rules::load(&bad));
        cap.rules_changed(traffic_police_core::rules::load(&path));
        assert!(sent.lock().unwrap().is_empty());
        // a saved change is, while the capture runs
        let edit = path.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(600)).await;
            std::fs::write(&edit, file("true")).unwrap();
        });
        let stop = cap.run(Some(Duration::from_secs(5)), |_| sent.lock().unwrap().is_empty()).await;
        assert_eq!(stop, Stop::Done, "the change arrived before the time was up");
        let sets = sent.lock().unwrap().clone();
        assert_eq!(sets.len(), 1);
        assert_ne!(sets[0], first);
        assert!(sets[0].rules[0].enabled);
        drop(cap);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("500ms"), Ok(Duration::from_millis(500)));
        assert_eq!(parse_duration("60"), Ok(Duration::from_secs(60)));
        assert_eq!(parse_duration("1.5s"), Ok(Duration::from_millis(1500)));
        assert_eq!(parse_duration("5m"), Ok(Duration::from_secs(300)));
        assert_eq!(parse_duration("2h"), Ok(Duration::from_secs(7200)));
        for bad in ["", "s", "5x", "0s", "-1s", "1e3s"] {
            assert!(parse_duration(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn filter_errors_point_at_the_problem() {
        let f = parse_filter("method:GET status:4xx").unwrap().unwrap();
        assert_eq!(f.source, "method:GET status:4xx");
        assert!(parse_filter("").unwrap().is_none());
        let e = parse_filter("method:GET status:abc").unwrap_err().to_string();
        assert!(e.ends_with("  method:GET status:abc\n             ^^^^^^^^^^"), "{e}");
    }
}
