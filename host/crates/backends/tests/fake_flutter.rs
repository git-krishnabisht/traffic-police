//! The Flutter backend (ARCHITECTURE.md §5.16) against a fake adb server and a fake Dart VM
//! service: the address found in logcat or given by the app itself, HTTP logging turned on in
//! the app's isolates, requests read from the profile with their bodies, a failure, pause, an
//! isolate paused in a debugger, connections that drop, a device clock that is set, DDS in front
//! of the VM service, an app too old, and the app's exit. No device or Flutter app is needed.

#[path = "fakes/harness.rs"]
mod harness;
#[path = "fakes/vm.rs"]
mod vm;

use std::collections::HashSet;
use std::time::Duration;

use harness::{Harness, live};
use serde_json::json;
use tokio::time::Instant;
use traffic_police_adb::{AdbError, StaticString};
use traffic_police_backends::{DeviceTarget, flutter};
use traffic_police_core::backend::{BackendCommand, ConnectionStatus};
use traffic_police_core::decode::decode_body;
use traffic_police_core::model::TxnState;
use traffic_police_core::store::SessionStore;
use traffic_police_fakeadb::FakeAdb;
use vm::{FakeVm, MAIN, PID, TOKEN, get_entry, post_entry, serve_get, serve_get_now, serve_get_of};

const SERIAL: &str = "fake-1";
const PACKAGE: &str = "com.example.flutter_shop";
const DEVICE_PORT: u16 = 41_000;
/// The address on the device, as the app logs it and as Flutter's engine keeps it.
const ADDRESS: &str = "http://127.0.0.1:41000/Wq9tyH3o9fo=/";
const ENGINE: &str = "io.flutter.embedding.engine.FlutterJNI";
const WORKER: &str = "isolates/78";

fn target() -> DeviceTarget {
    DeviceTarget { serial: Some(SERIAL.into()), package: PACKAGE.into(), flutter: true, ..DeviceTarget::default() }
}

fn the_app(fake: &FakeAdb, vm: &FakeVm) {
    the_app_without_a_line(fake, vm);
    fake.log(SERIAL, PID, &format!("I/flutter ( 4321): The Dart VM service is listening on {ADDRESS}"));
}

/// The app after its log line has left the device's log.
fn the_app_without_a_line(fake: &FakeAdb, vm: &FakeVm) {
    fake.add_device(SERIAL, 36);
    fake.start_process(SERIAL, PID, PACKAGE);
    fake.listen_tcp(SERIAL, DEVICE_PORT, vm.addr);
    fake.run_clocks(SERIAL);
    vm.set(|st| st.started = Instant::now());
}

/// The first `n` requests have ended, with their bodies.
fn ended(s: &SessionStore, n: usize) -> bool {
    s.len() == n && s.txns().iter().all(|t| !t.state.is_open())
}

