//! The sessions of a run (ARCHITECTURE.md §5.5): one for each attached app, with an [`App`] of its
//! own (requests, log, view, filter, open request, place in the list) and backends of its own. All
//! of them take in what their backends send, and one is on the screen. Going to another changes
//! nothing in the one that is left: its capture goes on, and it is as it was when it comes back.
//! (Until 0.5.3 picking another app moved the one capture there, and the two shared a session.)

use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::Poll;
use std::time::Duration;

use serde_json::Value;
use tokio::sync::{mpsc, oneshot, watch};
use traffic_police_core::SessionEvent;
use traffic_police_core::backend::ConnectionStatus;
use traffic_police_core::rules::RulesFile;

use crate::app::{App, Overlay};
use crate::apps::Attached;
use crate::leftoff::Back;
use crate::picker::Picked;
use crate::terminal::{AbortOnDrop, ingest_waiting};

/// One app to watch: what the UI shows of it, and where its data comes from.
pub struct Session {
    pub app: App,
    /// What its backends send. When it closes, the UI keeps showing what was captured.
    pub events: mpsc::Receiver<Vec<SessionEvent>>,
    /// What its backend says about the connection, for the header.
    pub status: Option<watch::Receiver<ConnectionStatus>>,
    /// Starts its capture again, when its app is picked once more after that ended or did not
    /// find it; none where nothing can be picked.
    pub again: Option<Box<dyn Fn(Picked) + Send>>,
    /// The app's session from before, while it is being read. What its backends send waits until
    /// it is here, for that goes on after it.
    pub back: Option<oneshot::Receiver<Back>>,
}

/// What a session gets ([`Sessions::next`]).
pub(crate) enum Came {
    Back(Option<Back>),
    /// None: its backends are gone.
    Data(Option<Vec<SessionEvent>>),
}

/// A session in the event loop.
struct Open {
    /// What the results of its workers go by: sessions come and go.
    id: u64,
    app: App,
    events: mpsc::Receiver<Vec<SessionEvent>>,
    /// Its backends are there.
    live: bool,
    again: Option<Box<dyn Fn(Picked) + Send>>,
    /// The session from before while it is read, and how the UI was when that began.
    back: Option<(oneshot::Receiver<Back>, Value)>,
    /// It is the run's first one.
    first: bool,
    /// How many requests it had when it was left.
    seen: usize,
    /// Passes its status on.
    _status: AbortOnDrop,
}

pub(crate) struct Sessions {
    open: Vec<Open>,
    /// The one on the screen.
    shown: usize,
    next_id: u64,
    /// The one whose data is looked for first, in turn: a busy app does not hold up the others.
    first: usize,
    status: mpsc::UnboundedSender<(u64, ConnectionStatus)>,
    /// What the bodies of all sessions may use of the memory (`[storage] memory`).
    memory: u64,
}

impl Sessions {
    /// The run's first session. What the backends say about their connections goes to `status`,
    /// for [`Sessions::connection`].
    pub fn new(first: Session, status: mpsc::UnboundedSender<(u64, ConnectionStatus)>) -> Sessions {
        let memory = first.app.store.bodies().budget();
        let mut all = Sessions { open: Vec::new(), shown: 0, next_id: 0, first: 0, status, memory };
        all.push(first);
        all
    }

    fn push(&mut self, s: Session) {
        let Session { mut app, events, status, again, back } = s;
        let id = self.next_id;
        self.next_id += 1;
        app.session = id;
        let first = id == 0;
        if first {
            app.configured = app.looks();
        }
        let back = back.map(|b| (b, app.left()));
        let forward = status.map(|mut status| {
            app.connection = Some(status.borrow().clone());
            let to = self.status.clone();
            // (it ends with the backend, whose last word stays)
            tokio::spawn(async move {
                while status.changed().await.is_ok() {
                    let now = status.borrow_and_update().clone();
                    if to.send((id, now)).is_err() {
                        return;
                    }
                }
            })
        });
        let _status = AbortOnDrop(forward);
        self.open.push(Open { id, app, events, live: true, again, back, first, seen: 0, _status });
        self.share_memory();
    }

