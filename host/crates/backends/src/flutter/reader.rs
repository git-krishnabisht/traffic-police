//! One connection to an app's VM service: HTTP logging turned on in every isolate, each one's
//! profile read every second, and the bodies of the requests that ended fetched.
//!
//! No call waits for its answer here: it is sent, and its reply is acted on when it comes. An
//! isolate that is busy or paused in a debugger answers late, and the other isolates, the UI's
//! commands and quitting do not wait for it. (Until 0.5.2 one call was made at a time: a paused
//! isolate held everything up for 5 s a round, and one that took more than 2 s to answer when
//! traffic-police came, as a debug build does while it starts, was never read.)

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::time::Instant;
use traffic_police_adb::Device;
use traffic_police_core::SessionEvent;
use traffic_police_core::backend::{BackendCommand, ConnectionStatus};
use traffic_police_core::model::SourceInfo;
use traffic_police_core::normalize::Normalizer;
use traffic_police_core::session::DeviceRecord;
use traffic_police_proto::frame::Frame;
use traffic_police_proto::msg::{self, DeviceMsg};

use super::profile::{self, Full, Translator};
use super::vm::{Message, Reply, RpcError, Vm};
use super::{Commands, Run, Session, Trouble, device_facts};
use crate::clock::{DeviceClock, Timeline};
use crate::device::{frozen_text, is_frozen, set_status};

/// How often each isolate's profile is read (DevTools reads it every 2 s).
const POLL: Duration = Duration::from_secs(1);
const CALL: Duration = Duration::from_secs(5);
/// After this long without a word, Android may have frozen the process.
const QUIET: Duration = Duration::from_secs(3);
/// The dart:io profiling protocol whose times are wall-clock µs (Dart 3.4, Flutter 3.22).
const MIN_DART_IO: u64 = 4;

pub(super) const VERSION: &str = "ext.dart.io.getVersion";
const LOGGING: &str = "ext.dart.io.httpEnableTimelineLogging";
const PROFILE: &str = "ext.dart.io.getHttpProfile";
const BODIES: &str = "ext.dart.io.getHttpProfileRequest";

/// What `ext.dart.io.getVersion` answered, when it is too old to be read.
pub(super) fn too_old(version: &Value) -> Option<Trouble> {
    let major = version["major"].as_u64().unwrap_or(0);
    (major < MIN_DART_IO).then(|| Trouble {
        what: format!("this app's dart:io profiling is version {major}; traffic-police reads {MIN_DART_IO} and newer"),
        fix: "build it with Flutter 3.22 (Dart 3.4) or newer, or use library or attach mode for its OkHttp and java.net.URL requests",
    })
}

/// Why a connection to the VM service ended.
pub(super) enum End {
    /// The UI said so, or went.
    Quit,
    /// The connection closed or failed; the process may still run.
    Lost(String),
    /// The app cannot be captured this way.
    Fatal(String),
}

/// A request that ended, by its profile entry: its bodies are to be fetched.
pub(super) struct Ended {
    pub entry: Value,
    /// Connections that ended while its bodies were on their way.
    cut: u8,
}

struct Isolate {
    name: String,
    number: i64,
    /// Its logging was set: its profile is read.
    ready: bool,
    /// Its profile was asked for and has not come.
    polling: bool,
    /// The request whose bodies were asked for. One at a time: the app holds a body once more,
    /// as JSON, while it answers.
    fetching: Option<Ended>,
}

/// What a call asked, about which isolate.
enum Asked {
    Version(String),
    /// Whether its logging was on before.
    Logging(String),
    Profile(String),
    Bodies(String),
}

struct Connection<'a> {
    vm: &'a mut Vm,
    device: &'a Device,
    pid: u32,
    /// The app's Dart version.
    dart: Option<String>,
    isolates: HashMap<String, Isolate>,
    /// The calls whose replies matter, by number.
    asked: HashMap<u64, Asked>,
    frames: Vec<Frame>,
    opened: Instant,
    /// When something last came.
    heard: Instant,
    /// When the process was last checked for being frozen, and whether it was.
    checked: Instant,
    frozen: bool,
}

