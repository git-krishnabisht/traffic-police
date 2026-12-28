//! An app's other sides (ARCHITECTURE.md §5.18). The library and the agent capture the requests of
//! its Java and Kotlin code. What its Flutter code sends (dart:io) and what its web pages load
//! (WebView) does not pass there, and until 0.5.3 an app made of those two looked idle: its
//! traffic moved the graph, and no request was listed. Both can be read from outside: a Flutter
//! app's Dart VM service ([`crate::flutter`]) and the DevTools of its WebViews
//! ([`crate::webview`]). While a process is captured, a reader for each puts those requests into
//! the same session, as a source that is a part of the captured one.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use traffic_police_adb::{Adb, AdbError};
use traffic_police_core::SessionEvent;
use traffic_police_core::backend::BackendCommand;
use traffic_police_core::model::SourceId;
use traffic_police_core::session::Past;
use traffic_police_core::store::SourceIds;
use traffic_police_proto::msg::CaptureConfig;

use crate::clock::Timeline;
use crate::made::{Out, Process};
use crate::{flutter, webview};

/// What a reader is told while it reads.
pub(crate) struct Commands {
    rx: mpsc::UnboundedReceiver<BackendCommand>,
    /// It ends, and another traffic-police goes on: what that needs of the app stays as it is.
    handed_over: Arc<AtomicBool>,
}

impl Commands {
    pub fn new(rx: mpsc::UnboundedReceiver<BackendCommand>) -> Commands {
        Commands { rx, handed_over: Arc::default() }
    }

    /// The next one; `None` once nobody is there to say more. Cancel-safe.
    pub async fn recv(&mut self) -> Option<BackendCommand> {
        self.rx.recv().await
    }

    /// One that has come already.
    pub fn try_recv(&mut self) -> Result<BackendCommand, mpsc::error::TryRecvError> {
        self.rx.try_recv()
    }

    pub fn handed_over(&self) -> bool {
        self.handed_over.load(Ordering::Relaxed)
    }
}

/// Which other sides of an app are read (`[capture] dart` and `webview`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Beside {
    pub dart: bool,
    pub webview: bool,
}

/// How long a reader has to say goodbye (less than its capture has).
const GOODBYE: Duration = Duration::from_secs(2);

/// What every reader of a capture needs.
#[derive(Clone)]
pub(crate) struct Ctx {
    pub adb: Adb,
    pub ids: SourceIds,
    pub out: Out,
    pub capture: CaptureConfig,
}

/// A reader of one side of a process.
pub(crate) trait Reads: Send + Sized + 'static {
    /// Reads until it is told to stop, or there is nothing it could read.
    fn run(&mut self, heard: watch::Receiver<Heard>, commands: Commands) -> impl Future<Output = ()> + Send;
    /// Its source's end on the timeline (it may go on later).
    fn close(&mut self, reason: &str) -> impl Future<Output = ()> + Send;
    /// Goes on with the same process, which may be on a device that was away.
    fn go_on(&mut self, process: Process, recording: bool);
    fn source(&self) -> SourceId;
}

/// One of a process's other sides: its reader, which a task has while the process is captured.
struct Side<R> {
    reader: Option<R>,
    running: Option<Running<R>>,
}

struct Running<R> {
    task: JoinHandle<R>,
    commands: mpsc::UnboundedSender<BackendCommand>,
    handed_over: Arc<AtomicBool>,
    /// The device as the adb server knows it: one that was started again counts anew.
    transport: u64,
    /// To end the source of a reader that did not come back (it panicked).
    source: SourceId,
    clock: Timeline,
}

impl<R: Reads> Side<R> {
    fn new() -> Side<R> {
        Side { reader: None, running: None }
    }

    /// Reads the process, or tells the reader that does what is recorded now.
    async fn begin(
        &mut self,
        out: &Out,
        process: Process,
        recording: bool,
        heard: impl FnOnce() -> watch::Receiver<Heard>,
        new: impl FnOnce(Process) -> R,
    ) {
        let transport = process.device.transport_id;
        if self.running.as_ref().is_some_and(|r| r.transport == transport) {
            return self.record(recording);
        }
        self.stop(out, "the connection to the device was cut").await;
        let clock = process.clock.clone();
        let mut reader = match self.reader.take() {
            Some(mut r) => {
                r.go_on(process, recording);
                r
            }
            None => new(process),
        };
        let (commands, rx) = mpsc::unbounded_channel();
        let (source, heard) = (reader.source(), heard());
        let told = Commands::new(rx);
        let handed_over = told.handed_over.clone();
        let task = tokio::spawn(async move {
            reader.run(heard, told).await;
            reader
        });
        self.running = Some(Running { task, commands, handed_over, transport, source, clock });
    }

