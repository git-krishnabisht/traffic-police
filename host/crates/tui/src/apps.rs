//! The attached apps (`Ctrl+t l`, ARCHITECTURE.md §5.12): each has a session of its own
//! (`sessions.rs`), and this box lists them, with what each does and what came in since it was
//! left. Enter goes to one, which is as it was left: its view, filter, open request and place in
//! the list. Below them are the other apps on the devices that can be attached, and Enter attaches
//! one.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::Span;
use traffic_police_core::backend::ConnectionStatus;

use crate::actions::Action;
use crate::app::{App, Overlay};
use crate::cells::{cols, pad, truncate, truncate_start};
use crate::dialog;
use crate::picker::{Attach, Offer, Picked};
use crate::scroll::Scroll;
use crate::theme::Theme;
use crate::ui::{scroll_bar, text};

/// How a session stands: its header says it, and its line in the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Live,
    Paused,
    /// For the device, or for the app to start.
    Waiting,
    Detached,
    Failed,
    /// The view stands still, the capture goes on.
    Frozen,
    /// An opened file.
    Replay,
}

impl State {
    pub fn label(self) -> &'static str {
        match self {
            State::Live => "LIVE",
            State::Paused => "PAUSED",
            State::Waiting => "WAITING",
            State::Detached => "DETACHED",
            State::Failed => "FAILED",
            State::Frozen => "FROZEN",
            State::Replay => "REPLAY",
        }
    }

    pub(crate) fn style(self, t: &Theme) -> Style {
        match self {
            State::Live => t.ok(),
            State::Paused | State::Waiting => t.warn(),
            State::Detached | State::Failed => t.error(),
            State::Frozen | State::Replay => t.accent(),
        }
    }

    /// The state with its dot, as the header and the list show it.
    pub(crate) fn span(self, t: &Theme) -> Span<'static> {
        Span::styled(format!("● {}", self.label()), self.style(t).add_modifier(Modifier::BOLD))
    }
}

/// The app a session watches, as it was asked for: until it answers, nothing else names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Watched {
    /// The device; none: the only one there is.
    pub serial: Option<String>,
    /// The process's name.
    pub process: String,
}

/// An attached app, for its line in the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attached {
    /// Its session.
    pub id: u64,
    /// Its device, by its serial and as it is shown.
    pub serial: Option<String>,
    pub device: String,
    pub process: String,
    /// The process it runs in now.
    pub pid: Option<u32>,
    pub state: State,
    pub requests: usize,
    /// How many of them came since it was left.
    pub new: usize,
    /// A file is being written from it.
    pub writes: bool,
    /// Its session is kept: once it is attached again, it goes on.
    pub kept: bool,
}

/// An app that can be attached, for its line in the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offered {
    pub app: Picked,
    /// Its device, as it is shown.
    pub device: String,
    /// Android froze it in the background: its capture starts once it is opened.
    pub frozen: bool,
}

impl Offered {
    /// What its line says of it, where an attached app's has its state.
    fn note(&self, t: &Theme) -> Span<'static> {
        let (what, style) = match (self.frozen, self.app.capturing) {
            (true, _) => ("◐ frozen by Android", t.warn()),
            (false, true) => ("● capture running", t.ok()),
            (false, false) => ("○ no capture yet", t.dim()),
        };
        Span::styled(what, style)
    }
}

/// What is asked of the event loop, which has the sessions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ask {
    /// The device and app picker (`A`), to attach another app.
    Pick,
    /// This session on the screen.
    Show(u64),
    /// Another app, attached.
    Attach(Picked),
    /// This session's end.
    Detach(u64),
}

impl Attached {
    /// Whether it is this process. (Without a serial it is on the only device.)
    pub(crate) fn is(&self, serial: &str, process: &str) -> bool {
        self.process == process && self.serial.as_ref().is_none_or(|s| s == serial)
    }
}

/// `1 request`, `2 requests`.
pub(crate) fn requests(n: usize) -> String {
    format!("{n} request{}", if n == 1 { "" } else { "s" })
}

