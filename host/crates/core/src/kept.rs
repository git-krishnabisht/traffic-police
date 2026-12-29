//! Sessions that are kept between runs (ARCHITECTURE.md §5.19): what was captured of an app, the
//! device's log and how the UI was left stay on this computer when traffic-police is closed, and
//! the next one that attaches to the app goes on with them. (Until 0.5.3 they were gone when it
//! was closed.)
//!
//! Each app has a folder of its own for each device it was attached to on, that only the user may
//! read:
//!
//! - `stream-<n>.bin`: what was captured, as frames ([`SessionLog`]);
//! - `log-<n>.bin`: the lines of the device's log, as frames, in parts: the oldest part goes when
//!   there is more than `[logdawg] keep` allows;
//! - `session.json`: whose it is, when it was used, how the UI was left, and the user's marks;
//! - `lock`: held by the traffic-police that has it open. (A file of its own: on Windows nobody
//!   else can read a file that is locked.)
//!
//! The first two only grow, so that nothing is left to be written when traffic-police is closed,
//! and little is lost when it is killed.

use std::fs::{self, File, TryLockError};
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::BytesMut;
use serde_json::{Value, json};
use traffic_police_proto::frame::{self, kind};

use crate::fmt::Ts;
use crate::logdawg::LogStore;
use crate::session::{self, Past, SessionLog};
use crate::store::SessionStore;
use crate::store::spill::create_file;

/// The format of the files. A session of another one is not gone on with.
const FORMAT: u64 = 1;
/// The log's lines are in so many parts, and one more that is being written.
const LOG_PARTS: u64 = 4;
/// `session.json` says when the session was used, and is written again after this long for it.
const USED_EVERY: Duration = Duration::from_secs(60);
const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// Where the sessions are.
#[derive(Debug, Clone)]
pub struct Shelf {
    dir: PathBuf,
}

/// A session that is kept: begun, or read back.
pub struct Kept {
    pub log: Arc<SessionLog>,
    /// What was captured so far, and the log. Nothing in it is attached.
    pub store: SessionStore,
    /// What capture goes on with ([`Past`]).
    pub past: Vec<Past>,
    /// How the UI was left, as it said to [`Saved::save`]; null in a new session.
    pub left: Value,
    /// How long ago that was, by this computer's clock.
    pub away: Duration,
    pub saved: Arc<Saved>,
}

/// The folder of a session that this traffic-police has open.
pub struct Saved {
    dir: PathBuf,
    process: String,
    serial: Option<String>,
    lines: Mutex<Lines>,
    /// What `session.json` says, and since when.
    state: Mutex<(State, Instant)>,
    /// (With the folder's lock: it goes last.)
    log: Arc<SessionLog>,
}

/// What [`Saved::save`] is to write beside what was captured ([`state`]).
pub struct State {
    /// The later one counts, whichever is written first.
    made: u64,
    v: Value,
}

/// The files with the lines of the device's log.
struct Lines {
    /// The one that is written, its number, and how long it is; none before the first line.
    file: Option<(BufWriter<File>, u64)>,
    n: u32,
    /// The first line that is in none of them.
    next: u64,
    /// What was known of the processes when the last lines were written.
    info: Vec<u8>,
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

/// What a device goes by here. One that is reached over Wi-Fi has another port each time.
fn device_key(serial: &str) -> &str {
    // `adb-<serial>-<some letters>._adb-tls-connect._tcp`
    if let Some((own, _)) = serial.strip_prefix("adb-").and_then(|s| s.split_once("._adb")) {
        return own.rsplit_once('-').map_or(own, |(serial, _)| serial);
    }
    match serial.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => host,
        _ => serial,
    }
}