impl Connection<'_> {
    async fn ask(&mut self, method: &str, params: Value, what: Asked) -> Result<(), RpcError> {
        let n = self.vm.send(method, params).await?;
        self.asked.insert(n, what);
        Ok(())
    }

    /// An isolate that is new: what its dart:io speaks comes first.
    async fn begin(&mut self, isolate: &Value) -> Result<(), RpcError> {
        let Some(id) = isolate["id"].as_str() else { return Ok(()) };
        if self.isolates.contains_key(id) {
            return Ok(());
        }
        let new = Isolate {
            name: isolate["name"].as_str().unwrap_or("isolate").to_string(),
            number: isolate["number"].as_str().and_then(|n| n.parse().ok()).unwrap_or(0),
            ready: false,
            polling: false,
            fetching: None,
        };
        self.isolates.insert(id.to_string(), new);
        self.ask(VERSION, json!({ "isolateId": id }), Asked::Version(id.to_string())).await
    }

    fn ready(&self) -> Vec<String> {
        self.isolates.iter().filter(|(_, i)| i.ready).map(|(id, _)| id.clone()).collect()
    }
}

impl Run {
    /// Reads the app until the connection ends.
    pub(super) async fn read(&mut self, vm: &mut Vm, device: &Device, pid: u32, commands: &mut Commands) -> End {
        let now = Instant::now();
        let mut c = Connection {
            vm,
            device,
            pid,
            dart: None,
            isolates: HashMap::new(),
            asked: HashMap::new(),
            frames: Vec::new(),
            opened: now,
            heard: now,
            checked: now,
            frozen: false,
        };
        let end = self.serve(&mut c, commands).await.unwrap_or_else(|e| End::Lost(e.to_string()));
        // bodies that were on their way: once more over the next connection. Twice in a row they
        // may be why it ended (more than one message holds): the request ends without them
        if let Some(s) = &mut self.session {
            for (id, isolate) in std::mem::take(&mut c.isolates) {
                let Some(mut e) = isolate.fetching else { continue };
                e.cut += 1;
                if e.cut < 2 {
                    s.ended.entry(id).or_default().push_front(e);
                } else {
                    s.translator.finish(&Full::without_bodies(&e.entry), &mut c.frames);
                }
            }
        }
        self.flush(&mut c).await;
        end
    }

