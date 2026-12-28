//! Logdawg's reader: the device's log while an app's session runs (ARCHITECTURE.md §5.17).
//!
//! One stream per session, `exec:logcat -B` over every process, read in binary and filtered on
//! the host: the app's other processes, its restarts and its crash are its uid's lines, and the
//! view can show everything without asking the device again. Lines are sent in batches (every
//! 30 ms, or 2000 lines) on the session's event channel; each line's wall clock goes onto the
//! device's boot clock, the network timeline's, through an offset read from `/proc/uptime` and
//! `date` (and again every minute). After a break (the device gone, adb restarted) the stream
//! starts again from the last line's time, without repeating what was read; a pause (`Space` in
//! view 4) closes the stream, and going on is such a break. Process names, the clock and the
//! app's uid are asked for beside the stream, which does not wait for them.
//!
//! The device's clock may be set while its log is read (by the network, or by someone who tests
//! what happens then). Lines then get the wrong place on the timeline until the clock is asked
//! for again, which a jump in their times brings on. Set back, it also stops the log: up to
//! Android 11 logd sends an open stream only what is later than the last line, and later versions
//! send nothing older than a stream's start (seen on API 26 and 31). The stream then starts
//! again at a count of lines instead of a time. Up to Android 11 every new line then brings the
//! ones from before the change once more: a line that was read is skipped wherever it comes.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::Instant;
use traffic_police_adb::logcat::{self, Parser, Record, Start};
use traffic_police_adb::{Adb, AdbError, Device};
use traffic_police_core::SessionEvent;
use traffic_police_core::logdawg::{Level, LogInfo, LogLine, LogStore};

use crate::clock::{DeviceClock, JUMP, MOVED, SessionTime};
use crate::device::choose_device;

/// What to read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogdawgTarget {
    /// The device (the only one online when not given).
    pub serial: Option<String>,
    /// The session's app, whose uid marks its lines (`package:mine`).
    pub package: Option<String>,
    /// logcat's buffers: main, system, crash, radio, kernel.
    pub buffers: Vec<String>,
    /// Lines from before the session started: everything the device still has (`None`, as
    /// Android Studio reads it), or at most this many (0: none).
    pub history: Option<u32>,
}

impl Default for LogdawgTarget {
    fn default() -> Self {
        LogdawgTarget {
            serial: None,
            package: None,
            buffers: vec!["main".into(), "system".into(), "crash".into()],
            history: None,
        }
    }
}

/// What the reader is told while it runs.
#[derive(Debug, Default)]
pub struct LogdawgControl {
    /// From the UI: while true the log is not read. When it turns false the reader goes on after
    /// the last line it read, so what the device logged meanwhile comes too, while it has it.
    pub paused: Option<watch::Receiver<bool>>,
    /// The session's time, which its capture has too.
    pub time: SessionTime,
    /// Where an earlier traffic-police left the log of this session: the reader goes on there, as
    /// after a pause.
    pub left: Option<LeftLog>,
}

/// Where the reading of a kept session's log ended.
#[derive(Debug)]
pub struct LeftLog {
    serial: String,
    /// The last line's wall clock, in nanoseconds, and that minus the device's boot clock.
    wall: i128,
    offset: i128,
    /// The last lines that are there, to know them by when they come again: how many of each. (A
    /// kept line has its wall clock in milliseconds only.)
    lines: HashMap<LineId, u32>,
}

impl LeftLog {
    /// `logs` are the lines that are there. They are of the device with this serial, and its
    /// times were moved by `by`.
    pub(crate) fn of(serial: &str, by: i64, logs: &LogStore) -> Option<LeftLog> {
        let last = logs.get(logs.end_id().checked_sub(1)?)?;
        let wall = i128::from(last.wall_ms) * 1_000_000;
        let boot = i128::from(last.ts) - i128::from(by);
        let mut lines = HashMap::new();
        // (they come a little out of order: a few more than the stream brings again)
        let first = logs.end_id().saturating_sub(Position::LINES as u64);
        let from = last.wall_ms - 2 * (Position::MARGIN / 1_000_000) as i64;
        for l in logs.iter_from(first).filter(|l| l.wall_ms >= from) {
            *lines.entry((l.wall_ms, l.pid, l.tid, (l.tag.len() + l.message.len()) as u32)).or_default() += 1;
        }
        Some(LeftLog { serial: serial.to_string(), wall, offset: wall - boot, lines })
    }
}

