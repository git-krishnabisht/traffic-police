//! The device and process pickers (ARCHITECTURE.md §5.12): `traffic-police` without a target
//! lists devices, then the chosen device's debuggable processes, marking the ones that already
//! run the capture runtime. The others can be picked too when attach mode is possible: the
//! agent is then attached to them.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crossterm::event::{
    Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use tokio::sync::mpsc;
use tokio_stream::StreamExt;
use traffic_police_adb::{Adb, Device, TransportId, quote};

use crate::actions::{Action, Keymap};
use crate::app::{DOUBLE_CLICK, WHEEL_ROWS};
use crate::cells::{draw_line, pad};
use crate::palette::{CommandLine, command_line_key};
use crate::scroll::Scroll;
use crate::theme::Theme;
use crate::{terminal, ui};

/// The process the user chose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picked {
    pub serial: String,
    pub package: String,
    pub process: String,
    pub pid: u32,
    /// It runs the capture runtime already (the library, or an agent attached before); if not,
    /// the agent is to be attached.
    pub capturing: bool,
}

#[derive(Debug, Clone)]
struct ProcessRow {
    pid: u32,
    name: String,
    package: String,
    capturing: bool,
    /// Held by Android's cached-apps freezer.
    frozen: bool,
    arch: Option<String>,
}

enum Snapshot {
    /// "Android 16 · API 36", read once per device.
    About(TransportId, String),
    Processes(TransportId, Result<Vec<ProcessRow>, String>),
}

async fn about(adb: &Adb, id: TransportId) -> Option<String> {
    let out = adb.shell(id, "getprop ro.build.version.release; getprop ro.build.version.sdk").await.ok()?;
    let text = out.stdout_text();
    let mut lines = text.lines().map(str::trim);
    let (release, sdk) = (lines.next()?, lines.next()?);
    Some(format!("Android {release} · API {sdk}"))
}

/// Runs the pickers; `None` when the user quits. `attach`: whether a process without the
/// capture runtime can be picked (the agent is then attached to it), or why not. The keys are
/// the user's (`[keymap]`): up, down, top, bottom, the page keys, open, back and quit.
pub async fn pick(
    adb: Adb,
    theme: Theme,
    keymap: &Keymap,
    attach: Result<(), String>,
) -> anyhow::Result<Option<Picked>> {
    terminal::install_panic_hook();
    let mut term = terminal::setup()?;
    // dropping `term` puts the terminal back
    run(&mut term, adb, theme, keymap, attach, None).await
}

/// The pickers inside a session, on its screen (`A`: another app to inspect), opened on the
/// session's device (`serial`) when it is online; `None` when the user goes back to the session
/// (`Esc` at the devices, or `:q`).
pub(crate) async fn pick_in_session(
    term: &mut terminal::Term,
    adb: Adb,
    theme: Theme,
    keymap: &Keymap,
    attach: Result<(), String>,
    serial: Option<String>,
) -> anyhow::Result<Option<Picked>> {
    run(term, adb, theme, keymap, attach, Some(serial)).await
}

/// Which packages are debuggable, asked of `run-as` once each. On userdebug builds (many
/// emulator images) Android runs every app with JDWP, so the process list calls them all
/// debuggable; neither mode can capture the ones `run-as` refuses. With `run-as` disabled on the
/// device, every package counts.
async fn learn_debuggable(adb: &Adb, id: TransportId, packages: &[&str], known: &mut HashMap<String, bool>) {
    let unknown: Vec<&str> = packages.iter().copied().filter(|p| !known.contains_key(*p)).collect();
    if unknown.is_empty() {
        return;
    }
    let list: Vec<String> = unknown.iter().map(|p| quote(p)).collect();
    let cmd = format!(
        "[ \"$(getprop ro.boot.disable_runas)\" = 1 ] && echo '*' && exit 0; for p in {}; do run-as \"$p\" true >/dev/null 2>&1 && echo \"$p\"; done; true",
        list.join(" ")
    );
    let Ok(out) = adb.shell(id, &cmd).await else { return };
    let text = out.stdout_text();
    let yes: Vec<&str> = text.lines().map(str::trim).collect();
    for p in unknown {
        known.insert(p.to_string(), yes.contains(&"*") || yes.contains(&p));
    }
}

/// What the picker remembers about a device between refreshes.
#[derive(Default)]
struct Known {
    /// package → debuggable (`run-as` works)
    debuggable: HashMap<String, bool>,
    /// pid → whether its capture socket answered, and when it was asked: where the device hides
    /// its socket list, each process's socket is probed by name (a "no" is asked again later,
    /// since the agent can start a runtime in a running process)
    probed: HashMap<u32, (bool, Instant)>,
}

/// How long a probe's "no runtime" stands.
const PROBE_AGAIN: Duration = Duration::from_secs(5);

