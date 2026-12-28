//! An app's other sides (ARCHITECTURE.md §5.18) against the fake device: the requests of its
//! Flutter code (from a fake Dart VM service) and of its web pages (from a fake WebView's DevTools)
//! are listed beside those that the library or the agent captures, for as long as that does. Pause,
//! a restart, a device that is away and another traffic-police reach all of them. No device is
//! needed.

#[path = "fakes/harness.rs"]
mod harness;
#[path = "fakes/pages.rs"]
mod pages;
#[path = "fakes/vm.rs"]
mod vm;

use std::sync::Arc;
use std::time::{Duration, Instant};

use harness::{Harness, live};
use pages::FakePages;
use serde_json::{Value, json};
use traffic_police_backends::webview::{self, Pages};
use traffic_police_backends::{AgentKit, Beside, DeviceTarget};
use traffic_police_core::backend::{BackendCommand, ConnectionStatus};
use traffic_police_core::model::SourceInfo;
use traffic_police_core::store::SessionStore;
use traffic_police_fakeadb::{FakeAdb, FakeRuntime};
use vm::{FakeVm, MAIN, PID, TOKEN, serve_get_of};

const SERIAL: &str = "fake-1";
const PACKAGE: &str = "com.example.shop";
const ENGINE: &str = "io.flutter.embedding.engine.FlutterJNI";
const VM_PORT: u16 = 41_000;
const VM_LINE: &str = "I/flutter ( 4321): The Dart VM service is listening on http://127.0.0.1:41000/Wq9tyH3o9fo=/";
const WEBVIEW_LINE: &str =
    "I/WebViewFactory( 4321): Loading com.google.android.webview version 151.0.7922.199 (code 792219935)";

fn target() -> DeviceTarget {
    let beside = Beside { dart: true, webview: true };
    DeviceTarget {
        serial: Some(SERIAL.into()),
        package: PACKAGE.into(),
        follow: true,
        beside,
        ..DeviceTarget::default()
    }
}

/// Where the process's WebView listens.
fn devtools(pid: u32) -> String {
    format!("webview_devtools_remote_{pid}")
}

/// An app with all three: the capture library, Flutter, and a page in a WebView.
struct App {
    fake: FakeAdb,
    java: FakeRuntime,
    dart: FakeVm,
    pages: FakePages,
}

impl App {
    async fn start() -> App {
        let app = App::without_sides().await;
        app.fake.listen_local(SERIAL, &devtools(PID), Some(app.pages.addr));
        app.fake.log(SERIAL, PID, VM_LINE);
        app
    }

    /// Its Flutter engine has not said anything yet, and it has not loaded its WebView.
    async fn without_sides() -> App {
        let fake = FakeAdb::start().await;
        fake.add_device(SERIAL, 36);
        let dart = FakeVm::start(TOKEN).await;
        fake.listen_tcp(SERIAL, VM_PORT, dart.addr);
        fake.run_clocks(SERIAL);
        dart.set(|st| st.started = tokio::time::Instant::now());
        let pages = FakePages::start().await;
        let java = FakeRuntime::new(PACKAGE, PACKAGE, PID);
        fake.start_app(SERIAL, &java);
        App { fake, java, dart, pages }
    }

    /// HTTP logging in its Dart isolate.
    fn dart_logging(&self) -> Option<bool> {
        self.dart.state.lock().unwrap().logging.get(MAIN).copied()
    }
}

fn paths(s: &SessionStore) -> Vec<&str> {
    let mut paths: Vec<&str> = s.txns().iter().map(|t| t.url.path.as_str()).collect();
    paths.sort_unstable();
    paths
}

/// These requests are listed, and have ended.
fn has(s: &SessionStore, want: &[&str]) -> bool {
    paths(s) == want && s.txns().iter().all(|t| !t.state.is_open())
}