/// The list, while it is open.
#[derive(Debug, Clone, Default)]
pub struct AppList {
    /// The line the cursor is on, over both groups.
    pub cursor: usize,
    /// The part of the lines on screen.
    list: Scroll,
    /// The apps that can be attached, those that are too, or why none can be found; none while
    /// they are looked for.
    offer: Option<Offer>,
    /// The session to end, while that is asked.
    detaching: Option<u64>,
}

impl App {
    /// How the session stands, and what its backend says about it.
    pub fn state(&self) -> (State, Option<&str>) {
        let source = self.view_store().current_source();
        // a live backend's own account of the connection comes first
        match &self.connection {
            _ if self.is_frozen() => (State::Frozen, None),
            _ if self.replay.is_some() => (State::Replay, self.replay.as_deref()),
            Some(ConnectionStatus::Failed(m)) => (State::Failed, Some(m)),
            Some(ConnectionStatus::Waiting(m)) => (State::Waiting, Some(m)),
            Some(ConnectionStatus::Detached(m)) => (State::Detached, Some(m)),
            _ if source.is_none() => (State::Waiting, None),
            _ if source.is_some_and(|s| s.ended.is_some()) => (State::Detached, None),
            _ if !self.recording => (State::Paused, None),
            _ => (State::Live, None),
        }
    }

    /// The session's device and process: what answered, or what is waited for.
    fn watched(&self) -> (Option<&str>, Option<&str>) {
        match (self.store.current_source(), &self.target) {
            (Some(s), _) => (s.serial.as_deref(), Some(&s.process)),
            (None, Some(w)) => (w.serial.as_deref(), Some(&w.process)),
            (None, None) => (None, None),
        }
    }

    /// The session's device, to open the picker on.
    pub(crate) fn serial(&self) -> Option<String> {
        self.watched().0.map(str::to_string)
    }

    /// Whether this process is the session's app. (Without a serial that is on the only device.)
    pub(crate) fn watches(&self, serial: &str, process: &str) -> bool {
        let (on, name) = self.watched();
        name == Some(process) && on.is_none_or(|s| s == serial)
    }

    /// Whether the app is captured, also while its connection comes back by itself.
    pub(crate) fn captures(&self) -> bool {
        let over = matches!(self.connection, Some(ConnectionStatus::Failed(_) | ConnectionStatus::Detached(_)));
        !over && self.store.current_source().is_some_and(|s| s.ended.is_none())
    }

    /// The session's line in the list; `seen`: how many requests it had when it was left.
    pub(crate) fn attached_as(&self, id: u64, seen: usize) -> Attached {
        let source = self.store.current_source();
        let (serial, process) = self.watched();
        let nothing = if self.replay.is_some() { "an opened file" } else { "the app" };
        Attached {
            id,
            serial: serial.map(str::to_string),
            device: source.map_or_else(|| serial.unwrap_or_default().to_string(), |s| s.device_label.clone()),
            process: process.unwrap_or(nothing).to_string(),
            pid: source.filter(|s| s.ended.is_none()).map(|s| s.pid),
            state: self.state().0,
            requests: self.store.len(),
            new: self.store.len().saturating_sub(seen),
            writes: !self.exports.is_empty(),
            kept: self.saved.is_some(),
        }
    }

    /// The lines of the list: the attached apps, and the others that can be.
    fn listed(&self) -> (Vec<Attached>, Vec<Offered>) {
        let attached = match self.attached.is_empty() {
            // drawn without the event loop (`--dump-frame`): this one
            true => vec![self.attached_as(self.session, self.store.len())],
            false => self.attached.clone(),
        };
        let is_attached = |o: &Offered| attached.iter().any(|a| a.is(&o.app.serial, &o.app.process));
        let offered = self.apps.as_ref().and_then(|l| l.offer.as_ref());
        let offered = offered.into_iter().flatten().flatten().filter(|o| !is_attached(o)).cloned().collect();
        (attached, offered)
    }

    pub(crate) fn open_apps(&mut self) {
        let cursor = self.attached.iter().position(|a| a.id == self.session).unwrap_or(0);
        self.apps = Some(AppList { cursor, ..AppList::default() });
        self.overlay = Overlay::Apps;
    }

    /// Whether the list is open (also while it asks whether to detach one).
    pub(crate) fn lists_apps(&self) -> bool {
        matches!(self.overlay, Overlay::Apps | Overlay::ConfirmDetach)
    }

