//! The device backend (ARCHITECTURE.md §5.5): finds the app's capture runtime over adb, connects
//! through a forward, does the handshake, and streams its events into the session. It keeps
//! going across hiccups: the same process is resumed where it left off (by `seq`), and an app
//! that exited is DETACHED with all data kept, until it starts again and is attached to by itself
//! (always in the UI, with `--follow` elsewhere).

use std::sync::Arc;
use std::time::Duration;

use crate::attach::{self, AgentKit, Attacher, Problem, Step};
use crate::beside::{Beside, Ctx, Sides};
use crate::clock::{DeviceClock, SessionTime, Timeline};
use crate::made::{Out, Process};
use bytes::BytesMut;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::net::tcp::OwnedWriteHalf;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use traffic_police_adb::{Adb, AdbError, Device, DeviceList, RuntimeSocket};
use traffic_police_core::SessionEvent;
use traffic_police_core::backend::{BackendCommand, ConnectionStatus};
use traffic_police_core::event::moved;
use traffic_police_core::model::{SourceId, SourceInfo};
use traffic_police_core::normalize::{Control, Normalizer};
use traffic_police_core::session::{DeviceRecord, Past, StreamSink};
use traffic_police_core::store::SourceIds;
use traffic_police_proto::msg::{self, CaptureConfig, CaptureConfigPatch, HostMsg, RuleSet};
use traffic_police_proto::{Decoder, PROTOCOL_VERSION};

/// Which app to watch.
#[derive(Debug, Clone, Default)]
pub struct DeviceTarget {
    /// Device serial; with one online device it may be left out.
    pub serial: Option<String>,
    pub package: String,
    /// Process name (e.g. `com.app:sync`); the package's main process when absent.
    pub process: Option<String>,
    pub pid: Option<u32>,
    /// Attach again when the app starts again after its exit, as a new segment on the timeline.
    /// The UI always does; `tail`, `record` and `export` with `--follow`.
    pub follow: bool,
    /// What to capture (`[capture]`); recording follows pause and resume.
    pub capture: CaptureConfig,
    /// The project's rules (`.traffic-police/rules.toml`); `SetRules` replaces them.
    pub rules: RuleSet,
    /// Attach mode (ARCHITECTURE.md §4.7): with no capture socket, the agent is put into the
    /// app and attached, instead of waiting for the library.
    pub attach: Option<Arc<AgentKit>>,
    /// With `follow`: the agent for an app that one captured already when the session came (an
    /// earlier session attached it). An agent goes with its process, so the app's next one needs
    /// it again; an app with the library brings its own.
    pub reattach: Option<Arc<AgentKit>>,
    /// `--launch`: start the app when the session starts. In attach mode the app is restarted
    /// with the agent loading at its start where Android allows it (§4.7.4).
    pub launch: Option<Launch>,
    /// Flutter mode (§5.16): the app's dart:io traffic from its Dart VM service, instead of a
    /// capture runtime.
    pub flutter: bool,
    /// What else is read of the app beside that (§5.18).
    pub beside: Beside,
}

/// How to start the app (`--launch`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Launch {
    /// More `am start` arguments after the component, e.g. `--es run all`.
    pub extras: Vec<String>,
}

/// What the host wants the app to run with, kept across connections: the capture configuration
/// and the rules, sent in `hello_ack` and updated while connected.
struct Wanted {
    config: CaptureConfig,
    rules: RuleSet,
    /// What an earlier traffic-police read of the app's process in Flutter mode, for this one to
    /// go on with beside the capture of the same process.
    past: Vec<Past>,
}

impl Wanted {
    /// Commands that change what is wanted while no app is connected.
    fn note(&mut self, cmd: BackendCommand) {
        match cmd {
            BackendCommand::SetRecording(on) => self.config.recording = on,
            BackendCommand::SetRules(r) => self.rules = r,
            _ => {}
        }
    }
}

/// Removes forwards to capture sockets that no longer exist on the device: a traffic-police that
/// was killed (or crashed) could not remove its own. Forwards to live sockets, and anything that
/// is not a traffic-police socket, are left alone.
async fn sweep_stale_forwards(adb: &Adb, device: &Device) {
    let (Ok(forwards), Ok(sockets)) = (adb.list_forwards().await, adb.runtime_sockets(device.transport_id).await)
    else {
        return;
    };
    for (serial, local, remote) in forwards {
        let Some(name) = remote.strip_prefix("localabstract:") else { continue };
        if serial != device.serial
            || !name.starts_with(traffic_police_adb::PREFIX)
            || sockets.iter().any(|s| s.name == name)
        {
            continue;
        }
        if let Some(port) = local.strip_prefix("tcp:").and_then(|p| p.parse().ok()) {
            tracing::info!("removing a stale forward tcp:{port} to @{name} (its process is gone)");
            let _ = adb.kill_forward(device.transport_id, port).await;
        }
    }
}

/// The package's capture-runtime sockets (of process `pid` only, when given): from the device's
/// socket list, or where the shell may not read it, the name the runtime uses in each of the
/// package's processes, probed one by one (`traffic-police_<package>_<pid>`, PROTOCOL.md §2).
pub async fn package_sockets(
    adb: &Adb,
    device: &Device,
    package: &str,
    pid: Option<u32>,
) -> Result<Vec<RuntimeSocket>, AdbError> {
    let id = device.transport_id;
    let unreadable = match adb.runtime_sockets(id).await {
        Ok(sockets) => {
            return Ok(sockets.into_iter().filter(|s| s.is_for(package) && pid.is_none_or(|p| s.pid == p)).collect());
        }
        Err(AdbError::Unreadable(why)) => why,
        Err(e) => return Err(e),
    };
    tracing::debug!("{unreadable}; probing the socket names of {package}'s processes");
    let features = adb.device_features(id).await?;
    let mut found = Vec::new();
    for p in adb.app_processes(id, &features).await? {
        if !attach::of_package(&p, package) || pid.is_some_and(|want| p.pid != want) {
            continue;
        }
        let name = traffic_police_adb::socket_name(package, p.pid);
        if adb.probe_abstract(id, &name).await? {
            found.push(RuntimeSocket { name, package_part: traffic_police_adb::package_part(package), pid: p.pid });
        }
    }
    Ok(found)
}

