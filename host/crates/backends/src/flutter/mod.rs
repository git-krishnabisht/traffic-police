//! The Flutter backend (ARCHITECTURE.md §5.16): the dart:io HTTP traffic of a Flutter app's
//! debug or profile build, read from its Dart VM service, the way DevTools' Network page reads
//! it. No library and no agent: the app says where its VM service is, in its log or when asked;
//! traffic-police connects to it, turns HTTP logging on in every isolate, polls the profile and
//! fetches the bodies of the requests that ended ([`reader`]). What it reads becomes the device
//! protocol's messages ([`profile`]), so the store, the session log and `tail` take them as they
//! take the capture runtime's.
//!
//! Flutter mode ([`run_flutter`]) reads nothing else, besides the app's web pages. Where the
//! library or an agent captures the app, the same reader reads its Dart side beside that
//! ([`crate::beside`]).

mod find;
mod profile;
mod reader;
mod vm;

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use traffic_police_adb::{Adb, Device, DeviceList};
use traffic_police_core::SessionEvent;
use traffic_police_core::backend::{BackendCommand, ConnectionStatus};
use traffic_police_core::model::SourceId;
use traffic_police_core::session::{Past, StreamSink};
use traffic_police_core::store::SourceIds;
use traffic_police_proto::msg;

use crate::attach::{Problem, start_app};
use crate::beside::{Commands, Ctx, Heard, Reads, WebSide, say_why, take_past, unless_told};
use crate::clock::{DeviceClock, SessionTime, Timeline};
use crate::device::{DeviceTarget, ENDED, EXITED, Exited, Launch, choose_device, find_pid, set_status};
use crate::made::{Out, Process};
use find::{Finder, Why};
use reader::End;

pub use find::{Service, Trouble, check, vm_service_uri};
pub(crate) use reader::Reader;
pub use vm::ws_target;

/// What a source is called that was read this way.
pub(crate) const MODE: &str = "flutter";

/// How often to look for the app, and for its VM service's address.
const LOOK: Duration = Duration::from_secs(1);
/// After a connection that ended: the same process again (a hiccup, or DDS took over), or its end.
const RECONNECT: Duration = Duration::from_millis(300);
/// How long the Dart side of an app may take to be found before it is said why it is not.
const PATIENCE: Duration = Duration::from_secs(10);
/// The longest wait between two looks for it.
const LONGEST: Duration = Duration::from_secs(30);

/// The device's facts for `hello`, and its clocks.
async fn device_facts(adb: &Adb, device: &Device) -> Result<(msg::DeviceInfo, DeviceClock), String> {
    let cmd = "getprop ro.build.version.sdk; getprop ro.build.version.release; getprop ro.product.manufacturer; \
               getprop ro.product.model; getprop ro.product.cpu.abi";
    let (out, clock) = tokio::join!(adb.shell(device.transport_id, cmd), DeviceClock::read(adb, device, None));
    let text = out.map_err(|e| e.to_string())?.stdout_text();
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    let get = |i: usize| lines.get(i).filter(|s| !s.is_empty()).map(|s| s.to_string());
    let info = msg::DeviceInfo {
        api: get(0).and_then(|s| s.parse().ok()).unwrap_or(0),
        release: get(1),
        manufacturer: get(2),
        model: get(3),
        abi: get(4),
        abis: Vec::new(),
    };
    Ok((info, clock?))
}