    /// The apps that can be attached now, or why none can be found. The cursor stays on its app,
    /// also when that has started again meanwhile.
    pub fn apps_offered(&mut self, offer: Offer) {
        let (attached, before) = self.listed();
        let Some(list) = &mut self.apps else { return };
        let on = list.cursor.checked_sub(attached.len()).and_then(|i| before.get(i));
        list.offer = Some(offer);
        let now = self.listed().1;
        let Some(list) = &mut self.apps else { return };
        if let Some(Offered { app: on, .. }) = on {
            let of_it = |o: &Offered| (&o.app.serial, &o.app.process) == (&on.serial, &on.process);
            let same = now.iter().position(|o| of_it(o) && o.app.pid == on.pid);
            if let Some(i) = same.or_else(|| now.iter().position(of_it)) {
                list.cursor = attached.len() + i;
            }
        }
        list.cursor = list.cursor.min(attached.len() + now.len() - 1);
    }

    /// Whether the cursor is on an app that is not attached, which Enter attaches.
    pub(crate) fn on_offered(&self) -> bool {
        self.apps.as_ref().is_some_and(|l| l.cursor >= self.attached.len().max(1))
    }

    /// A key while the list is open.
    pub(crate) fn apps_key(&mut self, k: KeyEvent) {
        let (attached, offered) = self.listed();
        let last = attached.len() + offered.len() - 1;
        let Some(list) = &mut self.apps else { return self.close_dialog() };
        let (page, half) = (list.list.page(), (list.list.view / 2).max(1));
        // an app's own number first, as in the menus
        if let KeyCode::Char(c @ '1'..='9') = k.code
            && !k.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            let i = usize::from(c as u8 - b'1');
            if i <= last {
                self.choose_app(i);
            }
            return;
        }
        match self.keymap.action(&k) {
            Some(Action::Back | Action::Quit | Action::Apps) => self.close_dialog(),
            Some(Action::Up) => list.cursor = if list.cursor == 0 { last } else { list.cursor - 1 },
            Some(Action::Down) => list.cursor = if list.cursor >= last { 0 } else { list.cursor + 1 },
            Some(Action::Top) => list.cursor = 0,
            Some(Action::Bottom) => list.cursor = last,
            Some(Action::PageUp) => list.cursor = list.cursor.saturating_sub(page),
            Some(Action::PageDown) => list.cursor = (list.cursor + page).min(last),
            Some(Action::HalfPageUp) => list.cursor = list.cursor.saturating_sub(half),
            Some(Action::HalfPageDown) => list.cursor = (list.cursor + half).min(last),
            Some(Action::Activate) => {
                let i = list.cursor;
                self.choose_app(i);
            }
            Some(Action::SwitchApp) => {
                self.close_dialog();
                self.run(Action::SwitchApp);
            }
            Some(Action::RemoveItem) => self.detach_chosen(),
            _ => {}
        }
    }

    /// The wheel over the list.
    pub(crate) fn apps_wheel(&mut self, by: isize) {
        let (attached, offered) = self.listed();
        if let Some(list) = &mut self.apps {
            list.cursor = dialog::step(list.cursor, by, attached.len() + offered.len());
        }
    }

    /// Goes to the `i`th app of the list; one that is not attached yet is.
    pub(crate) fn choose_app(&mut self, i: usize) {
        let (attached, offered) = self.listed();
        self.close_dialog();
        if let Some(a) = attached.get(i) {
            // this one is on the screen already
            self.ask = (a.id != self.session).then_some(Ask::Show(a.id));
        } else if let Some(o) = offered.get(i - attached.len()) {
            self.ask = Some(Ask::Attach(o.app.clone()));
        }
    }

    /// Detaches the app the cursor is on; asks first when that discards requests.
    fn detach_chosen(&mut self) {
        let (attached, _) = self.listed();
        let Some(list) = &mut self.apps else { return };
        let Some(a) = attached.get(list.cursor) else {
            return self.flash("this app is not attached");
        };
        if attached.len() == 1 {
            let quits = self.keymap.note(Action::Quit, "quits");
            return self.flash(format!("the only attached app stays{quits}"));
        }
        if a.writes {
            return self.flash(format!("a file is being written from {}: detach it after that", a.process));
        }
        if a.requests == 0 || a.kept {
            self.ask = Some(Ask::Detach(a.id));
            return;
        }
        list.detaching = Some(a.id);
        self.overlay = Overlay::ConfirmDetach;
    }

    /// The question before an app with requests is detached: the box's title, what it asks, and
    /// what yes and no do.
    pub(crate) fn detach_question(&self) -> Option<[String; 4]> {
        let id = self.apps.as_ref()?.detaching?;
        let (attached, _) = self.listed();
        let a = attached.iter().find(|a| a.id == id)?;
        let asks = match a.requests {
            1 => "Discard its only request?".to_string(),
            n => format!("Discard its {n} requests?"),
        };
        Some([format!("Detach {}", a.process), asks, "detach it".into(), "keep it".into()])
    }

    /// The answer to it. The list stays open.
    pub(crate) fn detach_answered(&mut self, yes: bool) {
        self.overlay = Overlay::Apps;
        let id = self.apps.as_mut().and_then(|l| l.detaching.take());
        if yes {
            self.ask = id.map(Ask::Detach);
        }
    }
}