/// What is read beside the app's capture now.
fn parts(s: &SessionStore) -> Vec<&str> {
    let mut parts: Vec<&str> =
        s.current_source().map(|of| s.parts(of).map(|p| p.mode.as_str()).collect()).unwrap_or_default();
    parts.sort_unstable();
    parts
}

fn source<'a>(s: &'a SessionStore, mode: &str) -> &'a SourceInfo {
    let mut of_mode = s.sources().filter(|x| x.mode == mode);
    let first = of_mode.next().unwrap_or_else(|| panic!("a {mode} source"));
    assert!(of_mode.next().is_none(), "one {mode} source");
    first
}

#[tokio::test(flavor = "multi_thread")]
async fn the_requests_of_flutter_and_of_web_pages_are_listed_with_the_others() {
    let app = App::start().await;
    app.pages.open("page-1");
    serve_get_of(&app.dart, MAIN, "1");
    app.java.request("GET", "http://api.example.com/java", 200);
    let mut h = Harness::start(&app.fake, target());
    h.until("all sides", |s, st| live(st) && parts(s) == ["flutter", "webview"] && s.len() == 2).await;
    app.pages.listened("page-1").await;
    app.pages.asks_for("page-1", "7.1", "https://page.example/api/session");
    app.pages.answer("page-1", "7.1", "a page's text");
    let all = ["/api/session", "/java", "/v1/items"];
    h.until("a request of each", |s, _| has(s, &all)).await;
    assert_eq!(app.dart_logging(), Some(true));

    let s = &h.store;
    let main = s.current_source().expect("a source");
    assert_eq!((main.mode.as_str(), main.part_of.as_ref()), ("library", None));
    for (path, mode, client) in
        [("/v1/items", "flutter", "dart:io 3.13.5"), ("/api/session", "webview", "WebView 151.0.7922.199")]
    {
        let t = s.txns().iter().find(|t| t.url.path == path).unwrap();
        let of = source(s, mode);
        assert_eq!((t.key.source, of.part_of.as_ref()), (of.id, Some(&main.instance)), "{path}");
        assert_eq!((of.pid, of.package.as_str()), (PID, PACKAGE), "the same process");
        assert_eq!((t.status(), t.client.as_ref().unwrap().label().as_str()), (Some(200), client));
    }
    let t = s.txns().iter().find(|t| t.url.path == "/api/session").unwrap();
    let host = ("Host".to_string(), "page.example".to_string());
    assert_eq!(t.req_headers, [host], "what the page's request went out with");
    assert_eq!(&s.body_bytes(&t.resp_body)[..], b"a page's text");

    // all of it ends with the capture, and the app is left as it was found
    let store = h.quit().await;
    assert!(store.sources().count() == 3 && store.sources().all(|x| x.ended.is_some()));
    assert_eq!(app.dart_logging(), Some(false), "it was off before");
    app.pages.left_alone().await;
    assert!(app.fake.forwards().is_empty(), "no forward is left: {:?}", app.fake.forwards());
}

/// The page is held as it starts until it is listened to, so its first request is not missed.
#[tokio::test(flavor = "multi_thread")]
async fn a_web_view_that_the_app_loads_later_is_read_from_its_first_request() {
    let app = App::without_sides().await;
    let mut h = Harness::start(&app.fake, target());
    h.until("the app", |_, st| live(st)).await;
    app.fake.log(SERIAL, PID, WEBVIEW_LINE);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let there = Instant::now();
    app.fake.listen_local(SERIAL, &devtools(PID), Some(app.pages.addr));
    h.until("its pages", |s, _| parts(s) == ["webview"]).await;
    // (it is looked for by itself only every 10 s)
    assert!(there.elapsed() < Duration::from_secs(2), "{:?}", there.elapsed());
    app.pages.open("page-1");
    app.pages.asks_for("page-1", "1.1", "https://page.example/");
    app.pages.answer("page-1", "1.1", "<!doctype html>");
    h.until("the page itself", |s, _| has(s, &["/"])).await;
    let asked = app.pages.calls("page-1");
    let at = |m: &str| asked.iter().position(|a| a == m).unwrap_or_else(|| panic!("{m} in {asked:?}"));
    assert!(at("Network.enable") < at("Runtime.runIfWaitingForDebugger"), "{asked:?}");
    h.quit().await;
}