impl LogdawgControl {
    fn paused(&self) -> bool {
        self.paused.as_ref().is_some_and(|p| *p.borrow())
    }

    /// A change the reader acts on; none comes once the UI is gone.
    async fn changed(&mut self) {
        let Some(paused) = self.paused.as_mut() else { return std::future::pending().await };
        if paused.changed().await.is_err() {
            self.paused = None;
            std::future::pending::<()>().await
        }
    }
}

const FLUSH: Duration = Duration::from_millis(30);
const BATCH: usize = 2000;
/// How often there may be new processes to ask the names of.
const NAMES: Duration = Duration::from_millis(200);
const CLOCK: Duration = Duration::from_secs(60);
/// A device that logs nothing for this long may have had its clock set back.
const QUIET: Duration = Duration::from_secs(5);
/// How long a stream that brings old lines takes between two of them at most.
const REPLAY: Duration = Duration::from_millis(300);
/// How often to look whether the app is installed by now.
const INSTALLED: Duration = Duration::from_secs(2);
const RETRY: Duration = Duration::from_secs(1);

/// How many times to ask again for the name of a process that is not called what it will be yet:
/// an app until it is told what it runs, and a fork of the zygote (which keeps its own name).
fn asks_again(name: &str) -> u8 {
    match name {
        "<pre-initialized>" => 50,
        "zygote" | "zygote64" | "usap32" | "usap64" => 10,
        _ => 0,
    }
}

/// Where the reading is, for the next stream to go on from.
#[derive(Default)]
struct Position {
    /// The last line's wall clock.
    wall: Option<i128>,
    /// The device's wall clock minus its boot clock when that line was read.
    offset: i128,
    /// The lines read last, in order and to look up: the device sends some of them again. (Until
    /// 0.5.2 what was not later than the last line was skipped, which hid the log of a device
    /// whose clock was set back until the clock had caught up.)
    lines: VecDeque<LineId>,
    read: HashSet<LineId>,
    /// Those of a kept session ([`LeftLog`]) that did not come again yet.
    left: HashMap<LineId, u32>,
}

/// What tells a line from the others: its wall clock, pid, tid and length.
type LineId = (i64, u32, u32, u32);

impl Position {
    /// About as many as a device's log holds (some 50 bytes each).
    const LINES: usize = 32_768;
    /// Lines come a little out of order: the next stream starts this much before the last one.
    const MARGIN: i128 = 100_000_000;

    fn left(l: LeftLog) -> Position {
        Position { wall: Some(l.wall), offset: l.offset, left: l.lines, ..Position::default() }
    }

    /// Takes a line; false when it was read already.
    fn take(&mut self, r: &Record, wall: i128) -> bool {
        let line = (wall as i64, r.pid, r.tid, (r.tag.len() + r.message.len()) as u32);
        if !self.read.insert(line) {
            return false;
        }
        let kept = ((wall / 1_000_000) as i64, line.1, line.2, line.3);
        let is_kept = self.left.get_mut(&kept).filter(|n| **n > 0).map(|n| *n -= 1).is_some();
        self.wall = Some(wall);
        if self.lines.len() == Self::LINES
            && let Some(oldest) = self.lines.pop_front()
        {
            self.read.remove(&oldest);
        }
        self.lines.push_back(line);
        !is_kept
    }

    /// Where the next stream starts; `None` when nothing was read.
    fn next(&self, now: &DeviceClock) -> Option<Start> {
        let wall = self.wall?;
        // since then the clock was set back: a time would leave out what came after that
        if self.offset - now.offset > MOVED {
            return Some(Start::Latest(Self::LINES as u32));
        }
        Some(since(wall - Self::MARGIN))
    }
}