/// A line of the box.
enum Shown<'a> {
    /// The `i`th that can be chosen.
    Attached(usize, &'a Attached),
    Offered(usize, &'a Offered),
    /// Between the groups: what the next ones are, or why there are none.
    Says(String),
}

/// The devices of the list: the serial of each, and its name there.
struct Devices(Vec<(Option<String>, String)>);

impl Devices {
    fn of(attached: &[Attached], offered: &[Offered]) -> Devices {
        let mut all: Vec<(Option<String>, String)> = Vec::new();
        let of_attached = attached.iter().map(|a| (a.serial.as_ref(), &a.device)).filter(|(_, name)| !name.is_empty());
        for (serial, name) in of_attached.chain(offered.iter().map(|o| (Some(&o.app.serial), &o.device))) {
            match all.iter_mut().find(|(s, _)| s.as_ref() == serial) {
                // an attached app's goes by its serial until the app answered
                Some((serial, known)) if serial.as_ref() == Some(known) => *known = name.clone(),
                Some(_) => {}
                None => all.push((serial.cloned(), name.clone())),
            }
        }
        // among several the model is enough, unless two are the same
        if all.len() > 1 {
            let model = |name: &str| name.split(" [").next().unwrap_or_default().to_string();
            let models: Vec<String> = all.iter().map(|(_, name)| model(name)).collect();
            for (i, (_, name)) in all.iter_mut().enumerate() {
                if models.iter().filter(|m| **m == models[i]).count() == 1 {
                    *name = models[i].clone();
                }
            }
        }
        Devices(all)
    }

    fn name(&self, serial: Option<&str>) -> &str {
        self.0.iter().find(|(s, _)| s.as_deref() == serial).map_or("", |(_, name)| name)
    }
}

/// `128 requests · 3 new`.
fn count(a: &Attached, t: &Theme) -> Vec<Span<'static>> {
    let mut spans = vec![Span::styled(requests(a.requests), t.text())];
    if a.new > 0 {
        spans.push(Span::styled(format!(" · {} new", a.new), t.accent()));
    }
    spans
}

