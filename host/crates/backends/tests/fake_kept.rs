//! A session that is kept, against the fake device (ARCHITECTURE.md §5.19): traffic-police is
//! closed, and the next one that attaches to the app goes on where it was left. The process that
//! still runs goes on with every side of it, nothing is lost that can be had, and nothing is
//! listed twice. No device is needed.

#[path = "fakes/pages.rs"]
#[allow(dead_code)] // (each test program uses a part of it)
mod pages;
#[path = "fakes/vm.rs"]
mod vm;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use pages::FakePages;
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use traffic_police_adb::logcat::Record;
use traffic_police_backends::{Beside, DeviceTarget, LogdawgControl, LogdawgTarget, goes_on, run_logdawg, run_session};
use traffic_police_core::SessionEvent;
use traffic_police_core::backend::{BackendCommand, ConnectionStatus};
use traffic_police_core::kept::{self, Kept, Saved, Shelf};
use traffic_police_core::model::TxnState;
use traffic_police_core::store::SessionStore;
use traffic_police_fakeadb::{FakeAdb, FakeRuntime};
use vm::{FakeVm, MAIN, PID, TOKEN, serve_get_now};

const SERIAL: &str = "fake-1";
const PACKAGE: &str = "com.example.shop";
const VM_PORT: u16 = 41_000;
const VM_LINE: &str = "I/flutter ( 4321): The Dart VM service is listening on http://127.0.0.1:41000/Wq9tyH3o9fo=/";

/// An app with the capture library, Flutter, and a page in a WebView, on a device, and the folder
/// where its session is kept.
struct App {
    fake: FakeAdb,
    java: FakeRuntime,
    dart: FakeVm,
    pages: FakePages,
    began: Instant,
    dir: PathBuf,
    flutter: bool,
}

