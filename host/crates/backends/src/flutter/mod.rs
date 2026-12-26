//! The Flutter backend (ARCHITECTURE.md §5.16): the dart:io HTTP traffic of a Flutter app's
//! debug or profile build, read from its Dart VM service, the way DevTools' Network page reads
//! it. No library and no agent: the app says where its VM service is, in its log or when asked;
//! traffic-police connects to it, turns HTTP logging on in every isolate, polls the profile and
//! fetches the bodies of the requests that ended ([`reader`]). What it reads becomes the device
//! protocol's messages ([`profile`]), so the store, the session log and `tail` take them as they
//! take the capture runtime's.

mod find;
mod profile;
mod reader;
mod vm;
pub mod ws;

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use traffic_police_adb::{Adb, Device, DeviceList};
use traffic_police_core::SessionEvent;
use traffic_police_core::backend::{BackendCommand, ConnectionStatus};
use traffic_police_core::model::SourceId;
use traffic_police_core::normalize::Normalizer;
use traffic_police_core::session::StreamSink;
use traffic_police_core::store::SourceIds;
use traffic_police_proto::frame::Frame;

use crate::attach::{Problem, start_app};
use crate::clock::DeviceClock;
use crate::device::{DeviceTarget, Launch, choose_device, set_status};
use find::{Finder, find_pid};
use profile::{Full, Translator};
use reader::{End, Ended};

pub use find::{Service, Trouble, check, vm_service_uri};
pub use vm::ws_target;

type Commands = mpsc::UnboundedReceiver<BackendCommand>;

/// How often to look for the app, and for its VM service's address.
const LOOK: Duration = Duration::from_secs(1);
/// After a connection that ended: the same process again (a hiccup, or DDS took over), or its end.
const RECONNECT: Duration = Duration::from_millis(300);
/// The device's facts for `hello`, and its clocks.
struct DeviceFacts {
    api: u32,
    release: Option<String>,
    manufacturer: Option<String>,
    model: Option<String>,
    abi: Option<String>,
    clock: DeviceClock,
}

async fn device_facts(adb: &Adb, device: &Device) -> Result<DeviceFacts, String> {
    let cmd = "getprop ro.build.version.sdk; getprop ro.build.version.release; getprop ro.product.manufacturer; \
               getprop ro.product.model; getprop ro.product.cpu.abi";
    let (out, clock) = tokio::join!(adb.shell(device.transport_id, cmd), DeviceClock::read(adb, device, None));
    let text = out.map_err(|e| e.to_string())?.stdout_text();
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    let get = |i: usize| lines.get(i).filter(|s| !s.is_empty()).map(|s| s.to_string());
    Ok(DeviceFacts {
        api: get(0).and_then(|s| s.parse().ok()).unwrap_or(0),
        release: get(1),
        manufacturer: get(2),
        model: get(3),
        abi: get(4),
        clock: clock?,
    })
}

/// What carries over a reconnection to the same process: its source and what was sent.
struct Session {
    source: SourceId,
    pid: u32,
    translator: Translator,
    normalizer: Normalizer,
    /// Per isolate, the profile's `timestamp` of the last read (the next `updatedSince`).
    cursors: HashMap<String, i64>,
    /// Per isolate, the requests that ended and whose bodies have not come yet. The profile does
    /// not list them again, so they outlast the connection.
    ended: HashMap<String, VecDeque<Ended>>,
    /// Isolates whose HTTP logging was off when traffic-police came: off again when it leaves.
    found_off: Vec<String>,
}

struct Out {
    events: mpsc::Sender<Vec<SessionEvent>>,
    log: Option<Arc<dyn StreamSink>>,
}

impl Out {
    async fn frames(&self, session: &mut Session, frames: Vec<Frame>) -> bool {
        if frames.is_empty() {
            return true;
        }
        let mut batch = Vec::new();
        for f in frames {
            if let Some(log) = &self.log {
                log.frame(session.source, &f);
            }
            if let Err(e) = session.normalizer.frame(f, &mut batch) {
                tracing::warn!("a translated message did not decode: {e}");
            }
        }
        self.events.send(batch).await.is_ok()
    }

    /// The source's end on the timeline. A request that ended and whose bodies had not come did
    /// end: it is not left open.
    async fn close(&self, mut s: Session, reason: &str) {
        let mut frames = Vec::new();
        for e in std::mem::take(&mut s.ended).into_values().flatten() {
            s.translator.finish(&Full::without_bodies(&e.entry), &mut frames);
        }
        self.frames(&mut s, frames).await;
        let at = s.translator.clock.now();
        if let Some(log) = &self.log {
            log.source_end(s.source, at, reason);
        }
        let end = SessionEvent::SourceDown { source: s.source, at, reason: reason.to_string() };
        let _ = self.events.send(vec![end]).await;
    }
}