/// Whether Android's cached-apps freezer holds the process (it then runs no code at all).
pub(crate) async fn is_frozen(adb: &Adb, device: &Device, pid: u32) -> bool {
    adb.frozen_pids(device.transport_id, &[pid]).await.is_ok_and(|f| f.contains(&pid))
}

pub(crate) fn frozen(process: &str) -> String {
    format!("{process} is frozen by Android in the background")
}

/// What to do about that.
pub const THAW: &str = "open it, and capture starts";

pub(crate) fn frozen_text(process: &str) -> String {
    format!("{} · {THAW}", frozen(process))
}

/// The same of an app that is captured, whose name is on the screen beside it. Until 0.5.3 it
/// said that and its process's number again, which left no room for what to do.
pub(crate) fn frozen_while_captured() -> String {
    "frozen by Android in the background · open it, and capture goes on".into()
}

/// Publishes a status change (and logs it, for troubleshooting).
pub(crate) fn set_status(status: &watch::Sender<ConnectionStatus>, s: ConnectionStatus) {
    if *status.borrow() != s {
        tracing::info!("connection: {s:?}");
        status.send_replace(s);
    }
}

const HELLO_TIMEOUT: Duration = Duration::from_secs(3);
const PING_EVERY: Duration = Duration::from_secs(5);
const STALL_AFTER: Duration = Duration::from_secs(15);
const POLL: Duration = Duration::from_secs(1);

/// What the header says of an app that exited, when its next start is attached to and when not.
pub(crate) const EXITED: &str = "the app exited · open it again, and capture goes on";
pub(crate) const ENDED: &str = "the app exited · data kept";

/// An app that exited is often started again at once (a new build, a swipe and a tap): for this
/// long it is looked for more often.
const SOON: Duration = Duration::from_secs(15);
const QUICK: Duration = Duration::from_millis(300);
/// How long an app that runs again may take to open its capture socket before the header says
/// that it has none.
const OWN_SOCKET: Duration = Duration::from_secs(5);

/// The app exited, and its next process is looked for: by its name, whatever its number. A device
/// that is started again counts from the beginning, so it may have the one of the process that
/// went. (Until 0.5.3 one that had was passed over for good.)
pub(crate) struct Exited {
    at: Instant,
    /// The name of the process that went, when it had one.
    pub process: Option<String>,
    /// The process it runs in again, and since when, while that has no capture socket.
    back: Option<(u32, Instant)>,
}

impl Exited {
    pub fn now() -> Exited {
        Exited { at: Instant::now(), process: None, back: None }
    }

    /// How long to wait before the next look.
    pub fn poll(&self) -> Duration {
        if self.at.elapsed() < SOON { QUICK } else { POLL }
    }
}

/// Where a session's capture is: one that starts over goes on from there.
#[derive(Clone, Default)]
pub(crate) struct Place {
    /// The process it is attached to, or was last, so nothing comes twice. A capture has it for
    /// as long as it runs.
    process: Arc<tokio::sync::Mutex<Option<Resume>>>,
    time: SessionTime,
    /// What an earlier traffic-police captured last, for the first capture to go on with.
    past: Arc<std::sync::Mutex<Vec<Past>>>,
}

impl Place {
    pub fn new(time: SessionTime, past: Vec<Past>) -> Place {
        Place { time, past: Arc::new(std::sync::Mutex::new(past)), ..Place::default() }
    }

