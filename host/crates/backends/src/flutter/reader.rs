//! The Dart side of one process: for each connection to its VM service, HTTP logging turned on in
//! every isolate, each one's profile read every second, and the bodies of the requests that ended
//! fetched.
//!
//! No call waits for its answer here: it is sent, and its reply is acted on when it comes. An
//! isolate that is busy or paused in a debugger answers late, and the other isolates, the UI's
//! commands and quitting do not wait for it. (Until 0.5.2 one call was made at a time: a paused
//! isolate held everything up for 5 s a round, and one that took more than 2 s to answer when
//! traffic-police came, as a debug build does while it starts, was never read.)

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::time::Instant;
use traffic_police_adb::Adb;
use traffic_police_core::backend::{BackendCommand, ConnectionStatus};
use traffic_police_core::session::Past;
use traffic_police_proto::frame::Frame;

use super::find::{Trouble, Why};
use super::profile::{self, Full, Translator};
use super::vm::{Message, Reply, RpcError, Vm};
use crate::beside::{Commands, Ctx, WebSide};
use crate::clock::DeviceClock;
use crate::device::{frozen_text, frozen_while_captured, is_frozen, set_status};
use crate::made::{Made, Out, Process};

/// How often each isolate's profile is read (DevTools reads it every 2 s).
const POLL: Duration = Duration::from_secs(1);
/// Every so many reads it is asked whether HTTP logging is still on.
const LOOK: u32 = 5;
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
        why: Why::NoService,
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

/// Reads one process's Dart side into its source, over one connection after another.
pub(crate) struct Reader {
    pub(super) adb: Adb,
    pub(super) out: Out,
    pub process: Process,
    /// New requests are recorded.
    pub(super) recording: bool,
    /// Where to say how it goes. Beside another capture there is none: that says how it goes.
    pub(super) status: Option<watch::Sender<ConnectionStatus>>,
    /// The app's web pages, read beside this (in Flutter mode).
    pub(super) web: Option<WebSide>,
    pub(super) made: Made,
    translator: Translator,
    /// Per isolate, the profile's `timestamp` of the last read (the next `updatedSince`).
    cursors: HashMap<String, i64>,
    /// Per isolate, the requests that ended and whose bodies have not come yet. The profile does
    /// not list them again, so they outlast the connection.
    ended: HashMap<String, VecDeque<Ended>>,
    /// Isolates whose HTTP logging was off when traffic-police came: off again when it leaves.
    found_off: Vec<String>,
}

struct Isolate {
    name: String,
    number: i64,
    /// Its logging was set: its profile is read.
    ready: bool,
    /// Its profile was asked for and has not come.
    polling: bool,
    /// How often it was asked for.
    polls: u32,
    /// Its logging was found turned off while requests were recorded, which was said.
    turned_off: bool,
    /// The request whose bodies were asked for. One at a time: the app holds a body once more,
    /// as JSON, while it answers.
    fetching: Option<Ended>,
}

/// What a call asked, about which isolate.
enum Asked {
    Version(String),
    /// Whether its logging was on before.
    Logging(String),
    /// Whether it still is.
    StillOn(String),
    Profile(String),
    Bodies(String),
}

struct Connection<'a> {
    vm: &'a mut Vm,
    isolates: HashMap<String, Isolate>,
    /// The calls whose replies matter, by number, and when they were made.
    asked: HashMap<u64, (Asked, Instant)>,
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
        let at = Instant::now();
        let n = self.vm.send(method, params).await?;
        self.asked.insert(n, (what, at));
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
            polls: 0,
            turned_off: false,
            fetching: None,
        };
        self.isolates.insert(id.to_string(), new);
        self.ask(VERSION, json!({ "isolateId": id }), Asked::Version(id.to_string())).await
    }

    fn ready(&self) -> Vec<String> {
        self.isolates.iter().filter(|(_, i)| i.ready).map(|(id, _)| id.clone()).collect()
    }
}