/// The capture sockets on the device: its socket list, or where the shell may not read it, the
/// socket names of the debuggable processes, probed (each "yes" once per pid).
async fn find_sockets(
    adb: &Adb,
    id: TransportId,
    procs: &[traffic_police_adb::AppProcess],
    known: &mut Known,
) -> Result<Vec<traffic_police_adb::RuntimeSocket>, String> {
    match adb.runtime_sockets(id).await {
        Ok(s) => return Ok(s),
        Err(traffic_police_adb::AdbError::Unreadable(_)) => {}
        Err(e) => return Err(e.to_string()),
    }
    known.probed.retain(|pid, _| procs.iter().any(|p| p.pid == *pid));
    // only apps that run-as accepts can run capture (userdebug images list every app)
    let packages: Vec<String> = procs.iter().filter(|p| p.debuggable).map(package_of).collect();
    let packages: Vec<&str> = packages.iter().map(String::as_str).collect();
    learn_debuggable(adb, id, &packages, &mut known.debuggable).await;
    let mut found = Vec::new();
    for p in procs.iter().filter(|p| p.debuggable) {
        let package = package_of(p);
        if known.debuggable.get(&package) != Some(&true) {
            continue;
        }
        let name = traffic_police_adb::socket_name(&package, p.pid);
        let there = match known.probed.get(&p.pid) {
            Some((yes, at)) if *yes || at.elapsed() < PROBE_AGAIN => *yes,
            _ => {
                let yes = adb.probe_abstract(id, &name).await.unwrap_or(false);
                known.probed.insert(p.pid, (yes, Instant::now()));
                yes
            }
        };
        if there {
            found.push(traffic_police_adb::RuntimeSocket {
                name,
                package_part: traffic_police_adb::package_part(&package),
                pid: p.pid,
            });
        }
    }
    Ok(found)
}

/// The package a process belongs to: as `track-app` names it, else from the process name.
fn package_of(p: &traffic_police_adb::AppProcess) -> String {
    match p.package_names.first() {
        Some(package) => package.clone(),
        None => p.process_name.as_deref().unwrap_or_default().split(':').next().unwrap_or_default().to_string(),
    }
}

async fn fetch_processes(adb: &Adb, id: TransportId, known: &mut Known) -> Result<Vec<ProcessRow>, String> {
    let features = adb.device_features(id).await.map_err(|e| e.to_string())?;
    let procs = adb.app_processes(id, &features).await.map_err(|e| e.to_string())?;
    let sockets = find_sockets(adb, id, &procs, known).await?;
    let debuggable = &mut known.debuggable;
    let mut rows: Vec<ProcessRow> = procs
        .into_iter()
        .filter(|p| p.debuggable)
        .map(|p| {
            let name = p.process_name.clone().unwrap_or_else(|| format!("pid {}", p.pid));
            let package = package_of(&p);
            let capturing = sockets.iter().any(|s| s.pid == p.pid);
            ProcessRow { pid: p.pid, name, package, capturing, frozen: false, arch: p.architecture }
        })
        .collect();
    let packages: Vec<&str> = rows.iter().filter(|r| !r.capturing).map(|r| r.package.as_str()).collect();
    learn_debuggable(adb, id, &packages, debuggable).await;
    rows.retain(|r| r.capturing || debuggable.get(&r.package) != Some(&false));
    // a runtime socket whose process the tracker did not list
    for s in sockets {
        if !rows.iter().any(|r| r.pid == s.pid) {
            rows.push(ProcessRow {
                pid: s.pid,
                name: s.package_part.clone(),
                package: s.package_part.clone(),
                capturing: true,
                frozen: false,
                arch: None,
            });
        }
    }
    let pids: Vec<u32> = rows.iter().map(|r| r.pid).collect();
    if let Ok(frozen) = adb.frozen_pids(id, &pids).await {
        for r in &mut rows {
            r.frozen = frozen.contains(&r.pid);
        }
    }
    rows.sort_by(|a, b| b.capturing.cmp(&a.capturing).then(a.name.cmp(&b.name)));
    Ok(rows)
}

