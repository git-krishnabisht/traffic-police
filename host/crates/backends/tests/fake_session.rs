//! The captures of attached apps against the fake adb (ARCHITECTURE.md §5.5): two at once, each with
//! its own pause and forward; one that starts over when its app is picked once more; a device that
//! is started again; and the ends.

use std::time::Duration;

use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use traffic_police_adb::logcat::Record;
use traffic_police_backends::{DeviceTarget, LogdawgControl, LogdawgTarget, SessionTime, run_logdawg, run_session};
use traffic_police_core::SessionEvent;
use traffic_police_core::backend::{BackendCommand, ConnectionStatus};
use traffic_police_core::store::SessionStore;
use traffic_police_fakeadb::{FakeAdb, FakeRuntime};

const SERIAL: &str = "fake-1";
const SHOP: &str = "com.example.shop";
const OTHER: &str = "com.example.other";

/// A session as the UI has it: what it shows, and the channels to its capture.
struct Session {
    store: SessionStore,
    events: mpsc::Receiver<Vec<SessionEvent>>,
    commands: mpsc::UnboundedSender<BackendCommand>,
    again: mpsc::UnboundedSender<DeviceTarget>,
    status: watch::Receiver<ConnectionStatus>,
    task: JoinHandle<()>,
}

impl Session {
    fn start(fake: &FakeAdb, package: &str) -> Session {
        let store = SessionStore::new();
        let (event_tx, events) = mpsc::channel(256);
        let (commands, command_rx) = mpsc::unbounded_channel();
        let (again, again_rx) = mpsc::unbounded_channel();
        let (status_tx, status) = watch::channel(ConnectionStatus::Waiting(String::new()));
        let ids = store.source_ids();
        let time = SessionTime::default();
        let log =
            LogdawgTarget { serial: Some(SERIAL.into()), package: Some(package.into()), ..LogdawgTarget::default() };
        let control = LogdawgControl { time: time.clone(), ..LogdawgControl::default() };
        tokio::spawn(run_logdawg(fake.client(), log, control, event_tx.clone()));
        let capture = run_session(
            fake.client(),
            target(package),
            ids,
            event_tx,
            command_rx,
            again_rx,
            status_tx,
            None,
            time,
            Vec::new(),
        );
        Session { store, events, commands, again, status, task: tokio::spawn(capture) }
    }

    fn paths(&self) -> Vec<String> {
        self.store.txns().iter().map(|t| t.url.path.clone()).collect()
    }

    /// Applies events until `done` holds; fails after 10 s with the status and the requests.
    async fn until(&mut self, what: &str, done: impl Fn(&Session) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done(self) {
            tokio::select! {
                batch = self.events.recv() => {
                    batch.expect("the session runs").into_iter().for_each(|e| self.store.apply(e));
                }
                // (the header can change after the last event)
                Ok(()) = self.status.changed() => {}
                _ = tokio::time::sleep_until(deadline) => {
                    panic!("timed out waiting for {what}; status {:?}; {:?}", *self.status.borrow(), self.paths());
                }
            }
        }
    }

    /// The UI drops the session: its capture says goodbye.
    async fn end(self) {
        let Session { commands, events, again, task, .. } = self;
        drop((commands, events, again));
        tokio::time::timeout(Duration::from_secs(5), task).await.expect("the capture ends").unwrap();
    }
}

/// Whether the header says that the app exited and how to go on.
fn exited(s: &Session) -> bool {
    matches!(&*s.status.borrow(), ConnectionStatus::Detached(why) if why.contains("open it again"))
}

fn target(package: &str) -> DeviceTarget {
    DeviceTarget { serial: Some(SERIAL.into()), package: package.into(), follow: true, ..DeviceTarget::default() }
}

