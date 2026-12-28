//! A stand-in for the adb server and the devices behind it, for integration tests
//! (ARCHITECTURE.md §8): it answers the smart-socket requests traffic-police makes (PROTOCOL.md
//! Appendix A), runs the shell commands the host sends against a model of each device, forwards
//! TCP ports to fake abstract sockets, and stops and starts like a real server (transport ids
//! begin at 1 again). [`FakeRuntime`] plays the capture runtime in an app process: `hello`, the
//! handshake, replay from `resume_after_seq`, events as they happen, pings, and its process dying.

mod jdwp;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::BytesMut;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use traffic_police_adb::Adb;
use traffic_police_proto::{Decoder, Frame, PROTOCOL_VERSION};

/// A fake adb server on 127.0.0.1, with its devices.
#[derive(Clone)]
pub struct FakeAdb {
    inner: Arc<Inner>,
}

struct Inner {
    port: u16,
    state: Mutex<State>,
    /// Bumped on every change of the device list (`track-devices` sends the list again).
    devices_changed: watch::Sender<u64>,
    /// Bumped when a device's log gets a line or its streams are cut (`exec:logcat`).
    log_changed: watch::Sender<u64>,
    running: Mutex<Option<Running>>,
}

struct Running {
    accept: JoinHandle<()>,
    connections: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

#[derive(Default)]
struct State {
    devices: Vec<Dev>,
    forwards: Vec<Forward>,
    /// Every forward asked for, in order, as `(serial, remote)`: a socket probe is one.
    forwarded: Vec<(String, String)>,
    next_transport: u64,
}

struct Forward {
    serial: String,
    port: u16,
    remote: String,
    task: JoinHandle<()>,
}

struct Dev {
    serial: String,
    transport_id: u64,
    state: String,
    model: String,
    api: u32,
    features: Vec<String>,
    processes: Vec<Process>,
    sockets: HashMap<String, FakeRuntime>,
    unix_readable: bool,
    commands: Vec<String>,
    /// Logcat lines by pid (`logcat -d --pid=`).
    logs: Vec<(u32, String)>,
    /// The device's log in binary records (`exec:logcat -B`).
    records: Vec<traffic_police_adb::logcat::Record>,
    /// Bumped to end the log streams open now (as when logd restarts).
    log_epoch: u64,
    /// Installed packages' uids (`cmd package list packages -U`).
    uids: HashMap<String, u32>,
    /// Device TCP ports and the host address that serves each (`forward tcp:0 tcp:<port>`).
    tcp: HashMap<u16, std::net::SocketAddr>,
    /// Abstract sockets other than the runtimes', and the host address that serves each.
    locals: HashMap<String, std::net::SocketAddr>,
    /// Packages whose APK has Flutter's engine in it.
    flutter: HashSet<String>,
    /// Packages `run-as` refuses (release builds; a userdebug image lists every app as
    /// debuggable).
    run_as_refused: HashSet<String>,
    /// `ro.boot.disable_runas` is 1: `run-as` works for no package.
    run_as_disabled: bool,
    /// Android has not started yet, and the apps' files are locked until the device is unlocked.
    starting: bool,
    locked: bool,
    /// No process is debuggable (`jdwp:<pid>` is refused).
    no_debuggers: bool,
    clocks: Clocks,
    /// Shell commands with this in them are not answered yet.
    stalled: Option<String>,
    /// Which shell commands end without an exit code, by their place in `commands`.
    cut: std::ops::Range<usize>,
    /// Files pushed, by path.
    files: HashMap<String, Vec<u8>>,
    /// Runtimes that start when the agent is attached to their process.
    agents: Vec<FakeRuntime>,
    /// Packages with our agent in `code_cache/startup_agents`, and when its stamp passes.
    startup_agents: HashMap<String, i64>,
    /// What `am start` does.
    on_start: Option<OnStart>,
}

/// Called for every `am start`, with whether it stops the app first (`-S`).
type OnStart = Arc<dyn Fn(&FakeAdb, bool) + Send + Sync>;

/// A device's clocks, in hundredths of a second.
#[derive(Clone, Copy)]
struct Clocks {
    /// The boot clock and the wall clock, at `since`.
    up: i64,
    wall: i64,
    since: Instant,
    /// The device's shell says how far they are. Until then it says where they began, for tests
    /// that compare times. (The apps' clock always runs.)
    run: bool,
    /// How far the wall clock was set from where it was.
    set: i64,
}

impl Clocks {
    fn passed(&self) -> i64 {
        self.since.elapsed().as_millis() as i64 / 10
    }
}

/// How long a device was on when it was made.
const BASE_UP: i64 = 828_309;

#[derive(Clone)]
struct Process {
    pid: u32,
    name: String,
    /// What a debugger sees of it.
    classes: jdwp::Classes,
    /// Another debugger has it.
    held: bool,
    /// Android froze it (a cached app).
    frozen: bool,
}

impl Process {
    fn new(pid: u32, name: &str) -> Process {
        Process { pid, name: name.to_string(), classes: jdwp::Classes::new(), held: false, frozen: false }
    }
}

impl FakeAdb {
    /// Starts a server on a free port.
    pub async fn start() -> FakeAdb {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind a port for the fake adb server");
        let port = listener.local_addr().expect("local address").port();
        let (devices_changed, _) = watch::channel(0);
        let (log_changed, _) = watch::channel(0);
        let fake = FakeAdb {
            inner: Arc::new(Inner {
                port,
                state: Mutex::new(State { next_transport: 1, ..State::default() }),
                devices_changed,
                log_changed,
                running: Mutex::new(None),
            }),
        };
        fake.serve(listener);
        fake
    }

    /// A client for this server, with short timeouts.
    pub fn client(&self) -> Adb {
        Adb::at("127.0.0.1", self.inner.port).with_timeout(Duration::from_secs(3))
    }

    pub fn port(&self) -> u16 {
        self.inner.port
    }

    /// Adds an online device; returns its transport id.
    pub fn add_device(&self, serial: &str, api: u32) -> u64 {
        let id = {
            let mut st = self.inner.state.lock().unwrap();
            let id = st.next_transport;
            st.next_transport += 1;
            st.devices.push(Dev {
                serial: serial.to_string(),
                transport_id: id,
                state: "device".into(),
                model: "Fake_Phone".into(),
                api,
                features: ["shell_v2", "cmd", "stat_v2", "ls_v2", "fixed_push_mkdir", "abb", "abb_exec"]
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
                processes: Vec::new(),
                sockets: HashMap::new(),
                unix_readable: true,
                commands: Vec::new(),
                logs: Vec::new(),
                records: Vec::new(),
                log_epoch: 0,
                uids: HashMap::new(),
                tcp: HashMap::new(),
                locals: HashMap::new(),
                flutter: HashSet::new(),
                run_as_refused: HashSet::new(),
                run_as_disabled: false,
                starting: false,
                locked: false,
                no_debuggers: false,
                clocks: Clocks { up: BASE_UP, wall: 1_790_000_000 * 100, since: Instant::now(), run: false, set: 0 },
                stalled: None,
                cut: 0..0,
                files: HashMap::new(),
                agents: Vec::new(),
                startup_agents: HashMap::new(),
                on_start: None,
            });
            id
        };
        self.devices_changed();
        id
    }

    /// Connects or disconnects a device (`device` or `offline`); going away drops its forwards.
    pub fn set_online(&self, serial: &str, online: bool) {
        {
            let mut st = self.inner.state.lock().unwrap();
            if let Some(d) = st.devices.iter_mut().find(|d| d.serial == serial) {
                d.state = if online { "device".into() } else { "offline".into() };
            }
            if !online {
                drop_forwards(&mut st, |f| f.serial == serial);
            }
        }
        self.devices_changed();
        // an offline device's log streams end
        self.inner.log_changed.send_modify(|n| *n += 1);
    }