/// A page is held as it starts only by who can let it go: an old WebView is left alone, and it is
/// said why its pages are not read. Its version is known from the app's log, or from itself, and
/// one that does not know what it is asked is an old one.
#[tokio::test(flavor = "multi_thread")]
async fn an_old_web_view_is_left_alone() {
    const OLD: &str = "74.0.3729.185";
    for (says, logs) in [(OLD, true), (OLD, false), ("", true), ("", false)] {
        let app = App::without_sides().await;
        app.pages.is_version(says);
        app.pages.open("page-1");
        if logs {
            app.fake.log(SERIAL, PID, &WEBVIEW_LINE.replace(pages::VERSION, OLD));
        } else {
            app.fake.listen_local(SERIAL, &devtools(PID), Some(app.pages.addr));
        }
        let mut h = Harness::start(&app.fake, target());
        h.until("the reason", |s, _| !s.diagnostics().is_empty()).await;
        app.java.request("GET", "http://api.example.com/java", 200);
        h.until("the app's requests as before", |s, _| has(s, &["/java"])).await;
        let [d] = h.store.diagnostics() else { panic!("{:?}", h.store.diagnostics()) };
        assert_eq!((d.level.as_str(), d.code.as_str()), ("warn", "webview_too_old"));
        let which = if logs || !says.is_empty() { "(WebView 74.0.3729.185)" } else { "(an old WebView)" };
        assert!(d.message.contains(which) && d.message.contains("91 or newer"), "{}", d.message);
        assert_eq!(h.store.hidden_because().len(), 1);
        app.pages.left_alone().await;
        assert!(app.pages.calls("").iter().all(|c| c == "Browser.getVersion"), "{:?}", app.pages.calls(""));
        assert_eq!(app.pages.calls("page-1"), [""; 0], "its page runs as it does alone");
        h.quit().await;
    }
}