/// Two apps attached at once: each is captured all the time, a pause is its own app's, and the end
/// of one leaves the other as it is.
#[tokio::test(flavor = "multi_thread")]
async fn two_apps_are_captured_at_once() {
    let fake = FakeAdb::start().await;
    fake.add_device(SERIAL, 36);
    let shop = FakeRuntime::new(SHOP, SHOP, 4312);
    shop.request("GET", "http://api.example.com/shop", 200);
    fake.start_app(SERIAL, &shop);
    let other = FakeRuntime::new(OTHER, OTHER, 5100);
    other.request("GET", "http://api.example.com/other", 200);
    fake.start_app(SERIAL, &other);

    let (mut a, mut b) = (Session::start(&fake, SHOP), Session::start(&fake, OTHER));
    a.until("the shop's request", |s| s.paths() == ["/shop"]).await;
    b.until("the other app's request", |s| s.paths() == ["/other"]).await;
    assert_eq!(fake.forwards().len(), 2, "one each");

    a.commands.send(BackendCommand::SetRecording(false)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while shop.configs().is_empty() {
        assert!(Instant::now() < deadline, "the shop's pause did not arrive");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(shop.configs()[0]["recording"], false);
    assert!(other.configs().is_empty(), "a pause is one app's: {:?}", other.configs());

    a.end().await;
    assert_eq!(fake.forwards().len(), 1, "the shop's forward went: {:?}", fake.forwards());
    other.request("GET", "http://api.example.com/later", 200);
    b.until("a request after the shop was detached", |s| s.paths() == ["/other", "/later"]).await;
    b.end().await;
    assert!(fake.forwards().is_empty(), "{:?}", fake.forwards());
}

/// An app picked once more, after another traffic-police took it over: its capture starts over in
/// the same session and goes on where it ended, with the pause as it is now, and one forward.
#[tokio::test(flavor = "multi_thread")]
async fn an_app_picked_once_more_goes_on_where_its_capture_ended() {
    let fake = FakeAdb::start().await;
    fake.add_device(SERIAL, 36);
    let shop = FakeRuntime::new(SHOP, SHOP, 4312);
    shop.request("GET", "http://api.example.com/before", 200);
    fake.start_app(SERIAL, &shop);
    let mut s = Session::start(&fake, SHOP);
    s.until("the first request", |s| s.paths() == ["/before"]).await;
    s.commands.send(BackendCommand::SetRecording(false)).unwrap();

    shop.replace();
    s.until("the end of the capture", |s| {
        s.store.sources().all(|src| src.ended.is_some())
            && matches!(&*s.status.borrow(), ConnectionStatus::Detached(why) if why.contains("took over"))
    })
    .await;
    shop.request("GET", "http://api.example.com/meanwhile", 200);
    s.again.send(target(SHOP)).unwrap();
    s.until("what came meanwhile", |s| s.paths().last().is_some_and(|p| p == "/meanwhile")).await;
    assert_eq!(s.paths(), ["/before", "/meanwhile"], "none lost, none twice");
    let source = s.store.current_source().expect("the app");
    assert!(s.store.sources().count() == 1 && source.ended.is_none(), "the same process goes on");
    let acks = shop.acks();
    assert_eq!(acks.len(), 2);
    assert_eq!(acks[1]["config"]["recording"], false, "the pause goes on");
    assert_eq!(fake.forwards().len(), 1, "{:?}", fake.forwards());
    s.end().await;
    assert!(fake.forwards().is_empty(), "{:?}", fake.forwards());
}

/// The device is started again (an emulator, mostly), and its boot clock begins again. The app is
/// attached to once it is opened; its requests, and the log's lines, come after the ones from
/// before, which stay. (Until 0.5.3 they were drawn before them, and the header said DETACHED.)
#[tokio::test(flavor = "multi_thread")]
async fn a_device_that_is_started_again_goes_on() {
    let fake = FakeAdb::start().await;
    fake.add_device(SERIAL, 36);
    fake.install(SERIAL, SHOP, 10_234);
    fake.run_clocks(SERIAL);
    let began = std::time::Instant::now();
    let line = |pid: u32, message: &str| {
        let now = began.elapsed();
        let (sec, nsec) = (1_790_000_000 + now.as_secs() as u32, now.subsec_nanos());
        let (tag, message) = ("Shop".to_string(), message.to_string());
        fake.logcat(
            SERIAL,
            Record { pid, tid: pid, sec, nsec, buffer: 0, uid: Some(10_234), priority: 4, tag, message },
        );
    };
    let shop = FakeRuntime::new(SHOP, SHOP, 4312);
    fake.start_app(SERIAL, &shop);
    let mut s = Session::start(&fake, SHOP);
    s.until("the app", |s| matches!(*s.status.borrow(), ConnectionStatus::Live(_))).await;
    shop.request("GET", "http://api.example.com/before", 200);
    line(4312, "before");
    s.until("the request and the line", |s| s.paths() == ["/before"] && s.store.logs().len() == 1).await;

    fake.reboot(SERIAL, 20);
    s.until(
        "the device to be gone",
        |s| matches!(&*s.status.borrow(), ConnectionStatus::Waiting(w) if w.contains("disconnected")),
    )
    .await;
    fake.set_online(SERIAL, true);
    s.until("the way to go on", exited).await;
    let again = FakeRuntime::new(SHOP, SHOP, 2050);
    fake.start_app(SERIAL, &again);
    again.request("GET", "http://api.example.com/after", 200);
    line(2050, "after");
    s.until("what came after", |s| s.paths() == ["/before", "/after"] && s.store.logs().len() == 2).await;

    let store = &s.store;
    let source = store.current_source().expect("the app");
    assert_eq!((source.pid, source.ended.is_none(), store.sources().count()), (2050, true, 2));
    let logs: Vec<u64> = store.logs().iter_from(store.logs().first_id()).map(|l| l.ts).collect();
    for (what, times) in [("requests", [store.txn(0).start, store.txn(1).start]), ("lines", [logs[0], logs[1]])] {
        let apart = (times[1] as f64 - times[0] as f64) / 1e9;
        assert!((0.0..10.0).contains(&apart), "the {what} are {apart} s apart");
    }
    let apart = (store.txn(1).start as f64 - logs[1] as f64) / 1e9;
    assert!(apart.abs() < 1.0, "a request and a line of the same moment are {apart} s apart");
    s.end().await;
}

/// An emulator came back from a snapshot of an earlier moment: the app's process in it is the one
/// that was captured, with its clock and its count of events as they were then. It is not gone on
/// with where the capture was, which would leave out all it captures until it has caught up.
#[tokio::test(flavor = "multi_thread")]
async fn a_process_from_an_older_snapshot_is_captured_from_its_start() {
    let fake = FakeAdb::start().await;
    fake.add_device(SERIAL, 36);
    let shop = FakeRuntime::new(SHOP, SHOP, 4312);
    fake.start_app(SERIAL, &shop);
    for path in ["one", "two", "three"] {
        shop.request("GET", &format!("http://api.example.com/{path}"), 200);
    }
    let mut s = Session::start(&fake, SHOP);
    s.until("three requests", |s| s.paths() == ["/one", "/two", "/three"]).await;
    fake.reboot(SERIAL, 8_000);
    let then = FakeRuntime::new(SHOP, SHOP, 4312);
    fake.start_app(SERIAL, &then);
    then.request("GET", "http://api.example.com/one", 200);
    fake.set_online(SERIAL, true);
    s.until("the app", |s| matches!(*s.status.borrow(), ConnectionStatus::Live(_)) && s.paths().len() == 4).await;
    then.request("GET", "http://api.example.com/new", 200);
    s.until("a new request", |s| s.paths().last().is_some_and(|p| p == "/new")).await;
    assert_eq!(then.acks()[0]["resume_after_seq"], 0);
    assert_eq!(s.store.sources().map(|s| s.ended.is_some()).collect::<Vec<_>>(), [true, false]);
    s.end().await;
}