    fn record(&self, on: bool) {
        if let Some(r) = &self.running {
            let _ = r.commands.send(BackendCommand::SetRecording(on));
        }
    }

    /// Its reader stops, and is there to go on.
    async fn stop(&mut self, out: &Out, reason: &str) {
        let Some(mut r) = self.running.take() else { return };
        let _ = r.commands.send(BackendCommand::Shutdown);
        match tokio::time::timeout(GOODBYE, &mut r.task).await {
            Ok(Ok(reader)) => self.reader = Some(reader),
            lost => {
                tracing::warn!("a reader beside the capture did not end: {:?}", lost.map(|r| r.err()));
                r.task.abort();
                let end = SessionEvent::SourceDown { source: r.source, at: r.clock.now(), reason: reason.to_string() };
                let _ = out.events.send(vec![end]).await;
            }
        }
    }

    async fn end(&mut self, out: &Out, reason: &str) {
        self.stop(out, reason).await;
        if let Some(r) = &mut self.reader {
            r.close(reason).await;
        }
    }

    fn hand_over(&self) {
        if let Some(r) = &self.running {
            r.handed_over.store(true, Ordering::Relaxed);
        }
    }
}

/// The app's web pages, read beside what captures its code.
pub(crate) struct WebSide {
    ctx: Ctx,
    side: Side<webview::Reader>,
    /// What an earlier traffic-police read of them, for the reader to go on with.
    past: Option<Past>,
}

impl WebSide {
    pub fn new(ctx: Ctx, past: Option<Past>) -> WebSide {
        WebSide { ctx, side: Side::new(), past }
    }

    pub async fn begin(&mut self, process: Process, recording: bool) {
        let (adb, p) = (self.ctx.adb.clone(), process.clone());
        self.read(process, recording, || hear(&adb, &p)).await;
    }

    async fn read(&mut self, process: Process, recording: bool, heard: impl FnOnce() -> watch::Receiver<Heard>) {
        let (ctx, past) = (&self.ctx, &mut self.past);
        let new = |p| webview::Reader::new(ctx, p, recording, past.take());
        self.side.begin(&ctx.out, process, recording, heard, new).await;
    }

    pub fn record(&self, on: bool) {
        self.side.record(on);
    }

    pub async fn end(&mut self, reason: &str) {
        self.side.end(&self.ctx.out, reason).await;
    }
}

/// The other sides of a process that the library or an agent captures.
pub(crate) struct Sides {
    ctx: Ctx,
    dart: Option<Side<flutter::Reader>>,
    web: Option<WebSide>,
    /// What an earlier traffic-police read of the Dart side.
    past: Option<Past>,
}

/// Takes what was read in one way ([`crate::made::Made::new`]) of what is gone on with.
pub(crate) fn take_past(past: &mut Vec<Past>, mode: &str) -> Option<Past> {
    past.iter().position(|p| p.hello.runtime.mode == mode).map(|i| past.remove(i))
}

impl Sides {
    /// `past` is what an earlier traffic-police read of the same process.
    pub fn new(which: Beside, ctx: Ctx, mut past: Vec<Past>) -> Sides {
        let web = take_past(&mut past, webview::MODE);
        Sides {
            dart: which.dart.then(Side::new),
            web: which.webview.then(|| WebSide::new(ctx.clone(), web)),
            past: take_past(&mut past, flutter::MODE),
            ctx,
        }
    }

    /// The process is captured (again): its other sides are read, until [`Sides::end`].
    pub async fn begin(&mut self, process: Process, recording: bool) {
        // one look at the process's log for both
        let mut ear = None;
        let (adb, p) = (self.ctx.adb.clone(), process.clone());
        let mut heard = || ear.get_or_insert_with(|| hear(&adb, &p)).clone();
        if let Some(dart) = &mut self.dart {
            let (ctx, past) = (&self.ctx, &mut self.past);
            let new = |p| flutter::Reader::new(ctx, p, recording, past.take());
            dart.begin(&ctx.out, process.clone(), recording, &mut heard, new).await;
        }
        if let Some(web) = &mut self.web {
            web.read(process, recording, &mut heard).await;
        }
    }

    /// Another traffic-police captures the process now, and reads its other sides too: what it
    /// needs of them stays as it is when these end.
    pub fn hand_over(&self) {
        if let Some(dart) = &self.dart {
            dart.hand_over();
        }
    }

    pub fn record(&self, on: bool) {
        if let Some(dart) = &self.dart {
            dart.record(on);
        }
        if let Some(web) = &self.web {
            web.record(on);
        }
    }