/// What a look for the app, and the connection when it was found, came to.
enum Next {
    /// Look again after a while, and say this until then.
    Wait(String, Duration),
    /// The app exited: look for its next start after a while.
    Exited(Duration),
    /// The UI said to stop, or went.
    Quit,
    /// The end: what it is to the source, and to the user.
    Stop(&'static str, ConnectionStatus),
}

struct Run {
    ctx: Ctx,
    target: DeviceTarget,
    finder: Finder,
    status: watch::Sender<ConnectionStatus>,
    devices: watch::Receiver<DeviceList>,
    recording: bool,
    launch: Option<Launch>,
    /// The process that is read, once it answered.
    reader: Option<Reader>,
    /// The app exited, and its next start is waited for.
    exited: Option<Exited>,
    /// What an earlier traffic-police read of its last process, which may still run.
    past: Vec<Past>,
}

#[allow(clippy::too_many_arguments)]
pub async fn run_flutter(
    adb: Adb,
    target: DeviceTarget,
    ids: SourceIds,
    events: mpsc::Sender<Vec<SessionEvent>>,
    commands: mpsc::UnboundedReceiver<BackendCommand>,
    status: watch::Sender<ConnectionStatus>,
    log: Option<Arc<dyn StreamSink>>,
    time: SessionTime,
    past: Vec<Past>,
) {
    let mut commands = Commands::new(commands);
    let mut run = Run {
        devices: adb.watch_devices(),
        recording: target.capture.recording,
        launch: target.launch.clone(),
        finder: Finder::new(&adb, target.process.as_ref().unwrap_or(&target.package)),
        ctx: Ctx { adb, ids, out: Out { events, log, time }, capture: target.capture.clone() },
        target,
        status,
        reader: None,
        exited: (!past.is_empty()).then(Exited::now),
        past,
    };
    let (why, said) = loop {
        let (said, d) = match run.look(&mut commands).await {
            Next::Wait(what, d) => (ConnectionStatus::Waiting(what), d),
            Next::Exited(d) => (ConnectionStatus::Detached(EXITED.into()), d),
            Next::Quit => break ("traffic-police quit", None),
            Next::Stop(why, status) => break (why, Some(status)),
        };
        set_status(&run.status, said);
        let waited = unless_told(&mut commands, &mut run.recording, tokio::time::sleep(d)).await;
        if waited.is_none() || run.ctx.out.events.is_closed() {
            break ("traffic-police quit", None);
        }
    };
    if let Some(mut r) = run.reader.take() {
        r.end(why).await;
    }
    if let Some(status) = said {
        set_status(&run.status, status);
    }
}

impl Run {
    /// Looks for the app once, and reads it while it is there.
    async fn look(&mut self, commands: &mut Commands) -> Next {
        // a pause that came before the app did applies to its first connection
        while let Ok(cmd) = commands.try_recv() {
            match cmd {
                BackendCommand::Shutdown => return Next::Quit,
                BackendCommand::SetRecording(on) => self.recording = on,
                _ => {}
            }
        }
        let snapshot = self.devices.borrow_and_update().clone();
        let device = match choose_device(&snapshot, self.target.serial.as_deref()) {
            Ok(d) => d,
            Err(m) => return Next::Wait(m, LOOK),
        };
        if let Some(l) = self.launch.take() {
            let starting = format!("starting {}…", self.target.package);
            set_status(&self.status, ConnectionStatus::Waiting(starting));
            match start_app(&self.ctx.adb, &device, &self.target.package, false, None, &l.extras).await {
                Ok(()) => {}
                Err(Problem::Fatal(m)) => return Next::Stop("traffic-police stopped", ConnectionStatus::Failed(m)),
                Err(Problem::Passing(m)) => {
                    self.launch = Some(l);
                    return Next::Wait(m, LOOK);
                }
            }
        }
        let found = match find_pid(&self.ctx.adb, &device, &self.target).await {
            Ok(pid) => pid,
            // adb had a hiccup, which says nothing about the app (until 0.5.2: "the app exited")
            Err(e) => return Next::Wait(format!("{}: {e}", device.label()), LOOK),
        };
        if let Some(mut r) = self.reader.take_if(|r| Some(r.process.pid) != found) {
            r.end("the app exited").await;
            if found.is_none() {
                if !self.target.follow {
                    return Next::Stop("the app exited", ConnectionStatus::Detached(ENDED.into()));
                }
                self.exited = Some(Exited::now());
                // the pid was that process's: the next one is found by its name
                self.target.pid = None;
            }
        }
        let name = self.finder.name.clone();
        let Some(pid) = found else {
            return match &self.exited {
                Some(e) => Next::Exited(e.poll()),
                None => Next::Wait(
                    format!(
                        "waiting for {name} on {} (start the app: a debug or profile build of a Flutter app)",
                        device.label()
                    ),
                    LOOK,
                ),
            };
        };
        let mut vm = match self.finder.connect(&device, pid).await {
            Ok((vm, _)) => vm,
            Err(trouble) => return Next::Wait(trouble.to_string(), LOOK),
        };
        let end = match self.reader(&device, name, pid).await {
            Ok(r) => r.read(&mut vm, commands).await,
            Err(why) => End::Lost(why),
        };
        vm.close().await;
        if let Some(r) = &self.reader {
            self.recording = r.recording;
        }
        match end {
            End::Quit => Next::Quit,
            End::Fatal(m) => Next::Stop("traffic-police stopped", ConnectionStatus::Failed(m)),
            End::Lost(why) => {
                tracing::info!("the VM service connection ended: {why}");
                Next::Wait(format!("{why}; reconnecting"), RECONNECT)
            }
        }
    }