/// WebView opens no DevTools for an app that does not let its pages be read, and the user is told
/// what to change.
#[tokio::test(flavor = "multi_thread")]
async fn it_is_said_once_that_an_apps_web_pages_may_not_be_read() {
    let app = App::without_sides().await;
    let mut h = Harness::start(&app.fake, target());
    h.until("the app", |_, st| live(st)).await;
    app.fake.log(SERIAL, PID, WEBVIEW_LINE);
    h.until("the reason", |s, _| !s.diagnostics().is_empty()).await;
    app.java.request("GET", "http://api.example.com/java", 200);
    h.until("the app's requests as before", |s, _| has(s, &["/java"])).await;
    let [d] = h.store.diagnostics() else { panic!("{:?}", h.store.diagnostics()) };
    assert_eq!((d.level.as_str(), d.code.as_str()), ("warn", "webview_not_debuggable"));
    assert!(
        d.message.contains("WebView 151.0.7922.199") && d.message.contains("setWebContentsDebuggingEnabled(true)"),
        "{}",
        d.message
    );
    // it is no source of requests
    assert_eq!(h.store.sources().count(), 1);
    h.quit().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pause_reaches_every_side() {
    let app = App::start().await;
    app.pages.open("page-1");
    let mut h = Harness::start(&app.fake, target());
    h.until("all sides", |s, _| parts(s) == ["flutter", "webview"]).await;
    let turned = |on: bool| {
        let app = &app;
        async move {
            for _ in 0..200 {
                if app.dart_logging() == Some(on) && app.java.configs().last().is_some_and(|c| c["recording"] == on) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("recording is not {on}: {:?}, {:?}", app.dart_logging(), app.java.configs());
        }
    };
    app.pages.listened("page-1").await;
    h.send(BackendCommand::SetRecording(false));
    turned(false).await;
    app.pages.asks_for("page-1", "7.1", "https://page.example/while-paused");
    app.pages.answer("page-1", "7.1", "not listed");
    tokio::time::sleep(Duration::from_millis(100)).await;
    h.send(BackendCommand::SetRecording(true));
    turned(true).await;
    app.pages.asks_for("page-1", "7.2", "https://page.example/after");
    app.pages.answer("page-1", "7.2", "listed");
    h.until("the page's next request", |s, _| has(s, &["/after"])).await;
    h.quit().await;
}

/// The app's next process has its own sides, each a part of its own capture.
#[tokio::test(flavor = "multi_thread")]
async fn an_app_that_starts_again_has_its_sides_again() {
    let app = App::start().await;
    app.pages.open("page-1");
    let mut h = Harness::start(&app.fake, target());
    h.until("all sides", |s, _| parts(s) == ["flutter", "webview"]).await;
    app.pages.listened("page-1").await;
    app.pages.asks_for("page-1", "7.1", "https://page.example/first");
    app.pages.answer("page-1", "7.1", "1");
    h.until("the first run's request", |s, _| has(s, &["/first"])).await;

    app.fake.listen_local(SERIAL, &devtools(PID), None);
    app.pages.close("page-1");
    app.pages.hang_up();
    app.fake.kill_process(SERIAL, PID);
    h.until("the end of all", |s, _| s.sources().count() == 3 && s.sources().all(|x| x.ended.is_some())).await;
    assert!(matches!(&*h.status.borrow(), ConnectionStatus::Detached(why) if why.contains("open it again")));

    let next = FakeRuntime::new(PACKAGE, PACKAGE, PID + 1);
    let pages = FakePages::start().await;
    app.fake.start_app(SERIAL, &next);
    app.fake.listen_local(SERIAL, &devtools(PID + 1), Some(pages.addr));
    h.until("the second run's pages", |s, st| live(st) && parts(s) == ["webview"]).await;
    pages.open("page-1");
    pages.asks_for("page-1", "7.1", "https://page.example/second");
    pages.answer("page-1", "7.1", "2");
    h.until("the second run's request", |s, _| has(s, &["/first", "/second"])).await;
    let of = h.store.current_source().expect("a source");
    assert_eq!(of.pid, PID + 1);
    h.quit().await;
}

/// The same process after the device was away: its sources go on, and nothing is listed twice.
#[tokio::test(flavor = "multi_thread")]
async fn a_device_that_was_away_goes_on_with_every_side() {
    let app = App::start().await;
    app.pages.open("page-1");
    serve_get_of(&app.dart, MAIN, "1");
    app.java.request("GET", "http://api.example.com/java", 200);
    let mut h = Harness::start(&app.fake, target());
    h.until("all sides", |s, _| parts(s) == ["flutter", "webview"] && s.len() == 2).await;
    app.pages.listened("page-1").await;
    app.pages.asks_for("page-1", "7.1", "https://page.example/before");
    app.pages.answer("page-1", "7.1", "1");
    h.until("a request of each", |s, _| has(s, &["/before", "/java", "/v1/items"])).await;

    app.fake.set_online(SERIAL, false);
    app.pages.hang_up();
    h.until("the end of all", |s, _| s.sources().all(|x| x.ended.is_some())).await;
    app.fake.set_online(SERIAL, true);
    h.until("all sides again", |s, st| live(st) && parts(s) == ["flutter", "webview"]).await;
    app.pages.listened("page-1").await;
    app.pages.asks_for("page-1", "7.2", "https://page.example/later");
    app.pages.answer("page-1", "7.2", "2");
    app.java.request("GET", "http://api.example.com/later-too", 200);
    let all = ["/before", "/java", "/later", "/later-too", "/v1/items"];
    h.until("what came later", |s, _| has(s, &all)).await;
    // (a second round of the Dart side's reading)
    tokio::time::sleep(Duration::from_millis(1_200)).await;
    let store = h.quit().await;
    assert_eq!(paths(&store), all);
    assert_eq!(store.sources().count(), 3, "the same sources");
    assert_eq!(app.dart_logging(), Some(false), "it is still known that it was off");
}

/// A bad moment of the app's own connection does not touch the others.
#[tokio::test(flavor = "multi_thread")]
async fn the_sides_are_read_on_while_the_capture_connects_again() {
    let app = App::start().await;
    app.pages.open("page-1");
    let mut h = Harness::start(&app.fake, target());
    h.until("all sides", |s, _| parts(s) == ["flutter", "webview"]).await;
    app.pages.listened("page-1").await;
    app.pages.asks_for("page-1", "7.1", "https://page.example/open");
    h.until("the page's request", |s, _| s.len() == 1).await;
    app.java.hang_up();
    h.until("the capture to go", |_, st| !live(st)).await;
    app.pages.answer("page-1", "7.1", "and its answer");
    h.until("both", |s, st| live(st) && has(s, &["/open"])).await;
    assert_eq!(h.store.txn(0).status(), Some(200));
    let asked = app.pages.calls("");
    assert_eq!(asked.iter().filter(|m| *m == "Target.setAutoAttach").count(), 1, "one connection: {asked:?}");
    h.quit().await;
}

/// Another traffic-police captures the app, and reads its Dart side as well: what that needs stays
/// on.
#[tokio::test(flavor = "multi_thread")]
async fn what_another_traffic_police_needs_stays_on() {
    let app = App::start().await;
    let mut h = Harness::start(&app.fake, target());
    h.until("all sides", |s, _| parts(s) == ["flutter", "webview"] && app.dart_logging() == Some(true)).await;
    app.java.replace();
    h.until("the end", |s, st| {
        matches!(st, ConnectionStatus::Detached(why) if why.contains("another traffic-police"))
            && s.sources().all(|x| x.ended.is_some())
    })
    .await;
    h.quit().await;
    assert_eq!(app.dart_logging(), Some(true));
    app.pages.left_alone().await;
}

/// Attach mode, where the app has no library in it: the agent sees none of these requests either.
#[tokio::test(flavor = "multi_thread")]
async fn attach_mode_has_the_sides_too() {
    let fake = FakeAdb::start().await;
    fake.add_device(SERIAL, 36);
    let (dart, pages) = (FakeVm::start(TOKEN).await, FakePages::start().await);
    fake.listen_tcp(SERIAL, VM_PORT, dart.addr);
    fake.run_clocks(SERIAL);
    dart.set(|st| st.started = tokio::time::Instant::now());
    fake.start_plain_app(SERIAL, &FakeRuntime::new(PACKAGE, PACKAGE, PID));
    fake.listen_local(SERIAL, &devtools(PID), Some(pages.addr));
    fake.log(SERIAL, PID, VM_LINE);
    serve_get_of(&dart, MAIN, "1");
    let kit = AgentKit::embedded(b"boot", b"runtime", [b"arm64", b"arm", b"x64"]);
    let mut h = Harness::start(&fake, DeviceTarget { attach: Some(Arc::new(kit)), ..target() });
    h.until("all sides", |s, st| live(st) && parts(s) == ["flutter", "webview"]).await;
    pages.open("page-1");
    pages.asks_for("page-1", "1.1", "https://page.example/");
    pages.answer("page-1", "1.1", "<!doctype html>");
    h.until("a request of each", |s, _| has(s, &["/", "/v1/items"])).await;
    assert_eq!(h.store.current_source().map(|s| s.mode.as_str()), Some("attach"));
    h.quit().await;
}

/// In Flutter mode it is the Dart side that the pages are a part of.
#[tokio::test(flavor = "multi_thread")]
async fn flutter_mode_lists_the_apps_web_pages_too() {
    let app = App::start().await;
    app.pages.open("page-1");
    serve_get_of(&app.dart, MAIN, "1");
    let beside = Beside { dart: true, webview: true };
    let mut h = Harness::start(&app.fake, DeviceTarget { flutter: true, beside, ..target() });
    h.until("the pages", |s, st| live(st) && parts(s) == ["webview"]).await;
    app.pages.listened("page-1").await;
    app.pages.asks_for("page-1", "7.1", "https://page.example/api/session");
    app.pages.answer("page-1", "7.1", "a page's text");
    h.until("a request of each", |s, _| has(s, &["/api/session", "/v1/items"])).await;
    let main = h.store.current_source().expect("a source");
    assert_eq!((main.mode.as_str(), main.part_of.as_ref()), ("flutter", None));
    assert_eq!(source(&h.store, "webview").part_of.as_ref(), Some(&main.instance));
    let store = h.quit().await;
    assert!(store.sources().count() == 2 && store.sources().all(|x| x.ended.is_some()));
    app.pages.left_alone().await;
}

/// OkHttp requests that Flutter's `ok_http` package makes are the capture's: dart:io's profile has
/// them as well.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_that_two_sides_know_of_is_listed_once() {
    let app = App::start().await;
    serve_get_of(&app.dart, MAIN, "1");
    app.dart.set(|st| {
        let made_by = |entry: &mut Value| entry["request"]["connectionInfo"]["package"] = json!("package:ok_http");
        st.requests.iter_mut().for_each(made_by);
        st.full.values_mut().for_each(made_by);
    });
    app.java.request("GET", "https://api.example.com/v1/items?page=2", 200);
    let mut h = Harness::start(&app.fake, target());
    h.until("both", |s, _| parts(s).contains(&"flutter") && s.len() == 1).await;
    tokio::time::sleep(Duration::from_millis(1_200)).await;
    let store = h.quit().await;
    assert_eq!(paths(&store), ["/v1/items"]);
    assert_eq!(store.txn(0).key.source, source(&store, "library").id);
}

/// Reading the Dart side goes over a socket of the app, so Android counts it for the app. The app
/// did not do that: its graph stays empty while it does nothing, and a body that is fetched is
/// not one that it sent.
#[tokio::test(flavor = "multi_thread")]
async fn reading_the_dart_side_is_not_drawn_as_the_apps_traffic() {
    const OF_THE_APP: (u64, u64) = (1 << 20, 1 << 18);
    let app = App::start().await;
    // (as the library samples it: every 500 ms, and sent when it changed)
    let sampler = {
        let (java, state) = (app.java.clone(), app.dart.state.clone());
        let (mut last, mut since) = (OF_THE_APP, java.traffic(None, OF_THE_APP.0, OF_THE_APP.1));
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                let (rx, tx) = state.lock().unwrap().counted;
                let now = (OF_THE_APP.0 + rx, OF_THE_APP.1 + tx);
                if now != last {
                    java.traffic(Some(since), now.0, now.1);
                    last = now;
                }
                since = java.now();
            }
        })
    };
    let counted = || app.dart.state.lock().unwrap().counted;
    let mut h = Harness::start(&app.fake, target());
    h.until("both", |s, _| parts(s).contains(&"flutter") && s.traffic().has_app_data()).await;
    let (began, polls) = (counted(), app.dart.calls("ext.dart.io.getHttpProfile").len());
    h.until("four more questions", |_, _| app.dart.calls("ext.dart.io.getHttpProfile").len() >= polls + 4).await;
    assert!(counted().0 > began.0 + 4 * 200 && counted().1 > began.1 + 4 * 150, "{began:?} {:?}", counted());

    // a body of 300,000 bytes, which comes as an array of numbers
    serve_get_of(&app.dart, MAIN, "1");
    app.dart.set(|st| {
        let entry = st.full.values_mut().next().unwrap();
        entry["responseBody"] = json!(vec![b'x'; 300_000]);
    });
    h.until("the request", |s, _| has(s, &["/v1/items"])).await;
    let sent = counted().1;
    assert!(sent > 1_200_000, "{sent}");
    // (its last sample comes at most 500 ms later)
    let end = Instant::now() + Duration::from_millis(1_500);
    h.until("the samples", |_, _| Instant::now() > end).await;
    sampler.abort();
    let store = h.quit().await;
    assert_eq!(store.txn(0).resp_body.total, 300_000);
    assert_eq!(store.traffic().app_total(), (0, 0), "{:?} were counted", counted());
}