    /// Each session's part of the memory for bodies. (Past it the oldest go to disk, and are
    /// read from there.)
    fn share_memory(&mut self) {
        let part = self.memory / self.open.len().max(1) as u64;
        for s in &mut self.open {
            s.app.store.set_body_memory(part);
        }
    }

    /// The session on the screen.
    pub fn app(&mut self) -> &mut App {
        &mut self.open[self.shown].app
    }

    /// Its id, for what its workers send back.
    pub fn id(&self) -> u64 {
        self.open[self.shown].id
    }

    fn at(&self, id: u64) -> Option<usize> {
        self.open.iter().position(|s| s.id == id)
    }

    /// A session, if it is still there.
    pub fn get(&mut self, id: u64) -> Option<&mut App> {
        self.open.iter_mut().find(|s| s.id == id).map(|s| &mut s.app)
    }

    /// Whether what changed in this session shows: it is on the screen, or in the list there.
    pub fn shows(&mut self, id: u64) -> bool {
        self.id() == id || self.app().lists_apps()
    }

    // --- data --------------------------------------------------------------------------------

    /// Whether any session has a backend.
    pub fn any_live(&self) -> bool {
        self.open.iter().any(|s| s.live)
    }

    /// What any of the sessions gets next, and whose it is: its session from before, then the
    /// batches of its backends.
    pub async fn next(&mut self) -> (u64, Came) {
        std::future::poll_fn(|cx| {
            let n = self.open.len();
            for i in (0..n).map(|k| (self.first + k) % n) {
                let s = &mut self.open[i];
                if let Some((back, _)) = &mut s.back {
                    if let Poll::Ready(back) = Pin::new(back).poll(cx) {
                        return Poll::Ready((s.id, Came::Back(back.ok())));
                    }
                } else if s.live
                    && let Poll::Ready(batch) = s.events.poll_recv(cx)
                {
                    self.first = (i + 1) % n;
                    return Poll::Ready((s.id, Came::Data(batch)));
                }
            }
            Poll::Pending
        })
        .await
    }

    /// Takes in what [`Sessions::next`] brought; true when some of it shows.
    pub fn take(&mut self, id: u64, came: Came) -> bool {
        let Some(i) = self.at(id) else { return false };
        let s = &mut self.open[i];
        match came {
            Came::Data(Some(batch)) => s.app.ingest(batch),
            Came::Data(None) => {
                s.live = false;
                return false;
            }
            Came::Back(back) => {
                if let (Some(back), Some((_, began))) = (back, s.back.take()) {
                    s.app.go_on(back, &began, s.first);
                }
                s.seen = s.app.store.len();
                self.share_memory();
            }
        }
        self.shows(id)
    }

    /// Takes in the data that waits in all sessions, for about `budget`; true when some of it
    /// shows.
    pub fn take_waiting(&mut self, budget: Duration) -> bool {
        let live = self.open.iter().filter(|s| s.live).count().max(1) as u32;
        let mut shows = false;
        for i in 0..self.open.len() {
            let s = &mut self.open[i];
            if !s.live || s.back.is_some() {
                continue;
            }
            let taken = ingest_waiting(&mut s.events, &mut s.app, budget / live);
            s.live = !taken.closed;
            let id = s.id;
            shows |= taken.batches > 0 && self.shows(id);
        }
        shows
    }

    /// What a backend says about its connection now.
    pub fn connection(&mut self, id: u64, status: ConnectionStatus) {
        if let Some(app) = self.get(id) {
            app.connection = Some(status);
        }
    }

    // --- rules -------------------------------------------------------------------------------

    /// The project's rules were read again: they are every app's.
    pub fn rules_reloaded(&mut self, f: &RulesFile) {
        for s in &mut self.open {
            s.app.rules_reloaded(f.clone());
        }
    }

    /// The rules file to watch, once there is one. The session on the screen may just have made
    /// it: then the others get it from there.
    pub fn rules_file(&mut self) -> Option<PathBuf> {
        let app = self.app();
        let (path, file, dir) = (app.rules_path()?, app.rules_file.clone()?, app.rules_dir.clone());
        for s in self.open.iter_mut().filter(|s| s.app.rules_file.is_none()) {
            s.app.rules_dir = dir.clone();
            s.app.rules_reloaded(file.clone());
        }
        Some(path)
    }