async fn run(
    term: &mut terminal::Term,
    adb: Adb,
    theme: Theme,
    keymap: &Keymap,
    attach: Result<(), String>,
    session: Option<Option<String>>,
) -> anyhow::Result<Option<Picked>> {
    // in a session: its device, to open on
    let in_session = session.is_some();
    let open_on = session.flatten();
    let mut stop = terminal::StopSignals::new()?;
    let (tx, mut rx) = mpsc::unbounded_channel::<Snapshot>();
    let (want_tx, mut want_rx) = mpsc::unbounded_channel::<Option<TransportId>>();
    // devices as adb reports them (pushed on every change)
    let mut device_watch = adb.watch_devices();
    // background refresh: each device's Android version once, while the devices are listed, and
    // the chosen device's processes every second (nothing is asked of a device not shown)
    let fetch_adb = adb.clone();
    let mut fetch_watch = device_watch.clone();
    let fetch_open_on = open_on.clone();
    let fetcher = tokio::spawn(async move {
        let mut device: Option<TransportId> = None;
        // the session's device was opened on (once; going back lists the devices)
        let mut opened = false;
        let mut asked = std::collections::HashSet::new();
        // per device: which packages are debuggable, which sockets answered
        let mut known: HashMap<TransportId, Known> = HashMap::new();
        loop {
            let online: Vec<(TransportId, String)> = match &*fetch_watch.borrow_and_update() {
                Some(Ok(list)) => {
                    list.iter().filter(|d| d.is_online()).map(|d| (d.transport_id, d.serial.clone())).collect()
                }
                _ => Vec::new(),
            };
            if device.is_none()
                && !opened
                && let Some((id, _)) = online.iter().find(|(_, s)| fetch_open_on.as_ref() == Some(s))
            {
                device = Some(*id);
                opened = true;
            }
            for (id, _) in online.into_iter().filter(|_| device.is_none()) {
                if asked.insert(id)
                    && let Some(text) = about(&fetch_adb, id).await
                    && tx.send(Snapshot::About(id, text)).is_err()
                {
                    return;
                }
            }
            if let Some(id) = device {
                let procs = fetch_processes(&fetch_adb, id, known.entry(id).or_default()).await;
                if tx.send(Snapshot::Processes(id, procs)).is_err() {
                    return;
                }
            }
            tokio::select! {
                w = want_rx.recv() => match w {
                    Some(d) => device = d,
                    None => return,
                },
                _ = fetch_watch.changed() => {}
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
        }
    });

    let mut input = EventStream::new();
    let mut picker = Picker::new(theme, keymap, attach, open_on, in_session);
    let picked = loop {
        term.draw(|f| picker.draw(f.area(), f.buffer_mut()))?;
        let step = tokio::select! {
            changed = device_watch.changed() => {
                if changed.is_err() {
                    break None;
                }
                let latest = device_watch.borrow_and_update().clone();
                latest.map_or(Step::Stay, |devices| picker.devices_are(devices))
            }
            snap = rx.recv() => match snap {
                Some(Snapshot::About(id, text)) => {
                    picker.abouts.insert(id, text);
                    Step::Stay
                }
                Some(Snapshot::Processes(id, processes)) => {
                    picker.processes_are(id, processes);
                    Step::Stay
                }
                None => break None,
            },
            signal = stop.recv() => {
                tracing::info!(?signal, "stopping in the picker");
                break None;
            }
            ev = input.next() => match ev {
                Some(Ok(Event::Key(k))) if k.kind != KeyEventKind::Release => picker.key(&k),
                Some(Ok(Event::Mouse(m))) => picker.mouse(&m),
                Some(Ok(_)) => Step::Stay,
                // the terminal is gone
                Some(Err(_)) | None => break None,
            },
        };
        match step {
            Step::Stay => {}
            Step::List(device) => {
                let _ = want_tx.send(device);
            }
            Step::Done(picked) => break picked,
        }
    };
    fetcher.abort();
    Ok(picked)
}

/// What the pickers show, and what the keys and the mouse do to it.
struct Picker<'a> {
    theme: Theme,
    /// The user's keys (`[keymap]`).
    keymap: &'a Keymap,
    /// Whether a process without the capture runtime can be picked (attach mode), or why not.
    attach: Result<(), String>,
    /// The device to open on: the session's.
    open_on: Option<String>,
    /// Inside a session (another app to inspect): `:q` and the devices' Esc go back to it.
    in_session: bool,
    /// adb answered.
    loaded: bool,
    devices: Result<Vec<Device>, String>,
    abouts: HashMap<TransportId, String>,
    /// The device whose processes are listed; none: the devices are.
    chosen: Option<Device>,
    /// A device was opened without asking, which is done once.
    auto_chosen: bool,
    processes: Option<Result<Vec<ProcessRow>, String>>,
    cursor: usize,
    /// The part of the list on screen.
    list: Scroll,
    message: Option<String>,
    /// A `:` command being typed (`:q` quits, as in Neovim).
    command: Option<String>,
    /// Where the rows of the list were drawn, from [`Scroll::top`] on.
    rows: Rect,
    last_click: Option<(Instant, usize)>,
}

/// What a key, a click or news from adb asks of the loop.
#[derive(Debug, PartialEq, Eq)]
enum Step {
    Stay,
    /// The processes of this device from now on; none: the devices.
    List(Option<TransportId>),
    /// Something was picked, or nothing.
    Done(Option<Picked>),
}