/// Neither is looked for when the settings say so, nor is an app without Flutter asked for it.
#[tokio::test(flavor = "multi_thread")]
async fn only_what_may_be_read_is_looked_for() {
    let app = App::start().await;
    let mut h = Harness::start(&app.fake, DeviceTarget { beside: Beside::default(), ..target() });
    h.until("the app", |_, st| live(st)).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let store = h.quit().await;
    assert_eq!(store.sources().count(), 1);
    assert_eq!((app.dart_logging(), app.pages.calls("").len()), (None, 0));
    let commands = app.fake.commands(SERIAL);
    assert!(!commands.iter().any(|c| c.contains("logcat")), "{commands:?}");

    let app = App::without_sides().await;
    let mut h = Harness::start(&app.fake, target());
    h.until("the app", |_, st| live(st)).await;
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    let store = h.quit().await;
    assert_eq!(store.sources().count(), 1);
    assert!(store.diagnostics().is_empty(), "{:?}", store.diagnostics());
}

/// A Flutter app without a VM service (a release engine in a debuggable app): it is said why its
/// requests are missing.
#[tokio::test(flavor = "multi_thread")]
async fn it_is_said_once_that_an_apps_flutter_requests_cannot_be_read() {
    let app = App::without_sides().await;
    app.fake.has_flutter(SERIAL, PACKAGE);
    app.fake.set_static(SERIAL, PID, ENGINE, "vmServiceUri", None);
    let mut h = Harness::start(&app.fake, target());
    h.within(20, "the reason", |s, _| !s.diagnostics().is_empty()).await;
    let [d] = h.store.diagnostics() else { panic!("{:?}", h.store.diagnostics()) };
    assert_eq!((d.level.as_str(), d.code.as_str()), ("warn", "flutter_not_read"));
    assert!(live(&h.status.borrow()), "the capture itself goes on");
    // and its log may say later that it is there after all
    app.fake.log(SERIAL, PID, VM_LINE);
    serve_get_of(&app.dart, MAIN, "1");
    h.until("its requests", |s, _| has(s, &["/v1/items"])).await;
    h.quit().await;
}

/// What `doctor` finds of an app's web pages.
#[tokio::test(flavor = "multi_thread")]
async fn doctor_tells_whether_web_pages_can_be_read() {
    let app = App::without_sides().await;
    let adb = app.fake.client();
    let device = adb.devices().await.unwrap().remove(0);
    let check = || webview::check(&adb, &device, PID);
    assert_eq!(check().await, Ok(Pages::None));
    app.fake.log(SERIAL, PID, WEBVIEW_LINE);
    let version = pages::VERSION.to_string();
    assert_eq!(check().await, Ok(Pages::Closed(version.clone())));
    app.fake.listen_local(SERIAL, &devtools(PID), Some(app.pages.addr));
    assert_eq!(check().await, Ok(Pages::Open(version)));
    app.pages.is_version("90.0.4430.210");
    assert_eq!(check().await, Ok(Pages::TooOld("90.0.4430.210".into())));
    app.pages.is_version("");
    app.fake.log(SERIAL, PID, &WEBVIEW_LINE.replace(pages::VERSION, "58.0.3029.125"));
    assert_eq!(check().await, Ok(Pages::TooOld("58.0.3029.125".into())));
    app.pages.left_alone().await;
}