    /// Whether the device's shell may read `/proc/net/unix` (some devices hide it).
    pub fn set_unix_readable(&self, serial: &str, readable: bool) {
        self.with_device(serial, |d| d.unix_readable = readable);
    }

    /// A debuggable app process (it shows in `track-jdwp`).
    pub fn start_process(&self, serial: &str, pid: u32, name: &str) {
        self.with_device(serial, |d| d.processes.push(Process::new(pid, name)));
    }

    /// The process has loaded `class`, with a static `String` field (null when `None`), as a
    /// debugger sees it.
    pub fn set_static(&self, serial: &str, pid: u32, class: &str, field: &str, value: Option<&str>) {
        self.with_device(serial, |d| {
            let p = d.processes.iter_mut().find(|p| p.pid == pid).expect("the process runs");
            p.classes.entry(class.to_string()).or_default().insert(field.to_string(), value.map(str::to_string));
        });
    }

    /// Whether another debugger has the process: it talks to one at a time.
    pub fn hold_debugger(&self, serial: &str, pid: u32, held: bool) {
        self.with_device(serial, |d| {
            d.processes.iter_mut().find(|p| p.pid == pid).expect("the process runs").held = held;
        });
    }

    /// Android freezes the process, or lets it run again: `cgroup.events` says so, and its
    /// runtime says nothing meanwhile. What else answers for the process (a Dart VM service) stops
    /// only where the test makes it.
    pub fn freeze(&self, serial: &str, pid: u32, frozen: bool) {
        self.with_device(serial, |d| {
            d.processes.iter_mut().find(|p| p.pid == pid).expect("the process runs").frozen = frozen;
            for r in d.sockets.values().filter(|r| r.pid() == pid) {
                r.inner.frozen.send_replace(frozen);
            }
        });
    }

    /// The device's clocks run from now on. Until then they stand still at 1790000000 s, 8283.09 s
    /// after the boot.
    pub fn run_clocks(&self, serial: &str) {
        self.with_device(serial, |d| (d.clocks.since, d.clocks.run) = (Instant::now(), true));
    }

    /// The device's wall clock is set `seconds` from where it began. Records keep the times they
    /// are given.
    pub fn set_clock(&self, serial: &str, seconds: i64) {
        self.with_device(serial, |d| d.clocks.set = seconds * 100);
    }

    /// The device is started again: its processes go, and so does its log. It is offline until
    /// `set_online`; its boot clock shows `up` seconds now, and its wall clock went on.
    pub fn reboot(&self, serial: &str, up: i64) {
        self.set_online(serial, false);
        let pids: Vec<u32> = self.with_device(serial, |d| d.processes.iter().map(|p| p.pid).collect());
        pids.into_iter().for_each(|pid| self.kill_process(serial, pid));
        self.with_device(serial, |d| {
            let wall = d.clocks.wall + d.clocks.passed();
            d.clocks = Clocks { up: up * 100, wall, since: Instant::now(), ..d.clocks };
            d.records.clear();
        });
    }

    /// Shell commands with `text` in them get their answers once this is set back to `None`.
    pub fn stall_commands(&self, serial: &str, text: Option<&str>) {
        self.with_device(serial, |d| d.stalled = text.map(str::to_string));
    }

    /// None of the device's processes is debuggable: adbd passes no debugger on.
    pub fn refuse_debuggers(&self, serial: &str) {
        self.with_device(serial, |d| d.no_debuggers = true);
    }

    /// What the process logged is gone (`logcat -c`, or a small buffer that turned over).
    pub fn clear_log(&self, serial: &str) {
        self.with_device(serial, |d| (d.logs.clear(), d.records.clear()));
    }

    /// A line the process logs (what `logcat -d --pid=<pid>` shows); one that is read as it comes
    /// has it at once.
    pub fn log(&self, serial: &str, pid: u32, line: &str) {
        self.with_device(serial, |d| d.logs.push((pid, line.to_string())));
        self.inner.log_changed.send_modify(|n| *n += 1);
    }

    /// A line of the device's log, as `logcat -B` writes it; open streams get it at once.
    pub fn logcat(&self, serial: &str, record: traffic_police_adb::logcat::Record) {
        self.with_device(serial, |d| d.records.push(record));
        self.inner.log_changed.send_modify(|n| *n += 1);
    }

    /// Ends the device's open log streams (the reader starts again where it was).
    pub fn break_logcat(&self, serial: &str) {
        self.with_device(serial, |d| d.log_epoch += 1);
        self.inner.log_changed.send_modify(|n| *n += 1);
    }

    /// An installed package and the uid its processes run as.
    pub fn install(&self, serial: &str, package: &str, uid: u32) {
        self.with_device(serial, |d| {
            d.uids.insert(package.to_string(), uid);
        });
    }

    /// `run-as` refuses the package, as for a release build, though its processes may be
    /// listed as debuggable (a userdebug image lists every app).
    pub fn refuse_run_as(&self, serial: &str, package: &str) {
        self.with_device(serial, |d| {
            d.run_as_refused.insert(package.to_string());
        });
    }

    /// Android is `starting`, or has not been unlocked since: `run-as` finds no app's folder.
    pub fn set_starting(&self, serial: &str, starting: bool, locked: bool) {
        self.with_device(serial, |d| (d.starting, d.locked) = (starting, locked));
    }

    /// `ro.boot.disable_runas` is 1: `run-as` works for no package, and the device says so.
    pub fn disable_run_as(&self, serial: &str) {
        self.with_device(serial, |d| d.run_as_disabled = true);
    }

    /// The shell commands at these places in [`FakeAdb::commands`] run, but their output and exit
    /// code never arrive (an adb hiccup; Android 8's adbd does it now and then).
    pub fn cut_commands(&self, serial: &str, which: std::ops::Range<usize>) {
        self.with_device(serial, |d| d.cut = which);
    }

    /// Files pushed to the device and not removed since, by path.
    pub fn files(&self, serial: &str) -> Vec<String> {
        self.with_device(serial, |d| d.files.keys().cloned().collect())
    }

    /// The packages whose next start would load our agent (`code_cache/startup_agents`).
    pub fn startup_agents(&self, serial: &str) -> Vec<String> {
        self.with_device(serial, |d| d.startup_agents.keys().cloned().collect())
    }

    /// The app is updated: Android empties its `code_cache`, and the agent there goes.
    pub fn update_app(&self, serial: &str, package: &str) {
        self.with_device(serial, |d| d.startup_agents.remove(package));
    }

    /// A debuggable process without capture; its runtime starts when the agent is attached.
    pub fn start_plain_app(&self, serial: &str, runtime: &FakeRuntime) {
        runtime.inner.agent.store(true, Ordering::Relaxed);
        self.with_device(serial, |d| {
            runtime.runs_on(d);
            d.processes.push(Process::new(runtime.pid(), runtime.process()));
            d.agents.push(runtime.clone());
        });
    }

    /// What `am start` does, given whether it stops the app first (`-S`).
    pub fn on_start(&self, serial: &str, f: impl Fn(&FakeAdb, bool) + Send + Sync + 'static) {
        self.with_device(serial, |d| d.on_start = Some(Arc::new(f)));
    }

    /// A TCP port on the device, served by `to` on this computer (a Flutter app's VM service).
    pub fn listen_tcp(&self, serial: &str, port: u16, to: std::net::SocketAddr) {
        self.with_device(serial, |d| {
            d.tcp.insert(port, to);
        });
    }