impl<'a> Picker<'a> {
    fn new(
        theme: Theme,
        keymap: &'a Keymap,
        attach: Result<(), String>,
        open_on: Option<String>,
        in_session: bool,
    ) -> Picker<'a> {
        Picker {
            theme,
            keymap,
            attach,
            open_on,
            in_session,
            loaded: false,
            devices: Ok(Vec::new()),
            abouts: HashMap::new(),
            chosen: None,
            auto_chosen: false,
            processes: None,
            cursor: 0,
            list: Scroll::default(),
            message: None,
            command: None,
            rows: Rect::default(),
            last_click: None,
        }
    }

    /// Rows in the list.
    fn len(&self) -> usize {
        match (&self.chosen, &self.processes, &self.devices) {
            (Some(_), Some(Ok(p)), _) => p.len(),
            (None, _, Ok(d)) => d.len(),
            _ => 0,
        }
    }

    /// The devices as adb lists them now. The cursor stays on its device, wherever that is in
    /// the list; with one online device, or the session's, its processes open at once (once).
    fn devices_are(&mut self, devices: Result<Vec<Device>, String>) -> Step {
        self.loaded = true;
        if self.chosen.is_none()
            && let (Ok(old), Ok(new)) = (&self.devices, &devices)
        {
            let on = old.get(self.cursor).map(|d| &d.serial);
            self.cursor = moved_to(self.cursor, new.len(), new.iter().position(|d| Some(&d.serial) == on));
        }
        self.devices = devices;
        if self.chosen.is_some() || self.auto_chosen {
            return Step::Stay;
        }
        let Ok(list) = &self.devices else { return Step::Stay };
        let mut online = list.iter().filter(|d| d.is_online());
        let start = match &self.open_on {
            Some(serial) => online.find(|d| d.serial == *serial),
            None => online.next().filter(|_| online.next().is_none()),
        };
        match start.cloned() {
            Some(d) => {
                self.auto_chosen = true;
                self.choose(d)
            }
            None => Step::Stay,
        }
    }

    /// A device's processes as they are now. They are read again every second, and the ones that
    /// capture come first: the cursor stays on its process, wherever that moves. (Until 0.5.2 it
    /// stayed on its row, and Enter could open the app that had just moved there.)
    fn processes_are(&mut self, id: TransportId, processes: Result<Vec<ProcessRow>, String>) {
        if self.chosen.as_ref().is_none_or(|d| d.transport_id != id) {
            return;
        }
        if let (Some(Ok(old)), Ok(new)) = (&self.processes, &processes) {
            let on = old.get(self.cursor).map(|p| p.pid);
            self.cursor = moved_to(self.cursor, new.len(), new.iter().position(|p| Some(p.pid) == on));
        }
        self.processes = Some(processes);
    }

    fn choose(&mut self, device: Device) -> Step {
        let id = device.transport_id;
        self.chosen = Some(device);
        self.show_from_the_top();
        Step::List(Some(id))
    }

    fn show_from_the_top(&mut self) {
        (self.processes, self.cursor, self.list, self.message) = (None, 0, Scroll::default(), None);
    }

    /// Opens the row the cursor is on: a device's processes, or the app.
    fn open(&mut self) -> Step {
        self.message = None;
        match (&self.chosen, &self.processes, &self.devices) {
            (None, _, Ok(devices)) => match devices.get(self.cursor) {
                Some(d) if d.is_online() => {
                    let d = d.clone();
                    return self.choose(d);
                }
                Some(d) => self.message = Some(format!("{} is {}", d.label(), d.state)),
                None => {}
            },
            (Some(device), Some(Ok(processes)), _) => match (processes.get(self.cursor), &self.attach) {
                (Some(p), Err(why)) if !p.capturing => {
                    self.message = Some(format!("{} does not run the traffic-police library. {why}", p.name));
                }
                (Some(p), _) => {
                    return Step::Done(Some(Picked {
                        serial: device.serial.clone(),
                        package: p.package.clone(),
                        process: p.name.clone(),
                        pid: p.pid,
                        capturing: p.capturing,
                    }));
                }
                (None, _) => {}
            },
            _ => {}
        }
        Step::Stay
    }

    fn key(&mut self, k: &KeyEvent) -> Step {
        let ctrl_c = k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL);
        // a `:` line being typed takes every key but Ctrl+C
        if self.command.is_some() && !ctrl_c {
            match command_line_key(&mut self.command, k) {
                CommandLine::Quit if self.keymap.colon_q() => return Step::Done(None),
                // `:q` turned off in `[keymap]`
                CommandLine::Quit => self.message = Some(way_out(self.keymap, self.in_session)),
                CommandLine::Unknown(c) => {
                    let quit = self.keymap.labels(Action::Quit).join(" or ");
                    let does = if self.in_session { "goes back to the session" } else { "quits" };
                    self.message = Some(format!(":{c} is not a command here ({quit} {does})"));
                }
                CommandLine::Editing => {}
            }
            return Step::Stay;
        }
        let action = self.keymap.action(k);
        // as in Neovim, Ctrl+C does not quit (nor `q`), unless `[keymap]` binds it: say what does
        if action.is_none() && (ctrl_c || (k.code == KeyCode::Char('q') && k.modifiers.is_empty())) {
            self.command = None;
            self.message = Some(way_out(self.keymap, self.in_session));
            return Step::Stay;
        }
        let last = self.len().saturating_sub(1);
        let (page, half) = (self.list.page(), (self.list.view / 2).max(1));
        self.list.to_cursor();
        match action {
            Some(Action::Quit) => return Step::Done(None),
            Some(Action::Palette) => (self.command, self.message) = (Some(String::new()), None),
            Some(Action::Up) => self.cursor = self.cursor.saturating_sub(1),
            Some(Action::Down) => self.cursor = (self.cursor + 1).min(last),
            Some(Action::Top) => self.cursor = 0,
            Some(Action::Bottom) => self.cursor = last,
            Some(Action::PageUp) => self.cursor = self.cursor.saturating_sub(page),
            Some(Action::PageDown) => self.cursor = (self.cursor + page).min(last),
            Some(Action::HalfPageUp) => self.cursor = self.cursor.saturating_sub(half),
            Some(Action::HalfPageDown) => self.cursor = (self.cursor + half).min(last),
            Some(Action::Activate | Action::Right) => return self.open(),
            _ if matches!(action, Some(Action::Back | Action::Left)) || k.code == KeyCode::Backspace => {
                if self.chosen.take().is_some() {
                    self.show_from_the_top();
                    return Step::List(None);
                }
                // in a session the devices' Esc goes back to it
                if self.in_session {
                    return Step::Done(None);
                }
            }
            _ => {}
        }
        Step::Stay
    }

    /// The mouse, as in the session: a click puts the cursor on a row, a double click opens it,
    /// the wheel scrolls.
    fn mouse(&mut self, m: &MouseEvent) -> Step {
        match m.kind {
            MouseEventKind::Down(MouseButton::Left) if self.rows.contains(Position::new(m.column, m.row)) => {
                let row = self.list.top + usize::from(m.row - self.rows.y);
                if row >= self.len() {
                    return Step::Stay;
                }
                let again = self.last_click.is_some_and(|(at, on)| on == row && at.elapsed() < DOUBLE_CLICK);
                self.last_click = (!again).then(|| (Instant::now(), row));
                self.cursor = row;
                if again {
                    return self.open();
                }
            }
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                self.list.wheel(if m.kind == MouseEventKind::ScrollDown { WHEEL_ROWS } else { -WHEEL_ROWS });
                self.cursor = self.list.nearest(self.cursor).min(self.len().saturating_sub(1));
            }
            _ => {}
        }
        Step::Stay
    }

    /// The picker's box over the screen: its title on the border, the list inside with a margin,
    /// the columns spread over the whole width, and the keys below, as in a session.
    fn draw(&mut self, screen: Rect, buf: &mut Buffer) {
        let t = self.theme.clone();
        let area = Rect { height: screen.height.saturating_sub(1), ..screen };
        ui::panel(buf, area, true, &t);
        // the title after the corner, as on a session's boxes (`╭─ Choose … ─`)
        let bold = t.heading(true);
        let title = match (&self.chosen, self.in_session) {
            (None, false) => vec![Span::styled("Choose a device", bold)],
            (None, true) => vec![Span::styled("Another app: choose a device", bold)],
            (Some(d), _) => {
                vec![Span::styled("Choose an app process on ", bold), Span::styled(d.label(), t.text())]
            }
        };
        if ui::border_labels(buf, area, area.y, false, vec![title]).is_empty() {
            ui::border_labels(buf, area, area.y, false, vec![vec![Span::styled("Choose", bold)]]);
        }
        // a `:` command being typed takes the keys' line, as Neovim's command line does
        let footer = Rect { y: area.bottom(), height: 1, ..screen };
        match &self.command {
            Some(c) => {
                let line = Line::from(vec![Span::styled(format!(" :{c}"), t.text()), Span::styled("▏", t.accent())]);
                draw_line(buf, footer.x, footer.y, footer.width, &line, Style::default());
            }
            None => ui::draw_hints(buf, footer, &t, self.hints(), 0),
        }
        // a margin of one row and two columns inside the border
        let inner = Rect {
            x: area.x + 3,
            y: area.y + 2,
            width: area.width.saturating_sub(6),
            height: area.height.saturating_sub(4),
        };
        self.rows = Rect::default();
        if inner.width < 10 || inner.height < 3 {
            return;
        }
        // what went wrong, wrapped, at the bottom
        let message = self.message.as_ref().map_or_else(Vec::new, |m| {
            crate::wrap::wrap_line(&Line::styled(m.clone(), t.warn()), usize::from(inner.width), 0)
        });
        let message_h = (message.len() as u16).min(inner.height - 2);
        for (y, line) in (inner.bottom() - message_h..inner.bottom()).zip(&message) {
            draw_line(buf, inner.x, y, inner.width, line, Style::default());
        }
        let above = inner.height - message_h - u16::from(message_h > 0);
        let (header, rows) = self.lines(usize::from(inner.width));
        draw_line(buf, inner.x, inner.y, inner.width, &header, Style::default());
        self.rows = Rect { y: inner.y + 1, height: above.saturating_sub(1), ..inner };
        self.cursor = self.cursor.min(rows.len().saturating_sub(1));
        let top = self.list.fit(self.cursor, rows.len(), usize::from(self.rows.height));
        for (y, (i, line)) in (self.rows.y..self.rows.bottom()).zip(rows.iter().enumerate().skip(top)) {
            let ground = if i == self.cursor { t.selected() } else { Style::default() };
            ui::fill(buf, Rect { y, height: 1, ..self.rows }, ground);
            draw_line(buf, inner.x, y, inner.width, line, ground);
        }
        ui::scroll_bar(buf, area, &t, true, self.list.shown());
    }

    /// The keys, for the last line: what quits as `[keymap]` says (`:q`, keys, or both).
    fn hints(&self) -> Vec<(String, &'static str)> {
        let key = |a: Action| self.keymap.key_label(a);
        let quit = self.keymap.labels(Action::Quit).join(" or ");
        let mut hints = vec![(key(Action::Up) + &key(Action::Down), "move"), (key(Action::Activate), "open")];
        match (self.chosen.is_some(), self.in_session) {
            (true, _) => hints.push((key(Action::Back), "devices")),
            (false, true) => hints.push((key(Action::Back), "back to the session")),
            (false, false) => {}
        }
        hints.push((quit, if self.in_session { "session" } else { "quit" }));
        hints
    }

    /// The list `w` columns wide: its header, or what there is to say instead of it, and its
    /// rows.
    fn lines(&self, w: usize) -> (Line<'static>, Vec<Line<'static>>) {
        let t = &self.theme;
        let head = t.dim().add_modifier(Modifier::BOLD);
        let say = |text: String, style: Style| (Line::styled(text, style), Vec::new());
        let Some(_) = &self.chosen else {
            let list = match &self.devices {
                _ if !self.loaded => return say("Asking adb for devices…".into(), t.dim()),
                Err(e) => return say(format!("adb: {e}"), t.error()),
                Ok(list) if list.is_empty() => {
                    let none = "No devices. Connect a phone with USB debugging on, or start an emulator.";
                    return say(none.into(), t.dim());
                }
                Ok(list) => list,
            };
            // device · state · Android version, spread over the width
            let state_w = 16;
            let device_w = (w.saturating_sub(state_w + 6) * 2 / 5).max(20);
            let header = format!("{:<device_w$}   {:<state_w$}   {}", "Device", "State", "Android");
            let row = |d: &Device| {
                Line::from(vec![
                    Span::styled(pad(&d.label(), device_w) + "   ", t.text()),
                    Span::styled(pad(&d.state, state_w) + "   ", if d.is_online() { t.ok() } else { t.warn() }),
                    Span::styled(self.abouts.get(&d.transport_id).cloned().unwrap_or_default(), t.dim()),
                ])
            };
            return (Line::styled(header, head), list.iter().map(row).collect());
        };
        let list = match &self.processes {
            None => return say("Reading the device's processes…".into(), t.dim()),
            Some(Err(e)) => return say(format!("adb: {e}"), t.error()),
            Some(Ok(list)) if list.is_empty() => {
                let library = if self.attach.is_ok() { "" } else { " (with the traffic-police library)" };
                let none = "No debuggable app is running. Start a debug build of your app";
                return say(format!("{none}{library}."), t.dim());
            }
            Some(Ok(list)) => list,
        };
        // mark · process · pid · arch · capture: the process and capture columns share the width
        // left over, so the table spans the box
        let (pid_w, arch_w, gaps) = (8, 8, 9);
        let process_w = (w.saturating_sub(2 + pid_w + arch_w + gaps) * 2 / 5).max(16);
        let header = format!("  {:<process_w$}   {:>pid_w$}   {:<arch_w$}   {}", "Process", "Pid", "Arch", "Capture");
        let attaches = match self.keymap.key_label(Action::Activate) {
            key if key.is_empty() => "no library: opening it attaches the agent".to_string(),
            key => format!("no library: {key} attaches the agent"),
        };
        let row = |p: &ProcessRow| {
            let (mark, note, style) = match (p.capturing, p.frozen, self.attach.is_ok()) {
                (true, true, _) => {
                    ("◐ ", "capture running · frozen by Android (cached): connects when it runs", t.warn())
                }
                (true, false, _) => ("● ", "capture running: ready", t.ok()),
                (false, _, true) => ("○ ", attaches.as_str(), t.dim()),
                (false, _, false) => ("○ ", "debuggable, no library", t.dim()),
            };
            Line::from(vec![
                Span::styled(mark, style),
                Span::styled(pad(&p.name, process_w) + "   ", t.text()),
                Span::styled(format!("{:>pid_w$}   ", p.pid), t.dim()),
                Span::styled(pad(p.arch.as_deref().unwrap_or(""), arch_w) + "   ", t.dim()),
                Span::styled(note.to_string(), style),
            ])
        };
        (Line::styled(header, head), list.iter().map(row).collect())
    }
}