    /// The process's reader, for as long as it runs.
    async fn reader(&mut self, device: &Device, name: String, pid: u32) -> Result<&mut Reader, String> {
        if self.reader.is_none() {
            let facts = device_facts(&self.ctx.adb, device).await;
            let (info, clock) = facts.map_err(|e| format!("cannot read the device's clock: {e}"))?;
            // (the times that are made here are on the session's line as they are)
            let by = self.ctx.out.time.shows(&device.serial, clock.ts());
            // the process that was captured last still runs: what is there of it goes on
            let mut past = std::mem::take(&mut self.past);
            past.retain(|p| p.hello.app.pid == pid && self.ctx.out.time.same_boot());
            let web = take_past(&mut past, crate::webview::MODE);
            let past = take_past(&mut past, MODE);
            let clock = Timeline::new(&clock.moved(by));
            let package = self.target.package.clone();
            let process = Process { device: device.clone(), package, name, pid, info, clock, by, beside: None };
            let mut r = Reader::new(&self.ctx, process, self.recording, past);
            r.status = Some(self.status.clone());
            r.web = self.target.beside.webview.then(|| WebSide::new(self.ctx.clone(), web));
            self.reader = Some(r);
        }
        let r = self.reader.as_mut().expect("just made");
        r.process.device = device.clone();
        r.recording = self.recording;
        Ok(r)
    }
}

/// Beside what captures the app's Java and Kotlin code: its Dart side, if it has one.
impl Reads for Reader {
    async fn run(&mut self, mut heard: watch::Receiver<Heard>, mut commands: Commands) {
        let p = self.process.clone();
        let mut finder = Finder::new(&self.adb, &p.name);
        // a process without a word of it in its log is asked where its VM service is, as a
        // debugger would ask: only one of an app that has Flutter in it
        let packages = [p.package.as_str()];
        let look = self.adb.flutter_packages(p.device.transport_id, &packages);
        let Some(flutter) = unless_told(&mut commands, &mut self.recording, look).await else { return };
        let flutter = flutter.is_ok_and(|found| !found.is_empty());
        let (began, mut said, mut wait) = (Instant::now(), false, LOOK);
        loop {
            let mut trouble = None;
            if flutter || heard.borrow_and_update().vm_service.is_some() {
                let connect = finder.connect(&p.device, p.pid);
                match unless_told(&mut commands, &mut self.recording, connect).await {
                    None => return,
                    Some(Ok((mut vm, _))) => {
                        let end = self.read(&mut vm, &mut commands).await;
                        vm.close().await;
                        match end {
                            End::Quit => return,
                            End::Fatal(why) => return self.cannot(&why).await,
                            End::Lost(why) => tracing::info!("the VM service connection ended: {why}"),
                        }
                        (wait, said) = (LOOK, true);
                    }
                    Some(Err(t)) => trouble = Some(t),
                }
            }
            if let Some(t) = &trouble
                && !said
                && t.why != Why::NotOpen
                && began.elapsed() >= PATIENCE
            {
                said = true;
                self.cannot(&t.to_string()).await;
            }
            // its log says when it has a VM service, and so there is nothing to ask for before
            let ask = flutter && trouble.is_none_or(|t| t.why == Why::Passing || (!said && t.why != Why::NotOpen));
            let next = async {
                tokio::select! {
                    Ok(()) = heard.changed() => {}
                    _ = tokio::time::sleep(wait), if ask => {}
                    // (nothing to wait for but the end)
                    else => std::future::pending().await,
                }
            };
            if unless_told(&mut commands, &mut self.recording, next).await.is_none() {
                return;
            }
            wait = (wait * 2).min(LONGEST);
        }
    }

    async fn close(&mut self, reason: &str) {
        self.end(reason).await;
    }

    fn go_on(&mut self, process: Process, recording: bool) {
        self.process = process;
        self.recording = recording;
    }

    fn source(&self) -> SourceId {
        self.made.beside().0
    }
}

impl Reader {
    /// The app has Flutter in it, and its Dart side cannot be read: why.
    async fn cannot(&self, why: &str) {
        let message = format!("The app's Flutter requests (dart:io) are not read. {why}.");
        say_why(&self.out, &self.process, "flutter_not_read", message).await;
    }
}
