//! The web pages of an app (ARCHITECTURE.md §5.18): what its WebViews load and their scripts
//! fetch, read from the DevTools socket that WebView opens in a debuggable app, the way
//! `chrome://inspect` reads it. No library and no agent, and nothing is changed in the page.
//!
//! traffic-police is attached to every page and worker as it starts. The browser holds a new one
//! until that is done (about 14 ms; it is what Chrome's own DevTools asks for), so its first
//! request is not missed, and lets it go should the connection end. So this never makes it wait
//! for anything slow: what it reads is kept while the UI is busy, and what it has to look up is
//! looked up beside.

mod cdp;
mod network;

use std::collections::HashMap;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use traffic_police_adb::{Adb, Device};
use traffic_police_core::SessionEvent;
use traffic_police_core::backend::BackendCommand;
use traffic_police_core::model::SourceId;
use traffic_police_core::session::Past;
use traffic_police_proto::frame::Frame;

use crate::beside::{Commands, Ctx, Heard, Reads, say_why, unless_told};
use crate::clock::DeviceClock;
use crate::made::{Made, Out, Process};
use cdp::{Cdp, Message};
use network::{Ask, Key, Translator};

/// What a source is called that was read this way.
pub(crate) const MODE: &str = "webview";

/// How often to look for the socket while nothing says that there is one: an app may let its
/// pages be read (`setWebContentsDebuggingEnabled`) long after it loaded its WebView.
const LOOK: Duration = Duration::from_secs(10);
/// How often requests that a page holds up are looked at.
const TICK: Duration = Duration::from_millis(250);
/// The clocks are not read again sooner.
const CLOCKS: Duration = Duration::from_secs(5);
/// The most that is kept while the UI does not take it, in bytes. Beyond it a page may wait.
const KEPT: usize = 64 << 20;
/// The oldest WebView that is read: a page that is held as it starts must be let go, and this is
/// the oldest one that was seen to do both. (WebView 58 knows neither. Android 8 to 11 came with
/// older ones than this, which the Play Store updates; emulators without it keep them.)
const OLDEST: u32 = 91;

/// Where a process's WebView listens (an abstract socket).
fn socket_name(pid: u32) -> String {
    format!("webview_devtools_remote_{pid}")
}

/// Reads the web pages of one process into its source, over one connection after another.
pub(crate) struct Reader {
    adb: Adb,
    out: Out,
    process: Process,
    made: Made,
    translator: Translator,
    /// It was said why the pages are not read.
    said: bool,
}

/// Why a connection ended.
enum End {
    /// The capture said so, or the UI went.
    Quit,
    Lost(String),
}

/// What a command asked.
enum Asked {
    ResponseBody(Key),
    RequestBody(Key, u64),
}

impl Reader {
    /// A reader of the process, whose source begins when its WebView has answered.
    /// That source is an earlier traffic-police's, when it read the same process.
    pub fn new(ctx: &Ctx, process: Process, recording: bool, past: Option<Past>) -> Reader {
        Reader {
            adb: ctx.adb.clone(),
            out: ctx.out.clone(),
            made: match &past {
                Some(p) => Made::again(p, &process, &ctx.capture),
                None => Made::new(&ctx.ids, &process, MODE, &ctx.capture),
            },
            translator: Translator::new(process.clock.clone(), ctx.capture.clone(), recording, past.as_ref()),
            process,
            said: false,
        }
    }

    /// Reads the pages until the connection ends.
    async fn read(&mut self, cdp: &mut Cdp, commands: &mut Commands) -> End {
        let mut c = Connection::default();
        // what an earlier connection left open will not be told of any more
        self.translator.forget();
        c.events.extend(self.made.end(&self.out, self.translator.clock.now(), "the connection to its pages was cut"));
        let end = match self.serve(cdp, &mut c, commands).await {
            Ok(()) => End::Quit,
            Err(why) => End::Lost(why),
        };
        self.translator.give_up_bodies(&mut c.frames);
        self.keep(&mut c);
        if !c.events.is_empty() && self.out.events.send(c.events).await.is_err() {
            return End::Quit;
        }
        end
    }