    /// An abstract socket on the device, served by `to` on this computer (a WebView's DevTools);
    /// it is gone with `None`.
    pub fn listen_local(&self, serial: &str, name: &str, to: Option<std::net::SocketAddr>) {
        self.with_device(serial, |d| match to {
            Some(to) => drop(d.locals.insert(name.to_string(), to)),
            None => drop(d.locals.remove(name)),
        });
    }

    /// The package is a Flutter app: its APK has the engine's library in it.
    pub fn has_flutter(&self, serial: &str, package: &str) {
        self.with_device(serial, |d| d.flutter.insert(package.to_string()));
    }

    /// A process with a capture runtime listening on its socket.
    pub fn start_app(&self, serial: &str, runtime: &FakeRuntime) {
        let name = runtime.socket_name();
        self.with_device(serial, |d| {
            runtime.runs_on(d);
            d.processes.push(Process::new(runtime.pid(), runtime.process()));
            d.sockets.insert(name, runtime.clone());
        });
    }

    /// The runtime in a process that runs already opens its socket.
    pub fn open_socket(&self, serial: &str, runtime: &FakeRuntime) {
        self.with_device(serial, |d| {
            runtime.runs_on(d);
            d.sockets.insert(runtime.socket_name(), runtime.clone());
        });
    }

    /// The process exits: its socket goes, and connections to it close.
    pub fn kill_process(&self, serial: &str, pid: u32) {
        let runtimes: Vec<FakeRuntime> = self.with_device(serial, |d| {
            d.processes.retain(|p| p.pid != pid);
            let gone: Vec<String> = d.sockets.iter().filter(|(_, r)| r.pid() == pid).map(|(n, _)| n.clone()).collect();
            gone.iter().filter_map(|n| d.sockets.remove(n)).collect()
        });
        for r in runtimes {
            r.die();
        }
    }

    /// Stops the server: every connection closes, forwards go (as when someone runs
    /// `adb kill-server`).
    pub fn stop(&self) {
        if let Some(r) = self.inner.running.lock().unwrap().take() {
            r.accept.abort();
            for c in r.connections.lock().unwrap().drain(..) {
                c.abort();
            }
        }
        let mut st = self.inner.state.lock().unwrap();
        drop_forwards(&mut st, |_| true);
    }