    // --- which one is on the screen ----------------------------------------------------------

    /// What the list shows of each.
    fn attached(&self) -> Vec<Attached> {
        let line = |(i, s): (usize, &Open)| {
            let seen = if i == self.shown { s.app.store.len() } else { s.seen };
            s.app.attached_as(s.id, seen)
        };
        self.open.iter().enumerate().map(line).collect()
    }

    /// Before a frame: the session on the screen draws the list, and says how many there are.
    pub fn before_frame(&mut self) {
        let attached = self.attached();
        self.app().attached = attached;
    }

    /// The session with this id on the screen, as it was left.
    pub fn show(&mut self, id: u64) {
        let Some(i) = self.at(id).filter(|i| *i != self.shown) else { return };
        let left = &mut self.open[self.shown];
        left.app.leave();
        left.seen = left.app.store.len();
        // a quit that waits for a file goes on waiting
        let quits = std::mem::take(&mut left.app.quit_when_written);
        self.shown = i;
        let s = &mut self.open[i];
        s.app.quit_when_written = quits;
        match s.app.store.len().saturating_sub(s.seen) {
            0 => {}
            1 => s.app.flash("1 new request since you left"),
            n => s.app.flash(format!("{n} new requests since you left")),
        }
    }

    /// An app was picked: its session comes to the screen, one that `start` makes when it has
    /// none yet. A session whose capture ended starts it again.
    pub fn picked(&mut self, p: Picked, start: &mut dyn FnMut(Picked) -> Session) {
        let Some(i) = self.open.iter().position(|s| s.app.watches(&p.serial, &p.process)) else {
            let process = p.process.clone();
            let mut new = start(p);
            new.app.look_like(self.app());
            self.push(new);
            let id = self.next_id - 1;
            self.show(id);
            let lists = self.app().keymap.note(crate::actions::Action::Apps, "lists the attached apps");
            return self.app().flash(format!("attaching to {process}{lists}"));
        };
        let was_shown = i == self.shown;
        self.show(self.open[i].id);
        let s = &mut self.open[i];
        match &s.again {
            Some(again) if !s.app.captures() => {
                s.app.flash(format!("attaching to {} again", p.process));
                again(p);
            }
            _ if was_shown => s.app.flash(format!("{} is the app on the screen", p.process)),
            _ => {}
        }
    }

    /// Ends a session: its backends stop as what they talk to goes. Its requests are gone, or
    /// kept as they are when traffic-police is closed. The last one stays.
    pub fn detach(&mut self, id: u64) {
        let Some(i) = self.at(id).filter(|_| self.open.len() > 1) else { return };
        let mut gone = self.open.remove(i);
        gone.app.stop_searches();
        let save = gone.app.save();
        let kept = if save.is_some() { " · its session is kept" } else { "" };
        if let Some(save) = save {
            save();
        }
        let name = gone.app.attached_as(id, 0).process;
        if i == self.shown {
            // the one after it takes its place, with the list
            self.shown = i.min(self.open.len() - 1);
            let app = self.app();
            (app.apps, app.overlay) = (gone.app.apps.take(), Overlay::Apps);
            app.quit_when_written |= gone.app.quit_when_written;
        } else if i < self.shown {
            self.shown -= 1;
        }
        self.share_memory();
        let last = self.open.len() - 1;
        let app = self.app();
        if let Some(list) = &mut app.apps {
            list.cursor = list.cursor.min(last);
        }
        app.flash(format!("detached {name}{kept}"));
    }

    // --- files being written, and quitting -----------------------------------------------------

    /// A file of a session is written, or failed. What there is to say about another session's is
    /// said on the screen.
    pub fn finish_export(&mut self, id: u64, path: &Path, result: Result<String, String>) {
        let failed = result.is_err();
        let Some(i) = self.at(id) else { return };
        self.open[i].app.finish_export(path, result);
        if i == self.shown {
            // the last one of this session, but another session's is still written
            self.open[i].app.should_quit &= self.writing().is_empty();
            return;
        }
        let said = self.open[i].app.message.take();
        let app = self.app();
        app.message = said;
        if failed && app.quit_when_written {
            app.quit_when_written = false;
            if let Some((m, _)) = &mut app.message {
                m.push_str(" · so not quitting yet");
            }
        }
    }