    async fn serve(&mut self, c: &mut Connection<'_>, commands: &mut Commands) -> Result<End, RpcError> {
        let info = c.vm.call("getVM", json!({}), CALL).await?;
        c.dart = info["version"].as_str().and_then(|v| v.split_whitespace().next()).map(str::to_string);
        for stream in ["Isolate", "Extension"] {
            c.vm.send("streamListen", json!({ "streamId": stream })).await?;
        }
        for isolate in info["isolates"].as_array().map(Vec::as_slice).unwrap_or_default() {
            c.begin(isolate).await?;
        }
        let mut tick = tokio::time::interval(POLL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                m = c.vm.recv() => {
                    let m = m?;
                    c.heard = Instant::now();
                    if std::mem::take(&mut c.frozen) {
                        self.live(c);
                    }
                    let end = match m {
                        Message::Event(e) => self.event(c, &e).await?,
                        Message::Reply(n, reply) => self.reply(c, n, &reply).await?,
                    };
                    if let Some(end) = end {
                        return Ok(end);
                    }
                }
                _ = tick.tick() => self.tick(c).await?,
                cmd = commands.recv() => match cmd {
                    None | Some(BackendCommand::Shutdown) => {
                        self.restore(c).await;
                        return Ok(End::Quit);
                    }
                    Some(BackendCommand::SetRecording(on)) => {
                        self.recording = on;
                        for id in c.ready() {
                            c.vm.send(LOGGING, json!({ "isolateId": id, "enabled": on })).await?;
                        }
                    }
                    Some(_) => {}
                },
            }
            if !self.flush(c).await {
                self.restore(c).await;
                return Ok(End::Quit);
            }
        }
    }

    /// Every second: each isolate's profile, unless the last one has not come yet.
    async fn tick(&mut self, c: &mut Connection<'_>) -> Result<(), RpcError> {
        for id in c.ready() {
            self.poll(c, &id).await?;
        }
        if c.asked.is_empty() || c.heard.elapsed() < QUIET || c.checked.elapsed() < QUIET {
            return Ok(());
        }
        c.checked = Instant::now();
        if is_frozen(&self.adb, c.device, c.pid).await {
            c.frozen = true;
            set_status(&self.status, ConnectionStatus::Waiting(frozen_text(self.name(), c.pid)));
        } else if self.session.is_none() {
            let (name, waited) = (self.name(), c.opened.elapsed().as_secs());
            let what = format!(
                "connected to {name}'s Dart VM service, but its isolates have not answered for {waited} s: they are busy, or paused in a debugger"
            );
            set_status(&self.status, ConnectionStatus::Waiting(what));
        }
        Ok(())
    }

    async fn poll(&mut self, c: &mut Connection<'_>, id: &str) -> Result<(), RpcError> {
        let Some(isolate) = c.isolates.get_mut(id).filter(|i| !i.polling) else { return Ok(()) };
        isolate.polling = true;
        let mut params = json!({ "isolateId": id });
        if let Some(t) = self.session.as_ref().and_then(|s| s.cursors.get(id)) {
            params["updatedSince"] = json!(t);
        }
        c.ask(PROFILE, params, Asked::Profile(id.to_string())).await
    }

    /// Asks for the bodies of the isolate's next request that ended.
    async fn fetch(&mut self, c: &mut Connection<'_>, id: &str) -> Result<(), RpcError> {
        let Some(isolate) = c.isolates.get_mut(id).filter(|i| i.fetching.is_none()) else { return Ok(()) };
        let queue = self.session.as_mut().and_then(|s| s.ended.get_mut(id));
        let Some(next) = queue.and_then(std::collections::VecDeque::pop_front) else { return Ok(()) };
        let params = json!({ "isolateId": id, "id": next.entry["id"] });
        isolate.fetching = Some(next);
        c.ask(BODIES, params, Asked::Bodies(id.to_string())).await
    }

    async fn reply(&mut self, c: &mut Connection<'_>, n: u64, reply: &Reply) -> Result<Option<End>, RpcError> {
        // replies that say nothing of interest (logging set, a stream listened to) are not awaited
        let Some(asked) = c.asked.remove(&n) else { return Ok(None) };
        match asked {
            Asked::Version(id) => {
                let Ok(version) = reply.json() else {
                    // no dart:io in it yet: `ServiceExtensionAdded` tells when it has
                    c.isolates.remove(&id);
                    return Ok(None);
                };
                // an app has one Dart, so another isolate would not be newer
                if let Some(trouble) = too_old(&version) {
                    return Ok(Some(End::Fatal(trouble.to_string())));
                }
                if self.session.is_none()
                    && let Err(end) = self.start(c).await
                {
                    return Ok(Some(end));
                }
                self.live(c);
                c.ask(LOGGING, json!({ "isolateId": id }), Asked::Logging(id)).await?;
            }
            Asked::Logging(id) => {
                let Ok(state) = reply.json() else {
                    c.isolates.remove(&id);
                    return Ok(None);
                };
                let (Some(isolate), Some(s)) = (c.isolates.get_mut(&id), &mut self.session) else { return Ok(None) };
                // a reconnection finds it on (it was turned on): what was off stays known
                if state["enabled"] == false && !s.found_off.contains(&id) {
                    s.found_off.push(id.clone());
                }
                isolate.ready = true;
                s.translator.isolate(&id, &isolate.name, isolate.number);
                c.vm.send(LOGGING, json!({ "isolateId": id, "enabled": self.recording })).await?;
                self.poll(c, &id).await?;
                self.fetch(c, &id).await?;
            }
            Asked::Profile(id) => {
                let (Some(isolate), Some(s)) = (c.isolates.get_mut(&id), &mut self.session) else { return Ok(None) };
                isolate.polling = false;
                // an error: its turn comes again, unless it exits
                let Ok(mut profile) = reply.json() else { return Ok(None) };
                if profile["type"] == "Sentinel" {
                    self.gone(c, &id);
                    return Ok(None);
                }
                if let Some(t) = profile["timestamp"].as_i64() {
                    // earlier than the last read: the clock was set back, and what changed since
                    // then was not listed for being older. The next read lists everything
                    if s.cursors.insert(id.clone(), t).is_some_and(|last| t < last) {
                        s.cursors.remove(&id);
                    }
                    if !s.translator.clock.agrees(i128::from(t) * 1000)
                        && let Ok(now) = DeviceClock::read(&self.adb, c.device, None).await
                        && s.translator.clock.reset(&now)
                    {
                        tracing::info!("the device's clock was set");
                    }
                }
                if let Value::Array(entries) = profile["requests"].take() {
                    for entry in entries {
                        if s.translator.update(&entry, &mut c.frames) {
                            s.ended.entry(id.clone()).or_default().push_back(Ended { entry, cut: 0 });
                        }
                    }
                }
                self.fetch(c, &id).await?;
            }
            Asked::Bodies(id) => {
                let fetched = c.isolates.get_mut(&id).and_then(|i| i.fetching.take());
                let (Some(e), Some(s)) = (fetched, &mut self.session) else { return Ok(None) };
                let caps = s.translator.body_caps();
                // read straight into bytes; the request ends without them when they are gone
                // (another tool cleared the profile)
                let full = reply.read(|text| profile::read_full(text, caps)).ok().flatten();
                s.translator.finish(&full.unwrap_or_else(|| Full::without_bodies(&e.entry)), &mut c.frames);
                self.fetch(c, &id).await?;
            }
        }
        Ok(None)
    }

    /// One `streamNotify`: a new isolate gets profiling, one that exits is dropped, DDS taking
    /// over ends this connection (the next one goes through DDS), and logging turned off
    /// elsewhere is said.
    async fn event(&mut self, c: &mut Connection<'_>, e: &Value) -> Result<Option<End>, RpcError> {
        let e = &e["params"]["event"];
        match e["kind"].as_str().unwrap_or_default() {
            "IsolateRunnable" => c.begin(&e["isolate"]).await?,
            "ServiceExtensionAdded" if e["extensionRPC"] == LOGGING => c.begin(&e["isolate"]).await?,
            "IsolateExit" => self.gone(c, e["isolate"]["id"].as_str().unwrap_or_default()),
            "DartDevelopmentServiceConnected" => {
                let uri = e["uri"].as_str().unwrap_or_default();
                return Ok(Some(End::Lost(format!("a Flutter tool's DDS took over the VM service ({uri})"))));
            }
            "Extension"
                if e["extensionKind"] == "HttpTimelineLoggingStateChange"
                    && self.recording
                    && e["extensionData"]["enabled"] == false =>
            {
                if let Some(s) = &mut self.session {
                    let at = s.translator.clock.now();
                    c.frames.push(s.translator.diag(
                        at,
                        "warn",
                        "flutter_logging_off",
                        "another tool (or the app) turned dart:io's HTTP logging off: new requests are not recorded until it is on again",
                    ));
                }
            }
            _ => {}
        }
        Ok(None)
    }

    /// An isolate that is no more: its last requests end without their bodies.
    fn gone(&mut self, c: &mut Connection<'_>, id: &str) {
        let fetching = c.isolates.remove(id).and_then(|i| i.fetching);
        let Some(s) = &mut self.session else { return };
        for e in fetching.into_iter().chain(s.ended.remove(id).unwrap_or_default()) {
            s.translator.finish(&Full::without_bodies(&e.entry), &mut c.frames);
        }
    }

    /// Leaves the app as it was found: HTTP logging off again where it was off (dart:io keeps
    /// every request and body it records in the app's memory). An isolate that is paused does it
    /// when it goes on.
    async fn restore(&mut self, c: &mut Connection<'_>) {
        let Some(s) = &self.session else { return };
        let mut waiting = HashSet::new();
        for id in &s.found_off {
            match c.vm.send(LOGGING, json!({ "isolateId": id, "enabled": false })).await {
                Ok(n) => waiting.insert(n),
                Err(_) => return,
            };
        }
        let answers = async {
            while !waiting.is_empty() {
                match c.vm.recv().await {
                    Ok(Message::Reply(n, _)) => _ = waiting.remove(&n),
                    Ok(Message::Event(_)) => {}
                    Err(_) => return,
                }
            }
        };
        let _ = tokio::time::timeout(Duration::from_secs(1), answers).await;
    }

    /// The process's source on the timeline: once per process, kept across reconnections.
    async fn start(&mut self, c: &Connection<'_>) -> Result<(), End> {
        let facts = device_facts(&self.adb, c.device)
            .await
            .map_err(|e| End::Lost(format!("cannot read the device's clock: {e}")))?;
        let boot = facts.clock.boot().max(0) as u64;
        let source = self.ids.next();
        let hello = msg::Hello {
            protocol: traffic_police_proto::PROTOCOL_VERSION,
            runtime: msg::RuntimeInfo {
                version: c.dart.clone().unwrap_or_else(|| "?".into()),
                build: None,
                mode: "flutter".into(),
            },
            instance: format!("flutter-{}-{boot}", c.pid),
            app: msg::AppInfo {
                package: self.target.package.clone(),
                process: self.name().to_string(),
                pid: c.pid,
                uid: None,
                debuggable: Some(true),
            },
            device: msg::DeviceInfo {
                api: facts.api,
                release: facts.release,
                manufacturer: facts.manufacturer,
                model: facts.model,
                abi: facts.abi,
                abis: Vec::new(),
            },
            clock: msg::Clock { ts: boot, wall_ms: (facts.clock.wall / 1_000_000) as i64 },
            started_ts: None,
            capabilities: Vec::new(),
            clients: [("dart:io".to_string(), c.dart.clone())].into_iter().collect(),
            hooks: Vec::new(),
            buffer: None,
            config: Some(self.target.capture.clone()),
        };
        let raw = serde_json::to_vec(&DeviceMsg::Hello(hello.clone())).expect("hello serializes");
        let label = c.device.label();
        let serial = Some(c.device.serial.clone());
        if let Some(log) = &self.out.log {
            log.source(source, &DeviceRecord { label: label.clone(), serial: serial.clone() }, &raw, false);
        }
        let info = SourceInfo::from_hello(source, &hello, label, serial);
        if self.out.events.send(vec![SessionEvent::SourceUp(Box::new(info))]).await.is_err() {
            return Err(End::Quit);
        }
        self.session = Some(Session {
            source,
            pid: c.pid,
            translator: Translator::new(Timeline::new(&facts.clock), self.target.capture.clone(), c.dart.clone()),
            normalizer: Normalizer::new(source),
            cursors: HashMap::new(),
            ended: HashMap::new(),
            found_off: Vec::new(),
        });
        Ok(())
    }

    fn live(&self, c: &Connection<'_>) {
        if self.session.is_some() {
            let what = format!("{} · {} · Dart VM service", c.device.label(), self.target.package);
            set_status(&self.status, ConnectionStatus::Live(what));
        }
    }

    /// Sends what was read on; false when the UI is gone.
    async fn flush(&mut self, c: &mut Connection<'_>) -> bool {
        let frames = std::mem::take(&mut c.frames);
        match &mut self.session {
            Some(s) => self.out.frames(s, frames).await,
            None => true,
        }
    }
}