    /// Starts the server again on the same port; transport ids begin at 1 again.
    pub async fn restart(&self) {
        self.stop();
        {
            let mut st = self.inner.state.lock().unwrap();
            st.next_transport = 1;
            for i in 0..st.devices.len() {
                let id = st.next_transport;
                st.next_transport += 1;
                st.devices[i].transport_id = id;
            }
        }
        let mut tries = 0;
        let listener = loop {
            match TcpListener::bind(("127.0.0.1", self.inner.port)).await {
                Ok(l) => break l,
                Err(e) if tries < 50 => {
                    tries += 1;
                    let _ = e;
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(e) => panic!("rebinding the fake adb server's port: {e}"),
            }
        };
        self.serve(listener);
        self.devices_changed();
    }

    /// The forwards the server holds, as `(serial, local port, remote)`.
    pub fn forwards(&self) -> Vec<(String, u16, String)> {
        let st = self.inner.state.lock().unwrap();
        st.forwards.iter().map(|f| (f.serial.clone(), f.port, f.remote.clone())).collect()
    }

    /// Every forward asked for, in order, as `(serial, remote)`, also those removed since: a
    /// socket probe is one.
    pub fn forwarded(&self) -> Vec<(String, String)> {
        self.inner.state.lock().unwrap().forwarded.clone()
    }

    /// The shell commands the device ran, in order.
    pub fn commands(&self, serial: &str) -> Vec<String> {
        self.with_device(serial, |d| d.commands.clone())
    }

    fn with_device<T>(&self, serial: &str, f: impl FnOnce(&mut Dev) -> T) -> T {
        let mut st = self.inner.state.lock().unwrap();
        let d = st.devices.iter_mut().find(|d| d.serial == serial).expect("no such fake device");
        f(d)
    }

    fn devices_changed(&self) {
        self.inner.devices_changed.send_modify(|n| *n += 1);
    }

    fn serve(&self, listener: TcpListener) {
        let connections: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::default();
        let inner = self.inner.clone();
        let conns = connections.clone();
        let accept = tokio::spawn(async move {
            loop {
                let Ok((s, _)) = listener.accept().await else { return };
                let _ = s.set_nodelay(true);
                let inner = inner.clone();
                let task = tokio::spawn(async move { serve_connection(inner, s).await });
                let mut c = conns.lock().unwrap();
                c.retain(|t| !t.is_finished());
                c.push(task);
            }
        });
        *self.inner.running.lock().unwrap() = Some(Running { accept, connections });
    }
}

fn drop_forwards(st: &mut State, which: impl Fn(&Forward) -> bool) {
    let (gone, kept): (Vec<Forward>, Vec<Forward>) = st.forwards.drain(..).partition(|f| which(f));
    st.forwards = kept;
    for f in gone {
        f.task.abort();
    }
}

async fn read_request(s: &mut TcpStream) -> Option<String> {
    let mut len = [0u8; 4];
    s.read_exact(&mut len).await.ok()?;
    let n = usize::from_str_radix(std::str::from_utf8(&len).ok()?, 16).ok()?;
    let mut buf = vec![0u8; n];
    s.read_exact(&mut buf).await.ok()?;
    String::from_utf8(buf).ok()
}

fn hex4(payload: &[u8]) -> Vec<u8> {
    let mut out = format!("{:04x}", payload.len()).into_bytes();
    out.extend_from_slice(payload);
    out
}

async fn okay(s: &mut TcpStream) -> bool {
    s.write_all(b"OKAY").await.is_ok()
}

async fn fail(s: &mut TcpStream, message: &str) {
    let mut out = b"FAIL".to_vec();
    out.extend(hex4(message.as_bytes()));
    let _ = s.write_all(&out).await;
}

fn device_list(st: &State) -> String {
    st.devices
        .iter()
        .map(|d| {
            format!(
                "{}\t{} product:fake model:{} device:fake transport_id:{}\n",
                d.serial, d.state, d.model, d.transport_id
            )
        })
        .collect()
}

async fn serve_connection(inner: Arc<Inner>, mut s: TcpStream) {
    let Some(req) = read_request(&mut s).await else { return };
    match req.as_str() {
        "host:version" => {
            if okay(&mut s).await {
                let _ = s.write_all(&hex4(b"0029")).await;
            }
        }
        "host:host-features" => {
            if okay(&mut s).await {
                let _ = s.write_all(&hex4(b"shell_v2,cmd,stat_v2,ls_v2,fixed_push_mkdir,apex,abb,abb_exec")).await;
            }
        }
        "host:devices-l" => {
            let list = device_list(&inner.state.lock().unwrap());
            if okay(&mut s).await {
                let _ = s.write_all(&hex4(list.as_bytes())).await;
            }
        }
        "host:track-devices-l" => {
            if !okay(&mut s).await {
                return;
            }
            let mut changed = inner.devices_changed.subscribe();
            loop {
                let list = device_list(&inner.state.lock().unwrap());
                if s.write_all(&hex4(list.as_bytes())).await.is_err() || changed.changed().await.is_err() {
                    return;
                }
            }
        }
        "host:list-forward" => {
            let text: String = {
                let st = inner.state.lock().unwrap();
                st.forwards.iter().map(|f| format!("{} tcp:{} {}\n", f.serial, f.port, f.remote)).collect()
            };
            if okay(&mut s).await {
                let _ = s.write_all(&hex4(text.as_bytes())).await;
            }
        }
        r if r.starts_with("host-transport-id:") => {
            let rest = &r["host-transport-id:".len()..];
            let Some((id, command)) = rest.split_once(':') else { return fail(&mut s, "bad request").await };
            let id: u64 = id.parse().unwrap_or(0);
            let serial = {
                let st = inner.state.lock().unwrap();
                st.devices.iter().find(|d| d.transport_id == id && d.state == "device").map(|d| d.serial.clone())
            };
            let Some(serial) = serial else { return fail(&mut s, "").await };
            transport_command(&inner, &mut s, &serial, command).await;
        }
        r if r.starts_with("host:transport-id:") => {
            let id: u64 = r["host:transport-id:".len()..].parse().unwrap_or(0);
            let serial = {
                let st = inner.state.lock().unwrap();
                st.devices.iter().find(|d| d.transport_id == id && d.state == "device").map(|d| d.serial.clone())
            };
            let Some(serial) = serial else { return fail(&mut s, "device not found").await };
            if !okay(&mut s).await {
                return;
            }
            let Some(service) = read_request(&mut s).await else { return };
            device_service(&inner, s, &serial, &service).await;
        }
        _ => fail(&mut s, "unknown host service").await,
    }
}

async fn transport_command(inner: &Arc<Inner>, s: &mut TcpStream, serial: &str, command: &str) {
    if command == "features" {
        let features = {
            let st = inner.state.lock().unwrap();
            st.devices.iter().find(|d| d.serial == serial).map(|d| d.features.join(",")).unwrap_or_default()
        };
        if okay(s).await {
            let _ = s.write_all(&hex4(features.as_bytes())).await;
        }
    } else if let Some(remote) = command.strip_prefix("forward:tcp:0;") {
        let Ok(listener) = TcpListener::bind("127.0.0.1:0").await else { return fail(s, "cannot bind").await };
        let port = listener.local_addr().expect("local address").port();
        let task = {
            let inner = inner.clone();
            let serial = serial.to_string();
            let remote = remote.to_string();
            tokio::spawn(async move {
                // the forward's connections: they end with it (dropping the set aborts them)
                let mut connections = tokio::task::JoinSet::new();
                loop {
                    let Ok((stream, _)) = listener.accept().await else { return };
                    // a device TCP port: the host address that serves it
                    let tcp = remote.strip_prefix("tcp:").and_then(|p| p.parse::<u16>().ok()).and_then(|p| {
                        let st = inner.state.lock().unwrap();
                        st.devices
                            .iter()
                            .find(|d| d.serial == serial && d.state == "device")
                            .and_then(|d| d.tcp.get(&p).copied())
                    });
                    if let Some(to) = tcp {
                        let mut stream = stream;
                        connections.spawn(async move {
                            if let Ok(mut there) = TcpStream::connect(to).await {
                                let _ = tokio::io::copy_bidirectional(&mut stream, &mut there).await;
                            }
                        });
                        continue;
                    }
                    let runtime = remote.strip_prefix("localabstract:").and_then(|name| {
                        let st = inner.state.lock().unwrap();
                        st.devices
                            .iter()
                            .find(|d| d.serial == serial && d.state == "device")
                            .and_then(|d| d.sockets.get(name).cloned())
                    });
                    // a missing socket: adbd cannot connect, and the server closes the connection
                    if let Some(r) = runtime {
                        connections.spawn(async move { r.serve(stream).await });
                    }
                    while connections.try_join_next().is_some() {}
                }
            })
        };
        {
            let mut st = inner.state.lock().unwrap();
            st.forwarded.push((serial.to_string(), remote.to_string()));
            st.forwards.push(Forward { serial: serial.to_string(), port, remote: remote.to_string(), task });
        }
        if okay(s).await && okay(s).await {
            let _ = s.write_all(&hex4(port.to_string().as_bytes())).await;
        }
    } else if let Some(port) = command.strip_prefix("killforward:tcp:") {
        let port: u16 = port.parse().unwrap_or(0);
        let found = {
            let mut st = inner.state.lock().unwrap();
            let before = st.forwards.len();
            drop_forwards(&mut st, |f| f.port == port && f.serial == serial);
            st.forwards.len() != before
        };
        if found {
            if okay(s).await {
                okay(s).await;
            }
        } else {
            fail(s, &format!("listener 'tcp:{port}' not found")).await;
        }
    } else {
        fail(s, "unknown transport command").await;
    }
}

async fn device_service(inner: &Arc<Inner>, mut s: TcpStream, serial: &str, service: &str) {
    if let Some(command) = service.strip_prefix("shell,v2,raw:exec logcat ") {
        serve_log_lines(inner, s, serial, command).await;
    } else if let Some(command) = service.strip_prefix("shell,v2,raw:") {
        if !okay(&mut s).await {
            return;
        }
        if command.contains("/proc/net/unix; r=$?") {
            let r = wait_for_socket(inner, serial, command).await;
            let mut packets = vec![1, 2, 0, 0, 0, b'0' + r, b'\n'];
            packets.extend_from_slice(&[3, 1, 0, 0, 0, 0]);
            let _ = s.write_all(&packets).await;
            return;
        }
        let ((out, err, exit), cut, start) = {
            let mut st = inner.state.lock().unwrap();
            let Some(d) = st.devices.iter_mut().find(|d| d.serial == serial) else { return };
            let ran = run_shell(d, command);
            let cut = d.cut.contains(&(d.commands.len() - 1));
            (ran, cut, d.on_start.clone().filter(|_| command.starts_with("am start ")))
        };
        if let Some(start) = start {
            start(&FakeAdb { inner: inner.clone() }, command.starts_with("am start -S "));
        }
        if cut {
            return;
        }
        let stalled = || {
            let st = inner.state.lock().unwrap();
            let d = st.devices.iter().find(|d| d.serial == serial);
            d.and_then(|d| d.stalled.as_ref()).is_some_and(|text| command.contains(text))
        };
        while stalled() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let mut packets = Vec::new();
        for (id, data) in [(1u8, out.as_bytes()), (2u8, err.as_bytes())] {
            if !data.is_empty() {
                packets.push(id);
                packets.extend_from_slice(&(data.len() as u32).to_le_bytes());
                packets.extend_from_slice(data);
            }
        }
        packets.extend_from_slice(&[3, 1, 0, 0, 0, exit]);
        let _ = s.write_all(&packets).await;
        let mut rest = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(1), s.read_to_end(&mut rest)).await;
    } else if let Some(command) = service.strip_prefix("exec:")
        && command.starts_with("logcat ")
    {
        serve_logcat(inner, s, serial, command).await;
    } else if service == "sync:" {
        if !okay(&mut s).await {
            return;
        }
        let (mut path, mut data) = (String::new(), Vec::new());
        loop {
            let mut head = [0u8; 8];
            if s.read_exact(&mut head).await.is_err() {
                return;
            }
            let len = u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as usize;
            if &head[..4] == b"DONE" {
                break; // `len` is the file's time
            }
            let mut body = vec![0u8; len];
            if s.read_exact(&mut body).await.is_err() {
                return;
            }
            if &head[..4] == b"SEND" {
                let to = String::from_utf8_lossy(&body).into_owned();
                path = to.rsplit_once(',').map_or(to.clone(), |(p, _)| p.to_string());
            } else {
                data.extend_from_slice(&body);
            }
        }
        {
            let mut st = inner.state.lock().unwrap();
            if let Some(d) = st.devices.iter_mut().find(|d| d.serial == serial) {
                d.files.insert(path, data);
            }
        }
        let _ = s.write_all(b"OKAY\0\0\0\0").await;
        let _ = tokio::time::timeout(Duration::from_secs(1), s.read_to_end(&mut Vec::new())).await;
    } else if service.starts_with("tcp:") || service.starts_with("localabstract:") {
        // a port or socket of the device's own, as a forward to it reaches it
        let to = {
            let st = inner.state.lock().unwrap();
            let d = st.devices.iter().find(|d| d.serial == serial);
            d.and_then(|d| match service.split_once(':')? {
                ("tcp", port) => d.tcp.get(&port.parse().ok()?).copied(),
                (_, name) => d.locals.get(name).copied(),
            })
        };
        let there = match to {
            Some(to) => TcpStream::connect(to).await.ok(),
            None => None,
        };
        let Some(mut there) = there else { return fail(&mut s, "closed").await };
        if okay(&mut s).await {
            let _ = tokio::io::copy_bidirectional(&mut s, &mut there).await;
        }
    } else if let Some(pid) = service.strip_prefix("jdwp:") {
        let process = {
            let st = inner.state.lock().unwrap();
            let d = st.devices.iter().find(|d| d.serial == serial && !d.no_debuggers);
            d.and_then(|d| Some((d.processes.iter().find(|p| Some(p.pid) == pid.parse().ok())?.clone(), d.api)))
        };
        let Some((process, api)) = process else { return fail(&mut s, "closed").await };
        if !okay(&mut s).await {
            return;
        }
        if !process.held {
            let _ = jdwp::serve(s, process.classes).await;
        } else if api >= 28 {
            // Android 9 and newer let a second debugger wait; Android 8 hangs up
            let _ = s.read_to_end(&mut Vec::new()).await;
        }
    } else if service == "track-jdwp" {
        let pids: String = {
            let st = inner.state.lock().unwrap();
            st.devices
                .iter()
                .find(|d| d.serial == serial)
                .map(|d| d.processes.iter().map(|p| format!("{}\n", p.pid)).collect())
                .unwrap_or_default()
        };
        if okay(&mut s).await && s.write_all(&hex4(pids.as_bytes())).await.is_ok() {
            let mut rest = Vec::new();
            let _ = s.read_to_end(&mut rest).await;
        }
    } else {
        fail(&mut s, &format!("unknown service {service}")).await;
    }
}

/// `exec logcat -v brief --pid=<pid> -e '<regex>' -s <tag>:I …`, for as long as it is read: the
/// process's lines with one of the tags, those from before first.
async fn serve_log_lines(inner: &Arc<Inner>, mut s: TcpStream, serial: &str, command: &str) {
    let mut changed = inner.log_changed.subscribe();
    let pid: u32 = (command.split("--pid=").nth(1))
        .and_then(|rest| rest.split_whitespace().next()?.parse().ok())
        .expect("a process's log");
    let tags: Vec<String> = (command.split(" -s ").nth(1).unwrap_or_default().split_whitespace())
        .map(|t| format!("I/{}", t.trim_end_matches(":I")))
        .collect();
    let epoch = {
        let mut st = inner.state.lock().unwrap();
        let Some(d) = st.devices.iter_mut().find(|d| d.serial == serial) else { return };
        d.commands.push(format!("exec logcat {command}"));
        d.log_epoch
    };
    if !okay(&mut s).await {
        return;
    }
    let mut had = 0;
    let mut ended = [0u8; 1];
    loop {
        let lines = {
            let st = inner.state.lock().unwrap();
            match st.devices.iter().find(|d| d.serial == serial) {
                Some(d) if d.state == "device" && d.log_epoch == epoch => {
                    let of_it = d.logs.iter().filter(|(p, l)| *p == pid && tags.iter().any(|t| l.starts_with(t)));
                    of_it.map(|(_, l)| format!("{l}\n")).collect::<Vec<_>>()
                }
                _ => return,
            }
        };
        for l in lines.iter().skip(had) {
            let mut packet = vec![1u8];
            packet.extend_from_slice(&(l.len() as u32).to_le_bytes());
            packet.extend_from_slice(l.as_bytes());
            if s.write_all(&packet).await.is_err() {
                return;
            }
        }
        // (a log that was cleared begins anew)
        had = lines.len();
        tokio::select! {
            r = changed.changed() => if r.is_err() { return },
            _ = s.read(&mut ended) => return, // the client hung up
        }
    }
}

/// The device looks for an abstract socket in its list, up to so many times 30 ms, as grep says
/// it: 0 there, 1 not there, 2 the list may not be read.
async fn wait_for_socket(inner: &Arc<Inner>, serial: &str, command: &str) -> u8 {
    let word = |before: &str, end: char| command.split(before).nth(1).and_then(|r| r.split(end).next()).unwrap_or("");
    let (name, times) = (word("grep -q -F '@", '\''), word("-lt ", ' ').parse().unwrap_or(1));
    for i in 0..times {
        {
            let mut st = inner.state.lock().unwrap();
            let Some(d) = st.devices.iter_mut().find(|d| d.serial == serial) else { return 1 };
            if i == 0 {
                d.commands.push(command.to_string());
            }
            if !d.unix_readable {
                return 2;
            }
            if d.locals.contains_key(name) {
                return 0;
            }
        }
        if i + 1 < times {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }
    1
}

/// `exec:logcat -B … [-T <count | sssss.mmm>]`: the lines of the device's log from there (all it
/// has without `-T`), then each new one, until the device goes offline, its streams are cut, or
/// the client closes.
async fn serve_logcat(inner: &Arc<Inner>, mut s: TcpStream, serial: &str, command: &str) {
    let start = command.split_whitespace().skip_while(|w| *w != "-T").nth(1).map(str::to_string);
    let since = start.as_deref().and_then(|t| t.split_once('.')).map(|(sec, ms)| {
        sec.parse::<i128>().unwrap_or(0) * 1_000_000_000 + ms.parse::<i128>().unwrap_or(0) * 1_000_000
    });
    let found = {
        let mut st = inner.state.lock().unwrap();
        st.devices.iter_mut().find(|d| d.serial == serial).map(|d| {
            d.commands.push(command.to_string());
            let count = d.records.len();
            let from = match (since, &start) {
                (Some(at), _) if d.api > 30 => d.records.iter().position(|r| r.wall_ns() >= at).unwrap_or(count),
                (Some(at), _) => later_than(&d.records, at - 1),
                (None, Some(latest)) => count.saturating_sub(latest.parse().unwrap_or(1)),
                (None, None) => 0,
            };
            (from, d.log_epoch, d.api)
        })
    };
    let Some((mut from, epoch, api)) = found else {
        fail(&mut s, "device gone").await;
        return;
    };
    let mut changed = inner.log_changed.subscribe();
    if !okay(&mut s).await {
        return;
    }
    // how many records were looked at, and the last one's time that was sent
    let (mut had, mut last) = (0, since.unwrap_or(i128::MIN));
    loop {
        let (bytes, open) = {
            let st = inner.state.lock().unwrap();
            match st.devices.iter().find(|d| d.serial == serial) {
                Some(d) if d.state == "device" && d.log_epoch == epoch => {
                    let mut bytes: Vec<u8> = Vec::new();
                    if d.records.len() > had {
                        for r in &d.records[from..] {
                            // Android 12's logd leaves out what is older than the start, for good
                            if api <= 30 || since.is_none_or(|at| r.wall_ns() > at) {
                                bytes.extend(traffic_police_adb::logcat::encode(r));
                                last = r.wall_ns();
                            }
                        }
                        had = d.records.len();
                    }
                    (bytes, true)
                }
                _ => (Vec::new(), false),
            }
        };
        if !bytes.is_empty() && s.write_all(&bytes).await.is_err() {
            return;
        }
        if !open || changed.changed().await.is_err() {
            return;
        }
        let st = inner.state.lock().unwrap();
        if let Some(d) = st.devices.iter().find(|d| d.serial == serial) {
            // what comes next: by place, or up to Android 11 by time
            from = if api > 30 { had } else { later_than(&d.records, last) };
        }
    }
}

/// Where logd goes on after a time, up to Android 11: back from the end over all that is later,
/// until a record from 3 s before it. (After the clock was set back that is nothing, or, once
/// newer records came, also the ones from before the change: seen on API 26.)
fn later_than(records: &[traffic_police_adb::logcat::Record], at: i128) -> usize {
    let mut from = records.len();
    for (i, r) in records.iter().enumerate().rev() {
        if r.wall_ns() > at {
            from = i;
        } else if r.wall_ns() < at - 3_000_000_000 {
            break;
        }
    }
    from
}

/// `/proc/uptime` and `date`, now or at the next second's start (`tick`): both in the same steps
/// of a hundredth. Android 8's date has no nanoseconds.
fn clocks(d: &Dev, tick: bool) -> String {
    let run = if d.clocks.run { d.clocks.passed() } else { 0 };
    let run = if tick { (run + 99) / 100 * 100 } else { run };
    let (up, wall) = (d.clocks.up + run, d.clocks.wall + d.clocks.set + run);
    let date = match (tick, d.api < 28) {
        (true, _) => (wall / 100).to_string(),
        (false, true) => format!("{}N", wall / 100),
        (false, false) => format!("{}{:02}0000000", wall / 100, wall % 100),
    };
    format!("{}.{:02} 18565.22\n{date}\n", up / 100, up % 100)
}

/// The device's answer to a shell command: the commands traffic-police sends, against the model.
fn run_shell(d: &mut Dev, command: &str) -> (String, String, u8) {
    d.commands.push(command.to_string());
    if command == "cat /proc/net/unix" {
        if !d.unix_readable {
            return (String::new(), "cat: /proc/net/unix: Permission denied\n".into(), 1);
        }
        let mut out = "Num       RefCount Protocol Flags    Type St Inode Path\n".to_string();
        for (i, name) in d.sockets.keys().enumerate() {
            out.push_str(&format!("0000000000000000: 00000002 00000000 00010000 0001 01 {} @{name}\n", 26000 + i));
        }
        return (out, String::new(), 0);
    }
    if let Some(list) = command.strip_prefix("for p in ")
        && command.contains("cmdline")
    {
        let pids = list.split("; do").next().unwrap_or_default();
        let mut out = String::new();
        for pid in pids.split_whitespace().filter_map(|p| p.parse::<u32>().ok()) {
            out.push_str(&format!("{pid} "));
            if let Some(p) = d.processes.iter().find(|p| p.pid == pid) {
                out.push_str(&p.name);
            }
            out.push('\n');
        }
        return (out, String::new(), 0);
    }
    if command.contains("cgroup.events")
        && let Some(list) = command.strip_prefix("for p in ").and_then(|rest| rest.split_once("; do"))
    {
        let asked: Vec<u32> = list.0.split_whitespace().filter_map(|p| p.parse().ok()).collect();
        let frozen = d.processes.iter().filter(|p| p.frozen && asked.contains(&p.pid));
        return (frozen.map(|p| format!("{}\n", p.pid)).collect(), String::new(), 0);
    }
    if command.starts_with("logcat -d ")
        && let Some((options, rest)) = command.split_once("--pid=")
    {
        let (pid, grep) = rest.split_once(" | grep -F ").unwrap_or((rest, "''"));
        let (pid, with): (u32, String) = (pid.trim().parse().unwrap_or(0), unquote(grep.trim()));
        // `-s <tag>`: only that tag's lines (`I/<tag>: …`)
        let tag = options.split_once("-s ").map_or(String::new(), |(_, tag)| format!("/{}", tag.trim()));
        let lines = d.logs.iter().filter(|(p, l)| *p == pid && l.contains(&with) && l.contains(&tag));
        let out: String = lines.map(|(_, l)| format!("{l}\n")).collect();
        let exit = u8::from(out.is_empty() && !with.is_empty());
        return (out, String::new(), exit);
    }
    // which of the packages have Flutter's engine in an APK
    if command.contains("/libflutter.so")
        && let Some(list) = command.strip_prefix("for p in ").and_then(|rest| rest.split_once("; do"))
    {
        let asked = list.0.split_whitespace().map(unquote);
        let out = asked.filter(|p| d.flutter.contains(p)).map(|p| format!("{p}\n")).collect();
        return (out, String::new(), 0);
    }
    if let Some(rest) = command.strip_prefix("test -d /proc/") {
        let pid: u32 = rest.split_whitespace().next().and_then(|p| p.parse().ok()).unwrap_or(0);
        return if d.processes.iter().any(|p| p.pid == pid) {
            ("up\n".into(), String::new(), 0)
        } else {
            (String::new(), String::new(), 1)
        };
    }
    // the picker's question, every package at once (tui/src/picker.rs, learn_debuggable): `*`
    // when run-as is disabled, else each package run-as accepts
    if command.contains("ro.boot.disable_runas")
        && let Some(list) = command.split_once("for p in ").and_then(|(_, rest)| rest.split_once("; do"))
    {
        if d.run_as_disabled {
            return ("*\n".into(), String::new(), 0);
        }
        let out: String = list
            .0
            .split_whitespace()
            .map(unquote)
            .filter(|p| !d.run_as_refused.contains(p))
            .map(|p| format!("{p}\n"))
            .collect();
        return (out, String::new(), 0);
    }
    if let Some((package, what)) = command.strip_prefix("run-as ").and_then(|rest| rest.split_once(' ')) {
        let package = unquote(package);
        return if d.run_as_disabled {
            (String::new(), "run-as: run-as is disabled from the kernel commandline\n".into(), 1)
        } else if d.starting || d.locked {
            (String::new(), format!("run-as: couldn't stat /data/user/0/{package}: No such file or directory\n"), 1)
        } else if d.run_as_refused.contains(&package) {
            (String::new(), format!("run-as: package not debuggable: {package}\n"), 1)
        } else if let Some(script) = what.strip_prefix("sh -c ") {
            (run_as_script(d, &package, &unquote(script)), String::new(), 0)
        } else {
            (String::new(), String::new(), 0)
        };
    }
    if let Some(rest) = command.strip_prefix("cmd activity attach-agent ") {
        let pid: u32 = rest.split_whitespace().next().and_then(|p| p.parse().ok()).unwrap_or(0);
        if !d.processes.iter().any(|p| p.pid == pid) {
            let text = format!("Exception occurred while executing: Unknown process: {pid}\n");
            return (String::new(), text, 255);
        }
        // the agent is one per process: a second attach changes nothing
        if let Some(r) = d.agents.iter().find(|r| r.pid() == pid) {
            d.sockets.insert(r.socket_name(), r.clone());
        }
        return (String::new(), String::new(), 0);
    }
    if let Some(dir) = command.strip_prefix("rm -rf ") {
        d.files.retain(|path, _| !path.starts_with(dir));
        return (String::new(), String::new(), 0);
    }
    if command.starts_with("umask 022; mkdir -p ") || command.starts_with("am start ") {
        return (String::new(), String::new(), 0);
    }
    if command.starts_with("dumpsys package ") {
        return (String::new(), String::new(), 1); // no native code: grep finds no line
    }
    if let Some(package) = command.strip_prefix("cmd package resolve-activity ").and_then(|r| r.split(' ').next_back())
    {
        return (format!("priority=0 preferredOrder=0\n{}/.MainActivity\n", unquote(package)), String::new(), 0);
    }
    if command.starts_with("getprop ") {
        let mut out = String::new();
        for part in command.split(';') {
            let key = part.trim().strip_prefix("getprop ").unwrap_or("").trim();
            let value = match key {
                "ro.build.version.sdk" => d.api.to_string(),
                "ro.build.version.release" => "16".to_string(),
                "ro.product.model" => d.model.clone(),
                "ro.product.cpu.abi" => "arm64-v8a".to_string(),
                "ro.boot.disable_runas" if d.run_as_disabled => "1".to_string(),
                "sys.boot_completed" if !d.starting => "1".to_string(),
                _ => String::new(),
            };
            out.push_str(&value);
            out.push('\n');
        }
        return (out, String::new(), 0);
    }
    // the clocks: at once, and at the next second's start
    if command == "cat /proc/uptime; date +%s%N" {
        return (clocks(d, false), String::new(), 0);
    }
    if command == "date +%s" {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        return (format!("{}\n", now.as_secs()), String::new(), 0);
    }
    if command.starts_with("a=$(date +%s); while ") {
        return (clocks(d, true), String::new(), 0);
    }
    if let Some(name) = command.strip_prefix("cmd package list packages -U ") {
        // every package whose name contains the text, as Android lists them
        let name = name.trim();
        let name = name.strip_prefix('\'').and_then(|n| n.strip_suffix('\'')).unwrap_or(name);
        let mut found: Vec<(&String, &u32)> = d.uids.iter().filter(|(p, _)| p.contains(name)).collect();
        found.sort();
        let out: String = found.into_iter().map(|(p, uid)| format!("package:{p} uid:{uid}\n")).collect();
        return (out, String::new(), 0);
    }
    if let Some(name) = command.strip_prefix("pidof ") {
        let name = unquote(name.trim());
        let pids: Vec<String> = d.processes.iter().filter(|p| p.name == name).map(|p| p.pid.to_string()).collect();
        return if pids.is_empty() {
            (String::new(), String::new(), 1)
        } else {
            (pids.join(" ") + "\n", String::new(), 0)
        };
    }
    (String::new(), format!("/system/bin/sh: {command}: not found\n"), 127)
}

/// The attach module's scripts in the app's data directory: the install, which prints the
/// directory first, and what is done with the startup agent.
fn run_as_script(d: &mut Dev, package: &str, script: &str) -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let stamp = script.split_once("package=%s\\n' ").and_then(|(_, rest)| rest.split(' ').next()?.parse::<i64>().ok());
    if script.starts_with("umask 077; pwd; ") {
        if let Some(stamp) = stamp {
            d.startup_agents.insert(package.to_string(), stamp);
        }
        return format!("/data/user/0/{package}\n");
    }
    if script.starts_with("rm -f code_cache/startup_agents/") {
        d.startup_agents.remove(package);
    } else if let (Some(stamp), Some(there)) = (stamp, d.startup_agents.get_mut(package)) {
        *there = stamp;
    } else if script.ends_with("date +%s") {
        let conf = d.startup_agents.get(package).map(|at| format!("expires_at_ms={at}\npackage={package}\n"));
        return format!("{}{now}\n", conf.unwrap_or_default());
    }
    String::new()
}

/// A word as the shell reads it: 'quoted' (traffic_police_adb::quote) or bare.
fn unquote(word: &str) -> String {
    word.strip_prefix('\'').and_then(|w| w.strip_suffix('\'')).map_or(word.to_string(), |w| w.replace("'\\''", "'"))
}

/// The capture runtime in one app process (PROTOCOL.md §6): it speaks first, waits for
/// `hello_ack`, replays what it buffered after the host's `resume_after_seq`, then sends events
/// as they happen and answers pings until its process dies.
#[derive(Clone)]
pub struct FakeRuntime {
    inner: Arc<Rt>,
}

struct Rt {
    package: String,
    process: String,
    pid: u32,
    instance: String,
    /// The attach agent started it, not the library.
    agent: AtomicBool,
    protocol: AtomicU32,
    /// Every event so far, encoded, with `seq` = index + 1.
    events: Mutex<Vec<Value>>,
    added: watch::Sender<usize>,
    alive: watch::Sender<bool>,
    /// Frozen by Android: it runs no code.
    frozen: watch::Sender<bool>,
    /// Bumped to close the connections (the process runs on).
    hung_up: watch::Sender<u64>,
    /// Bumped when another host takes over.
    replaced: watch::Sender<u64>,
    next_txn: AtomicU64,
    /// The device's boot clock at one moment.
    clock: Mutex<(u64, Instant)>,
    /// The `hello_ack`s received, for tests to look at, and what `set_config` asked for since.
    acks: Mutex<Vec<Value>>,
    configs: Mutex<Vec<Value>>,
}

impl FakeRuntime {
    pub fn new(package: &str, process: &str, pid: u32) -> FakeRuntime {
        let (added, _) = watch::channel(0);
        let (alive, _) = watch::channel(true);
        let (frozen, _) = watch::channel(false);
        let (hung_up, _) = watch::channel(0);
        let (replaced, _) = watch::channel(0);
        FakeRuntime {
            inner: Arc::new(Rt {
                package: package.to_string(),
                process: process.to_string(),
                pid,
                instance: format!("fake-{package}-{pid}"),
                agent: AtomicBool::new(false),
                protocol: AtomicU32::new(PROTOCOL_VERSION),
                events: Mutex::new(Vec::new()),
                added,
                alive,
                frozen,
                hung_up,
                replaced,
                next_txn: AtomicU64::new(1),
                clock: Mutex::new((BASE_UP as u64 * 10_000_000, Instant::now())),
                acks: Mutex::new(Vec::new()),
                configs: Mutex::new(Vec::new()),
            }),
        }
    }