    /// The files that are being written, of all sessions.
    fn writing(&self) -> Vec<PathBuf> {
        self.open.iter().flat_map(|s| &s.app.exports).map(|e| e.path.clone()).collect()
    }

    /// Whether to quit now. Files that other sessions write are waited for as this one's are
    /// ([`App::quit_once_written`]).
    pub fn quits(&mut self) -> bool {
        let writing = self.writing();
        let app = self.app();
        if app.should_quit && !app.quit_when_written && !writing.is_empty() {
            app.should_quit = false;
            app.quit_once_written(writing);
            return false;
        }
        app.should_quit || app.quit_when_written && writing.is_empty()
    }

    /// Whether any of them is kept, and so has something to save.
    pub fn any_kept(&self) -> bool {
        self.open.iter().any(|s| s.app.saved.is_some())
    }

    /// What the sessions that are kept have to write now ([`App::save`]).
    pub fn saves(&self) -> impl Iterator<Item = impl FnOnce() + Send + 'static> + '_ {
        self.open.iter().filter_map(|s| s.app.save())
    }

    /// The UI ends: the sessions are saved as they are now, and what workers still do for them is
    /// not wanted any more. Searches stop, and so do files that quitting did not wait for (a
    /// signal, a second quit, the terminal gone), which are removed.
    pub fn stop(&mut self) {
        for s in &mut self.open {
            s.app.stop_searches();
            s.app.stop_exports();
        }
        self.saves().for_each(|save| save());
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc as sync;

    use traffic_police_backends::demo::{DemoConfig, DemoSession};
    use traffic_police_core::backend::BackendCommand;
    use traffic_police_core::store::SessionStore;

    use super::*;
    use crate::app::{Exporting, View};
    use crate::apps::{Ask, State};
    use crate::theme::Theme;
    use crate::{parse_keys, render_text};

    const SERIAL: &str = "emulator-5554";

    /// The other side of a session: its backend.
    struct Backend {
        process: String,
        demo: DemoSession,
        at: u64,
        events: mpsc::Sender<Vec<SessionEvent>>,
        status: watch::Sender<ConnectionStatus>,
        commands: mpsc::UnboundedReceiver<BackendCommand>,
        again: sync::Receiver<Picked>,
    }

    impl Backend {
        /// What the app does in the next seconds.
        fn runs(&mut self, seconds: u64) {
            self.at += seconds * 1_000_000_000;
            let mut batch = self.demo.advance(self.at);
            for e in &mut batch {
                if let SessionEvent::SourceUp(s) = e {
                    (s.process, s.serial) = (self.process.clone(), Some(SERIAL.into()));
                }
            }
            self.events.try_send(batch).expect("room for it");
        }
    }

    fn app_of(process: &str) -> Picked {
        Picked { serial: SERIAL.into(), package: process.into(), process: process.into(), pid: 4312, capturing: true }
    }

    /// A session as the program makes it: the demo's traffic, as from `process` on a device.
    fn session(process: &str) -> (Session, Backend) {
        let mut app = App::new(SessionStore::new(), Theme::default());
        app.target = Some(crate::apps::Watched { serial: Some(SERIAL.into()), process: process.into() });
        let (command_tx, commands) = mpsc::unbounded_channel();
        app.commands = Some(command_tx);
        let (events, rx) = mpsc::channel(256);
        let (status, status_rx) = watch::channel(ConnectionStatus::Waiting("looking".into()));
        let (again_tx, again) = sync::channel();
        let demo = DemoSession::new(DemoConfig::default(), app.store.source_ids());
        let again_fn = move |p| again_tx.send(p).unwrap();
        let session = Session { app, events: rx, status: Some(status_rx), again: Some(Box::new(again_fn)), back: None };
        (session, Backend { process: process.into(), demo, at: 0, events, status, commands, again })
    }

    /// The sessions of these apps, the first one on the screen, and their backends.
    fn sessions<const N: usize>(processes: [&str; N]) -> (Sessions, [Backend; N], Statuses) {
        let mut backends = Vec::new();
        let (tx, statuses) = mpsc::unbounded_channel();
        let mut all: Option<Sessions> = None;
        for p in processes {
            let (s, b) = session(p);
            backends.push(b);
            match &mut all {
                None => all = Some(Sessions::new(s, tx.clone())),
                Some(all) => all.push(s),
            }
        }
        let mut all = all.expect("one at least");
        all.before_frame();
        (all, backends.try_into().ok().expect("as many"), statuses)
    }

    type Statuses = mpsc::UnboundedReceiver<(u64, ConnectionStatus)>;

    const ALL: Duration = Duration::from_secs(60);

    fn press(all: &mut Sessions, keys: &str) {
        for k in parse_keys(keys).unwrap() {
            all.before_frame();
            all.app().handle_key(k);
        }
    }

    fn screen(all: &mut Sessions) -> String {
        all.before_frame();
        render_text(all.app(), 140, 40)
    }

    fn said(all: &mut Sessions) -> String {
        all.app().message.as_ref().map(|(m, _)| m.clone()).unwrap_or_default()
    }

    fn filter(all: &mut Sessions) -> String {
        all.app().filter_input.value().to_string()
    }

    /// Each app is captured while another is on the screen, and comes back as it was left.
    #[tokio::test]
    async fn an_app_comes_back_as_it_was_left_with_what_came_meanwhile() {
        let (mut all, [mut a, mut b], _s) = sessions(["com.example.shop", "com.example.maps"]);
        a.runs(12);
        assert!(all.take_waiting(ALL), "it shows");
        screen(&mut all);
        press(&mut all, "/method:GET<CR>gjj<CR>");
        screen(&mut all);
        press(&mut all, "<Tab>");
        let left = (all.app().selected, all.app().detail_open, all.app().focus, filter(&mut all));
        assert!(left.0.is_some() && left.1 && left.3 == "method:GET", "{left:?}");
        let before = all.app().store.len();

        all.show(1);
        assert_eq!((all.id(), all.app().store.len(), filter(&mut all).as_str()), (1, 0, ""));
        press(&mut all, "2");
        a.runs(10);
        b.runs(3);
        assert!(all.take_waiting(ALL));
        all.before_frame();
        let line = |all: &mut Sessions, i: usize| {
            let a = &all.app().attached[i];
            (a.requests, a.new)
        };
        let (had, new) = line(&mut all, 0);
        assert!(new > 0 && had == before + new, "{had} requests, {new} new, {before} before");
        assert_eq!(line(&mut all, 1).1, 0, "the one on the screen has none that are new");

        all.show(0);
        assert_eq!(said(&mut all), format!("{new} new requests since you left"));
        let now = (all.app().selected, all.app().detail_open, all.app().focus, filter(&mut all));
        assert_eq!(now, left);
        assert_eq!(all.app().view, View::Connections);
        all.show(1);
        assert_eq!(all.app().view, View::Threads);
        assert_eq!(said(&mut all), "", "nothing came");
    }

    /// Data that another app sends while this one is on the screen draws no frame, unless the list
    /// shows its count.
    #[tokio::test]
    async fn only_what_shows_is_drawn() {
        let (mut all, [_a, mut b], _s) = sessions(["com.example.shop", "com.example.maps"]);
        b.runs(3);
        assert!(!all.take_waiting(ALL));
        press(&mut all, "<C-t>l");
        b.runs(3);
        assert!(all.take_waiting(ALL));
        assert!(screen(&mut all).contains("requests · "), "the new ones are counted");
    }

    /// A busy app does not hold the others up, and each batch goes to its own session.
    #[tokio::test]
    async fn the_apps_take_turns() {
        let (mut all, [mut a, mut b], _s) = sessions(["com.example.shop", "com.example.maps"]);
        for _ in 0..20 {
            a.runs(1);
        }
        b.runs(1);
        let mut order = Vec::new();
        for _ in 0..3 {
            let (id, batch) = all.next().await;
            all.take(id, batch);
            order.push(id);
        }
        assert_eq!(order, [0, 1, 0]);
        // no time at all is still a batch of each
        b.runs(1);
        let waiting = b.events.capacity();
        all.take_waiting(Duration::ZERO);
        assert_eq!(b.events.capacity(), waiting + 1);
        // the end of one's backends leaves the other's
        drop(b);
        all.take_waiting(ALL);
        assert!(all.any_live());
        drop(a);
        all.take_waiting(ALL);
        assert!(!all.any_live());
    }

    #[tokio::test]
    async fn a_status_goes_to_its_own_app() {
        let (mut all, [a, b], mut statuses) = sessions(["com.example.shop", "com.example.maps"]);
        assert_eq!(all.app().state().0, State::Waiting);
        b.status.send_replace(ConnectionStatus::Failed("no".into()));
        let (id, status) = statuses.recv().await.unwrap();
        all.connection(id, status);
        all.before_frame();
        let states: Vec<State> = all.app().attached.iter().map(|a| a.state).collect();
        assert_eq!(states, [State::Waiting, State::Failed]);
        // one that was detached meanwhile
        all.connection(7, ConnectionStatus::Live(String::new()));
        drop(a);
    }

    /// An app is attached once: picked again it comes to the screen, and its capture starts over
    /// when that ended.
    #[tokio::test]
    async fn a_picked_app_gets_a_session_once() {
        let (mut all, [mut a], _s) = sessions(["com.example.shop"]);
        a.runs(2);
        all.take_waiting(ALL);
        all.app().split_pct = 71;
        press(&mut all, "4");
        let mut backends = Vec::new();
        let mut start = |p: Picked| {
            let (s, b) = session(&p.process);
            backends.push(b);
            s
        };
        all.picked(app_of("com.example.maps"), &mut start);
        assert_eq!((all.id(), all.app().split_pct, all.app().view), (1, 71, View::Connections), "it looks the same");
        assert_eq!(said(&mut all), "attaching to com.example.maps · Ctrl+t l lists the attached apps");
        let shop = app_of("com.example.shop");
        all.picked(shop.clone(), &mut start);
        assert_eq!((all.id(), all.app().view), (0, View::Logdawg), "as it was left");
        assert!(a.again.try_recv().is_err(), "it is captured");
        all.picked(shop.clone(), &mut start);
        assert_eq!(said(&mut all), "com.example.shop is the app on the screen");
        all.connection(0, ConnectionStatus::Detached("another traffic-police took over".into()));
        all.picked(shop.clone(), &mut start);
        assert_eq!(a.again.try_recv(), Ok(shop));
        // the other one never answered
        all.picked(app_of("com.example.maps"), &mut start);
        assert_eq!(backends.len(), 1);
        assert_eq!(backends[0].again.try_recv(), Ok(app_of("com.example.maps")));
    }

    /// A detached app's backends stop, for what they talk to is gone; the others stay as they are.
    #[tokio::test]
    async fn detaching_ends_a_session() {
        let (mut all, [a, mut b, c], _s) = sessions(["com.example.shop", "com.example.maps", "com.example.pay"]);
        let memory = all.memory;
        assert_eq!(all.app().store.bodies().budget(), memory / 3);
        b.runs(3);
        all.take_waiting(ALL);
        press(&mut all, "<C-t>lj<Del>y");
        assert_eq!(all.app().ask.take(), Some(Ask::Detach(1)));
        all.detach(1);
        assert!(b.events.is_closed() && b.commands.is_closed());
        assert!(!a.events.is_closed() && !c.events.is_closed());
        assert_eq!((all.id(), said(&mut all)), (0, "detached com.example.maps".to_string()));
        assert_eq!(all.app().store.bodies().budget(), memory / 2);
        assert!(all.app().lists_apps(), "the list stays");
        // the one on the screen: the next takes its place, with the list
        all.detach(0);
        assert_eq!(all.id(), 2);
        assert!(all.app().lists_apps());
        let text = screen(&mut all);
        assert!(text.contains("com.example.pay") && !text.contains("com.example.maps"), "{text}");
        assert_eq!(all.app().store.bodies().budget(), memory);
        all.detach(2);
        assert_eq!(all.id(), 2, "the last one stays");
        assert!(!c.events.is_closed());
    }

    #[tokio::test]
    async fn the_projects_rules_are_every_apps() {
        let dir = std::env::temp_dir().join(format!("tp-sessions-rules-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("rules.toml");
        let write = |code: u16| {
            let text = format!(
                "version = 1\n[[rule]]\nid = \"r\"\n[rule.match]\nhost = \"x\"\n[[rule.action]]\ntype = \"status\"\ncode = {code}\n"
            );
            std::fs::write(&path, text).unwrap();
            traffic_police_core::rules::load(&path)
        };
        let (mut all, [mut a, mut b], _s) = sessions(["com.example.shop", "com.example.maps"]);
        assert_eq!(all.rules_file(), None);
        // the app on the screen made the file: the other one gets it too
        let first = write(500);
        assert!(first.is_valid(), "{:?}", first.problems);
        all.app().rules_dir = Some(dir.clone());
        all.app().rules_reloaded(first);
        assert_eq!(all.rules_file(), Some(path.clone()));
        let rules = |b: &mut Backend| match b.commands.try_recv() {
            Ok(BackendCommand::SetRules(r)) => r,
            other => panic!("{other:?}"),
        };
        assert_eq!(rules(&mut a), rules(&mut b));
        assert_eq!(all.get(1).unwrap().rules_path(), Some(path.clone()));
        // changed on disk
        let second = write(503);
        all.rules_reloaded(&second);
        assert_eq!((rules(&mut a), rules(&mut b)), (second.set.clone(), second.set));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Quitting waits for files that apps which are not on the screen write, too.
    #[tokio::test]
    async fn quitting_waits_for_the_files_of_all_apps() {
        let writes = |all: &mut Sessions, id: u64, name: &str| {
            let export = Exporting { path: name.into(), cancel: Arc::new(AtomicBool::new(false)) };
            all.get(id).unwrap().exports.push(export);
        };
        let ok = || Ok("wrote 3 requests".to_string());
        let apps = ["com.example.shop", "com.example.maps"];
        let (mut all, _b, _s) = sessions(apps);
        writes(&mut all, 1, "maps.har");
        press(&mut all, ":q<CR>");
        assert!(!all.quits());
        assert_eq!(said(&mut all), "quitting once maps.har is written · quit again to stop it and quit now");
        all.finish_export(1, Path::new("maps.har"), ok());
        assert_eq!(said(&mut all), "wrote 3 requests to maps.har");
        assert!(all.quits());

        // files of both; the first one to end is the one on the screen
        let (mut all, _b, _s) = sessions(apps);
        writes(&mut all, 0, "shop.har");
        writes(&mut all, 1, "maps.har");
        press(&mut all, ":q<CR>");
        assert!(!all.quits());
        all.finish_export(0, Path::new("shop.har"), ok());
        assert!(!all.quits(), "maps.har is still written");
        // the other app comes to the screen meanwhile
        all.show(1);
        assert!(!all.quits());
        all.finish_export(1, Path::new("maps.har"), Err("maps.har: the disk is full".into()));
        assert!(!all.quits());
        assert_eq!(said(&mut all), "maps.har: the disk is full · so not quitting yet");

        // one of another app that fails is said here, and quitting waits for an answer to it
        let (mut all, _b, _s) = sessions(apps);
        writes(&mut all, 1, "maps.har");
        press(&mut all, ":q<CR>");
        assert!(!all.quits());
        all.finish_export(1, Path::new("maps.har"), Err("maps.har: the disk is full".into()));
        assert_eq!(said(&mut all), "maps.har: the disk is full · so not quitting yet");
        assert!(!all.quits());
        press(&mut all, ":q<CR>");
        assert!(all.quits());

        // a second quit does not wait: the files are stopped
        let (mut all, _b, _s) = sessions(apps);
        writes(&mut all, 1, "maps.har");
        press(&mut all, ":q<CR>");
        assert!(!all.quits());
        press(&mut all, ":q<CR>");
        assert!(all.quits());
        let stopped = all.get(1).unwrap().exports[0].cancel.clone();
        all.stop();
        assert!(stopped.load(std::sync::atomic::Ordering::Relaxed));
    }
}