    fn take_past(&self) -> Vec<Past> {
        std::mem::take(&mut *self.past.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

/// A process we were attached to, so a reconnect can resume it.
pub(crate) struct Resume {
    instance: String,
    source: SourceId,
    pid: u32,
    /// Its name, to find the app's next process by when this one was given by its pid.
    process: String,
    /// An agent captured it, not the library in the app.
    agent: bool,
    last_seq: u64,
    /// The device clock at a known host instant (from `hello`, refreshed by `pong`), and what
    /// its times are moved by on the session's line.
    clock: (u64, Instant),
    by: i64,
    /// Its source has been ended on the timeline (it gets a new segment if it comes back).
    closed: bool,
    /// An earlier traffic-police captured it, and this one has not yet.
    earlier: bool,
    /// Its other sides, read for as long as it is captured.
    sides: Sides,
}

impl Resume {
    /// The process that an earlier traffic-police captured last: when it still runs, it is resumed
    /// as after a hiccup, and when it does not, the app's next one is what to look for.
    /// (What was read in Flutter mode has no capture runtime to resume, and stays in `past`.)
    fn before(past: &mut Vec<Past>, which: Beside, ctx: Ctx) -> Option<Resume> {
        let runtime = |p: &Past| p.hello.part_of.is_none() && p.hello.runtime.mode != crate::flutter::MODE;
        let at = past.iter().position(runtime)?;
        let p = past.remove(at);
        Some(Resume {
            instance: p.hello.instance,
            source: p.source,
            pid: p.hello.app.pid,
            process: p.hello.app.process,
            agent: p.hello.runtime.mode == "attach",
            last_seq: p.last_seq,
            clock: (p.said, Instant::now()),
            by: p.ts_offset,
            closed: true,
            earlier: true,
            sides: Sides::new(which, ctx, std::mem::take(past)),
        })
    }

    /// The device's clock now, estimated from the last clock pair.
    fn device_now(&self) -> u64 {
        self.clock.0 + self.clock.1.elapsed().as_nanos() as u64
    }
}

/// Why a connection ended.
enum End {
    /// The user quit or the UI went away.
    Shutdown,
    /// The socket closed or stalled; the process may still be alive.
    Lost(String),
    /// The runtime said goodbye.
    Bye(String, String),
    /// Nothing answered on the socket (not a capture runtime, or it just exited).
    NoRuntime,
    /// The runtime speaks another protocol version.
    Mismatch(String),
}

#[allow(clippy::too_many_arguments)]
pub async fn run_device(
    adb: Adb,
    target: DeviceTarget,
    ids: SourceIds,
    events: mpsc::Sender<Vec<SessionEvent>>,
    commands: mpsc::UnboundedReceiver<BackendCommand>,
    status: watch::Sender<ConnectionStatus>,
    log: Option<Arc<dyn StreamSink>>,
) {
    run_from(Place::default(), adb, target, ids, events, commands, status, log).await
}

/// [`run_device`], going on from `place` (not in Flutter mode, whose capture only starts over when
/// it read nothing of the app's process).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_from(
    place: Place,
    adb: Adb,
    target: DeviceTarget,
    ids: SourceIds,
    events: mpsc::Sender<Vec<SessionEvent>>,
    commands: mpsc::UnboundedReceiver<BackendCommand>,
    status: watch::Sender<ConnectionStatus>,
    log: Option<Arc<dyn StreamSink>>,
) {
    let mut past = place.take_past();
    if target.flutter {
        return crate::flutter::run_flutter(adb, target, ids, events, commands, status, log, place.time, past).await;
    }
    let mut attacher = target.attach.clone().map(|kit| Attacher::new(kit, &target));
    let mut resume = place.process.lock().await;
    let out = Out { events, log, time: place.time.clone() };
    if resume.is_none() {
        let ctx = Ctx { adb: adb.clone(), ids: ids.clone(), out: out.clone(), capture: target.capture.clone() };
        *resume = Resume::before(&mut past, target.beside, ctx);
    }
    let wanted = Wanted { config: target.capture.clone(), rules: target.rules.clone(), past };
    run(&adb, target, ids, out.clone(), commands, &status, &mut attacher, &mut resume, wanted).await;
    // (it was told to end while it waited to go on with the process)
    if let Some(r) = resume.as_mut() {
        close_source(&out, r, "traffic-police quit").await;
    }
    // however the session ended, a startup agent does not outlive it
    if let Some(a) = attacher.as_mut() {
        a.finish(&adb).await;
    }
}

/// The capture of the library or the agent. `resume` is the process it attaches to, kept across
/// hiccups and device disconnects.
#[allow(clippy::too_many_arguments)]
async fn run(
    adb: &Adb,
    mut target: DeviceTarget,
    ids: SourceIds,
    out: Out,
    mut commands: mpsc::UnboundedReceiver<BackendCommand>,
    status: &watch::Sender<ConnectionStatus>,
    attacher: &mut Option<Attacher>,
    resume: &mut Option<Resume>,
    mut wanted: Wanted,
) {
    let mut devices = adb.watch_devices();
    // the app exited, and its next start is waited for
    let mut exited: Option<Exited> = None;
    // library mode's --launch, still to do (attach mode's is the attacher's), and whether it
    // happened
    let mut launch = target.launch.clone().filter(|_| attacher.is_none());
    let mut launched = false;
    let mut swept = std::collections::HashSet::new();
    loop {
        // a quit while waiting ends the backend
        while let Ok(cmd) = commands.try_recv() {
            match cmd {
                BackendCommand::Shutdown => return,
                other => wanted.note(other),
            }
        }
        if out.events.is_closed() {
            return;
        }
        let snapshot = devices.borrow_and_update().clone();
        let device = match choose_device(&snapshot, target.serial.as_deref()) {
            Ok(d) => d,
            Err(msg) => {
                if let Some(a) = attacher.as_mut() {
                    a.device_went();
                }
                let msg = if resume.as_ref().is_some_and(|r| !r.earlier) {
                    format!("the device was disconnected; reconnect it to continue ({msg})")
                } else {
                    msg
                };
                set_status(status, ConnectionStatus::Waiting(msg));
                if wait_or_quit(&mut commands, &mut wanted, &mut devices, POLL).await {
                    return;
                }
                continue;
            }
        };
        if swept.insert(device.transport_id) {
            sweep_stale_forwards(adb, &device).await;
        }
        // before looking for the app: --launch, and attach mode's startup agent
        let prepared = match attacher.as_mut() {
            Some(a) => a.prepare(adb, &device, &target).await,
            None => match launch.take() {
                Some(l) => {
                    set_status(status, ConnectionStatus::Waiting(format!("starting {}…", target.package)));
                    match attach::start_app(adb, &device, &target.package, false, None, &l.extras).await {
                        Ok(()) => {
                            launched = true;
                            None
                        }
                        Err(p) => {
                            if matches!(p, Problem::Passing(_)) {
                                launch = Some(l);
                            }
                            Some(p.into())
                        }
                    }
                }
                None => None,
            },
        };
        let hold = match prepared {
            Some(Step::Fail(msg)) => {
                set_status(status, ConnectionStatus::Failed(msg));
                return;
            }
            Some(Step::Wait(msg, d)) => Some((msg, d)),
            Some(Step::NotRunning(msg)) => Some((msg, POLL)),
            None => None,
        };
        if let Some((msg, wait)) = hold {
            set_status(status, ConnectionStatus::Waiting(msg));
            if wait_or_quit(&mut commands, &mut wanted, &mut devices, wait).await {
                return;
            }
            continue;
        }
        let socket = match find_socket(adb, &device, &target, resume.as_ref(), exited.as_ref()).await {
            Ok(Some(s)) => s,
            Ok(None) => {
                if let Some(r) = resume.take() {
                    exited = app_exited(r, &mut target, attacher, &out, status).await;
                    if exited.is_none() {
                        return;
                    }
                    continue;
                }
                let (what, wait) = match (attacher.as_mut(), &mut exited) {
                    // attach mode: find the process and attach the agent (once per pid)
                    (Some(a), exited) => match (a.step(adb, &device, &target, exited.as_ref()).await, exited) {
                        (Step::Wait(what, wait), _) => (ConnectionStatus::Waiting(what), wait),
                        (Step::NotRunning(_), Some(e)) => {
                            let as_what = "as a build that is not debuggable: nothing captures it (attach mode needs one that is)";
                            (waits_for_a_start(adb, &device, &target, e, as_what).await, e.poll())
                        }
                        (Step::NotRunning(what), None) => (ConnectionStatus::Waiting(what), POLL),
                        (Step::Fail(msg), _) => {
                            set_status(status, ConnectionStatus::Failed(msg));
                            return;
                        }
                    },
                    (None, Some(e)) => {
                        let as_what = "as a build without the traffic-police library: nothing captures it (use one that has it, or --mode attach)";
                        (waits_for_a_start(adb, &device, &target, e, as_what).await, e.poll())
                    }
                    (None, None) => {
                        let name = target.process.as_deref().unwrap_or(&target.package);
                        let name = match target.pid {
                            Some(pid) => format!("{name} pid {pid}"),
                            None => name.to_string(),
                        };
                        let what = if launched {
                            format!(
                                "started {name}; waiting for its capture runtime (the app needs a debug build with the traffic-police library, or use --mode attach)"
                            )
                        } else {
                            format!(
                                "waiting for {name} on {} (start the app; it needs a debug build with the traffic-police library, or use --mode attach)",
                                device.label()
                            )
                        };
                        (ConnectionStatus::Waiting(what), POLL)
                    }
                };
                set_status(status, what);
                if wait_or_quit(&mut commands, &mut wanted, &mut devices, wait).await {
                    return;
                }
                continue;
            }
            Err(e) => {
                set_status(status, ConnectionStatus::Waiting(format!("{}: {e}", device.label())));
                if wait_or_quit(&mut commands, &mut wanted, &mut devices, POLL).await {
                    return;
                }
                continue;
            }
        };
        if let Some(a) = attacher.as_mut() {
            a.found(adb, &device, socket.pid).await;
        }

        // a frozen process would leave our connection unanswered in its backlog: wait for it to thaw
        if is_frozen(adb, &device, socket.pid).await {
            let name = target.process.as_deref().unwrap_or(&target.package);
            set_status(status, ConnectionStatus::Waiting(frozen_text(name)));
            if wait_or_quit(&mut commands, &mut wanted, &mut devices, POLL).await {
                return;
            }
            continue;
        }

        let ctx = Ctx { adb: adb.clone(), ids: ids.clone(), out: out.clone(), capture: wanted.config.clone() };
        let end = connect(&ctx, &device, &socket, target.beside, &mut commands, status, resume, &mut wanted).await;
        let reason = match end {
            End::Shutdown => {
                if let Some(r) = resume.as_mut() {
                    close_source(&out, r, "traffic-police quit").await;
                }
                return;
            }
            End::Mismatch(msg) => {
                set_status(status, ConnectionStatus::Failed(msg));
                return;
            }
            End::Bye(reason, message) if reason == "replaced" => {
                if let Some(r) = resume.as_mut() {
                    r.sides.hand_over();
                    close_source(&out, r, "another traffic-police connected to the app").await;
                }
                set_status(status, ConnectionStatus::Detached(format!("another traffic-police took over ({message})")));
                return;
            }
            End::Bye(reason, message) => {
                let detail = if message.is_empty() { String::new() } else { format!(": {message}") };
                format!("the app closed the connection ({reason}{detail})")
            }
            End::NoRuntime if resume.is_none() => {
                // a socket without a runtime behind it (it just exited): look again
                if wait_or_quit(&mut commands, &mut wanted, &mut devices, POLL).await {
                    return;
                }
                continue;
            }
            End::NoRuntime => "the app exited".to_string(),
            End::Lost(reason) => reason,
        };
        // nothing was captured yet, and what there is did not say hello: look again. (Until 0.5.3
        // this counted as the app's exit, and with --follow the next try came without a pause.)
        let Some(pid) = resume.as_ref().map(|r| r.pid) else {
            set_status(status, ConnectionStatus::Waiting(format!("{reason}; trying again")));
            if wait_or_quit(&mut commands, &mut wanted, &mut devices, POLL).await {
                return;
            }
            continue;
        };
        // Is the same process still there? Then this was a connection hiccup: resume it. A device
        // that is there but could not answer says nothing about the process, and the loop asks
        // again (until 0.5.2 it counted as "the app exited", which ends a session without --follow).
        let process = package_sockets(adb, &device, &target.package, Some(pid)).await.map(|s| !s.is_empty());
        if !matches!(process, Ok(true)) && find_device(adb, target.serial.as_deref()).await.is_err() {
            // keep `resume`: when the device returns with the process alive, it continues
            if let Some(r) = resume.as_mut() {
                close_source(&out, r, "the device was disconnected").await;
            }
            continue;
        }
        if !matches!(process, Ok(false)) {
            set_status(status, ConnectionStatus::Waiting(format!("{reason}; reconnecting")));
            if wait_or_quit(&mut commands, &mut wanted, &mut devices, Duration::from_millis(300)).await {
                return;
            }
            continue;
        }
        // the process is gone
        if let Some(r) = resume.take() {
            exited = app_exited(r, &mut target, attacher, &out, status).await;
            if exited.is_none() {
                return;
            }
        }
    }
}

/// The process is gone: its source ends. With `follow` the app's next process is what to look for
/// from now on: by its name, where this one was given by its pid, and with an agent, where one
/// captured this one. `None` when the session ends with it.
async fn app_exited(
    mut r: Resume,
    target: &mut DeviceTarget,
    attacher: &mut Option<Attacher>,
    out: &Out,
    status: &watch::Sender<ConnectionStatus>,
) -> Option<Exited> {
    close_source(out, &mut r, "the app exited").await;
    if !target.follow {
        set_status(status, ConnectionStatus::Detached(ENDED.into()));
        return None;
    }
    // (a process that was only starting may have had no name of its own yet)
    let process = Some(r.process).filter(|name| !name.starts_with('<'));
    if target.pid.take().is_some() && process.is_some() {
        target.process = process.clone();
    }
    if attacher.is_none() && r.agent {
        let started = DeviceTarget { launch: None, ..target.clone() };
        *attacher = target.reattach.clone().map(|kit| Attacher::new(kit, &started));
    }
    set_status(status, ConnectionStatus::Detached(EXITED.into()));
    Some(Exited { process, ..Exited::now() })
}

/// The app exited, and nothing captures it: it has not started again, or it has as another build,
/// which opening it once more would not help. `as_what` says what that build lacks.
async fn waits_for_a_start(
    adb: &Adb,
    device: &Device,
    target: &DeviceTarget,
    e: &mut Exited,
    as_what: &str,
) -> ConnectionStatus {
    // (asking for one name is cheap, where the list of all processes is not on older devices)
    let name = e.process.as_deref().or(target.process.as_deref()).unwrap_or(&target.package);
    let pid = newest_named(adb, device, name).await.ok().flatten();
    e.back = pid.map(|pid| match e.back {
        Some((same, since)) if same == pid => (pid, since),
        _ => (pid, Instant::now()),
    });
    match e.back {
        Some((_, since)) if since.elapsed() >= OWN_SOCKET => {
            ConnectionStatus::Waiting(format!("{name} runs again {as_what}"))
        }
        _ => ConnectionStatus::Detached(EXITED.into()),
    }
}

/// The pid of the target's process, if it runs.
pub(crate) async fn find_pid(adb: &Adb, device: &Device, target: &DeviceTarget) -> Result<Option<u32>, AdbError> {
    if let Some(pid) = target.pid {
        let out = adb.shell(device.transport_id, &format!("test -d /proc/{pid} && echo up")).await?;
        return Ok(out.stdout_text().contains("up").then_some(pid));
    }
    newest_named(adb, device, target.process.as_deref().unwrap_or(&target.package)).await
}

/// The newest process with this name.
async fn newest_named(adb: &Adb, device: &Device, name: &str) -> Result<Option<u32>, AdbError> {
    let out = adb.shell(device.transport_id, &format!("pidof {}", traffic_police_adb::quote(name))).await?;
    let pids = out.stdout_text();
    Ok(pids.split_whitespace().filter_map(|p| p.parse::<u32>().ok()).max())
}

/// Waits up to `d`, or until the device list changes; true if a shutdown arrived meanwhile.
/// Pause and resume that arrive while waiting apply to the next connection's configuration.
async fn wait_or_quit(
    commands: &mut mpsc::UnboundedReceiver<BackendCommand>,
    wanted: &mut Wanted,
    devices: &mut watch::Receiver<DeviceList>,
    d: Duration,
) -> bool {
    let deadline = Instant::now() + d;
    loop {
        tokio::select! {
            cmd = commands.recv() => match cmd {
                Some(BackendCommand::Shutdown) | None => return true,
                Some(other) => wanted.note(other),
            },
            changed = devices.changed() => {
                if changed.is_err() {
                    tokio::time::sleep_until(deadline).await;
                }
                return false;
            }
            _ = tokio::time::sleep_until(deadline) => return false,
        }
    }
}

/// The end of a capture that could not say so itself (it panicked).
pub(crate) async fn end_place(
    place: &Place,
    events: &mpsc::Sender<Vec<SessionEvent>>,
    log: &Option<Arc<dyn StreamSink>>,
    reason: &str,
) {
    if let Some(r) = place.process.lock().await.as_mut() {
        let out = Out { events: events.clone(), log: log.clone(), time: place.time.clone() };
        close_source(&out, r, reason).await;
    }
}

/// Ends the process's source on the timeline (once), and those of its other sides before it.
async fn close_source(out: &Out, r: &mut Resume, reason: &str) {
    if !r.closed {
        r.closed = true;
        r.sides.end(reason).await;
        let at = r.device_now();
        if let Some(log) = &out.log {
            log.source_end(r.source, at, reason);
        }
        let end = SessionEvent::SourceDown { source: r.source, at: moved(at, r.by), reason: reason.to_string() };
        let _ = out.events.send(vec![end]).await;
    }
}

/// The online device to use, asking adb now (the tracker can lag a disconnect by a moment).
async fn find_device(adb: &Adb, serial: Option<&str>) -> Result<Device, String> {
    choose_device(&Some(adb.devices().await.map_err(|e| e.to_string())), serial)
}

/// The online device to use from a device list: the given serial, or the only online one.
pub(crate) fn choose_device(list: &DeviceList, serial: Option<&str>) -> Result<Device, String> {
    let devices = match list {
        None => return Err("asking adb for devices…".into()),
        Some(Err(e)) => return Err(format!("cannot reach the adb server: {e}")),
        Some(Ok(d)) => d.clone(),
    };
    match serial {
        Some(s) => match devices.into_iter().find(|d| d.serial == s) {
            Some(d) if d.is_online() => Ok(d),
            Some(d) => Err(format!("{} is {}", d.label(), d.state)),
            None => Err(format!("device {s} is not connected")),
        },
        None => {
            let online: Vec<Device> = devices.into_iter().filter(Device::is_online).collect();
            match online.len() {
                0 => Err("no device connected (plug one in, or start an emulator)".into()),
                1 => Ok(online.into_iter().next().expect("one")),
                n => Err(format!("{n} devices connected; choose one with --serial")),
            }
        }
    }
}

/// Which of the package's processes is the one to capture, of these (their pids and names): the
/// one that `process` names, else the main process, which has the package's name. An app can do
/// without that one (`android:process`), or it captures nothing: then the newest of the others.
/// But once the captured process exited, only one named as it was (`before`) will do. Others that
/// run on do not take its place: the app would be opened again, and not be captured. (Until 0.5.3
/// they did, for an app given by its package alone.)
pub(crate) fn which(
    procs: &[(u32, Option<&str>)],
    package: &str,
    process: Option<&str>,
    before: Option<&str>,
) -> Option<u32> {
    let named = |name: &str| procs.iter().find(|(_, n)| *n == Some(name)).map(|(pid, _)| *pid);
    named(process.unwrap_or(package)).or_else(|| match (process, before) {
        (Some(_), _) => None,
        (None, Some(before)) => named(before),
        (None, None) => procs.iter().map(|(pid, _)| *pid).max(),
    })
}

/// The runtime socket for the target, if its process runs with capture; after it `exited`, that of
/// its next process.
async fn find_socket(
    adb: &Adb,
    device: &Device,
    target: &DeviceTarget,
    resume: Option<&Resume>,
    exited: Option<&Exited>,
) -> Result<Option<RuntimeSocket>, AdbError> {
    let only = resume.map(|r| r.pid).or(target.pid);
    let sockets = package_sockets(adb, device, &target.package, only).await?;
    if only.is_some() || sockets.is_empty() {
        return Ok(sockets.into_iter().next());
    }
    let pids: Vec<u32> = sockets.iter().map(|s| s.pid).collect();
    // without the names (adb hiccuped) the newest process would be taken for the main one
    let names = adb.process_names(device.transport_id, &pids).await?;
    let name = |pid: u32| names.iter().find(|(p, _)| *p == pid).map(|(_, n)| n.as_str());
    let procs: Vec<(u32, Option<&str>)> = pids.iter().map(|&pid| (pid, name(pid))).collect();
    let before = exited.and_then(|e| e.process.as_deref());
    let pid = which(&procs, &target.package, target.process.as_deref(), before);
    Ok(sockets.into_iter().find(|s| Some(s.pid) == pid))
}

/// One connection: forward, handshake, stream until it ends. Always removes its forward.
#[allow(clippy::too_many_arguments)]
async fn connect(
    ctx: &Ctx,
    device: &Device,
    socket: &RuntimeSocket,
    beside: Beside,
    commands: &mut mpsc::UnboundedReceiver<BackendCommand>,
    status: &watch::Sender<ConnectionStatus>,
    resume: &mut Option<Resume>,
    wanted: &mut Wanted,
) -> End {
    let adb = &ctx.adb;
    let port = match adb.forward(device.transport_id, &format!("localabstract:{}", socket.name)).await {
        Ok(p) => p,
        Err(e) => return End::Lost(format!("adb forward failed: {e}")),
    };
    let end = stream(ctx, port, device, socket, beside, commands, status, resume, wanted).await;
    if let Err(e) = adb.kill_forward(device.transport_id, port).await {
        tracing::debug!("removing forward tcp:{port}: {e}");
    }
    end
}

#[allow(clippy::too_many_arguments)]
async fn stream(
    ctx: &Ctx,
    port: u16,
    device: &Device,
    socket: &RuntimeSocket,
    beside: Beside,
    commands: &mut mpsc::UnboundedReceiver<BackendCommand>,
    status: &watch::Sender<ConnectionStatus>,
    resume: &mut Option<Resume>,
    wanted: &mut Wanted,
) -> End {
    let Ctx { adb, ids, out, .. } = ctx;
    let tcp = match TcpStream::connect(("127.0.0.1", port)).await {
        Ok(s) => s,
        Err(e) => return End::Lost(format!("cannot reach the forwarded port: {e}")),
    };
    let _ = tcp.set_nodelay(true);
    let (mut rd, mut wr) = tcp.into_split();
    let mut decoder = Decoder::new();
    let mut buf = vec![0u8; 64 * 1024];

    // hello, within a few seconds (a forward to a vanished socket connects and then reads EOF);
    // a process that froze meanwhile answers once Android thaws it, so keep this connection
    let hello = loop {
        tokio::select! {
            r = read_hello(&mut rd, &mut decoder, &mut buf) => match r {
                Ok(Some((h, raw))) => break (h, raw),
                Ok(None) => return End::NoRuntime,
                Err(e) => return End::Lost(e),
            },
            cmd = commands.recv() => match cmd {
                Some(BackendCommand::Shutdown) | None => return End::Shutdown,
                Some(other) => wanted.note(other),
            },
            _ = tokio::time::sleep(HELLO_TIMEOUT) => {
                if !is_frozen(adb, device, socket.pid).await {
                    return End::NoRuntime;
                }
                set_status(status, ConnectionStatus::Waiting(frozen_text(&socket.package_part)));
            }
        }
    };
    let (hello, raw_hello) = hello;
    if hello.protocol != PROTOCOL_VERSION {
        let bye = HostMsg::Bye(msg::Bye {
            reason: "protocol_mismatch".into(),
            message: Some(format!("this traffic-police supports protocol {PROTOCOL_VERSION}")),
            supported: vec![PROTOCOL_VERSION],
        });
        let _ = send(&mut wr, &bye).await;
        let (older, update) = if hello.protocol > PROTOCOL_VERSION {
            ("host", "traffic-police")
        } else {
            ("library", "the capture library in the app")
        };
        return End::Mismatch(format!(
            "the capture runtime in {} speaks protocol {}; this traffic-police supports {PROTOCOL_VERSION}. The {older} is older: update {update}.",
            hello.app.process, hello.protocol
        ));
    }

    // the same process, further on. (One whose clock is behind came back from an emulator's
    // snapshot of an earlier moment, and may number what it captures now as it did before)
    let same = |r: &&Resume| r.instance == hello.instance && hello.clock.ts >= r.clock.0;
    let resumed = resume.as_ref().filter(same).map(|r| (r.source, r.last_seq));
    if resumed.is_none()
        && let Some(old) = resume.as_mut()
    {
        // same pid, different runtime instance: the old process is gone
        close_source(out, old, "the app restarted").await;
    }
    let (source, resume_after) = resumed.unwrap_or_else(|| (ids.next(), 0));
    let ack = HostMsg::HelloAck(msg::HelloAck {
        id: 1,
        protocol: PROTOCOL_VERSION,
        host: msg::HostInfo { name: "traffic-police".into(), version: env!("CARGO_PKG_VERSION").into() },
        resume_after_seq: resume_after,
        config: wanted.config.clone(),
        rules: wanted.rules.clone(),
    });
    if let Err(e) = send(&mut wr, &ack).await {
        return End::Lost(e);
    }
    let mut info = SourceInfo::from_hello(source, &hello, device.label(), Some(device.serial.clone()));
    if resumed.is_some() {
        info.started = info.clock.map_or(info.started, |(ts, _)| ts);
    }
    let by = out.time.shows(&device.serial, hello.clock.ts);
    info.move_by(by);
    if let Some(log) = &out.log {
        let device = DeviceRecord { label: device.label(), serial: Some(device.serial.clone()) };
        log.source(source, &device, &raw_hello, resumed.is_some(), by);
    }
    // a resumed process gets a reattach marker from the store (same source, new segment)
    if out.events.send(vec![SessionEvent::SourceUp(Box::new(info))]).await.is_err() {
        return End::Shutdown;
    }
    let sides = resume.take().filter(|_| resumed.is_some()).map(|r| r.sides);
    let mut sides = sides.unwrap_or_else(|| {
        let mut past = std::mem::take(&mut wanted.past);
        past.retain(|p| p.hello.app.pid == socket.pid && out.time.same_boot());
        Sides::new(beside, ctx.clone(), past)
    });
    let clock = Timeline::new(&DeviceClock::of(&hello.clock).moved(by));
    let process = Process {
        device: device.clone(),
        package: hello.app.package.clone(),
        name: hello.app.process.clone(),
        pid: socket.pid,
        info: hello.device.clone(),
        clock,
        by,
        beside: Some((source, hello.instance.clone())),
    };
    sides.begin(process, wanted.config.recording).await;
    *resume = Some(Resume {
        instance: hello.instance.clone(),
        source,
        pid: socket.pid,
        process: hello.app.process.clone(),
        agent: hello.runtime.mode == "attach",
        last_seq: resume_after,
        clock: (hello.clock.ts, Instant::now()),
        by,
        closed: false,
        earlier: false,
        sides,
    });
    let live = format!("{} · {} (pid {})", device.label(), hello.app.process, hello.app.pid);
    set_status(status, ConnectionStatus::Live(live.clone()));
    let mut frozen = false;

    let mut normalizer = Normalizer::resume_after(source, resume_after);
    normalizer.move_by(by);
    let mut next_id = 2u64;
    let mut ping = tokio::time::interval(PING_EVERY);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_frame = Instant::now();

    // frames already buffered behind the hello
    let mut batch = Vec::new();
    if let Some(end) = drain(&mut decoder, &mut normalizer, &mut batch, out.log.as_deref()) {
        return end;
    }
    loop {
        if !batch.is_empty() {
            if let Some(r) = resume.as_mut() {
                r.last_seq = normalizer.last_seq();
                for e in &batch {
                    if let SessionEvent::Clock { ts, .. } = e {
                        r.clock = (moved(*ts, -by), Instant::now());
                        out.time.has_shown(by, r.clock.0);
                    }
                }
            }
            if out.events.send(std::mem::take(&mut batch)).await.is_err() {
                return End::Shutdown;
            }
        }
        tokio::select! {
            n = rd.read(&mut buf) => match n {
                Ok(0) => return End::Lost("the app closed the connection".into()),
                Ok(n) => {
                    last_frame = Instant::now();
                    if frozen {
                        frozen = false;
                        set_status(status, ConnectionStatus::Live(live.clone()));
                    }
                    decoder.push(&buf[..n]);
                    if let Some(end) = drain(&mut decoder, &mut normalizer, &mut batch, out.log.as_deref()) {
                        if let Some(r) = resume.as_mut() {
                            r.last_seq = normalizer.last_seq();
                        }
                        let _ = out.events.send(std::mem::take(&mut batch)).await;
                        return end;
                    }
                }
                Err(e) => return End::Lost(format!("connection error: {e}")),
            },
            cmd = commands.recv() => match cmd {
                Some(BackendCommand::SetRecording(on)) => {
                    wanted.config.recording = on;
                    if let Some(r) = resume.as_ref() {
                        r.sides.record(on);
                    }
                    let m = HostMsg::SetConfig(msg::SetConfig {
                        id: next_id,
                        config: CaptureConfigPatch { recording: Some(on), ..Default::default() },
                    });
                    next_id += 1;
                    if let Err(e) = send(&mut wr, &m).await {
                        return End::Lost(e);
                    }
                }
                Some(BackendCommand::Ping) => {
                    let _ = send(&mut wr, &HostMsg::Ping(msg::Ping { id: next_id })).await;
                    next_id += 1;
                }
                Some(BackendCommand::SetRules(rules)) => {
                    wanted.rules = rules.clone();
                    let m = HostMsg::SetRules(msg::SetRules { id: next_id, rules });
                    next_id += 1;
                    if let Err(e) = send(&mut wr, &m).await {
                        return End::Lost(e);
                    }
                }
                Some(BackendCommand::Shutdown) | None => {
                    let bye = HostMsg::Bye(msg::Bye { reason: "shutdown".into(), message: None, supported: Vec::new() });
                    let _ = send(&mut wr, &bye).await;
                    return End::Shutdown;
                }
            },
            _ = ping.tick() => {
                // pongs come back within milliseconds; silence past the next ping means trouble
                let quiet = last_frame.elapsed();
                if quiet > PING_EVERY + Duration::from_secs(2) {
                    if is_frozen(adb, device, socket.pid).await {
                        // the connection survives the freeze; the app answers once thawed
                        if !frozen {
                            frozen = true;
                            set_status(status, ConnectionStatus::Waiting(frozen_while_captured()));
                        }
                        continue;
                    }
                    if frozen {
                        // thawed: it answers this ping, or stalls from here on
                        frozen = false;
                        last_frame = Instant::now();
                        set_status(status, ConnectionStatus::Live(live.clone()));
                    } else if quiet > STALL_AFTER {
                        return End::Lost("no response from the app for 15 s".into());
                    }
                }
                if let Err(e) = send(&mut wr, &HostMsg::Ping(msg::Ping { id: next_id })).await {
                    return End::Lost(e);
                }
                next_id += 1;
            }
        }
    }
}

/// A runtime's `hello`, read without taking the app from a session that is connected: the
/// runtime hands over only after `hello_ack` (PROTOCOL.md §6), and this answers with `bye`.
/// `doctor` uses it for the hook status of a running agent.
pub async fn peek_hello(adb: &Adb, device: &Device, socket: &RuntimeSocket) -> Result<Box<msg::Hello>, String> {
    let port = adb
        .forward(device.transport_id, &format!("localabstract:{}", socket.name))
        .await
        .map_err(|e| format!("adb forward failed: {e}"))?;
    let hello = async {
        let tcp = TcpStream::connect(("127.0.0.1", port)).await.map_err(|e| e.to_string())?;
        let (mut rd, mut wr) = tcp.into_split();
        let (mut decoder, mut buf) = (Decoder::new(), vec![0u8; 64 * 1024]);
        let hello = match tokio::time::timeout(HELLO_TIMEOUT, read_hello(&mut rd, &mut decoder, &mut buf)).await {
            Ok(Ok(Some((h, _)))) => h,
            Ok(Ok(None)) => return Err("the socket closed without a hello".to_string()),
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err("no hello within 3 s (the app may be frozen or busy)".to_string()),
        };
        let bye =
            HostMsg::Bye(msg::Bye { reason: "shutdown".into(), message: Some("doctor".into()), supported: Vec::new() });
        let _ = send(&mut wr, &bye).await;
        Ok(hello)
    }
    .await;
    let _ = adb.kill_forward(device.transport_id, port).await;
    hello
}

/// Decodes buffered frames into `batch`; returns how the connection ends, if it does.
fn drain(
    decoder: &mut Decoder,
    normalizer: &mut Normalizer,
    batch: &mut Vec<SessionEvent>,
    log: Option<&dyn StreamSink>,
) -> Option<End> {
    loop {
        match decoder.next_frame() {
            // pongs become Clock events in the batch (the normalizer adds them)
            Ok(Some(frame)) => {
                if let Some(log) = log {
                    log.frame(normalizer.source(), &frame);
                }
                let control = normalizer.frame(frame, batch);
                match control {
                    Ok(Some(Control::Bye(b))) => return Some(End::Bye(b.reason, b.message.unwrap_or_default())),
                    Ok(_) => {}
                    Err(e) => tracing::warn!("undecodable message from the device: {e}"),
                }
            }
            Ok(None) => return None,
            Err(e) if e.is_fatal() => return Some(End::Lost(format!("corrupt stream from the device: {e}"))),
            Err(e) => tracing::warn!("bad frame from the device: {e}"),
        }
    }
}

async fn read_hello(
    rd: &mut tokio::net::tcp::OwnedReadHalf,
    decoder: &mut Decoder,
    buf: &mut [u8],
) -> Result<Option<(Box<msg::Hello>, bytes::Bytes)>, String> {
    loop {
        match decoder.next_frame() {
            Ok(Some(traffic_police_proto::Frame::Json(json))) => {
                return match msg::parse_device(&json) {
                    Ok(msg::DeviceMsg::Hello(h)) => Ok(Some((Box::new(h), json))),
                    Ok(other) => Err(format!("expected hello, got {other:?}")),
                    Err(e) => Err(format!("undecodable hello: {e}")),
                };
            }
            Ok(Some(_)) => return Err("expected hello, got a body chunk".into()),
            Ok(None) => {}
            Err(e) => return Err(format!("bad frame: {e}")),
        }
        let n = rd.read(buf).await.map_err(|e| e.to_string())?;
        if n == 0 {
            return Ok(None);
        }
        decoder.push(&buf[..n]);
    }
}

async fn send(wr: &mut OwnedWriteHalf, m: &HostMsg) -> Result<(), String> {
    let mut out = BytesMut::new();
    msg::encode_msg(m, &mut out).map_err(|e| e.to_string())?;
    wr.write_all(&out).await.map_err(|e| format!("write failed: {e}"))
}