    /// The attach agent put it into the app, in another session (`start_plain_app` says it of its
    /// own).
    pub fn of_an_agent(self) -> FakeRuntime {
        self.inner.agent.store(true, Ordering::Relaxed);
        self
    }

    /// Speaks another protocol version (for mismatch tests).
    pub fn with_protocol(self, version: u32) -> FakeRuntime {
        self.inner.protocol.store(version, Ordering::Relaxed);
        self
    }

    pub fn pid(&self) -> u32 {
        self.inner.pid
    }

    pub fn process(&self) -> &str {
        &self.inner.process
    }

    pub fn socket_name(&self) -> String {
        traffic_police_adb::socket_name(&self.inner.package, self.inner.pid)
    }

    /// The `hello_ack`s this runtime received.
    pub fn acks(&self) -> Vec<Value> {
        self.inner.acks.lock().unwrap().clone()
    }

    /// The changes to its configuration that this runtime received (pause and resume).
    pub fn configs(&self) -> Vec<Value> {
        self.inner.configs.lock().unwrap().clone()
    }

    /// Another traffic-police connects: this one's connection is told so and ends.
    pub fn replace(&self) {
        self.inner.replaced.send_modify(|n| *n += 1);
    }

    /// Its clock is the device's from now on.
    fn runs_on(&self, d: &Dev) {
        *self.inner.clock.lock().unwrap() = (d.clocks.up as u64 * 10_000_000, d.clocks.since);
    }