impl App {
    async fn start(name: &str) -> App {
        let fake = FakeAdb::start().await;
        fake.add_device(SERIAL, 36);
        fake.install(SERIAL, PACKAGE, 10_234);
        let dart = FakeVm::start(TOKEN).await;
        fake.listen_tcp(SERIAL, VM_PORT, dart.addr);
        fake.run_clocks(SERIAL);
        let began = Instant::now();
        dart.set(|st| st.started = tokio::time::Instant::now());
        let pages = FakePages::start().await;
        let java = FakeRuntime::new(PACKAGE, PACKAGE, PID);
        fake.start_app(SERIAL, &java);
        fake.listen_local(SERIAL, &devtools(PID), Some(pages.addr));
        fake.log(SERIAL, PID, VM_LINE);
        let dir = std::env::temp_dir().join(format!("tp-goes-on-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        App { fake, java, dart, pages, began, dir, flutter: false }
    }

    /// A line of the device's log, of now.
    fn logs(&self, message: &str) {
        self.logs_ahead(message, 0);
    }

    /// One whose time is this much ahead of the app's clock.
    fn logs_ahead(&self, message: &str, ms: u64) {
        let now = self.began.elapsed() + Duration::from_millis(ms);
        let (sec, nsec) = (1_790_000_000 + now.as_secs() as u32, now.subsec_nanos());
        let (tag, message) = ("Shop".to_string(), message.to_string());
        let uid = Some(10_234);
        let r = Record { pid: PID, tid: PID, sec, nsec, buffer: 0, uid, priority: 4, tag, message };
        self.fake.logcat(SERIAL, r);
    }

    /// The page's clock, and the wall clock.
    fn clocks(&self) -> (f64, f64) {
        let passed = self.began.elapsed().as_secs_f64();
        (8_283.09 + passed, 1_790_000_000.0 + passed)
    }

    /// The page opens a socket.
    fn opens(&self, id: &str, url: &str) {
        let (t, wall) = self.clocks();
        self.pages.event("page-1", "webSocketCreated", json!({ "requestId": id, "url": url }));
        let headers = json!({ "headers": { "Upgrade": "websocket" } });
        self.pages.event(
            "page-1",
            "webSocketWillSendHandshakeRequest",
            json!({ "requestId": id, "timestamp": t, "wallTime": wall, "request": headers }),
        );
        let response = json!({ "status": 101, "statusText": "Switching Protocols",
            "headers": { "Upgrade": "websocket" } });
        self.pages.event(
            "page-1",
            "webSocketHandshakeResponseReceived",
            json!({ "requestId": id, "timestamp": t, "response": response }),
        );
    }

    /// A message comes over it.
    fn says(&self, id: &str, text: &str) {
        let p = json!({ "requestId": id, "timestamp": self.clocks().0,
            "response": { "opcode": 1, "mask": false, "payloadData": text } });
        self.pages.event("page-1", "webSocketFrameReceived", p);
    }

    /// Attaches to the app, as the UI does when traffic-police starts.
    fn attach(&self) -> Run {
        let shelf = Shelf::new(self.dir.clone());
        let kept = shelf.open(PACKAGE, Some(SERIAL), SessionStore::new()).unwrap().expect("nobody has it");
        let (time, left) = goes_on(&kept, Some(SERIAL));
        let Kept { log, store, past, saved, .. } = kept;
        let (event_tx, events) = mpsc::channel(256);
        let (commands, command_rx) = mpsc::unbounded_channel();
        let (again, again_rx) = mpsc::unbounded_channel();
        let (status_tx, status) = watch::channel(ConnectionStatus::Waiting(String::new()));
        let target = DeviceTarget {
            serial: Some(SERIAL.into()),
            package: PACKAGE.into(),
            follow: true,
            flutter: self.flutter,
            beside: Beside { dart: true, webview: true },
            ..DeviceTarget::default()
        };
        let lines =
            LogdawgTarget { serial: Some(SERIAL.into()), package: Some(PACKAGE.into()), ..LogdawgTarget::default() };
        let control = LogdawgControl { time: time.clone(), left, ..LogdawgControl::default() };
        tokio::spawn(run_logdawg(self.fake.client(), lines, control, event_tx.clone()));
        let task = tokio::spawn(run_session(
            self.fake.client(),
            target,
            store.source_ids(),
            event_tx,
            command_rx,
            again_rx,
            status_tx,
            Some(log),
            time,
            past,
        ));
        Run { store, events, commands, status, task, saved, _again: again }
    }

    fn acks(&self) -> Vec<u64> {
        self.java.acks().iter().map(|a| a["resume_after_seq"].as_u64().unwrap()).collect()
    }

    fn done(self) {
        std::fs::remove_dir_all(self.dir).unwrap();
    }
}

/// Where the process's WebView listens.
fn devtools(pid: u32) -> String {
    format!("webview_devtools_remote_{pid}")
}

/// One traffic-police, with this app in it.
struct Run {
    store: SessionStore,
    events: mpsc::Receiver<Vec<SessionEvent>>,
    commands: mpsc::UnboundedSender<BackendCommand>,
    status: watch::Receiver<ConnectionStatus>,
    task: JoinHandle<()>,
    saved: Arc<Saved>,
    _again: mpsc::UnboundedSender<DeviceTarget>,
}

impl Run {
    /// Applies events until `done` holds; fails after 10 s.
    async fn until(&mut self, what: &str, done: impl Fn(&Run) -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !done(self) {
            tokio::select! {
                batch = self.events.recv() => self.store.apply_all(batch.expect("the session runs")),
                Ok(()) = self.status.changed() => {}
                _ = tokio::time::sleep_until(deadline) => {
                    panic!("timed out waiting for {what}; status {:?}; {:?}", *self.status.borrow(), rows(&self.store));
                }
            }
        }
    }

    /// Takes what comes for so long.
    async fn a_while(&mut self, ms: u64) {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(ms);
        while let Ok(Some(batch)) = tokio::time::timeout_at(deadline, self.events.recv()).await {
            self.store.apply_all(batch);
        }
    }

    fn live(&self) -> bool {
        matches!(*self.status.borrow(), ConnectionStatus::Live(_))
    }

    /// What is read beside the app's capture now.
    fn parts(&self) -> usize {
        self.store.current_source().map_or(0, |of| self.store.parts(of).count())
    }

    /// The user quits: the capture says goodbye, and what is not on the disk yet is written.
    async fn quit(mut self) -> SessionStore {
        self.commands.send(BackendCommand::Shutdown).unwrap();
        tokio::time::timeout(Duration::from_secs(5), &mut self.task).await.expect("the capture ends").unwrap();
        while let Ok(batch) = self.events.try_recv() {
            self.store.apply_all(batch);
        }
        self.saved.save(kept::state(Value::Null, &self.store), self.store.logs()).unwrap();
        assert!(self.store.sources().all(|s| s.ended.is_some()));
        self.store
    }

    /// Traffic-police is killed: nobody says goodbye.
    async fn killed(self) {
        self.saved.save(kept::state(Value::Null, &self.store), self.store.logs()).unwrap();
        self.task.abort();
        let _ = self.task.await;
        drop(self.events);
        // (its other tasks let go of the session's log as they see that nobody listens)
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

/// Each request in short, by its path: how it is, and how many messages it has.
fn rows(s: &SessionStore) -> Vec<String> {
    let row = |t: &Arc<traffic_police_core::model::Transaction>| {
        let messages = if t.ws.is_empty() { String::new() } else { format!(" {}", t.ws.messages.len()) };
        format!("{} {:?}{messages}", t.url.path, t.state)
    };
    let mut rows: Vec<String> = s.txns().iter().map(row).collect();
    rows.sort();
    rows
}

fn lines(s: &SessionStore) -> Vec<&str> {
    s.logs().iter_from(s.logs().first_id()).map(|l| l.message).collect()
}

fn has(want: &[&str]) -> impl Fn(&Run) -> bool {
    let want: Vec<String> = want.iter().map(|w| w.to_string()).collect();
    move |r| rows(&r.store) == want
}

/// The app ran on while traffic-police was closed: it is the same process with the same socket in
/// its page. Its requests, those of its Flutter code and of its page are there, once each; what
/// the app did meanwhile comes too, and the socket goes on in its row.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_goes_on_after_traffic_police_was_closed() {
    let app = App::start("same").await;
    app.pages.open("page-1");
    serve_get_now(&app.dart, MAIN, "1");
    app.java.request("GET", "http://api.example.com/java", 200);
    let mut r = app.attach();
    r.until("all sides", |r| r.live() && r.parts() == 2).await;
    app.pages.listened("page-1").await;
    app.pages.asks_for("page-1", "7.1", "https://page.example/page");
    app.pages.answer("page-1", "7.1", "a page's text");
    app.opens("7.2", "wss://page.example/socket");
    app.says("7.2", "one");
    app.logs("before");
    let before = ["/java Complete", "/page Complete", "/socket Receiving 1", "/v1/items Complete"];
    r.until("a request of each", has(&before)).await;
    r.until("the line", |r| lines(&r.store) == ["before"]).await;
    let first = r.quit().await;
    app.pages.left_alone().await;

    // closed: the app goes on
    app.java.request("GET", "http://api.example.com/meanwhile", 200);
    app.says("7.2", "nobody hears this");
    app.logs("meanwhile");

    let mut r = app.attach();
    let there = ["/java Complete", "/page Complete", "/socket Detached 1", "/v1/items Complete"];
    assert_eq!(rows(&r.store), there, "all of it is there before anything is attached");
    assert_eq!(lines(&r.store), ["before"]);
    r.until("all sides again", |r| r.live() && r.parts() == 2).await;
    app.pages.listened("page-1").await;
    app.says("7.2", "two");
    app.java.request("GET", "http://api.example.com/later", 200);
    app.logs("later");
    let all = [
        "/java Complete",
        "/later Complete",
        "/meanwhile Complete",
        "/page Complete",
        "/socket Receiving 2",
        "/v1/items Complete",
    ];
    r.until("what came since", has(&all)).await;
    r.until("the lines", |r| lines(&r.store).len() >= 3).await;
    // (another round of reading the Dart side's requests, which has the first one still)
    r.a_while(1_300).await;
    assert_eq!(rows(&r.store), all, "nothing twice");
    assert_eq!(lines(&r.store), ["before", "meanwhile", "later"]);
    let s = &r.store;
    assert_eq!(s.sources().map(|s| s.ended.is_none()).collect::<Vec<_>>(), [true; 3], "the same three");
    let socket = s.txns().iter().find(|t| t.url.path == "/socket").unwrap();
    assert_eq!(socket.end, None);
    let apart = (socket.ws.messages[1].at - socket.ws.messages[0].at) as f64 / 1e9;
    assert!((0.0..10.0).contains(&apart), "its messages are {apart} s apart");
    let body = |s: &SessionStore, path: &str| {
        let t = s.txns().iter().find(|t| t.url.path == path).unwrap().clone();
        s.body_bytes(&t.resp_body)
    };
    for path in ["/page", "/v1/items"] {
        assert!(!body(s, path).is_empty() && body(s, path) == body(&first, path), "{path}");
    }
    let acks = app.acks();
    assert_eq!((acks.len(), acks[0]), (2, 0));
    assert!(acks[1] > 0, "the app is asked for what is new only");
    r.quit().await;

    // and once more
    let r = app.attach();
    let closed = all.map(|row| row.replace("Receiving", "Detached"));
    assert_eq!(rows(&r.store), closed);
    r.quit().await;
    app.done();
}

/// It was killed, so nothing was written at the end. The next one goes on all the same.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_goes_on_after_traffic_police_was_killed() {
    let app = App::start("killed").await;
    app.pages.open("page-1");
    serve_get_now(&app.dart, MAIN, "1");
    app.java.request("GET", "http://api.example.com/java", 200);
    let mut r = app.attach();
    r.until("all sides", |r| r.live() && r.parts() == 2).await;
    app.pages.listened("page-1").await;
    app.opens("7.2", "wss://page.example/socket");
    app.says("7.2", "one");
    r.until("a request of each", has(&["/java Complete", "/socket Receiving 1", "/v1/items Complete"])).await;
    r.killed().await;
    app.java.hang_up();
    app.dart.hang_up();
    app.pages.hang_up();

    let mut r = app.attach();
    assert!(r.store.sources().count() == 3 && r.store.sources().all(|s| s.ended.is_some()));
    r.until("all sides again", |r| r.live() && r.parts() == 2).await;
    app.pages.listened("page-1").await;
    app.says("7.2", "two");
    r.until("the next message", has(&["/java Complete", "/socket Receiving 2", "/v1/items Complete"])).await;
    r.a_while(1_300).await;
    assert_eq!(r.store.len(), 3);
    r.quit().await;
    app.done();
}

/// A page opened a socket while nobody listened: where it goes is not known any more, but what
/// it brings is listed, and goes on in its row next time.
#[tokio::test(flavor = "multi_thread")]
async fn a_socket_from_before_is_listed_with_its_next_message() {
    let app = App::start("socket").await;
    app.pages.open("page-1");
    app.opens("7.2", "wss://page.example/socket");
    let mut r = app.attach();
    r.until("the pages", |r| r.parts() == 2).await;
    app.pages.listened("page-1").await;
    assert_eq!(r.store.len(), 0, "it says nothing");
    app.says("7.2", "one");
    r.until("its message", |r| r.store.len() == 1 && r.store.txn(0).ws.messages.len() == 1).await;
    let t = r.store.txn(0);
    assert_eq!((t.url.raw.as_str(), t.status(), t.state), ("(start not captured)", Some(101), TxnState::Receiving));
    assert!(t.is_websocket() && t.ws.messages[0].at >= t.start);
    r.quit().await;
    let mut r = app.attach();
    r.until("the pages", |r| r.parts() == 2).await;
    app.pages.listened("page-1").await;
    app.says("7.2", "two");
    r.until("its next message", |r| r.store.len() == 1 && r.store.txn(0).ws.messages.len() == 2).await;
    r.quit().await;
    app.done();
}

/// The app was closed too, and opened again: what was captured of its last process stays, and the
/// new one is attached to.
#[tokio::test(flavor = "multi_thread")]
async fn the_apps_next_process_is_captured_into_the_same_session() {
    let app = App::start("next").await;
    app.java.request("GET", "http://api.example.com/first", 200);
    let mut r = app.attach();
    r.until("the first run's request", has(&["/first Complete"])).await;
    r.quit().await;
    app.fake.kill_process(SERIAL, PID);

    // it does not run: the header says so, and what to do
    let mut r = app.attach();
    r.until(
        "the way to go on",
        |r| matches!(&*r.status.borrow(), ConnectionStatus::Detached(why) if why.contains("open it again")),
    )
    .await;
    assert_eq!(rows(&r.store), ["/first Complete"]);
    let next = FakeRuntime::new(PACKAGE, PACKAGE, PID + 1);
    app.fake.start_app(SERIAL, &next);
    next.request("GET", "http://api.example.com/second", 200);
    r.until("the second run's request", has(&["/first Complete", "/second Complete"])).await;
    let of = r.store.current_source().expect("a source");
    // (its Flutter code and its pages may have been read as well, before the first run was quit)
    let runs = r.store.sources().filter(|s| s.part_of.is_none()).count();
    assert_eq!((of.pid, of.ended.is_none(), runs), (PID + 1, true, 2));
    assert!(r.store.txn(1).start > r.store.txn(0).start);
    r.quit().await;
    app.done();
}

/// The device was started again meanwhile, and its boot clock with it: what comes then is after
/// what is there, by as much as has passed.
#[tokio::test(flavor = "multi_thread")]
async fn a_device_that_was_started_again_meanwhile_goes_on() {
    let app = App::start("reboot").await;
    app.java.request("GET", "http://api.example.com/before", 200);
    app.logs("before");
    let mut r = app.attach();
    r.until("the request", has(&["/before Complete"])).await;
    r.until("the line", |r| lines(&r.store) == ["before"]).await;
    r.quit().await;
    app.fake.reboot(SERIAL, 20);
    app.fake.set_online(SERIAL, true);
    // (it counts its processes from the beginning, and may come to the same number)
    let next = FakeRuntime::new(PACKAGE, PACKAGE, PID);
    app.fake.start_app(SERIAL, &next);
    next.request("GET", "http://api.example.com/after", 200);
    app.logs("after");
    let mut r = app.attach();
    r.until("what came after", has(&["/after Complete", "/before Complete"])).await;
    r.until("the line", |r| lines(&r.store) == ["before", "after"]).await;
    let s = &r.store;
    let logs: Vec<u64> = s.logs().iter_from(0).map(|l| l.ts).collect();
    for (what, times) in [("requests", [s.txn(0).start, s.txn(1).start]), ("lines", [logs[0], logs[1]])] {
        let apart = (times[1] as f64 - times[0] as f64) / 1e9;
        assert!((0.0..10.0).contains(&apart), "the {what} are {apart} s apart");
    }
    assert_eq!(s.sources().filter(|s| s.part_of.is_none()).count(), 2);
    r.quit().await;
    app.done();
}

/// The times of the log and of a web page are converted, and can be ahead of the app's clock.
/// That is no emulator's snapshot of an earlier moment: the same process goes on.
#[tokio::test(flavor = "multi_thread")]
async fn a_line_that_is_ahead_of_the_app_changes_nothing() {
    let app = App::start("ahead").await;
    app.java.request("GET", "http://api.example.com/once", 200);
    let mut r = app.attach();
    r.until("the request", has(&["/once Complete"])).await;
    app.logs_ahead("ahead", 1_900);
    r.until("the line", |r| lines(&r.store) == ["ahead"]).await;
    r.quit().await;
    let mut r = app.attach();
    r.until("the app", Run::live).await;
    app.java.request("GET", "http://api.example.com/next", 200);
    r.until("the next request", has(&["/next Complete", "/once Complete"])).await;
    let acks = app.acks();
    assert!(acks.len() == 2 && acks[0] == 0 && acks[1] > 0, "{acks:?}");
    r.quit().await;
    app.done();
}

/// `x` cleared the session before traffic-police was closed: what the app still has of it does
/// not come back.
#[tokio::test(flavor = "multi_thread")]
async fn what_was_cleared_does_not_come_back() {
    let app = App::start("cleared").await;
    app.pages.open("page-1");
    // (which began and ended before the device's clock was here: the app's profile has it still)
    serve_get_now(&app.dart, MAIN, "1");
    app.dart.set(|st| {
        let old = |v: &mut Value| {
            for at in ["/startTime", "/endTime", "/response/startTime", "/response/endTime"] {
                let t = v.pointer_mut(at).unwrap();
                *t = json!(t.as_i64().unwrap() - 60_000_000);
            }
        };
        st.requests.iter_mut().for_each(old);
        st.full.values_mut().for_each(old);
    });
    app.java.request("GET", "http://api.example.com/java", 200);
    let mut r = app.attach();
    r.until("a request of each", has(&["/java Complete", "/v1/items Complete"])).await;
    let at = r.store.latest();
    r.store = r.store.restarted();
    r.saved.clear_requests(at).unwrap();
    app.java.request("GET", "http://api.example.com/new", 200);
    r.until("a new one", has(&["/new Complete"])).await;
    r.quit().await;

    let mut r = app.attach();
    assert_eq!(rows(&r.store), ["/new Complete"]);
    r.until("both sides", |r| r.live() && r.parts() == 2).await;
    r.a_while(1_300).await;
    assert_eq!(rows(&r.store), ["/new Complete"]);
    r.quit().await;
    app.done();
}

/// In Flutter mode there is no capture in the app: the same process goes on by its requests.
#[tokio::test(flavor = "multi_thread")]
async fn flutter_mode_goes_on_too() {
    let app = App { flutter: true, ..App::start("flutter").await };
    app.pages.open("page-1");
    serve_get_now(&app.dart, MAIN, "1");
    let mut r = app.attach();
    r.until("the pages", |r| r.live() && r.parts() == 1).await;
    app.pages.listened("page-1").await;
    app.opens("7.2", "wss://page.example/socket");
    app.says("7.2", "one");
    r.until("a request of each", has(&["/socket Receiving 1", "/v1/items Complete"])).await;
    r.quit().await;

    let mut r = app.attach();
    r.until("the pages again", |r| r.live() && r.parts() == 1).await;
    app.pages.listened("page-1").await;
    app.says("7.2", "two");
    serve_get_now(&app.dart, MAIN, "2");
    let all = ["/socket Receiving 2", "/v1/items Complete", "/v1/items Complete"];
    r.until("what came since", has(&all)).await;
    r.a_while(1_300).await;
    assert_eq!(rows(&r.store), all);
    assert_eq!(r.store.sources().map(|s| s.ended.is_none()).collect::<Vec<_>>(), [true; 2]);
    r.quit().await;
    app.done();
}

/// The app is read in another mode than last time, and then as before: it is the same process, and
/// what each mode reads of it goes on where the last one that read it left off.
#[tokio::test(flavor = "multi_thread")]
async fn another_mode_goes_on_with_the_same_process() {
    for modes in [[false, true, false], [true, false, true]] {
        let mut app = App::start(if modes[0] { "modes-1" } else { "modes-2" }).await;
        app.pages.open("page-1");
        app.java.request("GET", "http://api.example.com/java", 200);
        serve_get_now(&app.dart, MAIN, "1");
        let mut java = false;
        for (n, flutter) in modes.into_iter().enumerate() {
            app.flutter = flutter;
            java |= !flutter;
            let mut r = app.attach();
            r.until("all sides", |r| r.live() && r.parts() == if flutter { 1 } else { 2 }).await;
            app.pages.listened("page-1").await;
            if n == 0 {
                app.opens("7.2", "wss://page.example/socket");
            }
            app.says("7.2", "a message");
            serve_get_now(&app.dart, MAIN, &(n + 2).to_string());
            let mut all = vec!["/v1/items Complete".to_string(); n + 2];
            all.insert(0, format!("/socket Receiving {}", n + 1));
            if java {
                all.insert(0, "/java Complete".into());
            }
            r.until("what came since", |r| rows(&r.store) == all).await;
            r.a_while(1_300).await;
            assert_eq!(rows(&r.store), all, "{modes:?}, run {n}: nothing twice");
            let now = r.store.current_source().expect("a source");
            assert_eq!((now.mode == "flutter", now.ended.is_none(), &now.part_of), (flutter, true, &None));
            assert_eq!(r.store.sources().count(), if java { 3 } else { 2 });
            r.quit().await;
            app.pages.left_alone().await;
        }
        app.done();
    }
}