impl Reader {
    /// A reader of the process, whose source begins when an isolate has answered: that of an
    /// earlier traffic-police, when it read the same process.
    pub fn new(ctx: &Ctx, process: Process, recording: bool, past: Option<Past>) -> Reader {
        let mut translator = Translator::new(process.clock.clone(), ctx.capture.clone(), past.as_ref());
        if process.beside.is_some() {
            // its requests are OkHttp's, which the app's capture has
            translator.leave_out("package:ok_http");
        }
        Reader {
            adb: ctx.adb.clone(),
            out: ctx.out.clone(),
            made: match &past {
                Some(p) => Made::again(p, &process, &ctx.capture),
                None => Made::new(&ctx.ids, &process, super::MODE, &ctx.capture),
            },
            translator,
            process,
            recording,
            status: None,
            web: None,
            cursors: HashMap::new(),
            ended: HashMap::new(),
            found_off: Vec::new(),
        }
    }

    /// The source's end on the timeline. A request that ended and whose bodies had not come did
    /// end: it is not left open.
    pub async fn end(&mut self, reason: &str) {
        if let Some(web) = &mut self.web {
            web.end(reason).await;
        }
        let mut frames = Vec::new();
        for e in std::mem::take(&mut self.ended).into_values().flatten() {
            self.translator.finish(&Full::without_bodies(&e.entry), &mut frames);
        }
        let mut events = Vec::new();
        self.made.events(&self.out, frames, &mut events);
        events.extend(self.made.end(&self.out, self.translator.clock.now(), reason));
        if !events.is_empty() {
            let _ = self.out.events.send(events).await;
        }
    }

    fn says(&self, s: ConnectionStatus) {
        if let Some(status) = &self.status {
            set_status(status, s);
        }
    }