    /// The device's boot clock.
    pub fn now(&self) -> u64 {
        let (up, since) = *self.inner.clock.lock().unwrap();
        up + since.elapsed().as_nanos() as u64
    }

    /// A finished request: `req`, `resp`, an empty response body, and `done`. Returns its id.
    pub fn request(&self, method: &str, url: &str, status: u16) -> u64 {
        let txn = self.inner.next_txn.fetch_add(1, Ordering::Relaxed);
        let ts = self.now();
        let host = url.split("://").nth(1).and_then(|r| r.split('/').next()).unwrap_or_default().to_string();
        self.push(json!({"t": "req", "ts": ts, "txn": txn, "call": txn, "method": method, "url": url,
            "headers": [["Host", host]], "client": {"kind": "okhttp", "version": "5.5.0"},
            "thread": {"name": "main", "id": 1, "origin": "call"}}));
        self.push(json!({"t": "resp", "ts": ts + 1_000_000, "txn": txn, "status": status, "message": "",
            "protocol": "http/1.1", "headers": [["Content-Length", "0"]], "conn": null}));
        self.push(json!({"t": "body_end", "ts": ts + 2_000_000, "txn": txn, "dir": "response", "bytes": 0,
            "captured": 0, "state": "none"}));
        self.push(json!({"t": "done", "ts": ts + 2_000_000, "txn": txn}));
        txn
    }