    pub async fn end(&mut self, reason: &str) {
        let Sides { ctx, dart, web, .. } = self;
        let dart = async {
            if let Some(dart) = dart {
                dart.end(&ctx.out, reason).await;
            }
        };
        let web = async {
            if let Some(web) = web {
                web.end(reason).await;
            }
        };
        tokio::join!(dart, web);
    }
}

/// Does `f`, and takes commands meanwhile; `None` when told to stop.
pub(crate) async fn unless_told<T>(
    commands: &mut Commands,
    recording: &mut bool,
    f: impl Future<Output = T>,
) -> Option<T> {
    let mut f = std::pin::pin!(f);
    loop {
        tokio::select! {
            cmd = commands.recv() => match cmd {
                None | Some(BackendCommand::Shutdown) => return None,
                Some(BackendCommand::SetRecording(on)) => *recording = on,
                Some(_) => {}
            },
            r = &mut f => return Some(r),
        }
    }
}

/// Says in the session why a side of the app is not read. It is the captured source that says it,
/// as the side's own has not begun, and it is only for the screen: what a session's file has of a
/// source is what its app sent.
pub(crate) async fn say_why(out: &Out, p: &Process, code: &str, message: String) {
    tracing::warn!(pid = p.pid, "{message}");
    let Some((source, _)) = &p.beside else { return };
    let (code, level) = (code.to_string(), "warn".to_string());
    let _ = out
        .events
        .send(vec![SessionEvent::Diagnostic { source: *source, at: p.clock.now(), level, code, message }])
        .await;
}

/// What a process said in its log that tells where another side of it is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Heard {
    /// Where its Dart VM service is.
    pub vm_service: Option<String>,
    /// The version of the WebView that it loaded.
    pub webview: Option<String>,
}

impl Heard {
    /// Takes a line of the log; true when it says something new.
    fn line(&mut self, line: &str) -> bool {
        let before = self.clone();
        if line.contains("no longer listening") {
            self.vm_service = None;
        } else if let Some(uri) = flutter::vm_service_uri(line) {
            self.vm_service = Some(uri);
        } else if let Some(version) = webview::loaded_version(line) {
            self.webview = Some(version);
        }
        *self != before
    }
}

/// Listens to the process's log for as long as somebody wants to know: one command that runs on,
/// and prints the lines that matter, those from before first. (Asking again and again would cost
/// the device more, and each time leaves a line of adbd's own in its log.)
fn hear(adb: &Adb, p: &Process) -> watch::Receiver<Heard> {
    let (tx, rx) = watch::channel(Heard::default());
    let (adb, id, pid) = (adb.clone(), p.device.transport_id, p.pid);
    tokio::spawn(async move {
        let mut wait = Duration::from_secs(1);
        loop {
            tokio::select! {
                _ = tx.closed() => return,
                r = listen(&adb, id, pid, &tx) => tracing::debug!(pid, "the process's log ended: {r:?}"),
            }
            tokio::select! {
                _ = tx.closed() => return,
                _ = tokio::time::sleep(wait) => wait = (wait * 2).min(Duration::from_secs(30)),
            }
        }
    });
    rx
}

async fn listen(adb: &Adb, id: u64, pid: u32, tx: &watch::Sender<Heard>) -> Result<(), AdbError> {
    let command =
        format!("exec logcat -v brief --pid={pid} -e '^Loading |listening on ' -s flutter:I WebViewFactory:I");
    let mut lines = adb.shell_lines(id, &command).await?;
    while let Some(line) = lines.next().await? {
        tx.send_if_modified(|heard| heard.line(&line));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_the_log_says_of_a_process() {
        let mut h = Heard::default();
        assert!(!h.line("--------- beginning of main"));
        assert!(h.line("I/flutter ( 9296): The Dart VM service is listening on http://127.0.0.1:43691/ghfUllA1l-0=/"));
        assert!(h.line(
            "I/WebViewFactory( 9296): Loading com.google.android.webview version 91.0.4472.114 (code 447211484)"
        ));
        let both = Heard {
            vm_service: Some("http://127.0.0.1:43691/ghfUllA1l-0=/".into()),
            webview: Some("91.0.4472.114".into()),
        };
        assert_eq!(h, both);
        // the stream was cut and prints them once more: nothing new
        assert!(!h.line("I/flutter ( 9296): The Dart VM service is listening on http://127.0.0.1:43691/ghfUllA1l-0=/"));
        assert!(!h.line("I/flutter ( 9296): Loading the list, version 3"), "an app's own words: {h:?}");
        assert!(
            h.line("I/flutter ( 9296): Dart VM service no longer listening on http://127.0.0.1:43691/ghfUllA1l-0=/")
        );
        assert_eq!(h.vm_service, None);
    }
}