    /// Reads the app until the connection ends.
    pub(super) async fn read(&mut self, vm: &mut Vm, commands: &mut Commands) -> End {
        let now = Instant::now();
        let mut c = Connection {
            vm,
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
        for (id, isolate) in std::mem::take(&mut c.isolates) {
            let Some(mut e) = isolate.fetching else { continue };
            e.cut += 1;
            if e.cut < 2 {
                self.ended.entry(id).or_default().push_front(e);
            } else {
                self.translator.finish(&Full::without_bodies(&e.entry), &mut c.frames);
            }
        }
        self.own(&mut c, None);
        self.flush(&mut c).await;
        end
    }

    async fn serve(&mut self, c: &mut Connection<'_>, commands: &mut Commands) -> Result<End, RpcError> {
        let info = c.vm.call("getVM", json!({}), CALL).await?;
        let dart = info["version"].as_str().and_then(|v| v.split_whitespace().next());
        self.made.reads("dart:io", dart);
        self.translator.dart = dart.map(str::to_string);
        // Not `Extension` too, which tells at once when logging is turned off: Flutter posts an event
        // there for each frame that it draws, if someone listens. Until 2026-12-29 this did, and an
        // app with nothing but a spinner sent 25 KB a second
        c.vm.send("streamListen", json!({ "streamId": "Isolate" })).await?;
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
                    // before the next calls: a call and its reply are said as one
                    let began = match &m {
                        Message::Reply(n, _) => c.asked.get(n).map(|(_, at)| *at),
                        Message::Event(_) => None,
                    };
                    self.own(c, began);
                    if std::mem::take(&mut c.frozen) {
                        self.live();
                    }
                    let end = match m {
                        Message::Event(e) => self.event(c, &e).await?,
                        Message::Reply(n, reply) => self.reply(c, n, &reply).await?,
                    };
                    if let Some(end) = end {
                        return Ok(end);
                    }
                }
                _ = tick.tick() => {
                    // (a long reply that is still coming is said bit by bit)
                    self.own(c, None);
                    self.tick(c).await?;
                }
                cmd = commands.recv() => match cmd {
                    None | Some(BackendCommand::Shutdown) => {
                        if !commands.handed_over() {
                            self.restore(c).await;
                        }
                        return Ok(End::Quit);
                    }
                    Some(BackendCommand::SetRecording(on)) => {
                        self.recording = on;
                        if let Some(web) = &self.web {
                            web.record(on);
                        }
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

    /// What went over the connection itself, for a call that was made at `began`. It ends in a
    /// socket of the app, so the counters that the capture samples have it as the app's: an app
    /// that did nothing was drawn with a few hundred bytes a second, and each body that was
    /// fetched as if the app had sent it.
    fn own(&mut self, c: &mut Connection<'_>, began: Option<Instant>) {
        if self.process.beside.is_none() || !self.made.is_up() {
            return;
        }
        if let Some(mut moved) = c.vm.take_moved() {
            // over a slow connection the app had sent it well before it was here
            moved.since = began.map_or(moved.since, |at| at.min(moved.since));
            c.frames.push(self.translator.own(&moved));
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
        let name = &self.process.name;
        if is_frozen(&self.adb, &self.process.device, self.process.pid).await {
            c.frozen = true;
            let what = if self.made.is_up() { frozen_while_captured() } else { frozen_text(name) };
            self.says(ConnectionStatus::Waiting(what));
        } else if !self.made.is_up() {
            let waited = c.opened.elapsed().as_secs();
            let what = format!(
                "connected to {name}'s Dart VM service, but its isolates have not answered for {waited} s: they are busy, or paused in a debugger"
            );
            self.says(ConnectionStatus::Waiting(what));
        }
        Ok(())
    }

    async fn poll(&mut self, c: &mut Connection<'_>, id: &str) -> Result<(), RpcError> {
        let Some(isolate) = c.isolates.get_mut(id).filter(|i| !i.polling) else { return Ok(()) };
        isolate.polling = true;
        isolate.polls = isolate.polls.wrapping_add(1);
        let look = self.recording && isolate.polls.is_multiple_of(LOOK);
        let mut params = json!({ "isolateId": id });
        if let Some(t) = self.cursors.get(id) {
            params["updatedSince"] = json!(t);
        }
        c.ask(PROFILE, params, Asked::Profile(id.to_string())).await?;
        if look {
            c.ask(LOGGING, json!({ "isolateId": id }), Asked::StillOn(id.to_string())).await?;
        }
        Ok(())
    }

    /// Asks for the bodies of the isolate's next request that ended.
    async fn fetch(&mut self, c: &mut Connection<'_>, id: &str) -> Result<(), RpcError> {
        let Some(isolate) = c.isolates.get_mut(id).filter(|i| i.fetching.is_none()) else { return Ok(()) };
        let Some(next) = self.ended.get_mut(id).and_then(VecDeque::pop_front) else { return Ok(()) };
        let params = json!({ "isolateId": id, "id": next.entry["id"] });
        isolate.fetching = Some(next);
        c.ask(BODIES, params, Asked::Bodies(id.to_string())).await
    }

    async fn reply(&mut self, c: &mut Connection<'_>, n: u64, reply: &Reply) -> Result<Option<End>, RpcError> {
        // replies that say nothing of interest (logging set, a stream listened to) are not awaited
        let Some((asked, _)) = c.asked.remove(&n) else { return Ok(None) };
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
                if !self.begin().await {
                    return Ok(Some(End::Quit));
                }
                self.live();
                c.ask(LOGGING, json!({ "isolateId": id }), Asked::Logging(id)).await?;
            }
            Asked::Logging(id) => {
                let Ok(state) = reply.json() else {
                    c.isolates.remove(&id);
                    return Ok(None);
                };
                let Some(isolate) = c.isolates.get_mut(&id) else { return Ok(None) };
                // a reconnection finds it on (it was turned on): what was off stays known
                if state["enabled"] == false && !self.found_off.contains(&id) {
                    self.found_off.push(id.clone());
                }
                isolate.ready = true;
                self.translator.isolate(&id, &isolate.name, isolate.number);
                c.vm.send(LOGGING, json!({ "isolateId": id, "enabled": self.recording })).await?;
                self.poll(c, &id).await?;
                self.fetch(c, &id).await?;
            }
            Asked::StillOn(id) => {
                let (Ok(state), Some(isolate)) = (reply.json(), c.isolates.get_mut(&id)) else { return Ok(None) };
                let off = state["enabled"] == false;
                // said once, until it was on again
                if off && !isolate.turned_off && self.recording && self.made.is_up() {
                    c.frames.push(self.translator.diag(
                        self.translator.clock.now(),
                        "warn",
                        "flutter_logging_off",
                        "another tool (or the app) turned dart:io's HTTP logging off: new requests are not recorded until it is on again",
                    ));
                }
                isolate.turned_off = off;
            }
            Asked::Profile(id) => {
                let Some(isolate) = c.isolates.get_mut(&id) else { return Ok(None) };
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
                    if self.cursors.insert(id.clone(), t).is_some_and(|last| t < last) {
                        self.cursors.remove(&id);
                    }
                    if !self.translator.clock.agrees(i128::from(t) * 1000)
                        && let Ok(now) = DeviceClock::read(&self.adb, &self.process.device, None).await
                        && self.translator.clock.reset(&now.moved(self.process.by))
                    {
                        tracing::info!("the device's clock was set");
                    }
                }
                if let Value::Array(entries) = profile["requests"].take() {
                    for entry in entries {
                        if self.translator.update(&entry, &mut c.frames) {
                            self.ended.entry(id.clone()).or_default().push_back(Ended { entry, cut: 0 });
                        }
                    }
                }
                self.fetch(c, &id).await?;
            }
            Asked::Bodies(id) => {
                let fetched = c.isolates.get_mut(&id).and_then(|i| i.fetching.take());
                let Some(e) = fetched else { return Ok(None) };
                let caps = self.translator.body_caps();
                // read straight into bytes; the request ends without them when they are gone
                // (another tool cleared the profile)
                let full = reply.read(|text| profile::read_full(text, caps)).ok().flatten();
                self.translator.finish(&full.unwrap_or_else(|| Full::without_bodies(&e.entry)), &mut c.frames);
                self.fetch(c, &id).await?;
            }
        }
        Ok(None)
    }

    /// One `streamNotify`: a new isolate gets profiling, one that exits is dropped, and DDS taking
    /// over ends this connection (the next one goes through DDS).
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
            _ => {}
        }
        Ok(None)
    }

    /// An isolate that is no more: its last requests end without their bodies.
    fn gone(&mut self, c: &mut Connection<'_>, id: &str) {
        let fetching = c.isolates.remove(id).and_then(|i| i.fetching);
        for e in fetching.into_iter().chain(self.ended.remove(id).unwrap_or_default()) {
            self.translator.finish(&Full::without_bodies(&e.entry), &mut c.frames);
        }
    }

    /// Leaves the app as it was found: HTTP logging off again where it was off (dart:io keeps
    /// every request and body it records in the app's memory). An isolate that is paused does it
    /// when it goes on.
    async fn restore(&mut self, c: &mut Connection<'_>) {
        let mut waiting = HashSet::new();
        for id in &self.found_off {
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

    /// The process's source on the timeline: once, and again when its capture had ended. False
    /// when the UI is gone.
    async fn begin(&mut self) -> bool {
        if let Some(up) = self.made.begin(&self.out, &self.translator.clock)
            && self.out.events.send(vec![up]).await.is_err()
        {
            return false;
        }
        if let Some(web) = &mut self.web {
            let (beside, clock) = (Some(self.made.beside()), self.translator.clock.clone());
            web.begin(Process { beside, clock, ..self.process.clone() }, self.recording).await;
        }
        true
    }

    fn live(&self) {
        if self.made.is_up() {
            let what = format!("{} · {} · Dart VM service", self.process.device.label(), self.process.package);
            self.says(ConnectionStatus::Live(what));
        }
    }

    /// Sends what was read on; false when the UI is gone.
    async fn flush(&mut self, c: &mut Connection<'_>) -> bool {
        if c.frames.is_empty() {
            return true;
        }
        let mut events = Vec::new();
        self.made.events(&self.out, std::mem::take(&mut c.frames), &mut events);
        self.out.events.send(events).await.is_ok()
    }
}