pub(crate) fn draw(app: &mut App, area: Rect, buf: &mut Buffer) {
    let (attached, offered) = app.listed();
    let Some(mut list) = app.apps.take() else { return };
    let t = app.theme.clone();

    let mut lines: Vec<Shown> = attached.iter().enumerate().map(|(i, a)| Shown::Attached(i, a)).collect();
    let above = lines.len();
    if let Some(attach) = &app.others {
        lines.push(Shown::Says(String::new()));
        lines.push(Shown::Says(match (&list.offer, attach) {
            (None, _) => "Looking for other apps…".into(),
            (Some(Err(why)), _) => why.clone(),
            (Some(Ok(_)), _) if !offered.is_empty() => "Ready to attach".into(),
            (_, Attach::Agent) => "No other debuggable app is running: open one to attach it".into(),
            (_, Attach::Flutter) => "No other Flutter app is running: open one to attach it".into(),
            (_, Attach::Not(_)) => "No other app runs capture now".into(),
        }));
        lines.extend(offered.iter().enumerate().map(|(i, o)| Shown::Offered(above + i, o)));
    }

    // the columns: a number, the process, its pid, its device when there are several, its state
    // and its requests (or what there is to say of one that is not attached)
    const KEY_W: usize = 3;
    const STATE_W: usize = 10;
    const PID_W: usize = 9;
    let devices = Devices::of(&attached, &offered);
    let width = |names: &mut dyn Iterator<Item = &String>| names.map(|s| cols(s)).max().unwrap_or(0);
    let device_w = if devices.0.len() > 1 { width(&mut devices.0.iter().map(|(_, name)| name)) } else { 0 };
    let counts: Vec<Vec<Span>> = attached.iter().map(|a| count(a, &t)).collect();
    let count_w = counts.iter().map(|c| c.iter().map(|s| cols(&s.content)).sum::<usize>()).max().unwrap_or(0);
    let note_w = offered.iter().map(|o| cols(&o.note(&t).content)).max().unwrap_or(0);
    let gaps = 2 * if device_w > 0 { 3 } else { 2 };
    let others = KEY_W + PID_W + device_w + (STATE_W + 2 + count_w).max(note_w) + gaps;
    let name_w = width(&mut attached.iter().map(|a| &a.process).chain(offered.iter().map(|o| &o.app.process)));
    let says_w = lines.iter().map(|l| if let Shown::Says(s) = l { cols(s) } else { 0 }).max().unwrap_or(0);
    let w = (name_w + others).max(says_w).max(48) + 4;
    let w = w.min(usize::from(area.width.saturating_sub(8)));
    let name_w = name_w.min((w - 4).saturating_sub(others));

    // it opens in the middle, and grows down from there when others are found
    let first = dialog::centered(area, w as u16, (lines.len() - offered.len() + 2) as u16);
    let height = (lines.len() + 2).min(usize::from(area.bottom().saturating_sub(first.y + 1)));
    let r = Rect { height: (height as u16).max(first.height), ..first };
    let inner = dialog::open(app, buf, r, "Attached apps");
    if let [(_, device)] = devices.0.as_slice() {
        dialog::note(buf, r, &t, truncate(device, usize::from(r.width.saturating_sub(6))));
    }

    let at = |i: usize| lines.iter().position(|l| matches!(l, Shown::Attached(k, _) | Shown::Offered(k, _) if *k == i));
    list.list.to_cursor();
    let top = list.list.fit(at(list.cursor).unwrap_or(0), lines.len(), usize::from(inner.height));
    for (y, line) in (inner.top()..inner.bottom()).zip(lines.iter().skip(top)) {
        let (i, name, pid, device, stands) = match line {
            Shown::Says(what) => {
                text(buf, inner.x, y, inner.width, vec![Span::styled(what.clone(), t.dim())]);
                continue;
            }
            Shown::Attached(i, a) => {
                let state = a.state.span(&t);
                let mut stands = vec![Span::styled(pad(&state.content, STATE_W + 2), state.style)];
                stands.extend(counts[*i].iter().cloned());
                (*i, &a.process, a.pid, devices.name(a.serial.as_deref()), stands)
            }
            Shown::Offered(i, o) => {
                (*i, &o.app.process, Some(o.app.pid), devices.name(Some(&o.app.serial)), vec![o.note(&t)])
            }
        };
        let ground = dialog::choice(app, buf, inner, y, i, i == list.cursor);
        let number = if i < 9 { (i + 1).to_string() } else { String::new() };
        // the one on the screen stands out
        let shown = attached.get(i).is_some_and(|a| a.id == app.session);
        let mut spans = vec![
            Span::styled(pad(&number, KEY_W), t.heading(true)),
            Span::styled(pad(&truncate_start(name, name_w), name_w + 2), if shown { t.title() } else { t.text() }),
            Span::styled(pad(&pid.map(|p| format!("pid {p}")).unwrap_or_default(), PID_W + 2), t.dim()),
        ];
        if device_w > 0 {
            spans.push(Span::styled(pad(device, device_w + 2), t.dim()));
        }
        spans.extend(stands);
        for s in &mut spans {
            s.style = s.style.patch(ground);
        }
        text(buf, inner.x, y, inner.width, spans);
    }
    scroll_bar(buf, r, &t, true, list.list.shown());
    app.apps = Some(list);
}