/// What a look for the app, and the connection when it was found, came to.
enum Next {
    /// Look again after a while, and say this until then.
    Wait(String, Duration),
    /// The UI said to stop, or went.
    Quit,
    /// The end: what it is to the source, and to the user.
    Stop(&'static str, ConnectionStatus),
}

struct Run {
    adb: Adb,
    target: DeviceTarget,
    finder: Finder,
    ids: SourceIds,
    out: Out,
    status: watch::Sender<ConnectionStatus>,
    devices: watch::Receiver<DeviceList>,
    recording: bool,
    launch: Option<Launch>,
    session: Option<Session>,
    /// The process that exited (with `--follow`): the next one is another.
    left: Option<u32>,
}

#[allow(clippy::too_many_arguments)]
pub async fn run_flutter(
    adb: Adb,
    target: DeviceTarget,
    ids: SourceIds,
    events: mpsc::Sender<Vec<SessionEvent>>,
    mut commands: mpsc::UnboundedReceiver<BackendCommand>,
    status: watch::Sender<ConnectionStatus>,
    log: Option<Arc<dyn StreamSink>>,
) {
    let mut run = Run {
        devices: adb.watch_devices(),
        recording: target.capture.recording,
        launch: target.launch.clone(),
        finder: Finder::new(&adb, &target),
        adb,
        target,
        ids,
        out: Out { events, log },
        status,
        session: None,
        left: None,
    };
    let (why, said) = loop {
        match run.look(&mut commands).await {
            Next::Wait(what, d) => {
                set_status(&run.status, ConnectionStatus::Waiting(what));
                if pause(&mut commands, &mut run.recording, d).await || run.out.events.is_closed() {
                    break ("traffic-police quit", None);
                }
            }
            Next::Quit => break ("traffic-police quit", None),
            Next::Stop(why, status) => break (why, Some(status)),
        }
    };
    if let Some(s) = run.session.take() {
        run.out.close(s, why).await;
    }
    if let Some(status) = said {
        set_status(&run.status, status);
    }
}

/// Waits `d` for a command; true when it was to shut down.
async fn pause(commands: &mut Commands, recording: &mut bool, d: Duration) -> bool {
    let until = Instant::now() + d;
    loop {
        match tokio::time::timeout_at(until, commands.recv()).await {
            Err(_) => return false,
            Ok(Some(BackendCommand::Shutdown)) | Ok(None) => return true,
            Ok(Some(BackendCommand::SetRecording(on))) => *recording = on,
            Ok(Some(_)) => {}
        }
    }
}

impl Run {
    /// The process to read.
    fn name(&self) -> &str {
        &self.finder.name
    }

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
            match start_app(&self.adb, &device, &self.target.package, false, None, &l.extras).await {
                Ok(()) => {}
                Err(Problem::Fatal(m)) => return Next::Stop("traffic-police stopped", ConnectionStatus::Failed(m)),
                Err(Problem::Passing(m)) => {
                    self.launch = Some(l);
                    return Next::Wait(m, LOOK);
                }
            }
        }
        let found = match find_pid(&self.adb, &device, &self.target, self.left).await {
            Ok(pid) => pid,
            // adb had a hiccup, which says nothing about the app (until 0.5.2: "the app exited")
            Err(e) => return Next::Wait(format!("{}: {e}", device.label()), LOOK),
        };
        if let Some(s) = self.session.take_if(|s| Some(s.pid) != found) {
            let pid = s.pid;
            self.out.close(s, "the app exited").await;
            if found.is_none() {
                if !self.target.follow {
                    let status = ConnectionStatus::Detached("the app exited · data kept".into());
                    return Next::Stop("the app exited", status);
                }
                self.left = Some(pid);
            }
        }
        let name = self.name().to_string();
        let Some(pid) = found else {
            let what = if self.left.is_some() {
                format!("{name} exited; waiting for it to start again (--follow)")
            } else {
                format!(
                    "waiting for {name} on {} (start the app: a debug or profile build of a Flutter app)",
                    device.label()
                )
            };
            return Next::Wait(what, LOOK);
        };
        let mut vm = match self.finder.connect(&device, pid).await {
            Ok((vm, _)) => vm,
            Err(trouble) => return Next::Wait(trouble.to_string(), LOOK),
        };
        let end = self.read(&mut vm, &device, pid, commands).await;
        vm.close().await;
        match end {
            End::Quit => Next::Quit,
            End::Fatal(m) => Next::Stop("traffic-police stopped", ConnectionStatus::Failed(m)),
            End::Lost(why) => {
                tracing::info!("the VM service connection ended: {why}");
                Next::Wait(format!("{why}; reconnecting"), RECONNECT)
            }
        }
    }
}