/// What was asked of the device beside the stream.
enum Fact {
    /// The pids asked about, and the names found.
    Names(Vec<u32>, Result<Vec<(u32, String)>, AdbError>),
    Clock(Result<DeviceClock, String>),
    Uid(Result<Option<u32>, AdbError>),
}

/// Why a stream ended.
enum Ended {
    /// The UI went: stop.
    Closed,
    /// The UI paused the log, or the device's clock was set back.
    Changed,
    /// The device or the stream went: try again.
    Lost(String),
}

/// Reads the device's log until the event receiver goes.
pub async fn run_logdawg(
    adb: Adb,
    target: LogdawgTarget,
    mut control: LogdawgControl,
    events: mpsc::Sender<Vec<SessionEvent>>,
) {
    let mut devices = adb.watch_devices();
    // where to go on, and the device it was read on (another device's log starts with its own
    // history)
    let left = control.left.take();
    let mut read_on: Option<String> = left.as_ref().map(|l| l.serial.clone());
    let mut position = left.map(Position::left).unwrap_or_default();
    let mut said = String::new();
    loop {
        if events.is_closed() {
            return;
        }
        if control.paused() {
            if !status(&events, &mut said, "paused".into()).await {
                return;
            }
            // the UI may go meanwhile: look now and then
            let _ = tokio::time::timeout(RETRY * 2, control.changed()).await;
            continue;
        }
        let snapshot = devices.borrow_and_update().clone();
        let device = match choose_device(&snapshot, target.serial.as_deref()) {
            Ok(d) => d,
            Err(why) => {
                if !status(&events, &mut said, format!("waiting for the device: {why}")).await {
                    return;
                }
                let _ = tokio::time::timeout(RETRY * 2, devices.changed()).await;
                continue;
            }
        };
        if read_on.as_deref() != Some(device.serial.as_str()) {
            position = Position::default();
            read_on = Some(device.serial.clone());
        }
        match read(&adb, &device, &target, &events, &mut position, &mut said, &mut control).await {
            Ended::Closed => return,
            Ended::Changed => {}
            Ended::Lost(why) => {
                tracing::info!(device = %device.serial, "the log stream ended: {why}");
                if !status(&events, &mut said, format!("the log stopped ({why}); trying again")).await {
                    return;
                }
                tokio::time::sleep(RETRY).await;
            }
        }
    }
}

/// Says what the reader is doing, once per change; false when the UI is gone.
async fn status(events: &mpsc::Sender<Vec<SessionEvent>>, said: &mut String, text: String) -> bool {
    if *said == text {
        return !events.is_closed();
    }
    *said = text.clone();
    let info = LogInfo { status: Some(text), ..LogInfo::default() };
    events.send(vec![SessionEvent::LogInfo(Box::new(info))]).await.is_ok()
}

/// logcat's start at a wall-clock time.
fn since(wall_ns: i128) -> Start {
    Start::Since { sec: (wall_ns / 1_000_000_000) as u32, millis: ((wall_ns / 1_000_000) % 1000) as u32 }
}

fn line_of(r: Record, offset: i128) -> LogLine {
    let wall = r.wall_ns();
    LogLine {
        ts: (wall - offset).clamp(0, i128::from(u64::MAX)) as u64,
        wall_ms: (wall / 1_000_000) as i64,
        pid: r.pid,
        tid: r.tid,
        uid: r.uid,
        level: Level::from_priority(r.priority),
        buffer: r.buffer,
        tag: r.tag,
        message: r.message,
    }
}

