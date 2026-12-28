//! The device backend against a fake adb server and fake capture runtimes (ARCHITECTURE.md §8):
//! connecting and streaming, protocol mismatch, attaching again to an app that restarts (`follow`),
//! resuming the same process after the adb server restarts, a device that hides its socket list,
//! stale forwards, attach mode, and commands whose answers adb loses. No device or adb binary is
//! needed.

#[path = "fakes/harness.rs"]
mod harness;

use std::sync::Arc;
use std::time::Duration;

use harness::{Harness, live};
use tokio::time::Instant;
use traffic_police_backends::{AgentKit, DeviceTarget};
use traffic_police_core::backend::ConnectionStatus;
use traffic_police_core::model::SourceId;
use traffic_police_core::store::SessionStore;
use traffic_police_fakeadb::{FakeAdb, FakeRuntime};
use traffic_police_proto::PROTOCOL_VERSION;

const SERIAL: &str = "fake-1";
const PACKAGE: &str = "com.example.shop";

fn target() -> DeviceTarget {
    DeviceTarget { serial: Some(SERIAL.into()), package: PACKAGE.into(), ..DeviceTarget::default() }
}

fn paths(store: &SessionStore, source: Option<SourceId>) -> Vec<String> {
    store.txns().iter().filter(|t| source.is_none_or(|s| t.key.source == s)).map(|t| t.url.path.clone()).collect()
}

/// Every request so far has finished (its last event arrived).
fn finished(store: &SessionStore, n: usize) -> bool {
    store.len() == n && store.txns().iter().all(|t| !t.state.is_open())
}