/// Where a list's cursor goes when the list changes: with its row, or where that was.
fn moved_to(cursor: usize, len: usize, row: Option<usize>) -> usize {
    row.unwrap_or(cursor).min(len.saturating_sub(1))
}

/// What `q` and Ctrl+C say when they do not quit: what does, or in a session what goes back to it.
fn way_out(keymap: &Keymap, in_session: bool) -> String {
    if !in_session {
        return keymap.quit_hint();
    }
    let quit = keymap.labels(Action::Quit).join(" or ");
    match keymap.key_label(Action::Back) {
        back if back.is_empty() => format!("{quit} goes back to the session"),
        back => format!("{back} (or {quit}) goes back to the session"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{Depth, Palette};

    const PHONE: TransportId = 1;

    fn phone() -> Device {
        device("0123456789ABCDEF", "Pixel_8", PHONE)
    }

    fn device(serial: &str, model: &str, transport_id: TransportId) -> Device {
        Device {
            serial: serial.into(),
            state: "device".into(),
            product: None,
            model: Some(model.into()),
            device: None,
            transport_id,
        }
    }

    fn process(pid: u32, name: &str, capturing: bool) -> ProcessRow {
        ProcessRow {
            pid,
            name: name.into(),
            package: name.into(),
            capturing,
            frozen: false,
            arch: Some("arm64".into()),
        }
    }

    /// A picker that lists two devices, attach mode there.
    fn picker(keymap: &Keymap) -> Picker<'_> {
        let mut p = Picker::new(Theme::new(Palette::Dark, Depth::TrueColor), keymap, Ok(()), None, false);
        assert_eq!(p.devices_are(Ok(vec![phone(), device("emulator-5554", "Pixel_7", 2)])), Step::Stay);
        p
    }

    /// A picker that lists the phone's processes.
    fn on_the_phone(keymap: &Keymap, processes: Vec<ProcessRow>) -> Picker<'_> {
        let mut p = picker(keymap);
        assert_eq!(p.open(), Step::List(Some(PHONE)));
        p.processes_are(PHONE, Ok(processes));
        p
    }

    fn render(p: &mut Picker, area: Rect) -> Buffer {
        let mut buf = Buffer::empty(area);
        p.draw(area, &mut buf);
        buf
    }

    fn text(p: &mut Picker) -> String {
        crate::buffer_text(&render(p, Rect::new(0, 0, 110, 12)))
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE }
    }

    #[test]
    fn a_colon_command_takes_the_hints_line() {
        let keymap = Keymap::default();
        let mut p = picker(&keymap);
        assert!(text(&mut p).ends_with(" ↑↓ move   Enter open   :q quit\n"), "{}", text(&mut p));
        p.key(&key(KeyCode::Char(':')));
        p.key(&key(KeyCode::Char('q')));
        assert!(text(&mut p).ends_with("\n :q▏\n"), "{}", text(&mut p));
        assert_eq!(p.key(&key(KeyCode::Enter)), Step::Done(None));
        // in a session the way out goes back to it
        p.in_session = true;
        let shown = text(&mut p);
        assert!(shown.contains("Another app: choose a device"), "{shown}");
        assert!(shown.ends_with(" ↑↓ move   Enter open   Esc back to the session   :q session\n"), "{shown}");
        assert_eq!(p.key(&key(KeyCode::Esc)), Step::Done(None));
    }

    #[test]
    fn the_way_out_follows_the_keymap() {
        let mut keymap = Keymap::default();
        assert_eq!(way_out(&keymap, false), "type :q and press Enter to quit");
        assert_eq!(way_out(&keymap, true), "Esc (or :q) goes back to the session");
        // `quit = "q"` in [keymap]: `q` instead of `:q`
        assert!(keymap.apply(&[("quit".into(), vec!["q".into()])]).is_empty());
        assert_eq!(way_out(&keymap, false), "press q to quit");
        assert_eq!(way_out(&keymap, true), "Esc (or q) goes back to the session");
        let mut p = picker(&keymap);
        assert!(text(&mut p).contains("Enter open   q quit"), "{}", text(&mut p));
        assert_eq!(p.key(&key(KeyCode::Char('q'))), Step::Done(None));
    }

    #[test]
    fn the_process_list_spans_the_width_inside_a_margin() {
        let keymap = Keymap::default();
        let rows = vec![process(10771, "com.example.shop", false), process(20, "com.example.other", false)];
        let mut processes = on_the_phone(&keymap, rows);
        let mut devices = picker(&keymap);
        devices.abouts.insert(PHONE, "Android 14 (API 34)".to_string());
        let area = Rect::new(0, 0, 160, 14);
        let selected = Theme::new(Palette::Dark, Depth::TrueColor).selected().bg.unwrap();
        for (p, title, last_column) in [
            (&mut processes, "╭─ Choose an app process on Pixel 8", "Capture"),
            (&mut devices, "╭─ Choose a device ─", "Android"),
        ] {
            let buf = render(p, area);
            let row_text = |y: u16| (0..area.width).map(|x| buf[(x, y)].symbol()).collect::<String>();
            assert!(row_text(0).starts_with(title), "{}", row_text(0));
            // the header sits one row and two columns inside the border (the process list's after
            // the column of marks)
            let first = row_text(2).chars().skip(1).position(|c| c != ' ').unwrap() + 1;
            assert!((3..=5).contains(&first), "{:?}", row_text(2));
            // the chosen row is highlighted across the width, up to the margin on the right
            assert_eq!(buf[(3, 3)].bg, selected);
            assert_eq!(buf[(area.width - 4, 3)].bg, selected);
            assert_ne!(buf[(area.width - 3, 3)].bg, selected, "the margin stays clear");
            // the columns are spread over the width, not packed on the left
            let at = row_text(2).find(last_column).unwrap();
            assert!(at > 70, "{last_column} at {at}: {:?}", row_text(2));
        }
    }

    #[test]
    fn processes_without_the_library_can_be_attached_to_when_the_agent_is_there() {
        let keymap = Keymap::default();
        let rows = vec![process(10, "com.library.app", true), process(20, "com.plain.app", false)];
        let mut p = on_the_phone(&keymap, rows);
        let shown = text(&mut p);
        assert!(shown.contains("● com.library.app") && shown.contains("capture running: ready"), "{shown}");
        assert!(shown.contains("○ com.plain.app") && shown.contains("no library: Enter attaches the agent"), "{shown}");
        p.attach = Err("no agent for this device".into());
        let shown = text(&mut p);
        assert!(shown.contains("debuggable, no library") && !shown.contains("Enter attaches"), "{shown}");
        // Enter says why not
        p.key(&key(KeyCode::Down));
        assert_eq!(p.key(&key(KeyCode::Enter)), Step::Stay);
        let shown = text(&mut p);
        assert!(shown.contains("com.plain.app does not run the traffic-police library. no agent for"), "{shown}");
        // and the one with the library opens
        p.key(&key(KeyCode::Up));
        let Step::Done(Some(picked)) = p.key(&key(KeyCode::Enter)) else { panic!("opens") };
        assert_eq!((picked.pid, picked.serial.as_str(), picked.capturing), (10, "0123456789ABCDEF", true));
    }

    /// The processes are read again every second, and one that starts to capture moves to the
    /// top: Enter opens the process the cursor was put on, not the one now on its row.
    #[test]
    fn the_cursor_stays_on_its_process_when_the_list_changes() {
        let keymap = Keymap::default();
        let rows = vec![process(1, "a", false), process(2, "b", false), process(3, "c", false)];
        let mut p = on_the_phone(&keymap, rows);
        p.key(&key(KeyCode::Down));
        // c captures now, and a new process sorts before b
        p.processes_are(
            PHONE,
            Ok(vec![process(3, "c", true), process(1, "a", false), process(4, "aa", false), process(2, "b", false)]),
        );
        assert_eq!(p.cursor, 3);
        assert!(matches!(p.key(&key(KeyCode::Enter)), Step::Done(Some(picked)) if picked.process == "b"));
        // it ended: the row stays, within the list
        p.processes_are(PHONE, Ok(vec![process(3, "c", true), process(1, "a", false)]));
        assert_eq!(p.cursor, 1);
        // another device's late answer changes nothing
        p.processes_are(2, Ok(vec![process(9, "z", false)]));
        assert_eq!(p.len(), 2);
        // the devices keep it too
        let mut p = picker(&keymap);
        p.key(&key(KeyCode::Down));
        p.devices_are(Ok(vec![device("a-new-one", "Pixel_9", 3), phone(), device("emulator-5554", "Pixel_7", 2)]));
        assert_eq!(p.open(), Step::List(Some(2)));
    }

    #[test]
    fn one_online_device_opens_at_once_and_only_once() {
        let keymap = Keymap::default();
        let theme = Theme::new(Palette::Dark, Depth::TrueColor);
        let offline = Device { state: "offline".into(), ..device("emulator-5554", "Pixel_7", 2) };
        let mut p = Picker::new(theme.clone(), &keymap, Ok(()), None, false);
        assert_eq!(p.devices_are(Ok(vec![offline.clone(), phone()])), Step::List(Some(PHONE)));
        // back to the devices: they stay
        assert_eq!(p.key(&key(KeyCode::Esc)), Step::List(None));
        assert_eq!(p.devices_are(Ok(vec![offline, phone()])), Step::Stay);
        // Enter on the one that is not online says so
        assert_eq!(p.key(&key(KeyCode::Enter)), Step::Stay);
        assert_eq!(p.message.as_deref(), Some("Pixel 7 [emulator-5554] is offline"));
        // in a session: the session's device, among several
        let mut p = Picker::new(theme, &keymap, Ok(()), Some("emulator-5554".into()), true);
        let both = vec![phone(), device("emulator-5554", "Pixel_7", 2)];
        assert_eq!(p.devices_are(Ok(both)), Step::List(Some(2)));
    }

    #[test]
    fn the_mouse_picks_and_a_long_list_scrolls() {
        let keymap = Keymap::default();
        let rows = (0..40).map(|i| process(100 + i, &format!("com.example.app{i:02}"), false)).collect();
        let mut p = on_the_phone(&keymap, rows);
        let shown = text(&mut p);
        assert!(shown.contains("app00") && !shown.contains("app20") && shown.contains('┃'), "{shown}");
        let first = p.rows;
        // the wheel scrolls, and the cursor stays in view
        for _ in 0..5 {
            p.mouse(&mouse(MouseEventKind::ScrollDown, first.x, first.y));
            text(&mut p);
        }
        assert_eq!((p.list.top, p.cursor), (15, 15));
        // a click puts the cursor on a row, another one there opens it
        let click = mouse(MouseEventKind::Down(MouseButton::Left), first.x + 4, first.y + 2);
        assert_eq!(p.mouse(&click), Step::Stay);
        assert_eq!(p.cursor, 17);
        assert!(matches!(p.mouse(&click), Step::Done(Some(picked)) if picked.process == "com.example.app17"));
        // outside the list it does nothing
        assert_eq!(p.mouse(&mouse(MouseEventKind::Down(MouseButton::Left), 0, 0)), Step::Stay);
        assert_eq!(p.cursor, 17);
        // the keys: a page, and the ends
        p.key(&key(KeyCode::End));
        assert!(text(&mut p).contains("app39"));
        p.key(&key(KeyCode::PageUp));
        assert_eq!(p.cursor, 39 - p.list.page());
        p.key(&key(KeyCode::Home));
        assert!(text(&mut p).contains("app00"));
    }

    /// Where the shell may not read the socket list (some devices hide it), the processes come
    /// from probing each one's socket by name: only those of apps run-as accepts (a userdebug
    /// image lists every app as debuggable), each "yes" once, and a "no" again after a while,
    /// since the agent can start a runtime in a running process. Until 2026-10-14 only the
    /// backend's probe was tested, not the picker's.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_device_that_hides_its_socket_list_has_each_app_process_probed() {
        use traffic_police_fakeadb::{FakeAdb, FakeRuntime};
        const SERIAL: &str = "emulator-5554";
        const SHOP: &str = "com.example.shop";
        let fake = FakeAdb::start().await;
        fake.add_device(SERIAL, 36);
        fake.set_unix_readable(SERIAL, false);
        // the app with the library, a process of it without, and a system app run-as refuses
        let app = FakeRuntime::new(SHOP, SHOP, 4312);
        fake.start_app(SERIAL, &app);
        fake.start_process(SERIAL, 4400, "com.example.shop:worker");
        fake.start_process(SERIAL, 612, "com.android.systemui");
        fake.refuse_run_as(SERIAL, "com.android.systemui");
        let adb = fake.client();
        let id = adb.devices().await.unwrap()[0].transport_id;
        let listed = |rows: &[ProcessRow]| rows.iter().map(|r| (r.name.clone(), r.capturing)).collect::<Vec<_>>();
        let probes = || fake.forwarded().into_iter().filter(|(_, r)| r.contains(SHOP)).count();
        let run_as = || fake.commands(SERIAL).iter().filter(|c| c.contains("run-as")).count();
        let mut known = Known::default();

        let rows = fetch_processes(&adb, id, &mut known).await.unwrap();
        let expected = [(SHOP.to_string(), true), ("com.example.shop:worker".to_string(), false)];
        assert_eq!(listed(&rows), expected);
        assert_eq!((probes(), fake.forwarded().len()), (2, 2), "the shop's two processes, not the system app");
        assert!(fake.forwards().is_empty(), "the probes remove their forwards: {:?}", fake.forwards());
        assert_eq!(run_as(), 1, "every package in one command");

        // a refresh asks nothing again: the "yes" stands, and the "no" is too recent
        assert_eq!(listed(&fetch_processes(&adb, id, &mut known).await.unwrap()), expected);
        assert_eq!((probes(), run_as()), (2, 1));

        // the agent starts a runtime in the worker; once the "no" is old, it is asked again
        fake.kill_process(SERIAL, 4400);
        fake.start_app(SERIAL, &FakeRuntime::new(SHOP, "com.example.shop:worker", 4400));
        let old = Instant::now().checked_sub(PROBE_AGAIN).expect("the clock has run 5 s");
        known.probed.insert(4400, (false, old));
        let rows = fetch_processes(&adb, id, &mut known).await.unwrap();
        assert_eq!(listed(&rows), [(SHOP.to_string(), true), ("com.example.shop:worker".to_string(), true)]);
        assert_eq!((probes(), run_as()), (3, 1), "the worker's socket only");

        // where the list can be read, nothing is probed
        fake.set_unix_readable(SERIAL, true);
        assert_eq!(listed(&fetch_processes(&adb, id, &mut known).await.unwrap()).len(), 2);
        assert_eq!(probes(), 3);

        // with run-as disabled on the device, every app counts (library mode needs no run-as)
        fake.add_device("emulator-5556", 34);
        fake.set_unix_readable("emulator-5556", false);
        fake.disable_run_as("emulator-5556");
        fake.start_process("emulator-5556", 700, "com.android.systemui");
        let id = adb.devices().await.unwrap().iter().find(|d| d.serial == "emulator-5556").unwrap().transport_id;
        let rows = fetch_processes(&adb, id, &mut Known::default()).await.unwrap();
        assert_eq!(listed(&rows), [("com.android.systemui".to_string(), false)]);
    }
}