async fn read(
    adb: &Adb,
    device: &Device,
    target: &LogdawgTarget,
    events: &mpsc::Sender<Vec<SessionEvent>>,
    position: &mut Position,
    said: &mut String,
    control: &mut LogdawgControl,
) -> Ended {
    let id = device.transport_id;
    let app_uid = |package: Option<String>| {
        let adb = adb.clone();
        async move {
            match package {
                Some(p) => adb.package_uid(id, &p).await,
                None => Ok(None),
            }
        }
    };
    let (now, uid) = tokio::join!(DeviceClock::read(adb, device, None), app_uid(target.package.clone()));
    let mut now = match now {
        Ok(c) => c,
        Err(e) => return Ended::Lost(format!("the device's clock: {e}")),
    };
    let mut uid = match uid {
        Ok(u) => u,
        Err(e) => return Ended::Lost(format!("the app's uid: {e}")),
    };
    let mut read_at = Instant::now();
    // the lines' times on the session's line, once per boot of the device
    let by = control.time.shows(&device.serial, now.ts());
    let next = position.next(&now);
    // a stream that goes on at a count of lines begins before the last one that was read, and
    // may begin before the first: what comes before one that was read is older than the session
    let mut older: Option<Vec<LogLine>> = matches!(next, Some(Start::Latest(_))).then(Vec::new);
    let start = match (next, target.history) {
        // after a break or a pause: from the last line read
        (Some(next), _) => next,
        (None, None) => Start::All,
        // nothing from before: from the device's time now
        (None, Some(0)) => since(now.wall),
        (None, Some(n)) => Start::Latest(n),
    };
    let mut stream = match adb.logcat(id, &logcat::command(&target.buffers, start)).await {
        Ok(s) => s,
        Err(e) => return Ended::Lost(e.to_string()),
    };
    let reading = format!("reading the log of {}", device.label());
    *said = reading.clone();
    let info = LogInfo {
        device: Some(device.label()),
        package: target.package.clone(),
        uid,
        processes: Vec::new(),
        status: Some(reading),
    };
    if events.send(vec![SessionEvent::LogInfo(Box::new(info))]).await.is_err() {
        return Ended::Closed;
    }
    let mut parser = Parser::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut batch: Vec<LogLine> = Vec::new();
    let mut known: HashSet<u32> = HashSet::new();
    let mut unnamed: Vec<u32> = Vec::new();
    position.offset = now.offset;
    let mut facts: JoinSet<Fact> = JoinSet::new();
    let mut asking_names = false;
    let mut asked: HashMap<u32, u8> = HashMap::new();
    // a tick that was missed is not made up for: the two below wait for their turn while there is
    // nothing to ask, and would then ask many times at once
    let every = |period| {
        let mut interval = tokio::time::interval(period);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        interval
    };
    let mut flush = every(FLUSH);
    let mut names = every(NAMES);
    // the clock: whether a line said that it was set, when one came last, when it was asked for
    let (mut jumped, mut heard, mut asked_clock, mut asking_clock) = (false, read_at, read_at, false);
    let mut installed = every(INSTALLED);
    installed.tick().await;
    let ended = loop {
        tokio::select! {
            n = stream.read(&mut buf) => {
                let n = match n {
                    Ok(0) => break Ended::Lost("the device closed it".into()),
                    Ok(n) => n,
                    Err(e) => break Ended::Lost(e.to_string()),
                };
                parser.push(&buf[..n]);
                heard = Instant::now();
                let device_now = now.wall + (heard - read_at).as_nanos() as i128;
                let broken = loop {
                    let r = match parser.next_record() {
                        Ok(Some(r)) => r,
                        Ok(None) => break None,
                        Err(e) => break Some(e.to_string()),
                    };
                    let wall = r.wall_ns();
                    let last = position.wall;
                    if !position.take(&r, wall) {
                        older = None;
                        continue;
                    }
                    jumped |= wall - device_now > JUMP || last.is_some_and(|last| last - wall > JUMP);
                    if known.insert(r.pid) {
                        unnamed.push(r.pid);
                    }
                    older.as_mut().unwrap_or(&mut batch).push(line_of(r, now.moved(by).offset));
                };
                if let Some(e) = broken {
                    break Ended::Lost(e);
                }
                if batch.len() >= BATCH && events.send(vec![SessionEvent::Logs(std::mem::take(&mut batch))]).await.is_err() {
                    return Ended::Closed;
                }
            }
            _ = flush.tick() => {
                // the device has none of the lines that were read any more: these are all new
                if let Some(new) = older.take_if(|_| heard.elapsed() >= REPLAY) {
                    batch.extend(new);
                }
                if !batch.is_empty() && events.send(vec![SessionEvent::Logs(std::mem::take(&mut batch))]).await.is_err() {
                    return Ended::Closed;
                }
                if events.is_closed() {
                    return Ended::Closed;
                }
                let since = asked_clock.elapsed();
                let due = since >= CLOCK;
                let doubt = (jumped && since >= RETRY) || (heard.elapsed() >= QUIET && since >= QUIET);
                if (due || doubt) && !asking_clock {
                    (asking_clock, jumped, asked_clock) = (true, false, Instant::now());
                    let (adb, device, known) = (adb.clone(), device.clone(), (!due).then_some(now.offset));
                    facts.spawn(async move { Fact::Clock(DeviceClock::read(&adb, &device, known).await) });
                    if due {
                        // an app that was removed and installed again has another uid
                        let ask = app_uid(target.package.clone());
                        facts.spawn(async move { Fact::Uid(ask.await) });
                    }
                }
            }
            _ = names.tick(), if !unnamed.is_empty() && !asking_names => {
                asking_names = true;
                let (adb, pids) = (adb.clone(), unnamed.drain(..unnamed.len().min(200)).collect::<Vec<u32>>());
                facts.spawn(async move {
                    let found = adb.process_names(id, &pids).await;
                    Fact::Names(pids, found)
                });
            }
            // not installed so far: then its lines are not known to be its
            _ = installed.tick(), if uid.is_none() && target.package.is_some() => {
                let ask = app_uid(target.package.clone());
                facts.spawn(async move { Fact::Uid(ask.await) });
            }
            Some(Ok(fact)) = facts.join_next() => {
                let learned = match fact {
                    // a process that is gone has no name to find: it is not asked again
                    Fact::Names(_, Ok(mut processes)) => {
                        asking_names = false;
                        processes.retain(|(pid, name)| {
                            let times = asked.entry(*pid).or_default();
                            let again = *times < asks_again(name);
                            if again {
                                *times += 1;
                                unnamed.push(*pid);
                            }
                            !again
                        });
                        LogInfo { processes, ..LogInfo::default() }
                    }
                    Fact::Names(pids, Err(_)) => {
                        asking_names = false;
                        unnamed.extend(pids);
                        continue;
                    }
                    Fact::Uid(Ok(Some(u))) if uid != Some(u) => {
                        uid = Some(u);
                        LogInfo { package: target.package.clone(), uid, ..LogInfo::default() }
                    }
                    Fact::Clock(clock) => {
                        asking_clock = false;
                        if let Ok(c) = clock {
                            if now.offset - c.offset > MOVED {
                                tracing::info!(device = %device.serial, "the clock was set back: the log starts again");
                                break Ended::Changed;
                            }
                            // the next lines use the new offset
                            (now, read_at) = (c, Instant::now());
                            control.time.has_shown(by, now.ts());
                            position.offset = c.offset;
                        }
                        continue;
                    }
                    Fact::Uid(_) => continue,
                };
                let empty = learned.processes.is_empty() && learned.uid.is_none();
                if !empty && events.send(vec![SessionEvent::LogInfo(Box::new(learned))]).await.is_err() {
                    return Ended::Closed;
                }
            }
            _ = control.changed() => {
                // the stream closes when it is dropped
                if control.paused() {
                    break Ended::Changed;
                }
            }
        }
    };
    // what was read goes to the UI however the stream ended: the next one starts after it
    // (until 0.5.2 the last 30 ms before a break were lost)
    if !batch.is_empty() && events.send(vec![SessionEvent::Logs(batch)]).await.is_err() {
        return Ended::Closed;
    }
    ended
}