#[tokio::test(flavor = "multi_thread")]
async fn reads_requests_with_their_bodies_and_follows_pause_and_exit() {
    let fake = FakeAdb::start().await;
    let vm = FakeVm::start(TOKEN).await;
    the_app(&fake, &vm);
    serve_get(&vm);
    let mut h = Harness::start(&fake, target());
    h.until("the GET", |s, st| live(st) && s.len() == 1 && !s.txn(0).state.is_open()).await;

    // HTTP logging is on in the app's isolate (asked first, then turned on)
    assert_eq!(vm.state.lock().unwrap().logging.get("isolates/77"), Some(&true));

    let src = h.store.sources().next().expect("a source");
    assert_eq!((src.mode.as_str(), src.package.as_str(), src.pid), ("flutter", PACKAGE, PID));
    let t = h.store.txn(0);
    assert_eq!((t.method.as_str(), t.url.raw.as_str()), ("GET", "https://api.example.com/v1/items?page=2"));
    assert_eq!(t.status(), Some(200));
    assert_eq!(t.client.as_ref().map(|c| c.label()).as_deref(), Some("dart:io 3.13.5"));
    assert_eq!(t.thread.as_ref().unwrap().name, "isolate main");
    assert_eq!(t.conn.as_ref().unwrap().remote.as_ref().unwrap().ip, "203.0.113.10");
    // the body as the app read it, decompressed, while the header still says gzip
    assert!(t.resp_body.decoded);
    let headers = t.resp.as_ref().map(|r| &r.headers);
    assert!(headers.unwrap().iter().any(|(n, v)| n == "content-encoding" && v == "gzip"));
    let d = decode_body(h.store.body_bytes(&t.resp_body), h.store.decoding_headers(t, headers).as_deref(), 1 << 20);
    assert_eq!((d.error, &d.bytes[..]), (None, &br#"{"items":[1,2]}"#[..]));
    // its timing, from dart:io's events (device time: the clocks the fake device reported):
    // connected 10 ms after the start, sent at 20 ms, headers at 200 ms, the body at 230 ms
    let p = t.phases(h.store.latest());
    assert_eq!(p.connect.map(|(a, b)| b - a), Some(10_000_000), "{p:?}");
    assert_eq!(p.wait.map(|(a, b)| b - a), Some(180_000_000), "{p:?}");
    assert_eq!(p.receive.map(|(a, b)| b - a), Some(30_000_000), "{p:?}");
    assert_eq!(t.start, 8_283_095_000_000 + 50_000_000_000, "wall-clock µs to device ns");
    // the POST is not shown before dart:io has its request
    assert_eq!(h.store.len(), 1);

    // the POST fails
    {
        let mut st = vm.state.lock().unwrap();
        let mut failed = post_entry();
        failed["endTime"] = json!(1_790_000_060_005_000i64);
        failed["request"] = json!({ "error": "SocketException: Connection refused (OS Error: Connection refused, errno = 111), address = 10.0.2.2, port = 9" });
        st.full.insert("17".into(), failed.clone());
        st.requests = vec![get_entry(), failed];
    }
    h.until("the failure", |s, _| s.len() == 2 && s.txn(1).state == TxnState::Failed).await;
    let f = h.store.txn(1).failure.clone().unwrap();
    assert_eq!((f.class.as_str(), f.phase.as_deref()), ("SocketException", Some("connect")));
    assert_eq!(h.store.len(), 2, "each request once, however often it is polled");
    assert_eq!(vm.calls("ext.dart.io.getHttpProfileRequest").len(), 2, "each body fetched once");

    // pause: dart:io stops recording new requests
    h.send(BackendCommand::SetRecording(false));
    vm.until_called("to stop logging", |vm| {
        vm.calls("ext.dart.io.httpEnableTimelineLogging").last().is_some_and(|p| p["enabled"] == false)
    })
    .await;

    // the app exits
    fake.kill_process(SERIAL, PID);
    let _ = vm.stop.send(true);
    h.until("the end", |_, st| matches!(st, ConnectionStatus::Detached(_))).await;
    let store = h.quit().await;
    assert!(store.sources().next().unwrap().ended.is_some(), "the source ended");
    assert!(fake.forwards().is_empty(), "none is made: {:?}", fake.forwards());
}

/// Another tool turns HTTP logging off: that is said, once. The app is asked now and then whether it
/// is on. The stream that would tell is not listened to: Flutter posts an event there for each frame
/// that it draws, so an app with a spinner sent 25 KB a second to nobody but us (until 2026-12-29).
#[tokio::test(flavor = "multi_thread")]
async fn logging_that_is_turned_off_is_noticed_without_an_event_for_each_frame() {
    let fake = FakeAdb::start().await;
    let vm = FakeVm::start(TOKEN).await;
    the_app(&fake, &vm);
    let mut h = Harness::start(&fake, target());
    h.until("the app is live", |_, st| live(st)).await;
    let is_on = |vm: &FakeVm| vm.state.lock().unwrap().logging.get(MAIN).copied();
    vm.until_called("to log requests", |vm| is_on(vm) == Some(true)).await;

    vm.state.lock().unwrap().logging.insert(MAIN.into(), false);
    let said = |s: &SessionStore| s.diagnostics().iter().filter(|d| d.code == "flutter_logging_off").count();
    h.until("it is said", |s, _| said(s) > 0).await;
    let asked = |vm: &FakeVm| {
        let calls = vm.calls("ext.dart.io.httpEnableTimelineLogging");
        calls.iter().filter(|p| p.get("enabled").is_none()).count()
    };
    let before = asked(&vm);
    vm.until_called("whether it is on now", |vm| asked(vm) > before).await;
    assert_eq!((is_on(&vm), said(&h.store)), (Some(false), 1), "said once, and left to whoever turned it off");
    let streams: Vec<_> = vm.calls("streamListen").iter().map(|p| p["streamId"].clone()).collect();
    assert_eq!(streams, ["Isolate"]);
    assert_eq!(said(&h.quit().await), 1);
}

/// The app exits and is opened again, as the UI follows it: its new process has another VM
/// service, and what was read before stays. The first one was picked by its pid; the next one may
/// have the same (the device was started again).
#[tokio::test(flavor = "multi_thread")]
async fn an_app_opened_again_is_read_again() {
    for pid in [PID + 1000, PID] {
        let fake = FakeAdb::start().await;
        let vm = FakeVm::start(TOKEN).await;
        the_app(&fake, &vm);
        serve_get_of(&vm, MAIN, "1");
        let mut h = Harness::start(&fake, DeviceTarget { pid: Some(PID), follow: true, ..target() });
        h.until("the first GET", |s, st| live(st) && ended(s, 1)).await;
        fake.kill_process(SERIAL, PID);
        vm.stop.send_replace(true);
        h.until("the way to go on", |_, st| matches!(st, ConnectionStatus::Detached(m) if m.contains("open it again")))
            .await;
        let again = FakeVm::start(TOKEN).await;
        let port = DEVICE_PORT + 1;
        fake.start_process(SERIAL, pid, PACKAGE);
        fake.listen_tcp(SERIAL, port, again.addr);
        again.set(|st| st.started = Instant::now());
        serve_get_of(&again, MAIN, "1");
        let address = format!("http://127.0.0.1:{port}/{TOKEN}/");
        fake.log(SERIAL, pid, &format!("I/flutter ( {pid}): The Dart VM service is listening on {address}"));
        h.until("the second GET", |s, st| live(st) && ended(s, 2)).await;
        let store = h.quit().await;
        let sources: Vec<(u32, bool)> = store.sources().map(|s| (s.pid, s.ended.is_some())).collect();
        assert_eq!(sources, [(PID, true), (pid, true)]);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn waits_for_the_address_and_goes_through_dds() {
    let fake = FakeAdb::start().await;
    // a Flutter tool's DDS on this computer owns the VM service: the upgrade is redirected there
    let dds = FakeVm::start("dds=").await;
    serve_get(&dds);
    let vm = FakeVm::start(TOKEN).await;
    vm.state.lock().unwrap().redirect = Some(format!("http://127.0.0.1:{}/dds=/", dds.addr.port()));
    fake.add_device(SERIAL, 36);
    fake.start_process(SERIAL, PID, PACKAGE);
    fake.listen_tcp(SERIAL, DEVICE_PORT, vm.addr);
    // the app starts: Flutter is loaded, and no address is known or logged yet
    fake.set_static(SERIAL, PID, ENGINE, "vmServiceUri", None);
    let mut h = Harness::start(&fake, target());
    h.until(
        "waiting for the address",
        |_, st| matches!(st, ConnectionStatus::Waiting(m) if m.contains("Dart VM service")),
    )
    .await;
    fake.log(
        SERIAL,
        PID,
        "I/flutter ( 4321): The Dart VM service is listening on http://127.0.0.1:41000/Wq9tyH3o9fo=/",
    );
    h.until("the GET through DDS", |s, st| live(st) && s.len() == 1 && !s.txn(0).state.is_open()).await;
    assert!(vm.calls("getVM").is_empty(), "the VM service itself was not used");
    assert!(!dds.calls("getVM").is_empty());
    assert_eq!(dds.state.lock().unwrap().logging.get("isolates/77"), Some(&true));
    h.quit().await;
    // the app is left as it was found: logging off
    assert_eq!(dds.state.lock().unwrap().logging.get("isolates/77"), Some(&false));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dart_too_old_is_refused_with_its_version() {
    let fake = FakeAdb::start().await;
    let vm = FakeVm::start(TOKEN).await;
    vm.state.lock().unwrap().dart_io_major = 3;
    the_app(&fake, &vm);
    let mut h = Harness::start(&fake, target());
    h.until("the refusal", |_, st| matches!(st, ConnectionStatus::Failed(_))).await;
    let ConnectionStatus::Failed(m) = h.status.borrow().clone() else { unreachable!() };
    assert!(m.contains("version 3") && m.contains("Flutter 3.22"), "{m}");
    h.quit().await;
    assert!(fake.forwards().is_empty());
}

/// Flutter's engine keeps the address in the app, and a debuggable app tells it a debugger. A
/// busy phone's log loses the line within a minute, and until 0.5.2 the app was then not found.
#[tokio::test(flavor = "multi_thread")]
async fn an_app_whose_log_line_is_gone_tells_its_address_itself() {
    let fake = FakeAdb::start().await;
    let vm = FakeVm::start(TOKEN).await;
    the_app_without_a_line(&fake, &vm);
    fake.set_static(SERIAL, PID, ENGINE, "vmServiceUri", Some(ADDRESS));
    serve_get(&vm);
    let mut h = Harness::start(&fake, target());
    h.until("the GET", |s, st| live(st) && ended(s, 1)).await;
    h.quit().await;
    assert!(fake.forwards().is_empty(), "none is made: {:?}", fake.forwards());
}

/// While a Flutter tool runs the app, the address in the app is the tool's DDS on this computer.
#[tokio::test(flavor = "multi_thread")]
async fn the_address_an_app_tells_may_be_a_tools_on_this_computer() {
    let fake = FakeAdb::start().await;
    let vm = FakeVm::start(TOKEN).await;
    let dds = FakeVm::start("dds=").await;
    the_app_without_a_line(&fake, &vm);
    fake.set_static(SERIAL, PID, ENGINE, "vmServiceUri", Some(&format!("http://127.0.0.1:{}/dds=/", dds.addr.port())));
    serve_get(&dds);
    let mut h = Harness::start(&fake, target());
    h.until("the GET through DDS", |s, st| live(st) && ended(s, 1)).await;
    // the tool lets go of the app, which has the VM service to itself again
    fake.set_static(SERIAL, PID, ENGINE, "vmServiceUri", Some(ADDRESS));
    serve_get_of(&vm, MAIN, "-7");
    dds.stop.send_replace(true);
    h.until("the GET after the tool", |s, st| live(st) && ended(s, 2)).await;
    assert_eq!(h.store.sources().count(), 1, "one process, one segment");
    h.quit().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_line_of_an_older_process_with_the_same_pid_does_not_hold_it_up() {
    let fake = FakeAdb::start().await;
    let vm = FakeVm::start(TOKEN).await;
    the_app_without_a_line(&fake, &vm);
    fake.log(SERIAL, PID, "I/flutter ( 4321): The Dart VM service is listening on http://127.0.0.1:40999/older=/");
    fake.set_static(SERIAL, PID, ENGINE, "vmServiceUri", Some(ADDRESS));
    serve_get(&vm);
    let mut h = Harness::start(&fake, target());
    h.until("the GET", |s, st| live(st) && ended(s, 1)).await;
    h.quit().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn it_says_why_an_app_has_no_address() {
    type Set = fn(&FakeAdb);
    let cases: [(&str, Set); 4] = [
        ("has not loaded Flutter", |_| {}),
        ("without a Dart VM service", |f| f.set_static(SERIAL, PID, ENGINE, "vmServiceUri", None)),
        ("a debugger attached to it", |f| f.hold_debugger(SERIAL, PID, true)),
        // the service of a process that is not debuggable is refused, like a missing one's
        ("is not debuggable", |f| f.refuse_debuggers(SERIAL)),
    ];
    for (says, set) in cases {
        let fake = FakeAdb::start().await;
        let vm = FakeVm::start(TOKEN).await;
        the_app_without_a_line(&fake, &vm);
        set(&fake);
        let mut h = Harness::start(&fake, target());
        h.until(says, |_, st| matches!(st, ConnectionStatus::Waiting(m) if m.contains(says) && m.contains(PACKAGE)))
            .await;
        h.quit().await;
    }
}

/// What `doctor --mode flutter` reports. Until 0.5.2 it looked for the capture library in the app,
/// and said that a Flutter app needs it.
#[tokio::test(flavor = "multi_thread")]
async fn doctor_finds_the_vm_service_and_changes_nothing() {
    let fake = FakeAdb::start().await;
    let vm = FakeVm::start(TOKEN).await;
    fake.add_device(SERIAL, 36);
    let adb = fake.client();
    let device = adb.devices().await.unwrap().remove(0);
    let check = || async { flutter::check(&adb, &device, &target()).await };
    assert_eq!(check().await, Ok(None), "the app does not run");
    fake.start_process(SERIAL, PID, PACKAGE);
    fake.listen_tcp(SERIAL, DEVICE_PORT, vm.addr);
    let trouble = check().await.unwrap_err();
    assert_eq!(trouble.what, format!("{PACKAGE} (pid {PID}) has not loaded Flutter"));
    // an older process's line is there, and the app tells its own address: found at once
    fake.log(SERIAL, PID, "I/flutter ( 4321): The Dart VM service is listening on http://127.0.0.1:40999/older=/");
    fake.set_static(SERIAL, PID, ENGINE, "vmServiceUri", Some(ADDRESS));
    let found = check().await.unwrap().expect("the app runs");
    assert_eq!((found.dart.as_str(), found.through_a_tool, &found.trouble), ("3.13.5", false, &None));
    // one isolate that answers is enough; none is said
    vm.set(|st| {
        st.isolates = vec![(MAIN, "main"), (WORKER, "worker")];
        st.paused = HashSet::from([MAIN]);
    });
    assert_eq!(check().await.unwrap().unwrap().trouble, None);
    vm.set(|st| st.paused = HashSet::from([MAIN, WORKER]));
    let trouble = check().await.unwrap().unwrap().trouble.expect("nothing answers");
    assert!(trouble.what.contains("paused in a debugger"), "{trouble}");
    vm.set(|st| {
        st.paused.clear();
        st.dart_io_major = 3;
    });
    let trouble = check().await.unwrap().unwrap().trouble.expect("too old");
    assert!(trouble.what.contains("version 3") && trouble.fix.contains("Flutter 3.22"), "{trouble}");
    // it only asked
    let asked: HashSet<String> = vm.state.lock().unwrap().calls.iter().map(|(m, _)| m.clone()).collect();
    assert_eq!(asked, HashSet::from(["getVM".to_string(), "ext.dart.io.getVersion".to_string()]));
    assert!(fake.forwards().is_empty());
}

/// The address that worked is kept: the line may be gone by the time the connection drops, and a
/// debugger may keep the app from telling.
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_connection_comes_back_without_the_log_line() {
    let fake = FakeAdb::start().await;
    let vm = FakeVm::start(TOKEN).await;
    the_app(&fake, &vm);
    serve_get(&vm);
    let mut h = Harness::start(&fake, target());
    h.until("the GET", |s, st| live(st) && ended(s, 1)).await;
    fake.clear_log(SERIAL);
    fake.hold_debugger(SERIAL, PID, true);
    vm.hang_up();
    h.until("the lost connection", |_, st| !live(st)).await;
    serve_get_of(&vm, MAIN, "-7");
    h.until("the GET after it", |s, st| live(st) && ended(s, 2)).await;
    assert_eq!(h.store.sources().count(), 1, "one process, one segment");
    h.quit().await;
    // logging was off before the first connection, and is again
    assert_eq!(vm.state.lock().unwrap().logging.get(MAIN), Some(&false));
}

/// Until 0.5.2 an adb command that failed after the connection dropped was "the app exited".
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_adb_loses_is_not_the_apps_exit() {
    let fake = FakeAdb::start().await;
    let vm = FakeVm::start(TOKEN).await;
    the_app(&fake, &vm);
    serve_get(&vm);
    let mut h = Harness::start(&fake, target());
    h.until("the GET", |s, st| live(st) && ended(s, 1)).await;
    let next = fake.commands(SERIAL).len();
    fake.cut_commands(SERIAL, next..next + 1);
    vm.hang_up();
    h.until("the lost connection", |_, st| !live(st)).await;
    serve_get_of(&vm, MAIN, "-7");
    h.until("the GET after it", |s, st| live(st) && ended(s, 2)).await;
    assert_eq!(fake.commands(SERIAL)[next], format!("pidof '{PACKAGE}'"), "whose answer was lost");
    h.quit().await;
}

/// An isolate that does not answer (paused in a debugger, or busy as the app starts) is read
/// once it does, and holds nothing up until then: not the other isolates, and not quitting.
#[tokio::test(flavor = "multi_thread")]
async fn a_paused_isolate_holds_nothing_up_and_is_read_when_it_goes_on() {
    let fake = FakeAdb::start().await;
    let vm = FakeVm::start(TOKEN).await;
    the_app(&fake, &vm);
    vm.set(|st| {
        st.isolates.push((WORKER, "worker"));
        st.paused.insert(MAIN);
    });
    serve_get_of(&vm, MAIN, "1");
    serve_get_of(&vm, WORKER, "2");
    let mut h = Harness::start(&fake, target());
    let start = Instant::now();
    h.until("the worker's GET", |s, st| live(st) && ended(s, 1)).await;
    assert!(start.elapsed() < Duration::from_secs(2), "after {:?}", start.elapsed());
    assert_eq!(h.store.txn(0).thread.as_ref().unwrap().name, "isolate worker");
    // it goes on after longer than any call used to wait
    tokio::time::sleep(Duration::from_millis(4_500)).await;
    vm.set(|st| st.paused.clear());
    h.until("the main isolate's GET", |s, _| ended(s, 2)).await;
    assert_eq!(h.store.txn(1).thread.as_ref().unwrap().name, "isolate main");
    // paused again, while its profile is asked for
    vm.set(|st| st.paused.extend([MAIN, WORKER]));
    let asked = vm.calls("ext.dart.io.getHttpProfile").len();
    vm.until_called("for a profile", |vm| vm.calls("ext.dart.io.getHttpProfile").len() > asked).await;
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    let profiles = |vm: &FakeVm| {
        let of = |i: &str| vm.calls("ext.dart.io.getHttpProfile").iter().filter(|p| p["isolateId"] == i).count();
        (of(MAIN), of(WORKER))
    };
    let waiting = profiles(&vm);
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    assert_eq!(profiles(&vm), waiting, "a paused isolate is asked once, not once a second");
    let start = Instant::now();
    h.quit().await;
    assert!(start.elapsed() < Duration::from_secs(2), "quitting took {:?}", start.elapsed());
}

/// A body on its way when the connection drops is fetched over the next one. Until 0.5.2 the
/// request stayed open for good: its entry had been read, and the profile does not repeat it.
#[tokio::test(flavor = "multi_thread")]
async fn a_body_cut_off_is_fetched_again_and_given_up_the_second_time() {
    let fake = FakeAdb::start().await;
    let vm = FakeVm::start(TOKEN).await;
    the_app(&fake, &vm);
    vm.set(|st| st.keep_bodies = true);
    serve_get_of(&vm, MAIN, "1");
    let mut h = Harness::start(&fake, target());
    let fetched = |vm: &FakeVm| vm.calls("ext.dart.io.getHttpProfileRequest").len();
    vm.until_called("for the body", |vm| fetched(vm) == 1).await;
    // the profile lists what changed since the last read: not this one again
    vm.set(|st| st.requests.clear());
    vm.hang_up();
    vm.until_called("for the body again", |vm| fetched(vm) == 2).await;
    assert!(h.store.txns().iter().all(|t| t.state.is_open()));
    vm.set(|st| st.keep_bodies = false);
    h.until("the GET with its body", |s, _| ended(s, 1)).await;
    let body = |h: &Harness, i: u32| h.store.body_bytes(&h.store.txn(i).resp_body).len();
    assert_eq!(body(&h, 0), br#"{"items":[1,2]}"#.len());

    // one that ends the connection each time (too large for one message, say)
    vm.set(|st| st.keep_bodies = true);
    serve_get_of(&vm, MAIN, "2");
    vm.until_called("for the second body", |vm| fetched(vm) == 3).await;
    vm.set(|st| st.requests.clear());
    vm.hang_up();
    vm.until_called("for it again", |vm| fetched(vm) == 4).await;
    vm.hang_up();
    h.until("the second GET, without its body", |s, _| ended(s, 2)).await;
    assert_eq!((h.store.txn(1).status(), body(&h, 1)), (Some(200), 0));
    assert_eq!(fetched(&vm), 4, "not asked for a third time");
    h.quit().await;
}

/// A request that ended just before the app did is not left open for want of its body.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_that_ended_before_the_app_did_is_not_left_open() {
    let fake = FakeAdb::start().await;
    let vm = FakeVm::start(TOKEN).await;
    the_app(&fake, &vm);
    vm.set(|st| st.keep_bodies = true);
    serve_get_of(&vm, MAIN, "1");
    serve_get_of(&vm, MAIN, "2");
    let mut h = Harness::start(&fake, target());
    vm.until_called("for a body", |vm| !vm.calls("ext.dart.io.getHttpProfileRequest").is_empty()).await;
    fake.kill_process(SERIAL, PID);
    vm.stop.send_replace(true);
    h.until("the end", |_, st| matches!(st, ConnectionStatus::Detached(_))).await;
    let store = h.quit().await;
    let states: Vec<TxnState> = store.txns().iter().map(|t| t.state).collect();
    assert_eq!(states, [TxnState::Complete, TxnState::Complete]);
    assert_eq!(store.txn(0).status(), Some(200));
}

/// The device is started again, and its boot clock with it: the app's next process comes after the
/// one before on the timeline.
#[tokio::test(flavor = "multi_thread")]
async fn a_device_that_is_started_again_goes_on() {
    let fake = FakeAdb::start().await;
    let vm = FakeVm::start(TOKEN).await;
    the_app(&fake, &vm);
    let began = vm.state.lock().unwrap().started;
    serve_get_now(&vm, MAIN, "1");
    let mut h = Harness::start(&fake, DeviceTarget { follow: true, ..target() });
    h.until("the first GET", |s, st| live(st) && ended(s, 1)).await;
    vm.stop.send_replace(true);
    fake.reboot(SERIAL, 20);
    h.until("the device to be gone", |_, st| !live(st)).await;
    fake.set_online(SERIAL, true);
    let again = FakeVm::start(TOKEN).await;
    let (pid, port) = (2050, DEVICE_PORT + 1);
    fake.start_process(SERIAL, pid, PACKAGE);
    fake.listen_tcp(SERIAL, port, again.addr);
    // the wall clock went on
    again.set(|st| st.started = began);
    serve_get_now(&again, MAIN, "1");
    let address = format!("http://127.0.0.1:{port}/{TOKEN}/");
    fake.log(SERIAL, pid, &format!("I/flutter ( {pid}): The Dart VM service is listening on {address}"));
    h.until("the second GET", |s, st| live(st) && ended(s, 2)).await;
    let store = h.quit().await;
    let ends: Vec<u64> = store.txns().iter().map(|t| t.end.unwrap()).collect();
    let apart = (ends[1] as f64 - ends[0] as f64) / 1e9;
    assert!((0.0..10.0).contains(&apart), "{apart} s apart");
    assert!(store.sources().all(|s| s.started >= ends[0] - 1_000_000_000), "{:?}", store.sources().collect::<Vec<_>>());
}

/// The app's times are the device's wall clock. Until 0.5.2 its requests moved on the timeline
/// when that was set, some were lost when it was set back, and the app's exit went where this
/// computer's clock said: hours away when the two did not agree.
#[tokio::test(flavor = "multi_thread")]
async fn a_clock_set_meanwhile_loses_no_request_and_moves_none() {
    let fake = FakeAdb::start().await;
    let vm = FakeVm::start(TOKEN).await;
    the_app(&fake, &vm);
    vm.set(|st| st.isolates.push((WORKER, "worker")));
    serve_get_now(&vm, MAIN, "main 1");
    serve_get_now(&vm, WORKER, "worker 1");
    let mut h = Harness::start(&fake, target());
    h.until("the GETs", |s, st| live(st) && ended(s, 2)).await;
    for (n, seconds) in [(2, -3_600), (3, 86_400), (4, 0)] {
        fake.set_clock(SERIAL, seconds);
        vm.set(|st| st.clock_set = seconds);
        // one of the two is read after the change was noticed
        serve_get_now(&vm, MAIN, &format!("main {n}"));
        serve_get_now(&vm, WORKER, &format!("worker {n}"));
        h.until(&format!("the GETs at {seconds} s"), |s, _| ended(s, 2 * n)).await;
    }
    fake.kill_process(SERIAL, PID);
    vm.stop.send_replace(true);
    h.until("the end", |_, st| matches!(st, ConnectionStatus::Detached(_))).await;
    let store = h.quit().await;
    let mut times: Vec<u64> = store.txns().iter().map(|t| t.start).collect();
    times.sort_unstable();
    times.push(store.sources().next().unwrap().ended.as_ref().unwrap().0);
    let seconds: Vec<f64> = times.windows(2).map(|w| (w[1] as f64 - w[0] as f64) / 1e9).collect();
    assert!(seconds.iter().all(|s| (0.0..10.0).contains(s)), "one after another: {seconds:?} s");
}

/// Android froze the app: it answers when it runs again, and the status says so meanwhile.
#[tokio::test(flavor = "multi_thread")]
async fn a_frozen_app_is_said_to_be_frozen() {
    let fake = FakeAdb::start().await;
    let vm = FakeVm::start(TOKEN).await;
    the_app(&fake, &vm);
    serve_get(&vm);
    let mut h = Harness::start(&fake, target());
    h.until("the GET", |s, st| live(st) && ended(s, 1)).await;
    fake.freeze(SERIAL, PID, true);
    vm.set(|st| _ = st.paused.insert(MAIN));
    h.until("frozen", |_, st| matches!(st, ConnectionStatus::Waiting(m) if m.contains("froze"))).await;
    fake.freeze(SERIAL, PID, false);
    serve_get_of(&vm, MAIN, "-7");
    vm.set(|st| st.paused.clear());
    h.until("the GET after it", |s, st| live(st) && ended(s, 2)).await;
    h.quit().await;
}

#[tokio::test]
async fn a_static_string_is_read_as_a_debugger_reads_it() {
    let fake = FakeAdb::start().await;
    for (serial, api) in [("android-8", 26), ("android-16", 36)] {
        fake.add_device(serial, api);
        fake.start_process(serial, PID, PACKAGE);
        fake.set_static(serial, PID, ENGINE, "observatoryUri", Some("older"));
        fake.set_static(serial, PID, ENGINE, "vmServiceUri", None);
        fake.set_static(serial, PID, "com.example.Other", "vmServiceUri", Some("another class's"));
        let adb = fake.client();
        let id = adb.devices().await.unwrap().into_iter().find(|d| d.serial == serial).unwrap().transport_id;
        let ask = async |class: &str, fields: &[&str]| adb.static_string(id, PID, class, fields).await.unwrap();
        // the first that is set, in the order asked for
        assert_eq!(ask(ENGINE, &["vmServiceUri", "observatoryUri"]).await, StaticString::Value("older".into()));
        fake.set_static(serial, PID, ENGINE, "vmServiceUri", Some("http://[::1]:8181/ü=/"));
        let both = ask(ENGINE, &["vmServiceUri", "observatoryUri"]).await;
        assert_eq!(both, StaticString::Value("http://[::1]:8181/ü=/".into()));
        assert_eq!(ask(ENGINE, &["count", "nothing"]).await, StaticString::Unset, "an int and a field it lacks");
        assert_eq!(ask("com.example.Missing", &["vmServiceUri"]).await, StaticString::NoClass);
        // another debugger has it: Android 8 hangs up, later versions let one wait
        fake.hold_debugger(serial, PID, true);
        assert_eq!(ask(ENGINE, &["vmServiceUri"]).await, StaticString::Busy);
        let e = adb.static_string(id, 1, ENGINE, &["vmServiceUri"]).await.unwrap_err();
        assert!(matches!(e, AdbError::Fail(_)), "no such process: {e}");
    }
}