    async fn serve(&mut self, cdp: &mut Cdp, c: &mut Connection, commands: &mut Commands) -> Result<(), String> {
        attach_to_what_starts(cdp, "").await?;
        // the source's start on the timeline: the app's WebView has answered
        self.made.reads("webview", Some(&cdp.version));
        self.translator.version = Some(cdp.version.clone());
        c.events.extend(self.made.begin(&self.out, &self.translator.clock));
        let mut tick = tokio::time::interval(TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let (clocks, mut clock) = mpsc::unbounded_channel();
        let ui = self.out.events.clone();
        let mut waits = false;
        loop {
            // (the UI takes the events when it can; the pages do not wait for it)
            let full = c.size > KEPT;
            tokio::select! {
                m = cdp.recv(), if !full => match m? {
                    Message::Event { session, method, params } => {
                        self.event(cdp, c, &session, &method, &params).await?;
                        waits |= method == "Network.requestWillBeSent";
                        if method == "Network.requestWillBeSent"
                            && let Some(wall) = params["wallTime"].as_f64()
                            && !self.translator.clock.is_near((wall * 1e9) as i128)
                            && c.clocks.is_none_or(|at| at.elapsed() > CLOCKS)
                        {
                            // it was set, or the page was held up for long
                            c.clocks = Some(Instant::now());
                            let (adb, device, clocks) = (self.adb.clone(), self.process.device.clone(), clocks.clone());
                            tokio::spawn(async move {
                                let _ = clocks.send(DeviceClock::read(&adb, &device, None).await);
                            });
                        }
                    }
                    Message::Reply(id, reply) => match c.asked.remove(&id) {
                        Some(Asked::ResponseBody(key)) => self.translator.response_body(&key, &reply, &mut c.frames),
                        Some(Asked::RequestBody(key, txn)) => {
                            self.translator.request_body(&key, txn, &reply, &mut c.frames);
                        }
                        None => {}
                    },
                },
                permit = ui.reserve(), if !c.events.is_empty() => match permit {
                    Ok(permit) => {
                        permit.send(std::mem::take(&mut c.events));
                        c.size = 0;
                    }
                    Err(_) => return Ok(()),
                },
                cmd = commands.recv() => match cmd {
                    None | Some(BackendCommand::Shutdown) => return Ok(()),
                    Some(BackendCommand::SetRecording(on)) => self.translator.recording = on,
                    Some(_) => {}
                },
                _ = tick.tick(), if waits => waits = self.translator.tick(&mut c.frames),
                Some(read) = clock.recv() => {
                    if read.is_ok_and(|now| self.translator.clock.reset(&now.moved(self.process.by))) {
                        tracing::info!("the device's clock was set");
                    }
                }
            }
            self.keep(c);
        }
    }

    /// What was read, as events for the UI when it can take them.
    fn keep(&mut self, c: &mut Connection) {
        let frames = std::mem::take(&mut c.frames);
        c.size += frames.iter().map(|f| if let Frame::Body(b) = f { b.data.len() } else { 256 }).sum::<usize>();
        self.made.events(&self.out, frames, &mut c.events);
    }

    async fn event(
        &mut self,
        cdp: &mut Cdp,
        c: &mut Connection,
        session: &str,
        method: &str,
        p: &Value,
    ) -> Result<(), String> {
        match method {
            "Target.attachedToTarget" => {
                let new = p["sessionId"].as_str().unwrap_or_default();
                if self.translator.attached(new, &p["targetInfo"]) {
                    // its workers start as it does: attached to, and held until they are
                    cdp.send(new, "Network.enable", self.translator.sizes()).await?;
                    attach_to_what_starts(cdp, new).await?;
                }
                cdp.send(new, "Runtime.runIfWaitingForDebugger", json!({})).await?;
            }
            "Target.detachedFromTarget" => {
                self.translator.detached(p["sessionId"].as_str().unwrap_or_default(), &mut c.frames);
            }
            _ => {
                let ask = self.translator.event(session, method, p, &mut c.frames);
                let (method, key, asked) = match ask {
                    None => return Ok(()),
                    Some(Ask::ResponseBody(key)) => ("Network.getResponseBody", key.clone(), Asked::ResponseBody(key)),
                    Some(Ask::RequestBody(key, txn)) => {
                        ("Network.getRequestPostData", key.clone(), Asked::RequestBody(key, txn))
                    }
                };
                let id = cdp.send(session, method, json!({ "requestId": key })).await?;
                c.asked.insert(id, asked);
            }
        }
        Ok(())
    }

    /// The app loaded its WebView, and its pages cannot be read: why, once.
    async fn cannot(&mut self, version: &str) {
        if std::mem::replace(&mut self.said, true) {
            return;
        }
        let (code, why) = if is_too_old(version) {
            ("webview_too_old", format!("WebView {OLDEST} or newer is needed"))
        } else {
            ("webview_not_debuggable", "it has to call WebView.setWebContentsDebuggingEnabled(true)".to_string())
        };
        let webview = if version.is_empty() { "an old WebView".into() } else { format!("WebView {version}") };
        let message =
            format!("The app's web pages ({webview}) cannot be read, so their requests are not listed: {why}.");
        say_why(&self.out, &self.process, code, message).await;
    }
}

/// The pages of a browser, or the workers of a page, are attached to as they start.
async fn attach_to_what_starts(cdp: &mut Cdp, session: &str) -> Result<(), String> {
    let how = json!({ "autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true });
    cdp.send(session, "Target.setAutoAttach", how).await.map(|_| ())
}

/// One connection.
#[derive(Default)]
struct Connection {
    /// The commands whose answers matter, by number.
    asked: HashMap<u64, Asked>,
    frames: Vec<Frame>,
    /// What the UI has not taken yet, and about how many bytes it has.
    events: Vec<SessionEvent>,
    size: usize,
    /// When the clocks were read again last.
    clocks: Option<Instant>,
}

impl Reads for Reader {
    async fn run(&mut self, mut heard: watch::Receiver<Heard>, mut commands: Commands) {
        let socket = socket_name(self.process.pid);
        loop {
            let open = Cdp::open(&self.adb, &self.process.device, &socket);
            match unless_told(&mut commands, &mut self.translator.recording, open).await {
                None => return,
                Some(Ok(cdp)) if is_too_old(&cdp.version) => {
                    self.cannot(&cdp.version).await;
                    return cdp.close().await;
                }
                Some(Ok(mut cdp)) => {
                    let end = self.read(&mut cdp, &mut commands).await;
                    cdp.close().await;
                    match end {
                        End::Quit => return,
                        End::Lost(why) => tracing::info!("the connection to the app's web pages ended: {why}"),
                    }
                }
                Some(Err(e)) => tracing::debug!("the app's web pages: {e}"),
            }
            // the log says that the app loads its WebView, and its socket is there a moment later
            loop {
                let wait = async {
                    let loaded = tokio::select! {
                        Ok(()) = heard.changed() => heard.borrow_and_update().webview.clone(),
                        _ = tokio::time::sleep(LOOK) => None,
                    };
                    let there = is_there(&self.adb, &self.process.device, &socket, loaded.is_some()).await;
                    (there != Some(false), loaded)
                };
                match unless_told(&mut commands, &mut self.translator.recording, wait).await {
                    None => return,
                    Some((_, Some(version))) if is_too_old(&version) => return self.cannot(&version).await,
                    Some((true, _)) => break,
                    Some((false, Some(version))) => self.cannot(&version).await,
                    Some((false, None)) => {}
                }
            }
        }
    }

    async fn close(&mut self, reason: &str) {
        let end = self.made.end(&self.out, self.translator.clock.now(), reason);
        self.translator.forget();
        if let Some(end) = end {
            let _ = self.out.events.send(vec![end]).await;
        }
    }

    fn go_on(&mut self, process: Process, recording: bool) {
        self.process = process;
        self.translator.recording = recording;
    }

    fn source(&self) -> SourceId {
        self.made.beside().0
    }
}

/// Whether the socket is there, from the device's list of them: when it is about to be
/// (`soon`), the device looks for up to 4 s. (To try and open one that is not there costs little,
/// and leaves an error of adbd's in the device's log.) `None` where the list may not be read: to
/// try is the only way then.
async fn is_there(adb: &Adb, device: &Device, socket: &str, soon: bool) -> Option<bool> {
    let times = if soon { 100 } else { 1 };
    let command = format!(
        "i=0; while [ $i -lt {times} ]; do grep -q -F '@{socket}' /proc/net/unix; r=$?; [ $r = 1 ] || break; i=$((i+1)); \
         [ $i -lt {times} ] && sleep 0.03; done; echo $r"
    );
    match adb.shell(device.transport_id, &command).await {
        Ok(out) => match out.stdout_text().trim() {
            "0" => Some(true),
            "1" => Some(false),
            _ => None,
        },
        Err(_) => Some(false),
    }
}

/// An app's web pages, as `doctor` finds them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pages {
    /// They can be read, through this version of WebView.
    Open(String),
    /// The app loaded this version of WebView, and does not let its pages be read.
    Closed(String),
    /// This version of WebView is too old to be read.
    TooOld(String),
    /// It loaded no WebView, as far as its log says.
    None,
}

/// Looks at the web pages of a process as a session does; an error is why its WebView does not
/// answer.
pub async fn check(adb: &Adb, device: &Device, pid: u32) -> Result<Pages, String> {
    let socket = socket_name(pid);
    let listed = is_there(adb, device, &socket, false).await;
    let mut answers = None;
    if listed != Some(false) {
        match Cdp::open(adb, device, &socket).await {
            Ok(cdp) => {
                answers = Some(cdp.version.clone());
                cdp.close().await;
            }
            Err(why) if listed == Some(true) => return Err(why),
            Err(_) => {}
        }
    }
    if let Some(version) = answers.as_ref().filter(|v| !is_too_old(v)) {
        return Ok(Pages::Open(version.clone()));
    }
    let log = format!("logcat -d -v brief -s WebViewFactory --pid={pid}");
    let log = adb.shell(device.transport_id, &log).await.map_err(|e| e.to_string())?.stdout_text();
    Ok(match (answers.filter(|v| !v.is_empty()), log.lines().rev().find_map(loaded_version)) {
        (Some(version), _) => Pages::TooOld(version),
        (None, Some(version)) if is_too_old(&version) => Pages::TooOld(version),
        (None, Some(version)) => Pages::Closed(version),
        (None, None) => Pages::None,
    })
}

/// Whether the pages of a WebView of this version are left alone ([`OLDEST`]). One that does not
/// say its version is an old one.
fn is_too_old(version: &str) -> bool {
    version.split('.').next().and_then(|v| v.parse::<u32>().ok()).is_none_or(|v| v < OLDEST)
}

/// The version of the WebView that a line of the app's log says it loads.
pub(crate) fn loaded_version(line: &str) -> Option<String> {
    let (_, version) = line.strip_prefix("I/WebViewFactory")?.split_once(" version ")?;
    version.split_whitespace().next().map(str::to_string)
}

#[cfg(test)]
mod tests;
