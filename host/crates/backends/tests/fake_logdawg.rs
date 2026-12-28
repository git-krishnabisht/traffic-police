//! Logdawg's reader against the fake adb (ARCHITECTURE.md §5.17): the app's uid, the lines from
//! before and after it starts, process names, the clock mapping, a clock that is set, a stream
//! cut and resumed without repeats or losses, a pause, a reader for each of two apps, a device that
//! is not there yet, answers that adb loses, and the UI going.

use std::time::Duration;

use tokio::sync::{mpsc, watch};
use traffic_police_adb::logcat::Record;
use traffic_police_backends::{LogdawgControl, LogdawgTarget, run_logdawg};
use traffic_police_core::SessionEvent;
use traffic_police_core::logdawg::{Level, LogInfo, LogLine};
use traffic_police_fakeadb::FakeAdb;

const SERIAL: &str = "emulator-5554";
const PACKAGE: &str = "com.example.shop";

fn record(sec: u32, pid: u32, uid: u32, priority: u8, tag: &str, message: &str) -> Record {
    Record {
        pid,
        tid: pid + 19,
        sec,
        nsec: 250_000_000,
        buffer: 0,
        uid: Some(uid),
        priority,
        tag: tag.into(),
        message: message.into(),
    }
}

/// What the reader sent, gathered until `done` says it is enough (or 10 s pass).
struct Seen {
    lines: Vec<LogLine>,
    infos: Vec<LogInfo>,
}

async fn until(rx: &mut mpsc::Receiver<Vec<SessionEvent>>, seen: &mut Seen, done: impl Fn(&Seen) -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !done(seen) {
        let batch = tokio::time::timeout_at(deadline, rx.recv())
            .await
            .unwrap_or_else(|_| panic!("timed out: {} lines, infos {:?}", seen.lines.len(), seen.infos))
            .expect("the reader runs");
        for e in batch {
            match e {
                SessionEvent::Logs(l) => seen.lines.extend(l),
                SessionEvent::LogInfo(i) => seen.infos.push(*i),
                other => panic!("the reader sent {other:?}"),
            }
        }
    }
}

impl Seen {
    fn nothing() -> Seen {
        Seen { lines: Vec::new(), infos: Vec::new() }
    }

    fn messages(&self) -> Vec<&str> {
        self.lines.iter().map(|l| l.message.as_str()).collect()
    }

    fn names(&self) -> Vec<(u32, String)> {
        self.infos.iter().flat_map(|i| i.processes.clone()).collect()
    }

    fn uid(&self) -> Option<u32> {
        self.infos.iter().rev().find_map(|i| i.uid)
    }
}