#[tokio::test(flavor = "multi_thread")]
async fn connects_streams_and_cleans_up() {
    let fake = FakeAdb::start().await;
    fake.add_device(SERIAL, 36);
    let app = FakeRuntime::new(PACKAGE, PACKAGE, 4312);
    app.request("GET", "http://api.example.com/before", 200);
    fake.start_app(SERIAL, &app);
    let mut h = Harness::start(&fake, target());
    // what the app did before the connection is replayed, what it does after streams
    h.until("the replayed request", |s, st| live(st) && paths(s, None) == ["/before"]).await;
    app.request("POST", "http://api.example.com/after", 201);
    h.until("the live request", |s, _| finished(s, 2)).await;
    assert_eq!(fake.forwards().len(), 1, "one forward while connected");
    let store = h.quit().await;
    assert_eq!(paths(&store, None), ["/before", "/after"]);
    assert!(store.txns().iter().all(|t| t.resp.is_some() && !t.state.is_open()));
    assert!(fake.forwards().is_empty(), "the forward is removed at the end: {:?}", fake.forwards());
    let ack = &app.acks()[0];
    assert_eq!(ack["protocol"], PROTOCOL_VERSION);
    assert_eq!(ack["resume_after_seq"], 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_runtime_of_another_protocol_fails_with_both_versions() {
    let fake = FakeAdb::start().await;
    fake.add_device(SERIAL, 36);
    let app = FakeRuntime::new(PACKAGE, PACKAGE, 4312).with_protocol(PROTOCOL_VERSION + 1);
    fake.start_app(SERIAL, &app);
    let mut h = Harness::start(&fake, target());
    h.until("the failure", |_, st| matches!(st, ConnectionStatus::Failed(_))).await;
    let ConnectionStatus::Failed(msg) = h.status.borrow().clone() else { unreachable!() };
    assert!(msg.contains(&PROTOCOL_VERSION.to_string()) && msg.contains(&(PROTOCOL_VERSION + 1).to_string()), "{msg}");
    h.quit().await;
    assert!(fake.forwards().is_empty());
}

/// The app's next process is found by its name. It may have the number of the one before: a device
/// that is started again counts from the beginning.
#[tokio::test(flavor = "multi_thread")]
async fn follows_the_app_across_a_restart() {
    for pid in [200, 100] {
        let fake = FakeAdb::start().await;
        fake.add_device(SERIAL, 36);
        let first = FakeRuntime::new(PACKAGE, PACKAGE, 100);
        first.request("GET", "http://api.example.com/one", 200);
        fake.start_app(SERIAL, &first);
        let mut h = Harness::start(&fake, DeviceTarget { follow: true, ..target() });
        h.until("the first run", |s, _| s.len() == 1).await;
        fake.kill_process(SERIAL, 100);
        h.until("the first run to end", |s, _| s.sources().any(|x| x.pid == 100 && x.ended.is_some())).await;
        h.until("the way to go on", |_, st| waits_for_a_start(st)).await;
        let second = FakeRuntime::new(PACKAGE, PACKAGE, pid);
        second.request("GET", "http://api.example.com/two", 200);
        fake.start_app(SERIAL, &second);
        h.until("the second run", |s, st| live(st) && s.len() == 2).await;
        let store = h.quit().await;
        let sources: Vec<(u32, Vec<String>)> = store.sources().map(|s| (s.pid, paths(&store, Some(s.id)))).collect();
        assert_eq!(sources, [(100, vec!["/one".to_string()]), (pid, vec!["/two".to_string()])]);
    }
}

/// The app exited, and the header says how to go on: open it again.
fn waits_for_a_start(s: &ConnectionStatus) -> bool {
    matches!(s, ConnectionStatus::Detached(m) if m.contains("open it again"))
}

/// A process picked in the list, or given with `--pid`: the pid goes with it, and the app's next
/// process is the one of the same name.
#[tokio::test(flavor = "multi_thread")]
async fn a_process_given_by_its_pid_is_followed_by_its_name() {
    let fake = FakeAdb::start().await;
    fake.add_device(SERIAL, 36);
    let sync = format!("{PACKAGE}:sync");
    fake.start_app(SERIAL, &FakeRuntime::new(PACKAGE, PACKAGE, 90));
    fake.start_app(SERIAL, &FakeRuntime::new(PACKAGE, &sync, 100));
    let mut h = Harness::start(&fake, DeviceTarget { pid: Some(100), follow: true, ..target() });
    h.until("the first run", |s, st| live(st) && s.sources().any(|x| x.pid == 100)).await;
    for pid in [90, 100] {
        fake.kill_process(SERIAL, pid);
    }
    h.until("its end", |_, st| waits_for_a_start(st)).await;
    // the main process first, then the one that was watched
    fake.start_app(SERIAL, &FakeRuntime::new(PACKAGE, PACKAGE, 190));
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(waits_for_a_start(&h.status.borrow()), "{:?}", *h.status.borrow());
    fake.start_app(SERIAL, &FakeRuntime::new(PACKAGE, &sync, 200));
    h.until("the second run", |_, st| live(st)).await;
    let store = h.quit().await;
    let sources: Vec<(u32, &str)> = store.sources().map(|s| (s.pid, s.process.as_str())).collect();
    assert_eq!(sources, [(100, sync.as_str()), (200, sync.as_str())]);
}

/// The app given by its package alone is its main process. When that exits, another of the app's
/// processes may run on, with a capture runtime of its own: it does not take the main one's place,
/// which goes on when the app is opened.
#[tokio::test(flavor = "multi_thread")]
async fn the_next_process_is_not_another_one_of_the_app() {
    let fake = FakeAdb::start().await;
    fake.add_device(SERIAL, 36);
    let sync = format!("{PACKAGE}:sync");
    fake.start_app(SERIAL, &FakeRuntime::new(PACKAGE, PACKAGE, 100));
    fake.start_app(SERIAL, &FakeRuntime::new(PACKAGE, &sync, 110));
    let mut h = Harness::start(&fake, DeviceTarget { follow: true, ..target() });
    h.until("the first run", |s, st| live(st) && s.sources().any(|x| x.pid == 100)).await;
    fake.kill_process(SERIAL, 100);
    h.until("its end", |_, st| waits_for_a_start(st)).await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(waits_for_a_start(&h.status.borrow()), "{:?}", *h.status.borrow());
    fake.start_app(SERIAL, &FakeRuntime::new(PACKAGE, PACKAGE, 200));
    h.until("the second run", |_, st| live(st)).await;
    let store = h.quit().await;
    let sources: Vec<(u32, &str)> = store.sources().map(|s| (s.pid, s.process.as_str())).collect();
    assert_eq!(sources, [(100, PACKAGE), (200, PACKAGE)]);
}

/// An app whose activities have a process of their own (`android:process`), and whose main process
/// has no capture runtime, or never runs: what was captured is waited for, or the main process.
#[tokio::test(flavor = "multi_thread")]
async fn an_app_without_a_main_process_is_followed_too() {
    let (ui, sync) = (format!("{PACKAGE}:ui"), format!("{PACKAGE}:sync"));
    for next in [ui.as_str(), PACKAGE] {
        let fake = FakeAdb::start().await;
        fake.add_device(SERIAL, 36);
        fake.start_app(SERIAL, &FakeRuntime::new(PACKAGE, &sync, 100));
        fake.start_app(SERIAL, &FakeRuntime::new(PACKAGE, &ui, 110));
        let mut h = Harness::start(&fake, DeviceTarget { follow: true, ..target() });
        h.until("the first run", |s, st| live(st) && s.sources().any(|x| x.pid == 110)).await;
        fake.kill_process(SERIAL, 110);
        h.until("its end", |_, st| waits_for_a_start(st)).await;
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert!(waits_for_a_start(&h.status.borrow()), "{:?}", *h.status.borrow());
        fake.start_app(SERIAL, &FakeRuntime::new(PACKAGE, next, 200));
        h.until("the second run", |_, st| live(st)).await;
        let store = h.quit().await;
        let sources: Vec<(u32, &str)> = store.sources().map(|s| (s.pid, s.process.as_str())).collect();
        assert_eq!(sources, [(110, ui.as_str()), (200, next)]);
    }
}

/// Another build of the app, without the library: opening it again would not help, so the header
/// says what is missing. No agent goes into an app that had the library.
#[tokio::test(flavor = "multi_thread")]
async fn an_app_that_comes_back_without_the_library_is_said_to() {
    let fake = FakeAdb::start().await;
    fake.add_device(SERIAL, 34);
    fake.start_app(SERIAL, &FakeRuntime::new(PACKAGE, PACKAGE, 100));
    let kit = attach_target().attach;
    let mut h = Harness::start(&fake, DeviceTarget { follow: true, reattach: kit, ..target() });
    h.until("the first run", |_, st| live(st)).await;
    fake.kill_process(SERIAL, 100);
    h.until("its end", |_, st| waits_for_a_start(st)).await;
    fake.start_process(SERIAL, 200, PACKAGE);
    h.until(
        "what is missing",
        |_, st| matches!(st, ConnectionStatus::Waiting(m) if m.contains("runs again") && m.contains("without the traffic-police library")),
    )
    .await;
    assert!(sent_agents(&fake).is_empty() && fake.startup_agents(SERIAL).is_empty());
    // the right build again
    fake.kill_process(SERIAL, 200);
    h.until("its end", |_, st| waits_for_a_start(st)).await;
    fake.start_app(SERIAL, &FakeRuntime::new(PACKAGE, PACKAGE, 300));
    h.until("the third run", |_, st| live(st)).await;
    h.quit().await;
}

/// Android freezes an app that stays in the background: it runs no code, so it answers nothing
/// until it is opened. The status says so, and the capture of the same process goes on.
#[tokio::test(flavor = "multi_thread")]
async fn a_frozen_app_is_said_to_be_frozen_and_its_capture_goes_on() {
    let fake = FakeAdb::start().await;
    fake.add_device(SERIAL, 36);
    let app = FakeRuntime::new(PACKAGE, PACKAGE, 100);
    fake.start_app(SERIAL, &app);
    fake.freeze(SERIAL, 100, true);
    let mut h = Harness::start(&fake, DeviceTarget { follow: true, ..target() });
    let says = |st: &ConnectionStatus, text: &str| matches!(st, ConnectionStatus::Waiting(m) if m == text);
    let before = "com.example.shop is frozen by Android in the background · open it, and capture starts";
    h.until("frozen before it was captured", |_, st| says(st, before)).await;
    fake.freeze(SERIAL, 100, false);
    app.request("GET", "http://api.example.com/one", 200);
    h.until("the first request", |s, st| live(st) && finished(s, 1)).await;
    // its connection stays, and says nothing: two pings later the capture looks why
    fake.freeze(SERIAL, 100, true);
    let while_captured = "frozen by Android in the background · open it, and capture goes on";
    h.within(20, "frozen while it is captured", |_, st| says(st, while_captured)).await;
    fake.freeze(SERIAL, 100, false);
    app.request("GET", "http://api.example.com/two", 200);
    h.until("the second request", |s, st| live(st) && finished(s, 2)).await;
    let store = h.quit().await;
    assert_eq!((paths(&store, None), store.sources().count()), (vec!["/one".into(), "/two".into()], 1));
    assert_eq!(app.acks().len(), 1, "one connection all the while");
}

#[tokio::test(flavor = "multi_thread")]
async fn without_follow_an_exit_detaches_and_keeps_the_data() {
    let fake = FakeAdb::start().await;
    fake.add_device(SERIAL, 36);
    let app = FakeRuntime::new(PACKAGE, PACKAGE, 100);
    app.request("GET", "http://api.example.com/one", 200);
    fake.start_app(SERIAL, &app);
    let mut h = Harness::start(&fake, target());
    h.until("the request", |s, _| s.len() == 1).await;
    fake.kill_process(SERIAL, 100);
    h.until("detached", |_, st| matches!(st, ConnectionStatus::Detached(_))).await;
    let store = h.quit().await;
    assert_eq!(paths(&store, None), ["/one"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_same_process_resumes_after_the_adb_server_restarts() {
    let fake = FakeAdb::start().await;
    fake.add_device(SERIAL, 36);
    let app = FakeRuntime::new(PACKAGE, PACKAGE, 4312);
    app.request("GET", "http://api.example.com/a", 200);
    fake.start_app(SERIAL, &app);
    let mut h = Harness::start(&fake, target());
    h.until("the first request", |s, st| live(st) && finished(s, 1)).await;
    // every connection drops and transport ids start again; the app keeps running
    fake.stop();
    tokio::time::sleep(Duration::from_millis(400)).await;
    app.request("GET", "http://api.example.com/b", 200);
    fake.restart().await;
    h.until("the request made while adb was down", |s, st| live(st) && finished(s, 2)).await;
    let store = h.quit().await;
    // nothing twice: the host asked to resume after what it had
    assert_eq!(paths(&store, None), ["/a", "/b"]);
    let acks = app.acks();
    assert_eq!(acks.len(), 2, "{acks:?}");
    assert_eq!(acks[1]["resume_after_seq"], 4, "the first request's four events were not sent again");
    assert!(fake.forwards().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_that_hides_its_socket_list_is_probed_by_name() {
    let fake = FakeAdb::start().await;
    fake.add_device(SERIAL, 36);
    fake.set_unix_readable(SERIAL, false);
    // a debuggable process of another app, and two of this app: one without the runtime
    fake.start_process(SERIAL, 50, "com.example.other");
    fake.start_process(SERIAL, 99, PACKAGE);
    let app = FakeRuntime::new(PACKAGE, &format!("{PACKAGE}:sync"), 4312);
    app.request("GET", "http://api.example.com/found", 200);
    fake.start_app(SERIAL, &app);
    let mut h = Harness::start(&fake, DeviceTarget { process: Some(format!("{PACKAGE}:sync")), ..target() });
    h.until("the request", |s, st| live(st) && s.len() == 1).await;
    let store = h.quit().await;
    assert_eq!(paths(&store, None), ["/found"]);
    assert!(fake.commands(SERIAL).iter().any(|c| c == "cat /proc/net/unix"));
    assert!(fake.forwards().is_empty(), "probes remove their forwards: {:?}", fake.forwards());

    // the probe itself: a missing socket closes at once, a runtime speaks first
    let adb = fake.client();
    let id = adb.devices().await.unwrap()[0].transport_id;
    assert!(adb.probe_abstract(id, &app.socket_name()).await.unwrap());
    assert!(!adb.probe_abstract(id, &traffic_police_adb::socket_name(PACKAGE, 99)).await.unwrap());
    assert!(fake.forwards().is_empty());
    let e = adb.runtime_sockets(id).await.unwrap_err();
    assert!(e.to_string().contains("Permission denied"), "{e}");
}

#[tokio::test(flavor = "multi_thread")]
async fn forwards_left_by_a_killed_traffic_police_are_removed() {
    let fake = FakeAdb::start().await;
    fake.add_device(SERIAL, 36);
    let adb = fake.client();
    let id = adb.devices().await.unwrap()[0].transport_id;
    // a forward to a capture socket that is gone, and one that is not ours
    adb.forward(id, &format!("localabstract:{}", traffic_police_adb::socket_name(PACKAGE, 7))).await.unwrap();
    adb.forward(id, "localabstract:AndroidStudioTransport").await.unwrap();
    let app = FakeRuntime::new(PACKAGE, PACKAGE, 4312);
    fake.start_app(SERIAL, &app);
    let mut h = Harness::start(&fake, target());
    h.until("the connection", |_, st| live(st)).await;
    let remotes: Vec<String> = fake.forwards().into_iter().map(|(_, _, r)| r).collect();
    assert!(!remotes.iter().any(|r| r.ends_with("_7")), "{remotes:?}");
    assert!(remotes.iter().any(|r| r == "localabstract:AndroidStudioTransport"), "{remotes:?}");
    h.quit().await;
    let remotes: Vec<String> = fake.forwards().into_iter().map(|(_, _, r)| r).collect();
    assert_eq!(remotes, ["localabstract:AndroidStudioTransport"], "only the forward that is not ours stays");
}

/// The connection drops while the process runs on, and the device's answer about that process is
/// lost too, as things go wrong together: the session continues. Until 0.5.2 the lost answer
/// counted as "the app exited", and without `--follow` that was the end.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_adb_loses_is_not_the_apps_exit() {
    let fake = FakeAdb::start().await;
    fake.add_device(SERIAL, 36);
    let app = FakeRuntime::new(PACKAGE, PACKAGE, 4312);
    app.request("GET", "http://api.example.com/a", 200);
    fake.start_app(SERIAL, &app);
    let mut h = Harness::start(&fake, target());
    h.until("the first request", |s, st| live(st) && finished(s, 1)).await;
    let next = fake.commands(SERIAL).len();
    fake.cut_commands(SERIAL, next..next + 2);
    app.hang_up();
    h.until("the lost connection", |_, st| !live(st)).await;
    app.request("GET", "http://api.example.com/b", 200);
    h.until("the request made meanwhile", |s, st| live(st) && finished(s, 2)).await;
    // both times it asked for the app's socket
    assert_eq!(fake.commands(SERIAL)[next..next + 2], ["cat /proc/net/unix", "cat /proc/net/unix"]);
    let store = h.quit().await;
    assert_eq!(paths(&store, None), ["/a", "/b"]);
    assert_eq!(store.sources().count(), 1, "one process, one segment");
}

fn attach_target() -> DeviceTarget {
    let kit = AgentKit::embedded(b"boot", b"runtime", [b"arm64", b"arm", b"x64"]);
    DeviceTarget { attach: Some(Arc::new(kit)), ..target() }
}

fn sent_agents(fake: &FakeAdb) -> Vec<String> {
    fake.commands(SERIAL).into_iter().filter(|c| c.starts_with("cmd activity attach-agent ")).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn attach_mode_sends_the_agent_once() {
    let fake = FakeAdb::start().await;
    fake.add_device(SERIAL, 26);
    fake.start_process(SERIAL, 50, "com.example.other");
    let app = FakeRuntime::new(PACKAGE, PACKAGE, 4312);
    app.request("GET", "http://api.example.com/found", 200);
    fake.start_plain_app(SERIAL, &app);
    let mut h = Harness::start(&fake, attach_target());
    h.until("the request", |s, st| live(st) && finished(s, 1)).await;
    let store = h.quit().await;
    assert_eq!(paths(&store, None), ["/found"]);
    let dir = format!("/data/user/0/{PACKAGE}/code_cache/traffic-police");
    // the app runs already, so nothing in the options lets the agent hold it (`launch=1`)
    assert_eq!(
        sent_agents(&fake),
        [format!("cmd activity attach-agent 4312 '{dir}/libtrafficpolice_agent.so=dir={dir};package={PACKAGE}'")]
    );
    assert!(fake.files(SERIAL).is_empty(), "the staging copies are removed: {:?}", fake.files(SERIAL));
}

/// The app starts as Android starts it: with our startup agent, when that is there.
fn start_with_what_is_there(fake: &FakeAdb, app: &FakeRuntime) {
    let loads_it = fake.startup_agents(SERIAL).iter().any(|p| p == PACKAGE);
    fake.start_plain_app(SERIAL, app);
    if loads_it {
        fake.open_socket(SERIAL, app);
    }
}

/// Attach mode on Android 11 and later: the agent goes into the app that runs, and its next start
/// brings the agent itself, so nothing of that start is missed.
#[tokio::test(flavor = "multi_thread")]
async fn attach_mode_goes_on_when_the_app_starts_again() {
    let fake = FakeAdb::start().await;
    fake.add_device(SERIAL, 34);
    let app = FakeRuntime::new(PACKAGE, PACKAGE, 100);
    app.request("GET", "http://api.example.com/one", 200);
    fake.start_plain_app(SERIAL, &app);
    let mut h = Harness::start(&fake, DeviceTarget { follow: true, ..attach_target() });
    h.until("the first run", |s, st| live(st) && finished(s, 1)).await;
    let installs = fake.commands(SERIAL).iter().filter(|c| c.contains("umask 077; pwd; ")).count();
    assert_eq!(installs, 1, "one copy serves this process and the next");
    fake.kill_process(SERIAL, 100);
    h.until("its end", |_, st| waits_for_a_start(st)).await;
    let again = FakeRuntime::new(PACKAGE, PACKAGE, 200);
    again.request("GET", "http://api.example.com/two", 200);
    start_with_what_is_there(&fake, &again);
    h.until("the second run", |s, st| live(st) && finished(s, 2)).await;
    assert_eq!(sent_agents(&fake).len(), 1, "the second start brought its own: {:?}", sent_agents(&fake));
    let store = h.quit().await;
    assert_eq!(paths(&store, None), ["/one", "/two"]);
    assert!(fake.startup_agents(SERIAL).is_empty(), "the startup agent goes with the session");
}

/// The agent went into the app's main process. When that exits, another process of the app may run
/// on, with the agent that came with its start or without one: it does not take the main one's
/// place, and gets no agent.
#[tokio::test(flavor = "multi_thread")]
async fn attach_mode_waits_for_the_main_process_again() {
    for loads_it in [true, false] {
        let fake = FakeAdb::start().await;
        fake.add_device(SERIAL, 34);
        fake.start_plain_app(SERIAL, &FakeRuntime::new(PACKAGE, PACKAGE, 100));
        let mut h = Harness::start(&fake, DeviceTarget { follow: true, ..attach_target() });
        h.until("the first run", |_, st| live(st)).await;
        let sync = FakeRuntime::new(PACKAGE, &format!("{PACKAGE}:sync"), 110);
        fake.start_plain_app(SERIAL, &sync);
        if loads_it {
            fake.open_socket(SERIAL, &sync);
        }
        fake.kill_process(SERIAL, 100);
        h.until("its end", |_, st| waits_for_a_start(st)).await;
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert!(waits_for_a_start(&h.status.borrow()), "{:?}", *h.status.borrow());
        start_with_what_is_there(&fake, &FakeRuntime::new(PACKAGE, PACKAGE, 200));
        h.until("the second run", |_, st| live(st)).await;
        assert_eq!(sent_agents(&fake).len(), 1, "{:?}", sent_agents(&fake));
        let pids: Vec<u32> = h.quit().await.sources().map(|s| s.pid).collect();
        assert_eq!(pids, [100, 200]);
    }
}

/// An update of the app (Android Studio's Run) empties its `code_cache`, and the startup agent goes:
/// the new process gets the agent at once, not after the 5 s one that loads it itself is given.
#[tokio::test(flavor = "multi_thread")]
async fn an_updated_app_is_attached_to_at_once() {
    let fake = FakeAdb::start().await;
    fake.add_device(SERIAL, 34);
    fake.start_plain_app(SERIAL, &FakeRuntime::new(PACKAGE, PACKAGE, 100));
    let mut h = Harness::start(&fake, DeviceTarget { follow: true, ..attach_target() });
    h.until("the first run", |_, st| live(st)).await;
    fake.kill_process(SERIAL, 100);
    fake.update_app(SERIAL, PACKAGE);
    h.until("its end", |_, st| waits_for_a_start(st)).await;
    let started = Instant::now();
    start_with_what_is_there(&fake, &FakeRuntime::new(PACKAGE, PACKAGE, 200));
    h.until("the second run", |s, st| live(st) && s.sources().any(|x| x.pid == 200)).await;
    assert!(started.elapsed() < Duration::from_secs(4), "{:?}", started.elapsed());
    assert_eq!(sent_agents(&fake).len(), 2, "{:?}", sent_agents(&fake));
    assert_eq!(fake.startup_agents(SERIAL), [PACKAGE], "and the start after this one brings it again");
    h.quit().await;
}

/// The device is started again, and the app gets the number that another process had when the session
/// began, before the startup agent was there. It loads that agent all the same, and is not sent a
/// second one while it does.
#[tokio::test(flavor = "multi_thread")]
async fn attach_mode_forgets_the_processes_of_the_boot_before() {
    let fake = FakeAdb::start().await;
    fake.add_device(SERIAL, 34);
    fake.start_process(SERIAL, 300, "com.example.other");
    fake.start_plain_app(SERIAL, &FakeRuntime::new(PACKAGE, PACKAGE, 100));
    let mut h = Harness::start(&fake, DeviceTarget { follow: true, ..attach_target() });
    h.until("the first run", |_, st| live(st)).await;
    fake.reboot(SERIAL, 20);
    h.until("the device to be gone", |_, st| matches!(st, ConnectionStatus::Waiting(m) if m.contains("disconnected")))
        .await;
    fake.set_online(SERIAL, true);
    h.until("the way to go on", |_, st| waits_for_a_start(st)).await;
    let again = FakeRuntime::new(PACKAGE, PACKAGE, 300);
    assert_eq!(fake.startup_agents(SERIAL), [PACKAGE]);
    fake.start_plain_app(SERIAL, &again);
    h.until("its agent to load", |_, st| matches!(st, ConnectionStatus::Waiting(m) if m.contains("is starting with")))
        .await;
    fake.open_socket(SERIAL, &again);
    h.until("the second run", |s, st| live(st) && s.sources().any(|x| x.pid == 300)).await;
    assert_eq!(sent_agents(&fake).len(), 1, "{:?}", sent_agents(&fake));
    h.quit().await;
}

/// The app was captured already when the session came, by the agent of an earlier one: its next
/// process needs the agent again, though the session began without attach mode.
#[tokio::test(flavor = "multi_thread")]
async fn an_app_with_an_earlier_sessions_agent_gets_one_again() {
    for api in [26, 34] {
        let fake = FakeAdb::start().await;
        fake.add_device(SERIAL, api);
        fake.start_app(SERIAL, &FakeRuntime::new(PACKAGE, PACKAGE, 100).of_an_agent());
        let kit = attach_target().attach;
        let mut h = Harness::start(&fake, DeviceTarget { follow: true, reattach: kit, ..target() });
        h.until("the first run", |_, st| live(st)).await;
        assert!(sent_agents(&fake).is_empty());
        fake.kill_process(SERIAL, 100);
        h.until("its end", |_, st| waits_for_a_start(st)).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        start_with_what_is_there(&fake, &FakeRuntime::new(PACKAGE, PACKAGE, 200));
        h.until("the second run", |s, st| live(st) && s.sources().any(|x| x.pid == 200)).await;
        // from Android 11 on the start itself brings it
        assert_eq!(sent_agents(&fake).len(), usize::from(api < 30), "API {api}: {:?}", sent_agents(&fake));
        h.quit().await;
        assert!(fake.startup_agents(SERIAL).is_empty());
    }
}

/// A start with the agent already in the app (`follow` on Android 11 and later).
async fn starts_with_the_agent(fake: &FakeAdb, app: &FakeRuntime) -> Harness {
    fake.add_device(SERIAL, 34);
    let mut h = Harness::start(fake, DeviceTarget { follow: true, ..attach_target() });
    h.until("waiting for the app", |_, st| matches!(st, ConnectionStatus::Waiting(m) if m.contains("start the app")))
        .await;
    fake.start_plain_app(SERIAL, app);
    h
}

/// On a slow device the agent that loads with the app takes longer than the 5 s it is given: it is
/// waited for, and no second one is sent. Until 0.5.2 one was, and what that one logged ("already
/// attached …") counted as the reason for the missing socket: the session failed.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_that_starts_slowly_with_the_app_is_waited_for() {
    let fake = FakeAdb::start().await;
    let app = FakeRuntime::new(PACKAGE, PACKAGE, 4312);
    app.request("GET", "http://api.example.com/first", 200);
    let mut h = starts_with_the_agent(&fake, &app).await;
    fake.log(SERIAL, 4312, "I/TrafficPoliceAgent: agent attached; initialization continues on a private thread");
    fake.log(
        SERIAL,
        4312,
        "W/TrafficPoliceAgent: capture is not ready after 5 s; the app starts, and its first requests may be missed",
    );
    h.until(
        "the grace to end",
        |_, st| matches!(st, ConnectionStatus::Waiting(m) if m.contains("the agent loaded with")),
    )
    .await;
    fake.open_socket(SERIAL, &app);
    h.until("the request", |s, st| live(st) && finished(s, 1)).await;
    assert!(sent_agents(&fake).is_empty(), "{:?}", sent_agents(&fake));
    h.quit().await;
}

/// One that did not load though it was there is attached at run time, once.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_that_did_not_load_with_the_app_is_sent() {
    let fake = FakeAdb::start().await;
    let app = FakeRuntime::new(PACKAGE, PACKAGE, 4312);
    app.request("GET", "http://api.example.com/first", 200);
    let mut h = starts_with_the_agent(&fake, &app).await;
    fake.log(SERIAL, 4312, "I/TrafficPoliceAgent: stale or incomplete startup-agent config; staying inert");
    h.until("the request", |s, st| live(st) && finished(s, 1)).await;
    assert_eq!(sent_agents(&fake).len(), 1, "{:?}", sent_agents(&fake));
    h.quit().await;
}

/// An agent that fails is reported, though it was only slow when the log was first read.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_that_fails_late_is_reported() {
    let fake = FakeAdb::start().await;
    let app = FakeRuntime::new(PACKAGE, PACKAGE, 4312);
    let mut h = starts_with_the_agent(&fake, &app).await;
    fake.log(SERIAL, 4312, "I/TrafficPoliceAgent: agent attached; initialization continues on a private thread");
    h.until(
        "the grace to end",
        |_, st| matches!(st, ConnectionStatus::Waiting(m) if m.contains("the agent loaded with")),
    )
    .await;
    fake.log(SERIAL, 4312, "E/TrafficPoliceAgent: runtime loading failed during starting AttachEntry");
    h.until("the failure", |_, st| matches!(st, ConnectionStatus::Failed(m) if m.contains("starting AttachEntry")))
        .await;
    assert!(sent_agents(&fake).is_empty());
    h.quit().await;
}

/// Attaches while the answer to one command (by its place) is lost, until the app's request is
/// there, and that of its next start. Returns the commands up to then.
async fn attach_with_a_lost_answer(api: u32, lost: Option<usize>) -> Vec<String> {
    let fake = FakeAdb::start().await;
    fake.add_device(SERIAL, api);
    fake.cut_commands(SERIAL, lost.map_or(0..0, |i| i..i + 1));
    let start = |pid: u32| {
        let app = FakeRuntime::new(PACKAGE, PACKAGE, pid);
        app.request("GET", "http://api.example.com/found", 200);
        start_with_what_is_there(&fake, &app);
    };
    start(4312);
    let mut h = Harness::start(&fake, DeviceTarget { follow: true, ..attach_target() });
    let with = format!("on API {api}, with the answer to {lost:?} lost");
    h.until(&format!("the request {with}"), |s, st| live(st) && finished(s, 1)).await;
    fake.kill_process(SERIAL, 4312);
    h.until(&format!("the exit {with}"), |_, st| waits_for_a_start(st)).await;
    start(4313);
    h.until(&format!("the second start's request {with}"), |s, st| live(st) && finished(s, 2)).await;
    let commands = fake.commands(SERIAL);
    h.quit().await;
    commands
}

/// Each command of an attach in turn is the one whose answer is lost: the attach goes on. Android
/// 8 loses about 1 in 200, and until 0.5.2 one was enough to end the session ("copying the agent
/// into the app failed: (no output)").
#[tokio::test(flavor = "multi_thread")]
async fn attach_mode_survives_any_command_adb_loses() {
    let mut runs = tokio::task::JoinSet::new();
    for api in [26, 34] {
        let commands = attach_with_a_lost_answer(api, None).await;
        assert!(commands.iter().any(|c| c.starts_with("cmd activity attach-agent ")), "{commands:?}");
        for i in 0..commands.len() {
            runs.spawn(attach_with_a_lost_answer(api, Some(i)));
        }
    }
    while let Some(run) = runs.join_next().await {
        run.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn attach_mode_says_why_an_app_cannot_be_attached_to() {
    let fake = FakeAdb::start().await;
    fake.add_device(SERIAL, 34);
    fake.start_process(SERIAL, 4312, PACKAGE);
    fake.refuse_run_as(SERIAL, PACKAGE);
    let mut h = Harness::start(&fake, attach_target());
    h.until("the failure", |_, st| matches!(st, ConnectionStatus::Failed(m) if m.contains("not debuggable"))).await;
    assert!(sent_agents(&fake).is_empty());
    h.quit().await;
}

/// The phone was started again, and adb sees it before Android is ready, and then before it is
/// unlocked: `run-as` does not find the app's folder. That passes. (Until 0.5.3 it was a failure,
/// and the app was not attached to any more.)
#[tokio::test(flavor = "multi_thread")]
async fn attach_mode_waits_for_a_device_that_is_starting() {
    let fake = FakeAdb::start().await;
    fake.add_device(SERIAL, 34);
    fake.set_starting(SERIAL, true, true);
    let mut h = Harness::start(&fake, attach_target());
    let waits = |text: &'static str| move |_: &SessionStore, st: &ConnectionStatus| matches!(st, ConnectionStatus::Waiting(m) if m.contains(text));
    h.until("Android to start", waits("is starting")).await;
    fake.set_starting(SERIAL, false, true);
    h.until("the device to be unlocked", waits("unlock the device")).await;
    fake.start_process(SERIAL, 4312, PACKAGE);
    fake.set_starting(SERIAL, false, false);
    h.until("the agent to be sent", |_, _| !sent_agents(&fake).is_empty()).await;
    h.quit().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn waits_for_a_device_and_for_the_app() {
    let fake = FakeAdb::start().await;
    let mut h = Harness::start(&fake, target());
    h.until(
        "waiting for the device",
        |_, st| matches!(st, ConnectionStatus::Waiting(m) if m.contains("not connected")),
    )
    .await;
    fake.add_device(SERIAL, 36);
    h.until("waiting for the app", |_, st| matches!(st, ConnectionStatus::Waiting(m) if m.contains(PACKAGE))).await;
    let app = FakeRuntime::new(PACKAGE, PACKAGE, 4312);
    app.request("GET", "http://api.example.com/late", 200);
    fake.start_app(SERIAL, &app);
    h.until("the app", |s, st| live(st) && s.len() == 1).await;
    h.quit().await;
}