    /// A sample of the app's counters: what it has received and sent. Gives its time, for the
    /// next one's `since`.
    pub fn traffic(&self, since: Option<u64>, rx: u64, tx: u64) -> u64 {
        let ts = self.now();
        self.push(json!({"t": "traffic", "ts": ts, "since": since, "rx": rx, "tx": tx}));
        ts
    }

    fn push(&self, mut event: Value) {
        let n = {
            let mut events = self.inner.events.lock().unwrap();
            event["seq"] = json!(events.len() + 1);
            events.push(event);
            events.len()
        };
        self.inner.added.send_replace(n);
    }

    /// The process is gone: connections close.
    pub fn die(&self) {
        self.inner.alive.send_replace(false);
    }

    /// Its connections close while the process runs on, as when a cable has a bad moment.
    pub fn hang_up(&self) {
        self.inner.hung_up.send_modify(|n| *n += 1);
    }

    fn hello(&self) -> Value {
        let mode = if self.inner.agent.load(Ordering::Relaxed) { "attach" } else { "library" };
        json!({"t": "hello", "protocol": self.inner.protocol.load(Ordering::Relaxed),
            "runtime": {"version": "0.1.0", "build": "fake", "mode": mode},
            "instance": self.inner.instance,
            "app": {"package": self.inner.package, "process": self.inner.process, "pid": self.inner.pid,
                "debuggable": true},
            "device": {"api": 36, "model": "Fake_Phone", "abi": "arm64-v8a"},
            "clock": self.clock(), "capabilities": ["rules", "pause", "traffic"], "clients": {"okhttp": "5.5.0"}})
    }