/// Waits until the device was asked for process names `times` times.
async fn asked_names(fake: &FakeAdb, times: usize) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while fake.commands(SERIAL).iter().filter(|c| c.contains("cmdline")).count() < times {
        assert!(tokio::time::Instant::now() < deadline, "names not asked for {times} times");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn target(history: Option<u32>) -> LogdawgTarget {
    LogdawgTarget { serial: Some(SERIAL.into()), package: Some(PACKAGE.into()), history, ..LogdawgTarget::default() }
}

#[tokio::test]
async fn lines_before_and_after_the_start_with_the_apps_uid_and_process_names() {
    let fake = FakeAdb::start().await;
    fake.add_device(SERIAL, 35);
    fake.install(SERIAL, PACKAGE, 10_234);
    // pm lists every package whose name contains the text
    fake.install(SERIAL, "com.example.shop.overlay", 10_500);
    fake.start_process(SERIAL, 4312, PACKAGE);
    for i in 0..3 {
        fake.logcat(SERIAL, record(1_790_000_001 + i, 4312, 10_234, 3, "OkHttp", &format!("history {i}")));
    }
    let (tx, mut rx) = mpsc::channel(64);
    let task = tokio::spawn(run_logdawg(fake.client(), target(Some(2)), LogdawgControl::default(), tx));
    let mut seen = Seen { lines: Vec::new(), infos: Vec::new() };
    until(&mut rx, &mut seen, |s| s.lines.len() >= 2).await;
    // the latest two of the history, then what comes
    assert_eq!(seen.lines.iter().map(|l| l.message.as_str()).collect::<Vec<_>>(), ["history 1", "history 2"]);
    fake.logcat(SERIAL, record(1_790_000_009, 4312, 10_234, 6, "Checkout", "failed:\nHTTP 500"));
    until(&mut rx, &mut seen, |s| s.lines.len() >= 3 && s.infos.iter().any(|i| !i.processes.is_empty())).await;
    let live = &seen.lines[2];
    assert_eq!((live.level, live.tag.as_str(), live.message.as_str()), (Level::Error, "Checkout", "failed:\nHTTP 500"));
    assert_eq!((live.pid, live.tid, live.uid), (4312, 4331, Some(10_234)));
    // the wall clock onto the boot clock: the fake device's date is 1790000000 s at 8283.09 s
    // of uptime (half a hundredth added to center /proc/uptime's rounding)
    assert_eq!(live.wall_ms, 1_790_000_009_250);
    assert_eq!(live.ts, (8283.09e9 as u64) + 5_000_000 + 9_250_000_000);
    let reading = seen.infos.iter().find(|i| i.uid.is_some()).expect("the app's uid");
    assert_eq!((reading.uid, reading.package.as_deref()), (Some(10_234), Some(PACKAGE)), "exactly the package");
    assert!(reading.status.as_deref().is_some_and(|s| s.starts_with("reading the log of")), "{reading:?}");
    let names: Vec<(u32, String)> = seen.infos.iter().flat_map(|i| i.processes.clone()).collect();
    assert_eq!(names, [(4312, PACKAGE.to_string())]);
    assert!(fake.commands(SERIAL).contains(&"logcat -B -b main,system,crash -T 2".to_string()));
    // the UI goes: the reader stops
    drop(rx);
    tokio::time::timeout(Duration::from_secs(5), task).await.expect("the reader stops").unwrap();
}

#[tokio::test]
async fn a_cut_stream_goes_on_from_its_last_line_without_repeats() {
    let fake = FakeAdb::start().await;
    fake.add_device(SERIAL, 35);
    fake.install(SERIAL, PACKAGE, 10_234);
    fake.logcat(SERIAL, record(1_790_000_001, 4312, 10_234, 4, "A", "one"));
    fake.logcat(SERIAL, record(1_790_000_002, 4312, 10_234, 4, "A", "two"));
    let (tx, mut rx) = mpsc::channel(64);
    let _task = tokio::spawn(run_logdawg(fake.client(), target(Some(100)), LogdawgControl::default(), tx));
    let mut seen = Seen { lines: Vec::new(), infos: Vec::new() };
    until(&mut rx, &mut seen, |s| s.lines.len() >= 2).await;
    fake.break_logcat(SERIAL);
    // a line while the reader is away, and one after it is back
    fake.logcat(SERIAL, record(1_790_000_003, 4312, 10_234, 4, "A", "three"));
    until(&mut rx, &mut seen, |s| s.lines.len() >= 3).await;
    fake.logcat(SERIAL, record(1_790_000_004, 4312, 10_234, 4, "A", "four"));
    until(&mut rx, &mut seen, |s| s.lines.len() >= 4).await;
    assert_eq!(seen.lines.iter().map(|l| l.message.as_str()).collect::<Vec<_>>(), ["one", "two", "three", "four"]);
    let starts: Vec<String> = fake.commands(SERIAL).into_iter().filter(|c| c.starts_with("logcat ")).collect();
    assert_eq!(starts.len(), 2, "{starts:?}");
    assert!(starts[1].ends_with("-T 1790000002.150"), "from just before the last line: {starts:?}");
}

#[tokio::test]
async fn it_waits_for_the_device_and_says_so() {
    let fake = FakeAdb::start().await;
    let (tx, mut rx) = mpsc::channel(64);
    let _task = tokio::spawn(run_logdawg(fake.client(), target(Some(10)), LogdawgControl::default(), tx));
    let mut seen = Seen { lines: Vec::new(), infos: Vec::new() };
    until(&mut rx, &mut seen, |s| s.infos.iter().any(|i| i.status.as_deref().is_some_and(|t| t.contains("waiting"))))
        .await;
    fake.add_device(SERIAL, 26);
    fake.logcat(SERIAL, record(1_790_000_001, 4312, 10_234, 5, "Late", "here now"));
    until(&mut rx, &mut seen, |s| !s.lines.is_empty()).await;
    assert_eq!(seen.lines[0].message, "here now");
    // not installed: no uid, and the view falls back to the app's processes
    assert!(seen.infos.iter().all(|i| i.uid.is_none()));
}

#[tokio::test]
async fn a_pause_reads_nothing_and_going_on_brings_what_came_meanwhile() {
    let fake = FakeAdb::start().await;
    fake.add_device(SERIAL, 35);
    fake.install(SERIAL, PACKAGE, 10_234);
    fake.logcat(SERIAL, record(1_790_000_001, 4312, 10_234, 4, "A", "before"));
    let (pause, paused) = watch::channel(false);
    let (tx, mut rx) = mpsc::channel(64);
    let control = LogdawgControl { paused: Some(paused), ..Default::default() };
    let _task = tokio::spawn(run_logdawg(fake.client(), target(Some(100)), control, tx));
    let mut seen = Seen { lines: Vec::new(), infos: Vec::new() };
    until(&mut rx, &mut seen, |s| !s.lines.is_empty()).await;
    pause.send(true).unwrap();
    until(&mut rx, &mut seen, |s| s.infos.iter().any(|i| i.status.as_deref().is_some_and(|t| t.starts_with("paused"))))
        .await;
    // logged while paused: nothing is read
    fake.logcat(SERIAL, record(1_790_000_002, 4312, 10_234, 4, "A", "while paused"));
    assert!(tokio::time::timeout(Duration::from_millis(500), rx.recv()).await.is_err(), "nothing read while paused");
    pause.send(false).unwrap();
    until(&mut rx, &mut seen, |s| s.lines.len() >= 2).await;
    fake.logcat(SERIAL, record(1_790_000_003, 4312, 10_234, 4, "A", "after"));
    until(&mut rx, &mut seen, |s| s.lines.len() >= 3).await;
    let messages: Vec<&str> = seen.lines.iter().map(|l| l.message.as_str()).collect();
    assert_eq!(messages, ["before", "while paused", "after"], "what came meanwhile, once");
    let starts: Vec<String> = fake.commands(SERIAL).into_iter().filter(|c| c.starts_with("logcat ")).collect();
    assert_eq!(starts.len(), 2, "{starts:?}");
    assert!(starts[1].ends_with("-T 1790000001.150"), "from just before the last line: {starts:?}");
}

#[tokio::test]
async fn everything_the_device_has_by_default_and_nothing_from_before_with_0() {
    let fake = FakeAdb::start().await;
    fake.add_device(SERIAL, 35);
    fake.install(SERIAL, PACKAGE, 10_234);
    // the fake device's clock reads 1790000000 s: two lines from before that
    fake.logcat(SERIAL, record(1_789_999_990, 4312, 10_234, 4, "A", "old"));
    fake.logcat(SERIAL, record(1_789_999_995, 4312, 10_234, 4, "A", "older still kept"));
    let (tx, mut rx) = mpsc::channel(64);
    let task = tokio::spawn(run_logdawg(fake.client(), target(None), LogdawgControl::default(), tx));
    let mut seen = Seen { lines: Vec::new(), infos: Vec::new() };
    until(&mut rx, &mut seen, |s| s.lines.len() >= 2).await;
    assert_eq!(seen.lines.iter().map(|l| l.message.as_str()).collect::<Vec<_>>(), ["old", "older still kept"]);
    assert!(fake.commands(SERIAL).contains(&"logcat -B -b main,system,crash".to_string()), "no -T: all of it");
    drop(rx);
    tokio::time::timeout(Duration::from_secs(5), task).await.expect("the reader stops").unwrap();
    // history = 0: from the device's time now on
    let (tx, mut rx) = mpsc::channel(64);
    let _task = tokio::spawn(run_logdawg(fake.client(), target(Some(0)), LogdawgControl::default(), tx));
    let mut seen = Seen { lines: Vec::new(), infos: Vec::new() };
    until(&mut rx, &mut seen, |s| s.infos.iter().any(|i| i.uid.is_some())).await;
    fake.logcat(SERIAL, record(1_790_000_005, 4312, 10_234, 4, "A", "new"));
    until(&mut rx, &mut seen, |s| !s.lines.is_empty()).await;
    assert_eq!(seen.lines.iter().map(|l| l.message.as_str()).collect::<Vec<_>>(), ["new"]);
    assert!(fake.commands(SERIAL).contains(&"logcat -B -b main,system,crash -T 1790000000.000".to_string()));
}

/// Two apps attached on a device: a reader for each, and each gets the whole log, with its own app's
/// uid. One that is paused does not hold up the other.
#[tokio::test]
async fn two_sessions_each_read_the_log_with_their_own_uid() {
    const OTHER: &str = "com.example.other";
    let fake = FakeAdb::start().await;
    fake.add_device(SERIAL, 35);
    fake.install(SERIAL, PACKAGE, 10_234);
    fake.install(SERIAL, OTHER, 10_301);
    fake.logcat(SERIAL, record(1_790_000_001, 4312, 10_234, 4, "A", "shop"));
    let read = |package: &str, paused: watch::Receiver<bool>| {
        let (tx, rx) = mpsc::channel(64);
        let target = LogdawgTarget { package: Some(package.into()), ..target(Some(100)) };
        tokio::spawn(run_logdawg(
            fake.client(),
            target,
            LogdawgControl { paused: Some(paused), ..Default::default() },
            tx,
        ));
        (rx, Seen::nothing())
    };
    let (pause, paused) = watch::channel(false);
    let (_on, reads) = watch::channel(false);
    let (mut shop_rx, mut shop) = read(PACKAGE, paused);
    let (mut other_rx, mut other) = read(OTHER, reads);
    until(&mut shop_rx, &mut shop, |s| !s.lines.is_empty()).await;
    until(&mut other_rx, &mut other, |s| !s.lines.is_empty()).await;
    pause.send_replace(true);
    until(&mut shop_rx, &mut shop, |s| s.infos.iter().any(|i| i.status.as_deref() == Some("paused"))).await;
    fake.logcat(SERIAL, record(1_790_000_002, 5100, 10_301, 4, "B", "other"));
    until(&mut other_rx, &mut other, |s| s.lines.len() >= 2).await;
    pause.send_replace(false);
    until(&mut shop_rx, &mut shop, |s| s.lines.len() >= 2).await;
    for (seen, uid) in [(&shop, 10_234), (&other, 10_301)] {
        assert_eq!(seen.messages(), ["shop", "other"], "none twice");
        assert!(seen.infos.iter().filter_map(|i| i.uid).all(|u| u == uid), "{:?}", seen.infos);
    }
}

/// A device whose clock was set back logs lines older than the ones before. Until 0.5.2 the log
/// stood still until the clock had caught up: logd compares times (two ways, by version), and
/// the reader did too.
#[tokio::test]
async fn a_clock_set_back_hides_and_repeats_nothing() {
    async fn check(api: u32) {
        let fake = FakeAdb::start().await;
        fake.add_device(SERIAL, api);
        fake.install(SERIAL, PACKAGE, 10_234);
        let log = |sec: u32, message: &str| fake.logcat(SERIAL, record(sec, 4312, 10_234, 4, "A", message));
        log(1_789_999_999, "one");
        let (tx, mut rx) = mpsc::channel(64);
        let _task = tokio::spawn(run_logdawg(fake.client(), target(None), LogdawgControl::default(), tx));
        let mut seen = Seen::nothing();
        until(&mut rx, &mut seen, |s| !s.lines.is_empty()).await;
        // while the reader is away
        fake.break_logcat(SERIAL);
        fake.set_clock(SERIAL, -3_600);
        log(1_789_996_401, "an hour back");
        until(&mut rx, &mut seen, |s| s.lines.len() >= 2).await;
        log(1_789_996_402, "three");
        until(&mut rx, &mut seen, |s| s.lines.len() >= 3).await;
        // while it reads: Android 11's logd says nothing more, and later ones go on
        fake.set_clock(SERIAL, -7_200);
        log(1_789_992_803, "two hours back");
        until(&mut rx, &mut seen, |s| s.lines.len() >= 4).await;
        log(1_789_992_804, "five");
        until(&mut rx, &mut seen, |s| s.lines.len() >= 5).await;
        // the clock was asked for again by then, or is now
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while fake.commands(SERIAL).iter().filter(|c| c.starts_with("logcat ")).count() < 3 {
            assert!(tokio::time::Instant::now() < deadline, "the stream did not start again");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        log(1_789_992_805, "six");
        until(&mut rx, &mut seen, |s| s.lines.len() >= 6).await;
        assert_eq!(seen.messages(), ["one", "an hour back", "three", "two hours back", "five", "six"], "API {api}");
        // the timeline's clock runs on through all of it
        let boot = |sec: u64| (8283.09e9 as u64) + 5_000_000 + 250_000_000 + sec * 1_000_000_000;
        assert_eq!((seen.lines[2].ts, seen.lines[5].ts), (boot(2), boot(5)), "API {api}");
    }
    tokio::join!(check(26), check(35));
}

/// Android 11's logd says nothing at all from the moment the clock was set back: it is the
/// silence that has the clock asked for again.
#[tokio::test]
async fn a_log_that_falls_silent_has_its_clock_asked_for() {
    let fake = FakeAdb::start().await;
    fake.add_device(SERIAL, 26);
    fake.install(SERIAL, PACKAGE, 10_234);
    fake.logcat(SERIAL, record(1_789_999_998, 4312, 10_234, 4, "A", "from before the session"));
    fake.logcat(SERIAL, record(1_789_999_999, 4312, 10_234, 4, "A", "one"));
    let (tx, mut rx) = mpsc::channel(64);
    let _task = tokio::spawn(run_logdawg(fake.client(), target(Some(1)), LogdawgControl::default(), tx));
    let mut seen = Seen::nothing();
    until(&mut rx, &mut seen, |s| !s.lines.is_empty()).await;
    fake.set_clock(SERIAL, -3_600);
    for i in 1..4 {
        fake.logcat(SERIAL, record(1_789_996_400 + i, 4312, 10_234, 4, "A", &format!("an hour back {i}")));
    }
    until(&mut rx, &mut seen, |s| s.lines.len() >= 4).await;
    assert_eq!(seen.messages(), ["one", "an hour back 1", "an hour back 2", "an hour back 3"]);
}

/// Set back and cleared while the reader was away: nothing that was read is there to go on from.
#[tokio::test]
async fn a_log_cleared_while_the_clock_was_set_back_is_all_new() {
    let fake = FakeAdb::start().await;
    fake.add_device(SERIAL, 35);
    fake.install(SERIAL, PACKAGE, 10_234);
    fake.logcat(SERIAL, record(1_789_999_999, 4312, 10_234, 4, "A", "one"));
    let (tx, mut rx) = mpsc::channel(64);
    let _task = tokio::spawn(run_logdawg(fake.client(), target(None), LogdawgControl::default(), tx));
    let mut seen = Seen::nothing();
    until(&mut rx, &mut seen, |s| !s.lines.is_empty()).await;
    fake.break_logcat(SERIAL);
    fake.clear_log(SERIAL);
    fake.set_clock(SERIAL, -3_600);
    fake.logcat(SERIAL, record(1_789_996_401, 4312, 10_234, 4, "A", "an hour back"));
    until(&mut rx, &mut seen, |s| s.lines.len() >= 2).await;
    fake.logcat(SERIAL, record(1_789_996_402, 4312, 10_234, 4, "A", "three"));
    until(&mut rx, &mut seen, |s| s.lines.len() >= 3).await;
    assert_eq!(seen.messages(), ["one", "an hour back", "three"]);
}

/// A clock set forward: the lines' times say so, and the clock is asked for again.
#[tokio::test]
async fn a_clock_set_forward_moves_no_line_on_the_timeline() {
    let fake = FakeAdb::start().await;
    fake.add_device(SERIAL, 35);
    fake.install(SERIAL, PACKAGE, 10_234);
    let (tx, mut rx) = mpsc::channel(64);
    let _task = tokio::spawn(run_logdawg(fake.client(), target(None), LogdawgControl::default(), tx));
    let mut seen = Seen::nothing();
    until(&mut rx, &mut seen, |s| s.uid().is_some()).await;
    fake.set_clock(SERIAL, 86_400);
    fake.logcat(SERIAL, record(1_790_086_401, 4312, 10_234, 4, "A", "tomorrow"));
    let clocks = || fake.commands(SERIAL).iter().filter(|c| c.starts_with("cat /proc/uptime")).count();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while clocks() < 2 {
        assert!(tokio::time::Instant::now() < deadline, "the clock was not asked for again");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    fake.logcat(SERIAL, record(1_790_086_402, 4312, 10_234, 4, "A", "a second later"));
    until(&mut rx, &mut seen, |s| s.lines.len() >= 2).await;
    assert_eq!(seen.lines[1].ts, (8283.09e9 as u64) + 5_000_000 + 2_250_000_000);
    assert_eq!(fake.commands(SERIAL).iter().filter(|c| c.starts_with("logcat ")).count(), 1, "the same stream");
}

/// Lines go to the UI every 30 ms. Until 0.5.2 the ones read since were lost when the stream
/// broke: the next one started after them.
#[tokio::test]
async fn what_was_read_just_before_a_break_is_not_lost() {
    let fake = FakeAdb::start().await;
    fake.add_device(SERIAL, 35);
    fake.install(SERIAL, PACKAGE, 10_234);
    let (tx, mut rx) = mpsc::channel(64);
    let _task = tokio::spawn(run_logdawg(fake.client(), target(None), LogdawgControl::default(), tx));
    let mut seen = Seen::nothing();
    for i in 0..3 {
        until(&mut rx, &mut seen, |s| s.infos.iter().filter(|i| i.uid.is_some()).count() > i).await;
        fake.logcat(SERIAL, record(1_790_000_001 + i as u32, 4312, 10_234, 4, "A", &format!("line {i}")));
        tokio::time::sleep(Duration::from_millis(3)).await;
        fake.break_logcat(SERIAL);
    }
    until(&mut rx, &mut seen, |s| s.lines.len() >= 3).await;
    assert_eq!(seen.messages(), ["line 0", "line 1", "line 2"]);
}

/// The device is asked for names, its clock and the app's uid beside the stream. Until 0.5.2 the
/// lines waited for the answer (on Android 8 for up to a second, every minute).
#[tokio::test]
async fn lines_do_not_wait_for_what_else_is_asked() {
    let fake = FakeAdb::start().await;
    fake.add_device(SERIAL, 35);
    fake.install(SERIAL, PACKAGE, 10_234);
    fake.start_process(SERIAL, 4312, PACKAGE);
    fake.stall_commands(SERIAL, Some("cmdline"));
    fake.logcat(SERIAL, record(1_790_000_001, 4312, 10_234, 4, "A", "one"));
    let (tx, mut rx) = mpsc::channel(64);
    let _task = tokio::spawn(run_logdawg(fake.client(), target(None), LogdawgControl::default(), tx));
    let mut seen = Seen::nothing();
    asked_names(&fake, 1).await;
    let start = tokio::time::Instant::now();
    fake.logcat(SERIAL, record(1_790_000_002, 4312, 10_234, 4, "A", "two"));
    until(&mut rx, &mut seen, |s| s.lines.len() >= 2).await;
    assert!(start.elapsed() < Duration::from_secs(2), "after {:?}", start.elapsed());
    assert!(seen.names().is_empty(), "no answer so far: {:?}", seen.names());
    fake.stall_commands(SERIAL, None);
    until(&mut rx, &mut seen, |s| !s.names().is_empty()).await;
    assert_eq!(seen.names(), [(4312, PACKAGE.to_string())]);
}

/// Until 0.5.2 the names in an answer that adb lost were never asked for again, and a uid that
/// adb lost was an app that is not installed.
#[tokio::test]
async fn answers_that_adb_loses_are_asked_for_again() {
    // the clock and the uid (at once, in either order), logcat, the names
    for lost in [0, 1, 3] {
        let fake = FakeAdb::start().await;
        fake.add_device(SERIAL, 35);
        fake.install(SERIAL, PACKAGE, 10_234);
        fake.start_process(SERIAL, 4312, PACKAGE);
        fake.cut_commands(SERIAL, lost..lost + 1);
        fake.logcat(SERIAL, record(1_790_000_001, 4312, 10_234, 4, "A", "one"));
        let (tx, mut rx) = mpsc::channel(64);
        let _task = tokio::spawn(run_logdawg(fake.client(), target(None), LogdawgControl::default(), tx));
        let mut seen = Seen::nothing();
        until(&mut rx, &mut seen, |s| !s.lines.is_empty() && !s.names().is_empty()).await;
        assert_eq!((seen.uid(), seen.names()), (Some(10_234), vec![(4312, PACKAGE.to_string())]), "{lost} lost");
        let names = fake.commands(SERIAL).iter().filter(|c| c.contains("cmdline")).count();
        assert_eq!(names, if lost == 3 { 2 } else { 1 }, "{:?}", fake.commands(SERIAL));
    }
}

/// An app's process is called `<pre-initialized>` until it is told what it runs, and a process
/// that logs its first line is asked for its name right then.
#[tokio::test]
async fn the_name_of_a_process_that_is_still_starting_is_asked_for_again() {
    let fake = FakeAdb::start().await;
    fake.add_device(SERIAL, 35);
    fake.install(SERIAL, PACKAGE, 10_234);
    fake.start_process(SERIAL, 4312, "<pre-initialized>");
    fake.logcat(SERIAL, record(1_790_000_001, 4312, 10_234, 4, "A", "starting"));
    let (tx, mut rx) = mpsc::channel(64);
    let _task = tokio::spawn(run_logdawg(fake.client(), target(None), LogdawgControl::default(), tx));
    asked_names(&fake, 2).await;
    fake.kill_process(SERIAL, 4312);
    fake.start_process(SERIAL, 4312, PACKAGE);
    let mut seen = Seen::nothing();
    until(&mut rx, &mut seen, |s| !s.names().is_empty()).await;
    assert_eq!(seen.names(), [(4312, PACKAGE.to_string())]);
}

/// A process that comes after a while without new ones is asked about at the same pace: all at
/// once, an app that starts slowly would have used up its tries, and be called `<pre-initialized>`
/// for good.
#[tokio::test]
async fn names_are_asked_for_at_the_same_pace_after_a_while_without_any() {
    let fake = FakeAdb::start().await;
    fake.add_device(SERIAL, 35);
    fake.start_process(SERIAL, 4312, PACKAGE);
    fake.logcat(SERIAL, record(1_790_000_001, 4312, 10_234, 4, "A", "one"));
    let (tx, mut rx) = mpsc::channel(64);
    let _task = tokio::spawn(run_logdawg(fake.client(), target(None), LogdawgControl::default(), tx));
    until(&mut rx, &mut Seen::nothing(), |s| !s.names().is_empty()).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    fake.start_process(SERIAL, 4313, "<pre-initialized>");
    fake.logcat(SERIAL, record(1_790_000_003, 4313, 10_234, 4, "A", "starting"));
    let start = tokio::time::Instant::now();
    asked_names(&fake, 4).await;
    assert!(start.elapsed() >= Duration::from_millis(350), "asked 3 times within {:?}", start.elapsed());
}

/// The app may be installed after traffic-police started, or be installed again with another uid.
#[tokio::test]
async fn an_app_installed_meanwhile_gets_its_uid() {
    let fake = FakeAdb::start().await;
    fake.add_device(SERIAL, 35);
    fake.logcat(SERIAL, record(1_790_000_001, 4312, 10_234, 4, "A", "one"));
    let (tx, mut rx) = mpsc::channel(64);
    let _task = tokio::spawn(run_logdawg(fake.client(), target(None), LogdawgControl::default(), tx));
    let mut seen = Seen::nothing();
    until(&mut rx, &mut seen, |s| !s.lines.is_empty()).await;
    assert_eq!(seen.uid(), None, "not installed");
    fake.install(SERIAL, PACKAGE, 10_234);
    until(&mut rx, &mut seen, |s| s.uid().is_some()).await;
    assert_eq!(seen.uid(), Some(10_234));
    assert_eq!(fake.commands(SERIAL).iter().filter(|c| c.starts_with("logcat ")).count(), 1, "the same stream");
}