/// A folder's name: what can be read of the process, and what tells it from all others.
fn folder_name(process: &str, serial: Option<&str>) -> String {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let device = serial.map_or("", device_key);
    for b in process.bytes().chain([0]).chain(device.bytes()) {
        hash = (hash ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
    }
    let safe = |c: char| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' };
    let name: String = process.chars().take(60).map(safe).collect();
    format!("{}-{hash:016x}", name.trim_start_matches('.'))
}

fn log_name(n: u32) -> String {
    format!("log-{n}.bin")
}

/// The numbers of the log's files in a folder, in their order.
fn logs_in(folder: &Path) -> io::Result<Vec<u32>> {
    let number = |name: &str| name.strip_prefix("log-")?.strip_suffix(".bin")?.parse::<u32>().ok();
    let mut all: Vec<u32> = fs::read_dir(folder)?.flatten().filter_map(|e| number(e.file_name().to_str()?)).collect();
    all.sort_unstable();
    Ok(all)
}

fn make_dir(dir: &Path) -> io::Result<()> {
    #[cfg_attr(not(unix), allow(unused_mut))] // only Unix sets a mode
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.recursive(true).create(dir)
}

/// The folder's lock, if nobody has it.
fn lock(folder: &Path) -> io::Result<Option<File>> {
    let mut options = File::options();
    options.write(true).create(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options.open(folder.join("lock"))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

fn read_state(folder: &Path) -> Option<Value> {
    let v: Value = serde_json::from_slice(&fs::read(folder.join("session.json")).ok()?).ok()?;
    (v["format"].as_u64() == Some(FORMAT)).then_some(v)
}

/// Removes a session's folder. The lock goes last, so that nobody takes what is half gone.
fn remove(folder: &Path, lock: File) -> io::Result<()> {
    for e in fs::read_dir(folder)?.flatten() {
        if e.file_name() != "lock" {
            fs::remove_file(e.path())?;
        }
    }
    fs::remove_file(folder.join("lock"))?;
    drop(lock);
    fs::remove_dir(folder)
}

impl Shelf {
    /// Sessions are kept in `dir`.
    pub fn new(dir: PathBuf) -> Shelf {
        Shelf { dir }
    }

    /// Removes the sessions that were not used for `days` days: all of them, with none. One that
    /// another traffic-police has open stays.
    pub fn tidy(&self, days: u32) {
        let Ok(folders) = fs::read_dir(&self.dir) else { return };
        for e in folders.flatten() {
            let folder = e.path();
            let changed = || {
                let at = e.metadata().ok()?.modified().ok()?;
                Some(at.duration_since(UNIX_EPOCH).ok()?.as_millis() as i64)
            };
            let used = read_state(&folder).and_then(|v| v["used"].as_i64()).or_else(changed).unwrap_or(0);
            if !folder.is_dir() || now_ms() - used < i64::from(days) * DAY_MS {
                continue;
            }
            match lock(&folder) {
                Ok(Some(lock)) => {
                    tracing::info!("removing a session that was not used for {days} days: {}", folder.display());
                    if let Err(e) = remove(&folder, lock) {
                        tracing::warn!("a session was not removed: {e}");
                    }
                }
                Ok(None) => {}
                Err(e) => tracing::warn!("a session was not removed: {e}"),
            }
        }
        if days == 0 {
            let _ = fs::remove_dir(&self.dir); // (only when nothing is in it)
        }
    }

    /// How many sessions there are, and the bytes they use.
    pub fn size(&self) -> (usize, u64) {
        let Ok(folders) = fs::read_dir(&self.dir) else { return (0, 0) };
        let bytes = |folder: PathBuf| -> u64 {
            let files = fs::read_dir(folder).into_iter().flatten().flatten();
            files.filter_map(|f| f.metadata().ok()).map(|m| m.len()).sum()
        };
        let all: Vec<u64> = folders.flatten().filter(|e| e.path().is_dir()).map(|e| bytes(e.path())).collect();
        (all.len(), all.iter().sum())
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The device that `process` was last watched on.
    pub fn last_device(&self, process: &str) -> Option<String> {
        let states = fs::read_dir(&self.dir).ok()?.flatten().filter_map(|e| read_state(&e.path()));
        let last = states.filter(|v| v["process"].as_str() == Some(process)).max_by_key(|v| v["used"].as_i64())?;
        last["serial"].as_str().map(str::to_string)
    }

    /// Opens the session of `process` on this device: the one that was kept, which `store` (an
    /// empty one) gets, or a new one. None when another traffic-police has it open.
    pub fn open(&self, process: &str, serial: Option<&str>, mut store: SessionStore) -> io::Result<Option<Kept>> {
        let dir = self.dir.join(folder_name(process, serial));
        make_dir(&dir)?;
        let Some(lock) = lock(&dir)? else { return Ok(None) };
        let state = read_state(&dir);
        if state.is_none() {
            // new, or of a traffic-police that writes it another way
            for e in fs::read_dir(&dir)?.flatten() {
                if e.file_name() != "lock" {
                    fs::remove_file(e.path())?;
                }
            }
        }
        let mut state = state.unwrap_or_else(|| json!({}));
        let (mut log, past) = SessionLog::kept(&dir, &mut store)?;
        log.lock = Some(lock);
        let lines = Lines::read(&dir, &mut store)?;
        session::annotate(&mut store, &state["state"]["annotations"]);
        let left = state["state"]["left"].clone();
        let away = state["used"].as_i64().map_or(0, |used| now_ms() - used);
        let log = Arc::new(log);
        let saved = Saved {
            dir,
            process: process.to_string(),
            serial: serial.map(str::to_string),
            lines: Mutex::new(lines),
            state: Mutex::new((State { made: 0, v: state["state"].take() }, Instant::now())),
            log: log.clone(),
        };
        saved.write_state()?;
        let away = Duration::from_millis(u64::try_from(away).unwrap_or(0));
        Ok(Some(Kept { log, store, past, left, away, saved: Arc::new(saved) }))
    }
}

impl Lines {
    /// Reads the lines that are there into `store`.
    fn read(dir: &Path, store: &mut SessionStore) -> io::Result<Lines> {
        let all = logs_in(dir)?;
        let mut lines = Lines { file: None, n: all.last().map_or(0, |n| n + 1), next: 0, info: Vec::new() };
        for (i, n) in all.iter().enumerate() {
            let mut file = File::options().read(true).write(true).open(dir.join(log_name(*n)))?;
            let whole = session::read_lines(&mut file, store)?;
            if i + 1 == all.len() {
                file.set_len(whole)?;
                file.seek(SeekFrom::End(0))?;
                (lines.file, lines.n) = (Some((BufWriter::new(file), whole)), *n);
            }
        }
        lines.next = store.logs().end_id();
        Ok(lines)
    }

    /// Adds the lines of `logs` that are not there yet.
    fn add(&mut self, dir: &Path, logs: &LogStore) -> io::Result<()> {
        let from = self.next.max(logs.first_id());
        if from >= logs.end_id() {
            return Ok(());
        }
        let part = logs.keep() as u64 / LOG_PARTS;
        let mut buf = BytesMut::new();
        let info = session::log_info(logs)?;
        let mut put = |this: &mut Lines, record: &[u8]| -> io::Result<()> {
            if this.file.as_ref().is_none_or(|(_, len)| *len >= part) {
                this.begin(dir)?;
            }
            let Some((file, len)) = &mut this.file else { return Ok(()) };
            buf.clear();
            // each part says for itself what was known of the processes
            if this.info != info {
                frame::encode_raw(kind::LOG, &info, &mut buf).map_err(io::Error::other)?;
                this.info.clone_from(&info);
            }
            frame::encode_raw(kind::LOG, record, &mut buf).map_err(io::Error::other)?;
            *len += buf.len() as u64;
            file.write_all(&buf)
        };
        session::log_lines(logs.iter_from(from), |record| put(self, record))?;
        self.next = logs.end_id();
        match &mut self.file {
            Some((file, _)) => file.flush(),
            None => Ok(()),
        }
    }

    /// The next file, in the place of the oldest when there are enough.
    fn begin(&mut self, dir: &Path) -> io::Result<()> {
        if let Some((mut file, _)) = self.file.take() {
            file.flush()?;
            self.n += 1;
        }
        self.file = Some((BufWriter::new(create_file(&dir.join(log_name(self.n)))?), 0));
        self.info.clear();
        for old in logs_in(dir)? {
            if u64::from(old) + LOG_PARTS < u64::from(self.n) {
                fs::remove_file(dir.join(log_name(old)))?;
            }
        }
        Ok(())
    }

    /// Removes all of it; lines before `next` do not come back.
    fn clear(&mut self, dir: &Path, next: u64) -> io::Result<()> {
        if self.file.take().is_some() {
            self.n += 1;
        }
        self.info.clear();
        self.next = self.next.max(next);
        for n in logs_in(dir)? {
            fs::remove_file(dir.join(log_name(n)))?;
        }
        Ok(())
    }
}

/// How the UI was left, and the marks that the user made.
pub fn state(left: Value, store: &SessionStore) -> State {
    static MADE: AtomicU64 = AtomicU64::new(1);
    let v = json!({ "left": left, "annotations": session::annotations(store) });
    State { made: MADE.fetch_add(1, Ordering::Relaxed), v }
}

impl Saved {
    fn write_state(&self) -> io::Result<()> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let v = json!({
            "format": FORMAT,
            "process": self.process,
            "serial": self.serial,
            "used": now_ms(),
            "state": state.0.v,
        });
        let new = self.dir.join("session.new");
        create_file(&new)?.write_all(&serde_json::to_vec(&v)?)?;
        fs::rename(new, self.dir.join("session.json"))?;
        state.1 = Instant::now();
        Ok(())
    }

    /// Writes what is not on the disk yet: what was captured, the lines of the log, and the UI's
    /// [`state`]. This is done every few seconds, on a thread for such work, and at the end.
    pub fn save(&self, state: State, logs: &LogStore) -> io::Result<()> {
        self.lines.lock().unwrap_or_else(|e| e.into_inner()).add(&self.dir, logs)?;
        self.log.flush()?;
        let changed = {
            let mut was = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.made < was.0.made {
                return Ok(());
            }
            let changed = was.0.v != state.v || was.1.elapsed() >= USED_EVERY;
            was.0 = state;
            changed
        };
        if changed { self.write_state() } else { Ok(()) }
    }

    /// The requests were cleared, at `at`.
    pub fn clear_requests(&self, at: Ts) -> io::Result<()> {
        self.log.clear(at)
    }

    /// The lines of the log were cleared: those before line `next` of it.
    pub fn clear_lines(&self, next: u64) -> io::Result<()> {
        self.lines.lock().unwrap_or_else(|e| e.into_inner()).clear(&self.dir, next)
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use traffic_police_proto::frame::Frame;

    use super::*;
    use crate::event::{MarkerKind, SessionEvent};
    use crate::logdawg::{Level, LogInfo, LogLine};
    use crate::model::TxnKey;
    use crate::session::{DeviceRecord, StreamSink};

    const APP: &str = "com.example.shop";
    const SERIAL: Option<&str> = Some("emulator-5554");

    fn shelf(name: &str) -> Shelf {
        let dir = std::env::temp_dir().join(format!("tp-kept-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        Shelf::new(dir.join("sessions"))
    }

    fn done(shelf: Shelf) {
        fs::remove_dir_all(shelf.dir.parent().unwrap()).unwrap();
    }

    fn open(shelf: &Shelf) -> Kept {
        shelf.open(APP, SERIAL, SessionStore::new()).unwrap().expect("nobody else has it")
    }

    fn capture(kept: &mut Kept, source: u32, pid: u32) {
        let hello = json!({
            "t": "hello", "protocol": 1, "runtime": { "version": "0.6.0", "mode": "library" },
            "instance": format!("i-{pid}"), "app": { "package": APP, "process": APP, "pid": pid },
            "device": { "api": 36 }, "clock": { "ts": 5, "wall_ms": 1_790_000_000_000i64 },
        });
        let device = DeviceRecord { label: "Pixel 8 [emulator-5554]".into(), serial: Some("emulator-5554".into()) };
        kept.log.source(source, &device, &serde_json::to_vec(&hello).unwrap(), false, 0);
        for txn in 1..=3 {
            let req =
                json!({ "t": "req", "seq": txn, "ts": 10 * txn, "txn": txn, "method": "GET", "url": "http://a/" });
            kept.log.frame(source, &Frame::Json(Bytes::from(serde_json::to_vec(&req).unwrap())));
        }
        kept.log.source_end(source, 40, "traffic-police quit");
    }

    fn line(i: u64, message: &str) -> SessionEvent {
        SessionEvent::Logs(vec![LogLine {
            ts: 1_000 + i,
            wall_ms: 1_790_000_000_000 + i as i64,
            pid: 7,
            tid: 8,
            uid: i.is_multiple_of(2).then_some(10_100),
            level: Level::ALL[i as usize % 6],
            buffer: 0,
            tag: format!("tag \"{}\"", i % 5),
            message: format!("{i} {message}"),
        }])
    }

    /// A UI that was left with nothing to say.
    fn plain() -> State {
        state(Value::Null, &SessionStore::new())
    }

    fn messages(s: &SessionStore) -> Vec<String> {
        s.logs().iter_from(s.logs().first_id()).map(|l| l.message.to_string()).collect()
    }

    /// Everything is there again after traffic-police was closed.
    #[test]
    fn a_session_is_there_again() {
        let shelf = shelf("again");
        let mut kept = open(&shelf);
        assert!(kept.store.is_empty() && kept.past.is_empty() && kept.left.is_null());
        assert_eq!(kept.away, Duration::ZERO);
        capture(&mut kept, 0, 100);
        let info = LogInfo {
            package: Some(APP.into()),
            uid: Some(10_100),
            processes: vec![(7, APP.into())],
            ..<_>::default()
        };
        let mut seen = SessionStore::new();
        seen.apply(SessionEvent::LogInfo(Box::new(info)));
        seen.apply_all((0..10).map(|i| line(i, "a\nb \"c\" \u{1b}[31m €")));
        kept.saved.save(state(json!({ "view": "threads" }), &seen), seen.logs()).unwrap();
        // more lines come, a request is pinned, and the user made a mark
        seen.apply_all((10..15).map(|i| line(i, "more")));
        seen.apply(SessionEvent::Marker { source: None, at: 30, kind: MarkerKind::Pause, label: "paused".into() });
        let mut marks = state(json!({ "view": "logdawg" }), &seen);
        marks.v["annotations"]["pins"] = json!([{ "source": 0, "txn": 2 }, { "source": 9, "txn": 2 }]);
        kept.saved.save(marks, seen.logs()).unwrap();
        drop(kept);

        let kept = open(&shelf);
        assert_eq!((kept.store.len(), kept.past.len()), (3, 1));
        assert_eq!(kept.left, json!({ "view": "logdawg" }));
        assert!(kept.away < Duration::from_secs(60));
        let line_of = |s: &SessionStore| s.logs().iter_from(0).map(|l| format!("{l:?}")).collect::<Vec<_>>();
        assert_eq!(line_of(&kept.store), line_of(&seen), "every line, once");
        assert_eq!((kept.store.logs().uid(), kept.store.logs().process(7)), (Some(10_100), Some(APP)));
        let pinned: Vec<TxnKey> = kept.store.txns().iter().filter(|t| t.pinned).map(|t| t.key).collect();
        assert_eq!(pinned, [TxnKey { source: 0, txn: 2 }]);
        assert!(kept.store.markers().iter().any(|m| m.kind == MarkerKind::Pause && m.at == 30));
        // and what comes next is added
        let Kept { mut store, saved, log, .. } = kept;
        store.apply_all((15..17).map(|i| line(i, "next")));
        saved.save(state(Value::Null, &store), store.logs()).unwrap();
        let all = messages(&store);
        drop((saved, store, log));
        assert_eq!(messages(&open(&shelf).store), all);
        assert_eq!(all.len(), 17);
        done(shelf);
    }

    #[cfg(unix)]
    #[test]
    fn only_the_user_reads_it() {
        use std::os::unix::fs::PermissionsExt;
        let shelf = shelf("mode");
        let mut kept = open(&shelf);
        capture(&mut kept, 0, 100);
        kept.store.apply(line(1, "x"));
        kept.saved.save(plain(), kept.store.logs()).unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&shelf.dir), mode(&kept.saved.dir)), (0o700, 0o700));
        let files: Vec<_> = fs::read_dir(&kept.saved.dir).unwrap().map(|e| e.unwrap().path()).collect();
        assert_eq!(files.len(), 4, "{files:?}");
        assert!(files.iter().all(|f| mode(f) == 0o600), "{files:?}");
        done(shelf);
    }

    /// The device's log is long: what `[logdawg] keep` allows is kept, in parts, and the oldest
    /// part goes. Each says for itself what the processes are.
    #[test]
    fn the_oldest_lines_go() {
        let shelf = shelf("lines");
        let Kept { mut store, saved, .. } = open(&shelf);
        store.logs_mut().set_keep(0); // (the least: 1 MiB)
        let part = store.logs().keep() as u64 / LOG_PARTS;
        let text = "x".repeat(900);
        store.apply(SessionEvent::LogInfo(Box::new(LogInfo { processes: vec![(7, APP.into())], ..<_>::default() })));
        for i in 0..4_000 {
            store.apply(line(i, &text));
            if i % 50 == 0 {
                saved.save(plain(), store.logs()).unwrap();
            }
        }
        saved.save(plain(), store.logs()).unwrap();
        let sizes: Vec<u64> = logs_in(&saved.dir)
            .unwrap()
            .iter()
            .map(|n| fs::metadata(saved.dir.join(log_name(*n))).unwrap().len())
            .collect();
        assert_eq!(sizes.len() as u64, LOG_PARTS + 1, "{sizes:?}");
        assert!(sizes.iter().all(|s| *s < part + 60_000), "{sizes:?} of {part}");
        drop((saved, store));
        let kept = open(&shelf);
        let lines = messages(&kept.store);
        assert!(lines.len() > 1_000 && lines.last().unwrap().starts_with("3999 "), "{}", lines.len());
        assert_eq!(kept.store.logs().process(7), Some(APP));
        // the file that was cut short goes on at the right place
        let last = saved_logs(&kept.saved);
        drop(kept);
        let path = last.last().unwrap();
        let len = fs::metadata(path).unwrap().len();
        File::options().write(true).open(path).unwrap().set_len(len - 10).unwrap();
        let Kept { mut store, saved, .. } = open(&shelf);
        assert!(messages(&store).len() < lines.len());
        store.apply(line(9_999, "after"));
        saved.save(plain(), store.logs()).unwrap();
        drop((saved, store));
        assert_eq!(messages(&open(&shelf).store).last().unwrap(), "9999 after");
        done(shelf);
    }

    fn saved_logs(s: &Saved) -> Vec<PathBuf> {
        logs_in(&s.dir).unwrap().iter().map(|n| s.dir.join(log_name(*n))).collect()
    }

    /// Cleared in the UI is cleared here, also when what is being saved is from before that.
    #[test]
    fn what_is_cleared_does_not_come_back() {
        let shelf = shelf("clear");
        let mut kept = open(&shelf);
        capture(&mut kept, 0, 100);
        let mut store = SessionStore::new();
        store.apply_all((0..5).map(|i| line(i, "old")));
        kept.saved.save(plain(), store.logs()).unwrap();
        store.apply_all((5..8).map(|i| line(i, "old")));
        let before = store.logs().clone();
        store.logs_mut().clear();
        kept.saved.clear_lines(store.logs().end_id()).unwrap();
        kept.saved.save(plain(), &before).unwrap();
        assert_eq!(saved_logs(&kept.saved), Vec::<PathBuf>::new());
        store.apply(line(8, "new"));
        kept.saved.save(plain(), store.logs()).unwrap();
        kept.saved.clear_requests(50).unwrap();
        drop(kept);
        let kept = open(&shelf);
        assert_eq!((messages(&kept.store), kept.store.len()), (vec!["8 new".to_string()], 0));
        assert_eq!(kept.past[0].last_seq, 3, "and the app is not asked for them again");
        done(shelf);
    }

    /// The state is made in the UI and written on another thread: what was made later stays.
    #[test]
    fn the_later_state_stays() {
        let shelf = shelf("later");
        let kept = open(&shelf);
        let of = |n: u32| state(json!(n), &kept.store);
        let (first, second) = (of(1), of(2));
        kept.saved.save(second, kept.store.logs()).unwrap();
        kept.saved.save(first, kept.store.logs()).unwrap();
        drop(kept);
        assert_eq!(open(&shelf).left, json!(2));
        done(shelf);
    }

    /// A session is one traffic-police's at a time, and goes when it is not used any more or not
    /// wanted.
    #[test]
    fn a_session_is_taken_and_goes() {
        let shelf = shelf("taken");
        let mut first = open(&shelf);
        capture(&mut first, 0, 100);
        assert!(shelf.open(APP, SERIAL, SessionStore::new()).unwrap().is_none(), "it is taken");
        let mut other = shelf.open(APP, Some("emulator-5556"), SessionStore::new()).unwrap().expect("another device");
        assert!(other.store.is_empty());
        capture(&mut other, 0, 7);
        shelf.tidy(0);
        assert_eq!(shelf.size().0, 2, "nobody takes one away that is open");
        drop(first);
        std::thread::sleep(Duration::from_millis(5)); // when it was used is told in milliseconds
        assert_eq!(open(&shelf).store.len(), 3, "free again");
        assert_eq!(shelf.last_device(APP).as_deref(), Some("emulator-5554"));
        assert_eq!(shelf.last_device("com.example"), None);

        // used two days ago
        let path = shelf.dir.join(folder_name(APP, SERIAL)).join("session.json");
        let mut state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        state["used"] = json!(now_ms() - 2 * DAY_MS - 1_000);
        fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
        assert!(open(&shelf).away > Duration::from_secs(2 * 24 * 60 * 60));
        assert!(open(&shelf).away < Duration::from_secs(60), "and now it is used");
        fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
        shelf.tidy(3);
        assert_eq!(shelf.size().0, 2);
        shelf.tidy(2);
        assert_eq!(shelf.size().0, 1);
        assert!(open(&shelf).store.is_empty());

        // its capture still says goodbye after the UI has let go of it
        let Kept { log, saved, .. } = other;
        drop(saved);
        let again = || shelf.open(APP, Some("emulator-5556"), SessionStore::new()).unwrap();
        assert!(again().is_none(), "somebody can still write");
        drop(log);
        assert_eq!(again().expect("free").store.len(), 3);
        shelf.tidy(0);
        assert!(!shelf.dir.exists());
        assert_eq!(shelf.size(), (0, 0));
        done(shelf);
    }

    /// One of a traffic-police that writes it another way is not read, and begins anew.
    #[test]
    fn another_format_begins_anew() {
        let shelf = shelf("format");
        let mut kept = open(&shelf);
        capture(&mut kept, 0, 100);
        let path = kept.saved.dir.join("session.json");
        drop(kept);
        for text in [r#"{"format":99,"state":{"left":1}}"#, "{", ""] {
            fs::write(&path, text).unwrap();
            let kept = open(&shelf);
            assert!(kept.store.is_empty() && kept.left.is_null(), "{text}");
        }
        done(shelf);
    }

    #[test]
    fn what_a_folder_is_called() {
        assert_eq!(device_key("0123456789ABCDEF"), "0123456789ABCDEF");
        assert_eq!(device_key("192.168.1.20:41231"), "192.168.1.20");
        assert_eq!(device_key("adb-0123456789ABCDEF-aB3xYz._adb-tls-connect._tcp"), "0123456789ABCDEF");
        assert_eq!(device_key("host:"), "host:");
        let name = folder_name("com.example.shop:sync", Some("192.168.1.20:41231"));
        assert_eq!(name, folder_name("com.example.shop:sync", Some("192.168.1.20:5555")), "the same device");
        assert!(name.starts_with("com.example.shop_sync-"), "{name}");
        assert_ne!(name, folder_name("com.example.shop_sync", Some("192.168.1.20:5555")));
        assert_ne!(name, folder_name("com.example.shop:sync", None));
        let odd = folder_name(&format!("../é/{}", "a".repeat(200)), None);
        assert!(odd.len() < 90 && odd.starts_with("_") && !odd.contains('/'), "{odd}");
    }
}