    fn clock(&self) -> Value {
        let wall = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
        json!({"ts": self.now(), "wall_ms": wall})
    }

    async fn serve(&self, mut s: TcpStream) {
        let mut alive = self.inner.alive.subscribe();
        let mut frozen = self.inner.frozen.subscribe();
        let mut hung_up = self.inner.hung_up.subscribe();
        let mut replaced = self.inner.replaced.subscribe();
        if !*alive.borrow() || !thawed(&mut frozen, &mut alive).await {
            return;
        }
        if send(&mut s, &self.hello()).await.is_err() {
            return;
        }
        let mut decoder = Decoder::new();
        let mut buf = vec![0u8; 64 * 1024];
        let Some(ack) = next_json(&mut s, &mut decoder, &mut buf, Duration::from_secs(10)).await else { return };
        if ack["t"] != "hello_ack" {
            return;
        }
        self.inner.acks.lock().unwrap().push(ack.clone());
        let mine = self.inner.protocol.load(Ordering::Relaxed);
        if ack["protocol"] != json!(mine) {
            let bye = json!({"t": "bye", "reason": "protocol_mismatch",
                "message": format!("host speaks protocol {}; this runtime supports {mine}", ack["protocol"]),
                "supported": [mine]});
            return say_bye(s, &bye).await;
        }
        let ack_id = ack["id"].as_u64().unwrap_or(0);
        if send(&mut s, &json!({"t": "rules_ack", "id": ack_id, "active": 0})).await.is_err() {
            return;
        }
        let mut sent = ack["resume_after_seq"].as_u64().unwrap_or(0) as usize;
        let mut added = self.inner.added.subscribe();
        loop {
            if !thawed(&mut frozen, &mut alive).await {
                return;
            }
            let batch: Vec<Value> = {
                let events = self.inner.events.lock().unwrap();
                events.get(sent.min(events.len())..).map(<[Value]>::to_vec).unwrap_or_default()
            };
            for e in batch {
                if send(&mut s, &e).await.is_err() {
                    return;
                }
                sent += 1;
            }
            tokio::select! {
                _ = added.changed() => {}
                _ = frozen.changed() => {}
                _ = hung_up.changed() => return,
                _ = replaced.changed() => {
                    let bye = json!({"t": "bye", "reason": "replaced", "message": "another host connected"});
                    return say_bye(s, &bye).await;
                }
                _ = alive.changed() => {
                    if !*alive.borrow() {
                        return;
                    }
                }
                m = next_json(&mut s, &mut decoder, &mut buf, Duration::from_secs(3600)) => match m {
                    None => return,
                    Some(m) => match m["t"].as_str() {
                        Some("ping") => {
                            let pong = json!({"t": "pong", "id": m["id"], "clock": self.clock()});
                            if send(&mut s, &pong).await.is_err() {
                                return;
                            }
                        }
                        Some("set_rules") => {
                            let _ = send(&mut s, &json!({"t": "rules_ack", "id": m["id"], "active": 0})).await;
                        }
                        Some("set_config") => {
                            self.inner.configs.lock().unwrap().push(m["config"].clone());
                            let config = json!({"recording": true, "body_cap": 10485760,
                                "capture_request_bodies": true, "capture_response_bodies": true, "stack_depth": 64});
                            let _ = send(&mut s, &json!({"t": "config_ack", "id": m["id"], "config": config})).await;
                        }
                        Some("bye") => return,
                        _ => {}
                    },
                },
            }
        }
    }
}

/// Waits while the process is frozen; `false` once it is gone.
async fn thawed(frozen: &mut watch::Receiver<bool>, alive: &mut watch::Receiver<bool>) -> bool {
    tokio::select! {
        r = frozen.wait_for(|frozen| !frozen) => r.is_ok(),
        _ = alive.wait_for(|alive| !alive) => false,
    }
}

async fn send(s: &mut TcpStream, msg: &Value) -> std::io::Result<()> {
    let mut out = BytesMut::new();
    traffic_police_proto::frame::encode_json(msg.to_string().as_bytes(), &mut out).expect("a small message");
    s.write_all(&out).await
}

/// Says goodbye and closes. What the host sent meanwhile is read first: TCP answers a close over
/// unread data with a reset, and Windows then drops what had arrived, the goodbye too. (An app's
/// own socket is not a TCP one, and loses nothing.)
async fn say_bye(mut s: TcpStream, bye: &Value) {
    if send(&mut s, bye).await.is_err() || s.shutdown().await.is_err() {
        return;
    }
    let mut rest = [0u8; 1024];
    let read = async { while s.read(&mut rest).await.is_ok_and(|n| n > 0) {} };
    let _ = tokio::time::timeout(Duration::from_secs(2), read).await;
}

/// The next JSON message from the host, or `None` at the end of the connection.
async fn next_json(s: &mut TcpStream, decoder: &mut Decoder, buf: &mut [u8], limit: Duration) -> Option<Value> {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        match decoder.next_frame() {
            Ok(Some(Frame::Json(json))) => return serde_json::from_slice(&json).ok(),
            Ok(Some(_)) => continue,
            Ok(None) => {}
            Err(_) => return None,
        }
        let n = tokio::time::timeout_at(deadline, s.read(buf)).await.ok()?.ok()?;
        if n == 0 {
            return None;
        }
        decoder.push(&buf[..n]);
    }
}
