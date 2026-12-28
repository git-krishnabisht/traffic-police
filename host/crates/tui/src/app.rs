//! Application state and input handling. Rendering reads this; nothing here draws.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use tokio::sync::mpsc;
use traffic_police_core::SessionEvent;
use traffic_police_core::backend::{BackendCommand, Capabilities, ConnectionStatus};
use traffic_police_core::event::MarkerKind;
use traffic_police_core::filter::{BodySearch, Filter, ParseError};
use traffic_police_core::fmt::{NS_PER_MS, NS_PER_SEC, Ts};
use traffic_police_core::model::{BodyDir, BodyMeta, TxnIdx};
use traffic_police_core::rows::{Column, Row, RowModel, SearchTicket, Sort};
use traffic_police_core::store::{GraphSource, SessionStore};
use traffic_police_proto::msg::RuleSet;
use tui_input::Input;
use tui_input::backend::crossterm::EventHandler;

use crate::actions::{Action, Key, Keymap};
use crate::apps::{AppList, Ask, Attached, Watched};
use crate::bodycache::{BodyCache, BodyJob, Lookup};
use crate::bodyview::BodyView;
use crate::cells::cols;
use crate::detail::{self, DocRow};
use crate::images::Images;
use crate::input;
use crate::picker::Attach;
use crate::scroll::Scroll;
use crate::theme::Theme;
use crate::wrap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Connections,
    Threads,
    Rules,
    /// The device's log (ARCHITECTURE.md §5.17).
    Logdawg,
}

impl View {
    /// `[ui] view`: connections, threads, rules or logdawg.
    pub fn parse(s: &str) -> Option<View> {
        match s.trim().to_ascii_lowercase().as_str() {
            "connections" | "connection" => Some(View::Connections),
            "threads" | "thread" => Some(View::Threads),
            "rules" => Some(View::Rules),
            "logdawg" | "logs" | "log" => Some(View::Logdawg),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Graph,
    List,
    /// The body explorer above the detail tabs.
    Preview,
    Detail,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Overview,
    Response,
    Request,
    CallStack,
    /// The app's log lines while the request ran (Logdawg).
    Logs,
}

impl Tab {
    pub const ALL: [Tab; 5] = [Tab::Overview, Tab::Response, Tab::Request, Tab::CallStack, Tab::Logs];

    /// `[ui] tab`: overview, response, request, call-stack or logs.
    pub fn parse(s: &str) -> Option<Tab> {
        match s.trim().to_ascii_lowercase().replace(['_', ' '], "-").as_str() {
            "overview" => Some(Tab::Overview),
            "response" => Some(Tab::Response),
            "request" => Some(Tab::Request),
            "call-stack" | "stack" => Some(Tab::CallStack),
            "logs" | "log" => Some(Tab::Logs),
            _ => None,
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Tab::Overview => "Overview",
            Tab::Response => "Response",
            Tab::Request => "Request",
            Tab::CallStack => "Call Stack",
            Tab::Logs => "Logs",
        }
    }
    fn index(self) -> usize {
        Tab::ALL.iter().position(|&t| t == self).unwrap_or(0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Overlay {
    None,
    Help,
    Columns {
        cursor: usize,
    },
    ConfirmClear,
    /// Leaving the rule form with changes: discard them? (`App::form`)
    ConfirmDiscard,
    Jq,
    /// Typing a filter in the bottom line.
    Filter,
    /// Typing a search for the detail pane in the bottom line.
    Search,
    /// A menu of choices (copy, export): `App::menu`.
    Menu,
    /// A path typed in the bottom line (save a body, export): `App::prompt`.
    Prompt,
    /// Two requests compared: `App::diff`.
    Diff,
    /// A decoded value (JWT, base64, URL encoding): `App::decoded`.
    Decoded,
    /// The command palette (`:`): `App::palette`.
    Palette,
    /// Typing Logdawg's filter in the bottom line.
    LogFilter,
    /// Clear the log (in Logdawg; the requests stay)?
    ConfirmClearLogs,
    /// The attached apps (`Ctrl+t l`): `App::apps`.
    Apps,
    /// Detach the app chosen there, and discard its requests?
    ConfirmDetach,
}

impl Overlay {
    /// A box over the screen; else nothing, or a line typed at the bottom.
    pub fn is_dialog(self) -> bool {
        use Overlay::*;
        !matches!(self, None | Filter | LogFilter | Search | Jq | Prompt)
    }
}

/// A search match in the detail pane: a row, and display columns in it (however it wraps).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchMatch {
    pub row: usize,
    pub start: usize,
    pub end: usize,
}

/// Search in the detail pane (`/` there): the matches in the current tab. Its rows are searched
/// from the first on, for at most [`SEARCH_SLICE`] a frame, and again once they changed; what was
/// found in them stays until then. (Until 0.5.2 they were searched in one go: 40 ms a key in a
/// body of a million lines, and 90 ms a frame in the messages of a busy socket.)
#[derive(Debug, Clone, Default)]
pub struct DetailSearch {
    pub query: String,
    pub matches: Vec<SearchMatch>,
    pub current: Option<usize>,
    /// The rows searched, and how many of them were so far.
    searched: Option<(Searched, usize)>,
    /// The query as a pattern, made once.
    pattern: Option<regex::Regex>,
    /// The query was just typed: its first match from the cursor on is to be shown.
    to_first: bool,
    /// Enter ended the typing: what was found is to be said, once all of it is searched.
    to_report: bool,
}

/// Which rows a search goes through: a request's in a tab and its view, how many there are above
/// its body and in all, and their number as they are ([`detail::Doc::rev`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Searched {
    txn: TxnIdx,
    tab: Tab,
    /// The view: parsed, and messages in pretty format.
    parsed: (bool, bool),
    head: usize,
    len: usize,
    rev: (u64, u64),
}

/// How long a frame searches the detail pane's tab for, at most: the next ones go on.
const SEARCH_SLICE: Duration = Duration::from_millis(10);

impl DetailSearch {
    /// Whether rows are still to be searched.
    pub fn unfinished(&self) -> bool {
        !self.query.is_empty() && self.searched.is_none_or(|(what, rows)| rows < what.len)
    }

    /// How many matches there are: `17 matches`, and with `…` while rows are still to be searched.
    pub fn count(&self) -> String {
        match (self.matches.len(), self.unfinished()) {
            (0, true) => "searching…".into(),
            (0, false) => "no matches".into(),
            (n, more) => format!("{n} match{}{}", if n == 1 { "" } else { "es" }, if more { "…" } else { "" }),
        }
    }

    /// Where the search is in them: `3 of 17`, or how many there are.
    pub fn place(&self) -> String {
        match self.current {
            Some(c) => format!("{} of {}{}", c + 1, self.matches.len(), if self.unfinished() { "…" } else { "" }),
            None => self.count(),
        }
    }

    /// The match after the cursor's (`dir` 1) or before it, among those found so far; none past
    /// the last one, nor while the rows before the cursor are still to be searched for the one
    /// before it.
    fn step(&self, cursor: usize, dir: i32) -> Option<usize> {
        let at = self.current.filter(|&c| self.matches[c].row == cursor);
        if dir > 0 {
            let next = at.map_or_else(|| self.matches.partition_point(|m| m.row <= cursor), |c| c + 1);
            return (next < self.matches.len()).then_some(next);
        }
        self.searched.filter(|&(what, rows)| rows == what.len || rows > cursor)?;
        at.unwrap_or_else(|| self.matches.partition_point(|m| m.row < cursor)).checked_sub(1)
    }

    /// Puts what `rows` have in the place of what they had. The current match stays the one it
    /// was, while there is one like it.
    fn put(&mut self, rows: std::ops::Range<usize>, found: Vec<SearchMatch>) {
        let at = |row: usize| self.matches.partition_point(|m| m.row < row);
        let (from, to, n) = (at(rows.start), at(rows.end), found.len());
        self.current = match self.current {
            Some(c) if c >= to => Some(c - to + from + n),
            Some(c) if c >= from => found.iter().position(|m| *m == self.matches[c]).map(|i| from + i),
            before => before,
        };
        self.matches.splice(from..to, found);
    }
}

/// Graph zoom levels (visible window width).
pub const SPANS: [u64; 13] = [
    NS_PER_SEC,
    2 * NS_PER_SEC,
    5 * NS_PER_SEC,
    10 * NS_PER_SEC,
    15 * NS_PER_SEC,
    30 * NS_PER_SEC,
    60 * NS_PER_SEC,
    120 * NS_PER_SEC,
    300 * NS_PER_SEC,
    600 * NS_PER_SEC,
    1800 * NS_PER_SEC,
    3600 * NS_PER_SEC,
    4 * 3600 * NS_PER_SEC,
];
pub const DEFAULT_SPAN: u64 = 30 * NS_PER_SEC;

#[derive(Debug, Clone, Default)]
pub struct GraphState {
    pub span: u64,
    /// `None`: follow the live edge. `Some(t)`: the window ends at `t`.
    pub pinned_right: Option<Ts>,
    /// Keyboard cursor on the graph (graph focus).
    pub cursor: Option<Ts>,
    /// Start of a range selection in progress.
    pub anchor: Option<Ts>,
    pub selection: Option<(Ts, Ts)>,
    /// The window the graph was last drawn with: ends on a column, and while following live
    /// a little before "now" ([`App::graph_window`]). The mouse picks times from it.
    pub drawn: Option<(Ts, Ts)>,
    /// The top of the graph's y axis: the one scale of the overlay layout, or the receiving
    /// half's in the mirror layout.
    pub scale: Option<crate::graph::Scale>,
    /// The sending half's scale in the mirror layout (its own peak, read downward).
    pub send_scale: Option<crate::graph::Scale>,
}

#[derive(Debug, Clone)]
pub struct DetailState {
    pub tab: Tab,
    pub cursor: usize,
    /// The row at the top of the pane, and (`[ui] wrap`) how many of its rows are above it.
    pub scroll: usize,
    pub scroll_part: usize,
    pub hscroll: u16,
    /// The cursor stays where it is when a WebSocket has new messages: it was moved off the last
    /// one, or put there with a click.
    pub held: bool,
    pub parsed: bool,
    /// A WebSocket's messages are listed in pretty format, here and in the body box.
    pub pretty: bool,
    /// One that is opened shows as it was sent, not in pretty format: as the last one was left.
    pub as_sent: bool,
    pub original: bool,
    pub expanded_runs: HashSet<usize>,
}

impl Default for DetailState {
    fn default() -> Self {
        DetailState {
            tab: Tab::Overview,
            cursor: 0,
            scroll: 0,
            scroll_part: 0,
            hscroll: 0,
            held: false,
            parsed: true,
            pretty: false,
            as_sent: false,
            original: false,
            expanded_runs: HashSet::new(),
        }
    }
}

/// `[ui]` settings for layout and movement (ARCHITECTURE.md §5.13); colors, borders and keys
/// live in the theme and the keymap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prefs {
    /// Wrap lines wider than their box instead of cutting them off (every box of text).
    pub wrap: bool,
    /// Lines a half-page jump (Ctrl+D, Ctrl+U) moves; 0 is half the box, like Neovim's 'scroll'.
    pub scroll: u16,
    /// The list follows new requests while its cursor is on the newest.
    pub follow: bool,
    /// Rows of the traffic graph: `None` sizes it to the screen (8 to 14); 0 hides it.
    pub graph_height: Option<u16>,
    /// The body box above the detail tabs, with the response and request bodies (`[ui]
    /// body_box`; `B` shows or hides it).
    pub body_box: bool,
    /// The body box's share of the detail pane, in percent.
    pub body_height: u16,
    /// From this width on, the detail pane sits beside the list instead of covering it.
    pub side_by_side: u16,
    /// Key hints in the footer.
    pub hints: bool,
    /// Blank rows between boxes one above the other; boxes side by side get `2 × gap + 1`
    /// columns, since a terminal cell is about twice as tall as it is wide.
    pub gap: u16,
}

impl Default for Prefs {
    fn default() -> Self {
        Prefs {
            wrap: true,
            scroll: 0,
            follow: true,
            graph_height: None,
            body_box: true,
            body_height: 40,
            side_by_side: crate::ui::SIDE_BY_SIDE_WIDTH,
            hints: true,
            gap: 0,
        }
    }
}

/// Rows a turn of the wheel moves a box.
pub(crate) const WHEEL_ROWS: isize = 3;

/// Two clicks on the same spot within this are a double click.
pub(crate) const DOUBLE_CLICK: Duration = Duration::from_millis(400);

/// Screen regions recorded while drawing, for mouse hit-testing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    ListRow(usize),
    ListHeader(Column),
    ViewTab(View),
    DetailTab(Tab),
    DetailLine(usize),
    ExplorerTab(crate::explorer::BodyTab),
    ExplorerLine(usize),
    Divider,
    Graph,
    ThreadBar(usize),
    RuleRow(usize),
    /// A line of the rule form.
    FormRow(usize),
    /// One of the methods on the form's checklist.
    FormMethod(usize),
    /// The `i`th line Logdawg lists.
    LogLine(usize),
    /// A box, where nothing in it takes the click: it gets the focus, and the wheel.
    Pane(Focus),
    /// The `i`th line to choose in the box over the screen.
    Choice(usize),
    /// The box over the screen, where it has nothing to choose.
    Dialog,
}

#[derive(Debug, Clone, Default)]
pub struct HitMap(Vec<(Rect, Target)>);

impl HitMap {
    pub fn clear(&mut self) {
        self.0.clear();
    }
    pub fn add(&mut self, r: Rect, t: Target) {
        self.0.push((r, t));
    }
    pub fn at(&self, x: u16, y: u16) -> Option<Target> {
        self.0
            .iter()
            .rev()
            .find(|(r, _)| x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height)
            .map(|&(_, t)| t)
    }
    pub fn rect_of(&self, t: Target) -> Option<Rect> {
        self.0.iter().rev().find(|(_, x)| *x == t).map(|&(r, _)| r)
    }
}

#[derive(Debug, Clone, Copy)]
enum Drag {
    Divider,
    Graph {
        anchor: Ts,
    },
    /// Over the text of a box, from where the mouse was pressed: that is selected.
    Text {
        from: (u16, u16),
    },
}

/// Outcome of a jq filter: `Ok((outputs, truncated))` or an error message.
pub type JqResult = Result<(Vec<String>, bool), String>;

/// Runs a jq filter over a body.
pub type JqRunner = fn(&str, &[u8]) -> JqResult;

/// In-process jq (tests); the binary installs a child-process runner with a time limit.
pub fn inproc_jq(filter: &str, input: &[u8]) -> JqResult {
    traffic_police_core::jq::run(filter, input, 200).map(|o| (o.values, o.truncated)).map_err(|e| e.to_string())
}

/// A filter waiting to run. The event loop runs it off the UI task and hands the result to
/// [`App::finish_jq`].
#[derive(Debug, Clone)]
pub struct JqJob {
    pub txn: TxnIdx,
    pub dir: BodyDir,
    pub filter: String,
    pub bytes: bytes::Bytes,
}

struct Frozen {
    store: SessionStore,
    rows: RowModel,
    now: Ts,
    events_since: u64,
}

/// A `body:` search for the filter, run off the UI task.
#[derive(Debug, Clone)]
pub struct SearchJob {
    pub txn: TxnIdx,
    pub needle: usize,
    pub rev: u64,
    pub search: BodySearch,
}

/// What a `body:` search found, for the searches of `generation` ([`SearchTicket`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchResult {
    pub generation: u64,
    pub txn: TxnIdx,
    pub needle: usize,
    pub rev: u64,
    pub hit: bool,
}

/// The `body:` searches a row model asked for, run in order by one worker, so that a big session
/// does not flood the pool.
#[derive(Debug, Clone)]
pub struct SearchBatch {
    pub ticket: SearchTicket,
    pub jobs: Vec<SearchJob>,
}

/// Results go to the UI this many at a time, or after this long, whichever comes first.
const SEARCH_RESULTS: usize = 512;
const SEARCH_RESULTS_EVERY: Duration = Duration::from_millis(20);

/// While the filter is typed, `body:` searches start once typing pauses this long: up to 0.5.1
/// each keystroke started a search of the whole session.
pub const SEARCH_PAUSE: Duration = Duration::from_millis(150);

/// The most `body:` searches made in one turn of the loop: the rest wait for the next ones, so a
/// big session's searches start over a few frames instead of in one long one.
const SEARCHES_PER_TURN: usize = 4096;

impl SearchBatch {
    /// Runs the searches, handing the results to `send` in groups (it says `false` once nobody
    /// takes them). Between two searches it stops when the ticket says so: the needles changed,
    /// so the rest is not wanted. A search that fails with a bug counts as no match.
    pub fn run(self, mut send: impl FnMut(Vec<SearchResult>) -> bool) {
        let generation = self.ticket.generation;
        let mut out = Vec::new();
        let mut sent = Instant::now();
        for job in self.jobs {
            if self.ticket.cancelled() {
                return;
            }
            let hit = crate::terminal::contained(|| job.search.run()).unwrap_or(false);
            out.push(SearchResult { generation, txn: job.txn, needle: job.needle, rev: job.rev, hit });
            if out.len() >= SEARCH_RESULTS || sent.elapsed() >= SEARCH_RESULTS_EVERY {
                if !send(std::mem::take(&mut out)) {
                    return;
                }
                sent = Instant::now();
            }
        }
        if !out.is_empty() {
            send(out);
        }
    }
}

/// The most frames drawn a second, unless `[ui] fps` says otherwise.
pub const DEFAULT_FPS: u16 = 60;
/// What `[ui] fps` accepts.
pub const FPS_RANGE: std::ops::RangeInclusive<u16> = 10..=240;

/// Recent frames, for the optional frame-rate readout.
#[derive(Debug, Clone, Default)]
pub struct FrameStats {
    /// Show the readout in the footer.
    pub visible: bool,
    /// Start of each frame in the last second, and how long it took to draw.
    recent: std::collections::VecDeque<(Instant, Duration)>,
}

impl FrameStats {
    pub fn record(&mut self, at: Instant, took: Duration) {
        self.recent.push_back((at, took));
        while self.recent.front().is_some_and(|(t, _)| at.duration_since(*t) > Duration::from_secs(1)) {
            self.recent.pop_front();
        }
    }

    /// Frames drawn in the last second, and the mean time to draw one.
    pub fn summary(&self) -> (usize, Duration) {
        let n = self.recent.len();
        let total: Duration = self.recent.iter().map(|(_, d)| *d).sum();
        (n, if n == 0 { Duration::ZERO } else { total / n as u32 })
    }
}

/// A file being written on a worker ([`crate::share::ExportJob`]).
#[derive(Debug, Clone)]
pub(crate) struct Exporting {
    pub path: PathBuf,
    pub cancel: Arc<std::sync::atomic::AtomicBool>,
}

/// Where the Thread View's bars are, flattened in visual order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bar {
    pub lane: usize,
    /// Its row in the view: its lane's first one, and further down where bars overlap.
    pub row: usize,
    pub txn: TxnIdx,
}

pub struct App {
    pub store: SessionStore,
    pub rows: RowModel,
    pub theme: Theme,
    pub view: View,
    pub focus: Focus,
    pub selected: Option<TxnIdx>,
    pub list_cursor: usize,
    /// The part of the list on screen.
    pub list: Scroll,
    pub detail_open: bool,
    /// Whether the last frame drew the body box above the tabs: it is on (`[ui] body_box`) and
    /// the pane has room for it.
    pub body_box_shown: bool,
    pub detail: DetailState,
    pub(crate) formatted: crate::messages::Formatted,
    pub detail_height: usize,
    /// The detail tabs' width when last drawn, for wrapping, and where their text was.
    pub detail_width: usize,
    pub detail_area: Rect,
    /// A block cursor in the text of a tab or of the body box (`v`).
    pub(crate) reading: Option<crate::reading::Reading>,
    pub explorer: crate::explorer::Explorer,
    pub graph: GraphState,
    pub graph_source: GraphSource,
    pub graph_style: crate::graph::GraphStyle,
    pub graph_layout: crate::graph::GraphLayout,
    /// Seconds the graph's curves are averaged over (`[ui] graph_smoothing`).
    pub graph_smoothing: f64,
    pub frames: FrameStats,
    /// The most frames drawn a second (`[ui] fps`).
    pub fps: u16,
    pub keymap: Keymap,
    pub wall_labels: bool,
    pub columns: Vec<Column>,
    pub split_pct: u16,
    /// Layout and movement settings from `[ui]`.
    pub prefs: Prefs,
    pub overlay: Overlay,
    pub jq_input: Input,
    pub filter_input: Input,
    pub search: DetailSearch,
    pub menu: Option<crate::share::Menu>,
    /// The part of the help on screen.
    pub help: Scroll,
    pub prompt: Option<crate::share::Prompt>,
    /// Where copied text goes.
    pub clipboard: crate::share::ClipboardMode,
    /// The last text copied (also kept when the clipboard is off).
    pub copied: Option<String>,
    /// The file being replayed (`open FILE`), for the header.
    pub replay: Option<String>,
    /// The request marked for comparison (`d`).
    pub diff_mark: Option<traffic_police_core::model::TxnKey>,
    pub diff: Option<crate::diffview::DiffView>,
    pub decoded: Option<crate::values::Decoded>,
    pub palette: Option<crate::palette::Palette>,
    /// The captured stream, for saving the session (`e`).
    pub session_log: Option<Arc<traffic_police_core::session::SessionLog>>,
    /// Where the session is kept when traffic-police is closed, if it is.
    pub(crate) saved: Option<Arc<traffic_police_core::kept::Saved>>,
    /// The layout as `config.toml` has it, before keys changed it ([`App::looks`]).
    pub(crate) configured: serde_json::Value,
    /// The place in the request that was open when traffic-police was closed, until it is drawn.
    pub(crate) detail_at: Option<(TxnIdx, crate::leftoff::Place)>,
    /// Files being written on workers, and those queued for the event loop to start.
    pub(crate) exports: Vec<Exporting>,
    pub(crate) export_jobs: Vec<crate::share::ExportJob>,
    /// Quitting waits for the exports to end (a second quit does not).
    pub(crate) quit_when_written: bool,
    pub search_input: Input,
    search_before: Option<String>,
    /// Logdawg's view, its filter as typed, where that stops parsing, and what it was before
    /// editing (for Esc).
    pub logdawg: crate::logdawg::LogdawgView,
    pub log_filter_input: Input,
    pub log_filter_error: Option<ParseError>,
    log_filter_before: Option<String>,
    /// Where the text being typed stops parsing (the previous filter stays active meanwhile).
    pub filter_error: Option<ParseError>,
    /// The filter before editing started, for Esc.
    filter_before: Option<Arc<Filter>>,
    pub message: Option<(String, Instant)>,
    /// The rules the app runs (the demo's built-in ones, or the last valid rules.toml).
    pub rules: Option<RuleSet>,
    pub rules_cursor: usize,
    /// The part of the rules' list on screen.
    pub rules_list: Scroll,
    /// rules.toml as last read (with its problems), and the `.traffic-police` directory.
    pub rules_file: Option<traffic_police_core::rules::RulesFile>,
    /// The rule form, while it is open in the Rules view.
    pub form: Option<crate::ruleform::RuleForm>,
    /// Where the terminal cursor goes after this frame (a field being typed into).
    pub cursor_position: Option<(u16, u16)>,
    pub rules_dir: Option<PathBuf>,
    pub bars: Vec<Bar>,
    pub bar_cursor: usize,
    /// The part of the lanes on screen.
    pub lanes: Scroll,
    pub recording: bool,
    pub caps: Capabilities,
    pub commands: Option<mpsc::UnboundedSender<BackendCommand>>,
    /// Logdawg's reader, which stops while this says so (`Space` in view 4); `None` when no
    /// reader runs (the demo writes its log itself).
    pub log_pause: Option<tokio::sync::watch::Sender<bool>>,
    /// The log is paused: no new lines are read.
    pub log_paused: bool,
    /// The app the session watches, as it was asked for.
    pub target: Option<Watched>,
    /// How another app is attached beside this one (`A`, their list); none in the demo and an
    /// opened file, where that cannot be.
    pub others: Option<Attach>,
    /// The sessions of the run, this one (`session`) among them, as the event loop has them.
    pub attached: Vec<Attached>,
    pub session: u64,
    /// Their list, while it is open.
    pub apps: Option<AppList>,
    /// What the event loop is to do with the sessions.
    pub ask: Option<Ask>,
    /// The first of two keys was pressed (`Ctrl+t`): the next one says what they do.
    pub begun: Option<Key>,
    pub hits: HitMap,
    pub should_quit: bool,
    /// Fixed "now" for tests and single-frame renders.
    pub now_override: Option<Ts>,
    pub images: Images,
    pub jq_runner: JqRunner,
    jq_jobs: Vec<JqJob>,
    jq_running: usize,
    /// `body:` searches wait until then: the filter is being typed ([`SEARCH_PAUSE`]).
    search_hold: Option<Instant>,
    pub source_roots: Vec<PathBuf>,
    /// What a live backend says about its connection, for the header.
    pub connection: Option<ConnectionStatus>,
    /// Set by input; the terminal loop suspends the UI and opens `$EDITOR`.
    pub editor_request: Option<(PathBuf, u32)>,
    pub area: Rect,
    frozen: Option<Box<Frozen>>,
    pub(crate) live_anchor: Option<(Ts, Instant)>,
    bodies: BodyCache,
    /// The Overview's JWT scan of a body: the token found, by body, for the body's content then
    /// ([`body_key`]).
    jwt_scans: std::collections::HashMap<(TxnIdx, BodyDir), (u64, Option<String>)>,
    last_click: Option<(Instant, u16, u16)>,
    drag: Option<Drag>,
    pub(crate) follow_list: bool,
    /// The user went to the bottom (G) with a request open: the list, and so the open request,
    /// follows new ones until the cursor moves away.
    pub(crate) follow_open: bool,
}

impl App {
    pub fn new(store: SessionStore, theme: Theme) -> Self {
        App {
            store,
            rows: RowModel::new(),
            theme,
            view: View::Connections,
            focus: Focus::List,
            selected: None,
            list_cursor: 0,
            list: Scroll::default(),
            detail_open: false,
            body_box_shown: true,
            detail: DetailState::default(),
            formatted: crate::messages::Formatted::default(),
            detail_height: 10,
            detail_width: 0,
            detail_area: Rect::default(),
            reading: None,
            explorer: crate::explorer::Explorer::default(),
            graph: GraphState { span: DEFAULT_SPAN, ..Default::default() },
            graph_source: GraphSource::AppTotal,
            graph_style: crate::graph::GraphStyle::default(),
            graph_layout: crate::graph::GraphLayout::default(),
            graph_smoothing: crate::graph::SMOOTHING_SECS,
            keymap: Keymap::default(),
            frames: FrameStats { visible: std::env::var_os("TRAFFIC_POLICE_FPS").is_some(), ..Default::default() },
            fps: DEFAULT_FPS,
            wall_labels: false,
            columns: Column::DEFAULT.to_vec(),
            split_pct: 55,
            prefs: Prefs::default(),
            overlay: Overlay::None,
            jq_input: Input::default(),
            filter_input: Input::default(),
            search: DetailSearch::default(),
            menu: None,
            help: Scroll::default(),
            prompt: None,
            clipboard: crate::share::ClipboardMode::default(),
            copied: None,
            session_log: None,
            saved: None,
            configured: serde_json::Value::Null,
            detail_at: None,
            exports: Vec::new(),
            export_jobs: Vec::new(),
            quit_when_written: false,
            replay: None,
            diff_mark: None,
            diff: None,
            decoded: None,
            palette: None,
            search_input: Input::default(),
            search_before: None,
            logdawg: crate::logdawg::LogdawgView::default(),
            log_filter_input: Input::new(crate::logdawg::DEFAULT_FILTER.into()),
            log_filter_error: None,
            log_filter_before: None,
            filter_error: None,
            filter_before: None,
            message: None,
            rules: None,
            rules_cursor: 0,
            rules_list: Scroll::default(),
            form: None,
            cursor_position: None,
            rules_file: None,
            rules_dir: None,
            bars: Vec::new(),
            bar_cursor: 0,
            lanes: Scroll::default(),
            recording: true,
            log_pause: None,
            log_paused: false,
            target: None,
            others: None,
            attached: Vec::new(),
            session: 0,
            apps: None,
            ask: None,
            begun: None,
            caps: Capabilities::default(),
            commands: None,
            hits: HitMap::default(),
            should_quit: false,
            now_override: None,
            images: Images::halfblocks(),
            jq_runner: inproc_jq,
            jq_jobs: Vec::new(),
            jq_running: 0,
            search_hold: None,
            source_roots: Vec::new(),
            connection: None,
            editor_request: None,
            area: Rect::default(),
            frozen: None,
            live_anchor: None,
            bodies: BodyCache::new(),
            jwt_scans: std::collections::HashMap::new(),
            last_click: None,
            drag: None,
            follow_list: true,
            follow_open: false,
        }
    }

    // --- data --------------------------------------------------------------------------------

    /// Apply a batch from a backend. Always goes to the live store, also while frozen.
    pub fn ingest(&mut self, batch: Vec<SessionEvent>) {
        let before = self.store.latest();
        let n = batch.len() as u64;
        // a paused log without a reader to stop (the demo writes its own): its lines are not taken
        let drop_logs = self.log_paused && self.log_pause.is_none();
        for e in batch {
            if drop_logs && matches!(e, SessionEvent::Logs(_)) {
                continue;
            }
            self.store.apply(e);
        }
        if let Some(f) = &mut self.frozen {
            f.events_since += n;
        }
        if self.store.latest() > before {
            self.live_anchor = Some((self.store.latest(), Instant::now()));
        }
    }

    pub fn is_frozen(&self) -> bool {
        self.frozen.is_some()
    }

    pub fn frozen_events(&self) -> Option<u64> {
        self.frozen.as_ref().map(|f| f.events_since)
    }

    /// The Logdawg view brought up to the store the UI shows.
    pub(crate) fn sync_logdawg(&mut self, pids: &HashSet<u32>, now: Ts, range: Option<(Ts, Ts)>) {
        let store = self.frozen.as_ref().map_or(&self.store, |f| &f.store);
        self.logdawg.sync(store, pids, now, range);
    }

    /// The store the UI shows (a snapshot while frozen).
    pub fn view_store(&self) -> &SessionStore {
        self.frozen.as_ref().map_or(&self.store, |f| &f.store)
    }

    pub fn view_rows(&self) -> &RowModel {
        self.frozen.as_ref().map_or(&self.rows, |f| &f.rows)
    }

    /// The wall clock at [`App::now`]: the device's time while live, the end of a recording in a
    /// replay (the system clock when the session has no clock).
    pub fn wall_now_ms(&self) -> i64 {
        self.view_store().wall_ms(self.now()).unwrap_or_else(|| {
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
        })
    }

    /// Current device time for live displays.
    pub fn now(&self) -> Ts {
        if let Some(f) = &self.frozen {
            return f.now;
        }
        if let Some(t) = self.now_override {
            return t;
        }
        // Between batches, extrapolate from the last event or clock reading so live bars grow
        // smoothly. A connected app reports its clock at least every 5 s (pongs), so allow a
        // little more than that; once no source is connected, time stops with the data.
        let connected = self.store.sources().any(|s| s.ended.is_none());
        let limit = if connected { Duration::from_secs(7) } else { Duration::ZERO };
        match self.live_anchor {
            Some((ts, at)) => ts + at.elapsed().min(limit).as_nanos() as u64,
            None => self.store.latest(),
        }
        .max(self.store.latest())
    }

    /// Visible graph window `[left, right)`.
    pub fn window(&self) -> (Ts, Ts) {
        let right = self.graph.pinned_right.unwrap_or_else(|| self.now());
        (right.saturating_sub(self.graph.span), right)
    }

    /// Time span of the Timeline column and the Thread View: the selected range if there is
    /// one, otherwise the graph window.
    pub fn list_window(&self) -> (Ts, Ts) {
        self.graph.selection.unwrap_or_else(|| self.window())
    }

    /// The graph's window: [`window`](Self::window), but while it follows "now" with an app
    /// connected, [`lag_ns`](crate::graph::lag_ns) before it, where the app's counters have
    /// arrived.
    pub fn graph_window(&self) -> (Ts, Ts) {
        let (left, right) = self.window();
        if self.graph.pinned_right.is_some() || !self.store.sources().any(|s| s.ended.is_none()) {
            return (left, right);
        }
        let lag = crate::graph::lag_ns(self.graph_smoothing);
        (left.saturating_sub(lag), right.saturating_sub(lag))
    }

    pub fn is_live(&self) -> bool {
        self.graph.pinned_right.is_none() && self.frozen.is_none()
    }

    /// Refresh derived rows and keep the cursor and selection consistent.
    pub fn refresh(&mut self) {
        if self.view == View::Logdawg {
            self.logdawg_refresh();
        }
        let now = self.now();
        let range = self.graph.selection;
        let frozen = self.frozen.is_some();
        let (store, rows) = match &mut self.frozen {
            Some(f) => (&f.store, &mut f.rows),
            None => (&self.store, &mut self.rows),
        };
        rows.set_range(range);
        rows.refresh(store, now);
        let len = rows.len();
        if len == 0 {
            self.list_cursor = 0;
            self.list.top = 0;
            return;
        }
        let following = self.prefs.follow && self.follow_list && (!self.detail_open || self.follow_open);
        if following && !frozen {
            self.list_cursor = len - 1;
            self.list.to_cursor();
        } else if let Some(sel) = self.selected
            && let Some(pos) = rows.position_near(sel, self.list_cursor)
        {
            self.list_cursor = pos;
        }
        self.list_cursor = self.list_cursor.min(len - 1);
        if self.selected.is_none() || following {
            let txn = rows.rows()[self.list_cursor].txn();
            if self.selected != Some(txn) && self.detail_open {
                // the open request follows the newest: start at its top
                self.reset_detail_position();
            }
            self.selected = Some(txn);
        }
        self.list.fit(self.list_cursor, len, self.list.view);
    }

    /// The body view for a transaction's body, cached until the body changes. Large bodies are
    /// decoded on a worker: until that finishes this returns the previous view, or `None`
    /// (see [`App::body_decoding`]).
    pub fn body_view(&mut self, txn: TxnIdx, dir: BodyDir) -> Option<&mut BodyView> {
        let store = self.frozen.as_ref().map_or(&self.store, |f| &f.store);
        let t = store.txn(txn);
        let (meta, headers) = match dir {
            BodyDir::Request => (&t.req_body, Some(&t.req_headers)),
            BodyDir::Response => (&t.resp_body, t.resp.as_ref().map(|r| &r.headers)),
            BodyDir::Delivered => (t.delivered_body.as_ref()?, t.delivered.as_ref().map(|d| &d.headers)),
        };
        meta.id?;
        let headers = store.decoding_headers(t, headers);
        let key = body_key(meta);
        let epoch = self.bodies.epoch();
        // a small body's bytes, read (from memory or the spill file) once, and only when a view is
        // built here; a worker reads a large one's
        let raw = std::cell::OnceCell::new();
        let bytes = || raw.get_or_init(|| store.body_bytes(meta)).clone();
        let inline = || {
            meta.captured as usize <= crate::bodycache::INLINE_LIMIT
                && crate::bodycache::builds_inline(&bytes(), headers.as_deref())
        };
        let lookup = self.bodies.lookup(txn, dir, key, inline, || BodyJob {
            epoch,
            txn,
            dir,
            key,
            raw: store.body_pieces(meta),
            headers: headers.as_deref().cloned(),
        });
        if let Lookup::BuildHere = lookup {
            let view = BodyView::build(bytes(), headers.as_deref());
            self.bodies.insert(txn, dir, key, view);
        }
        self.bodies.get_mut(txn, dir)
    }

    /// Whether a worker is decoding this body.
    pub fn body_decoding(&self, txn: TxnIdx, dir: BodyDir) -> bool {
        self.bodies.is_building(txn, dir)
    }

    /// The first JWT in a body that decodes to at most [`JWT_SCAN_LIMIT`], for the Overview,
    /// which is drawn every frame: found once for each content of the body. Up to 0.5.1 only the
    /// captured size was checked, and each frame copied the decoded body (a small gzip can hold
    /// 256 MiB) into a string and scanned all of it.
    pub(crate) fn body_jwt(&mut self, txn: TxnIdx, dir: BodyDir, meta: &BodyMeta) -> Option<String> {
        let key = body_key(meta);
        if let Some((k, found)) = self.jwt_scans.get(&(txn, dir))
            && *k == key
        {
            return found.clone();
        }
        let found = self.body_view(txn, dir).and_then(|v| {
            let bytes = &v.decoded.bytes[..];
            let text = std::str::from_utf8(bytes).ok().filter(|_| bytes.len() <= JWT_SCAN_LIMIT)?;
            traffic_police_core::values::find_jwt(text).map(|r| text[r].to_string())
        });
        // a view still being made is looked at again when it is there
        if !self.body_decoding(txn, dir) {
            if self.jwt_scans.len() >= 256 {
                self.jwt_scans.clear();
            }
            self.jwt_scans.insert((txn, dir), (key, found.clone()));
        }
        found
    }

    /// Bodies queued for decoding, for the event loop to run.
    pub fn take_body_jobs(&mut self) -> Vec<BodyJob> {
        self.bodies.take_jobs()
    }

    pub fn finish_body(&mut self, job: BodyJob, view: BodyView) {
        self.bodies.finish(&job, view);
    }

    /// Which response body the detail pane shows.
    pub fn response_dir(&self, txn: TxnIdx) -> BodyDir {
        let t = self.view_store().txn(txn);
        if t.delivered_body.is_some() && !self.detail.original { BodyDir::Delivered } else { BodyDir::Response }
    }

    // --- messages and commands ---------------------------------------------------------------

    pub fn flash(&mut self, msg: impl Into<String>) {
        self.message = Some((msg.into(), Instant::now()));
    }

    pub fn current_message(&self) -> Option<&str> {
        self.message.as_ref().filter(|(_, at)| at.elapsed() < Duration::from_secs(4)).map(|(m, _)| m.as_str())
    }

    fn send(&mut self, cmd: BackendCommand) -> bool {
        match &self.commands {
            Some(tx) => tx.send(cmd).is_ok(),
            None => false,
        }
    }

    // --- selection ---------------------------------------------------------------------------

    fn select_row(&mut self, row: usize) {
        let len = self.view_rows().len();
        if len == 0 {
            return;
        }
        let row = row.min(len - 1);
        self.list_cursor = row;
        self.list.to_cursor();
        self.follow_list = row == len - 1 && self.is_live();
        if !self.follow_list {
            self.follow_open = false;
        }
        let txn = self.view_rows().rows()[row].txn();
        if self.selected != Some(txn) {
            self.selected = Some(txn);
            self.reset_detail_position();
        }
        self.list.fit(row, len, self.list.view);
    }

    /// Another request in the detail pane starts at its top.
    fn reset_detail_position(&mut self) {
        (self.detail.cursor, self.detail.held) = (0, false);
        self.set_detail_top(wrap::Top::default());
        self.detail.hscroll = 0;
        self.detail.expanded_runs.clear();
        self.detail.original = false;
    }

    /// Lines a half-page jump moves in a box `visible` rows tall (`[ui] scroll`, else half).
    pub(crate) fn half_page(&self, visible: usize) -> usize {
        if self.prefs.scroll > 0 { usize::from(self.prefs.scroll) } else { (visible / 2).max(1) }
    }

    pub fn select_txn(&mut self, txn: TxnIdx) {
        if let Some(pos) = self.view_rows().position(txn) {
            self.select_row(pos);
        }
        if self.selected != Some(txn) {
            // not a row of its own: the filter or the range hides it, or it is in a closed group,
            // whose row stands for the newest one. It is the selected one all the same.
            self.selected = Some(txn);
            (self.follow_list, self.follow_open) = (false, false);
            self.reset_detail_position();
        }
    }

    pub(crate) fn open_detail(&mut self) {
        if self.selected.is_some() {
            self.detail_open = true;
            self.follow_open = false;
            self.focus = Focus::Detail;
        }
    }

    /// The open request stays the one it is when new ones come.
    pub(crate) fn hold_open(&mut self) {
        self.follow_open = false;
    }

    pub(crate) fn close_detail(&mut self) {
        self.detail_open = false;
        if matches!(self.focus, Focus::Detail | Focus::Preview) {
            self.focus = Focus::List;
        }
    }

    // --- graph -------------------------------------------------------------------------------

    fn zoom(&mut self, dir: i32, pointed: Option<Ts>) {
        let i = SPANS.iter().position(|&s| s >= self.graph.span).unwrap_or(SPANS.len() - 1) as i32;
        let j = (i - dir).clamp(0, SPANS.len() as i32 - 1) as usize;
        self.set_span(SPANS[j], pointed);
        self.flash(format!("window {}", traffic_police_core::fmt::duration(self.graph.span)));
    }

    /// Makes the window `span` wide. What is looked at stays where it is in it: what the mouse
    /// points at, or the graph's cursor while it shows; else the window's end does. A window that
    /// follows live goes on so, unless the cursor would be out of it.
    fn set_span(&mut self, span: u64, pointed: Option<Ts>) {
        let (left, right) = self.window();
        let old = self.graph.span.max(1);
        self.graph.span = span;
        let follows = self.graph.pinned_right.is_none();
        let cursor = self.graph.cursor.filter(|_| self.focus == Focus::Graph);
        let at = pointed.filter(|_| !follows).or(cursor).filter(|at| (left..=right).contains(at));
        if let Some(at) = at
            && !(follows && at >= right.saturating_sub(span))
        {
            let after = (right - at) as f64 / old as f64 * span as f64;
            self.end_window_at(at + after as u64);
        }
    }

    /// Moves the window to end at `right`; at the live edge it follows that again.
    fn end_window_at(&mut self, right: Ts) {
        let live = self.now();
        let earliest = self.view_store().origin() + self.graph.span / 10;
        let right = right.max(earliest.min(live));
        self.graph.pinned_right = (right < live).then_some(right);
    }

    fn pan(&mut self, frac: f64) {
        let (left, right) = self.window();
        let step = (self.graph.span as f64 * frac.abs()) as u64;
        let cursor = self.graph.cursor.unwrap_or(right.saturating_sub(self.graph.span / 2));
        let c = if frac < 0.0 { cursor.saturating_sub(step) } else { cursor + step };
        let origin = self.view_store().origin();
        let live_right = self.now();
        // not `clamp`, which panics if the clock ever reads earlier than the session's start
        let c = c.max(origin).min(live_right);
        self.graph.cursor = Some(c);
        if c < left {
            self.graph.pinned_right = Some(c + self.graph.span);
        } else if c > right {
            let r = c.min(live_right);
            self.graph.pinned_right = if r >= live_right { None } else { Some(r) };
        }
    }

    /// Move the graph window by `frac` of its width (negative: back in time). Reaching the live
    /// edge resumes following it.
    fn shift_window(&mut self, frac: f64) {
        let (_, right) = self.window();
        let step = (self.graph.span as f64 * frac.abs()) as u64;
        self.end_window_at(if frac < 0.0 { right.saturating_sub(step) } else { right + step });
        if self.graph.pinned_right.is_none() {
            self.follow_list = true;
        }
    }

    fn apply_graph_selection(&mut self, a: Ts, b: Ts) {
        let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
        if hi - lo < NS_PER_MS {
            self.graph.selection = None;
            return;
        }
        self.graph.selection = Some((lo, hi));
        self.rows.invalidate();
        self.follow_list = false;
        let clears = self.keymap.note(Action::Back, "clears");
        self.flash(format!("showing requests in the selected range{clears}"));
    }

    fn clear_graph_selection(&mut self) -> bool {
        let had = self.graph.selection.is_some() || self.graph.anchor.is_some();
        self.graph.selection = None;
        self.graph.anchor = None;
        self.rows.invalidate();
        had
    }

    /// Time at a column of the graph plot, if the point is on the plot.
    pub fn graph_time_at(&self, x: u16) -> Option<Ts> {
        let r = self.hits.rect_of(Target::Graph)?;
        if x < r.x || x >= r.x + r.width {
            return None;
        }
        let (left, right) = self.graph.drawn.unwrap_or_else(|| self.graph_window());
        let frac = f64::from(x - r.x) / f64::from(r.width.max(1));
        Some(left + ((right - left) as f64 * frac) as u64)
    }

    // --- freeze, pause, clear ----------------------------------------------------------------

    fn toggle_freeze(&mut self) {
        if let Some(mut f) = self.frozen.take() {
            // the frozen rows' own searches (after a filter change; before, they share the live
            // rows') are not wanted any more
            if f.rows.search_generation() != self.rows.search_generation() {
                f.rows.stop_searches();
            }
            self.flash("unfrozen");
            self.rows.invalidate();
        } else {
            let now = self.now();
            let mut rows = self.rows.clone();
            rows.invalidate();
            self.frozen = Some(Box::new(Frozen { store: self.store.clone(), rows, now, events_since: 0 }));
            let unfreezes = self.keymap.note(Action::Freeze, "unfreezes");
            self.flash(format!("frozen: capture continues in the background{unfreezes}"));
        }
    }

    fn toggle_recording(&mut self) {
        if !self.caps.pause {
            self.flash("this source cannot pause");
            return;
        }
        self.recording = !self.recording;
        let on = self.recording;
        self.send(BackendCommand::SetRecording(on));
        let now = self.now();
        let (kind, label) =
            if on { (MarkerKind::Resume, "recording resumed") } else { (MarkerKind::Pause, "recording paused") };
        self.store.apply(SessionEvent::Marker { source: None, at: now, kind, label: label.into() });
        self.flash(label);
    }

    /// `Space` in view 4: the log stops being read, or goes on after its last line, so what the
    /// device logged meanwhile comes in too (as Android Studio's pause does).
    pub(crate) fn toggle_log_pause(&mut self) {
        if !self.caps.live {
            self.flash("this session is not live: its log does not change");
            return;
        }
        self.log_paused = !self.log_paused;
        if let Some(tx) = &self.log_pause {
            let _ = tx.send(self.log_paused);
        }
        self.flash(match (self.log_paused, self.log_pause.is_some()) {
            (true, _) => format!("log paused: no new lines are read{}", self.keymap.note(Action::Pause, "goes on")),
            (false, true) => "the log goes on, with what the device logged meanwhile".into(),
            (false, false) => "the log goes on".into(),
        });
    }

    // --- beside other sessions -----------------------------------------------------------------

    /// Looks like `other`, whose app this one's is attached beside: the layout, the graph, the
    /// columns, also as changed since the start. What it shows of its own app (the view, the
    /// filter, the place in the list) begins as `config.toml` says.
    pub(crate) fn look_like(&mut self, other: &App) {
        self.theme = other.theme.clone();
        self.keymap = other.keymap.clone();
        self.prefs = other.prefs.clone();
        self.columns = other.columns.clone();
        self.split_pct = other.split_pct;
        self.wall_labels = other.wall_labels;
        self.graph_style = other.graph_style;
        self.graph_layout = other.graph_layout;
        self.graph_source = other.graph_source;
        self.graph_smoothing = other.graph_smoothing;
        self.fps = other.fps;
        self.frames.visible = other.frames.visible;
        self.clipboard = other.clipboard;
        self.images = other.images.like();
        self.others = other.others.clone();
        self.area = other.area;
        self.configured = other.configured.clone();
    }

    /// Another session comes to the screen. What was over this one closes, and the rest is as it
    /// was when this one comes back.
    pub(crate) fn leave(&mut self) {
        if self.overlay.is_dialog() {
            self.close_dialog();
        }
        (self.begun, self.drag, self.last_click, self.message) = (None, None, None, None);
    }

    pub(crate) fn clear_session(&mut self) {
        // (until 0.5.3 a session saved to a file after this still had what was cleared)
        if let Some(log) = &self.session_log
            && let Err(e) = log.clear(self.store.latest())
        {
            tracing::warn!("the recording was not cleared: {e}");
        }
        self.begin_with(self.store.restarted());
        self.flash("session cleared");
    }

    /// Shows this store from now on. How the UI is set up stays; what it knew of the one before
    /// goes.
    pub(crate) fn begin_with(&mut self, store: SessionStore) {
        self.store = store;
        self.logdawg.reset();
        self.stop_searches();
        // the filter, the sort and what is collapsed stay, as the bar and the header show them
        self.rows.restart();
        self.frozen = None;
        self.selected = None;
        self.diff_mark = None;
        self.detail_open = false;
        self.focus = Focus::List;
        // what is searched for stays too; what was found is gone
        self.search = DetailSearch { query: std::mem::take(&mut self.search.query), ..Default::default() };
        self.bodies.clear();
        self.jwt_scans.clear();
        self.list_cursor = 0;
        self.list = Scroll::default();
        self.follow_list = true;
        // live again: what the graph was looking at is gone
        self.graph.selection = None;
        self.graph.pinned_right = None;
        self.graph.cursor = None;
        self.graph.anchor = None;
    }

    /// Logdawg's `x`: the log goes, the requests stay.
    pub(crate) fn clear_logs(&mut self) {
        self.store.logs_mut().clear();
        if let Some(saved) = &self.saved
            && let Err(e) = saved.clear_lines(self.store.logs().end_id())
        {
            tracing::warn!("the log that is kept was not cleared: {e}");
        }
        if let Some(f) = &mut self.frozen {
            f.store.logs_mut().clear();
        }
        self.logdawg.reset();
        self.flash("log cleared");
    }

    /// `[logdawg] filter`: the view's filter at start, as if typed.
    pub fn set_log_filter_text(&mut self, text: &str) {
        self.log_filter_input = Input::new(text.to_string());
        self.apply_log_filter(text);
    }

    /// Applies Logdawg's filter as it is typed (a filter that does not parse leaves the one
    /// before active).
    pub fn apply_log_filter(&mut self, text: &str) {
        match traffic_police_core::logdawg::filter::LogFilter::parse(text) {
            Ok(f) => {
                self.logdawg.set_filter(f);
                self.log_filter_error = None;
            }
            Err(e) => self.log_filter_error = Some(e),
        }
    }

    // --- input -------------------------------------------------------------------------------

    pub fn handle_event(&mut self, ev: Event) {
        match ev {
            Event::Key(k) if k.kind != KeyEventKind::Release => self.handle_key(k),
            Event::Mouse(m) => self.handle_mouse(m),
            Event::Paste(text) => self.paste(&text),
            _ => {}
        }
    }

    /// A paste goes into the text being typed, as if typed at once; when none is, nowhere.
    fn paste(&mut self, text: &str) {
        self.begun = None;
        match self.overlay {
            Overlay::Jq => input::insert(&mut self.jq_input, text),
            Overlay::Search => {
                input::insert(&mut self.search_input, text);
                self.search_typed();
            }
            Overlay::Prompt => {
                if let Some(p) = &mut self.prompt {
                    input::insert(&mut p.input, text);
                }
            }
            Overlay::Palette => {
                if let Some(p) = &mut self.palette {
                    p.insert(text);
                }
            }
            Overlay::Filter => {
                input::insert(&mut self.filter_input, text);
                self.filter_typed();
            }
            Overlay::LogFilter => {
                input::insert(&mut self.log_filter_input, text);
                self.log_filter_typed();
            }
            Overlay::None if self.form_has_keys() => self.form_paste(text),
            _ => {}
        }
    }

    /// The search text changed: its first match from the cursor on shows.
    fn search_typed(&mut self) {
        let q = self.search_input.value().to_string();
        self.set_search(&q, true);
    }

    /// The filter's text changed: the list follows it (its body searches once typing pauses).
    fn filter_typed(&mut self) {
        let text = self.filter_input.value().to_string();
        self.apply_filter(&text);
        self.search_hold = Some(Instant::now() + SEARCH_PAUSE);
    }

    fn log_filter_typed(&mut self) {
        let text = self.log_filter_input.value().to_string();
        self.apply_log_filter(&text);
    }

    /// The rule form's checks and its match, again, on the requests the views show.
    pub(crate) fn form_recheck(&mut self) {
        let store = self.frozen.as_ref().map_or(&self.store, |f| &f.store);
        if let Some(form) = &mut self.form {
            form.recheck(store);
        }
    }

    /// Whether the rule form is open and takes the keys.
    pub(crate) fn form_has_keys(&self) -> bool {
        self.form.is_some() && self.view == View::Rules && self.focus == Focus::List
    }

    pub fn handle_key(&mut self, k: KeyEvent) {
        // keys can arrive faster than frames; act on the rows as they are now
        self.refresh();
        let begun = self.begun.take();
        if let Some(first) = begun
            && let Some(a) = self.keymap.after(first, &k)
        {
            return self.second_key(a);
        }
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        // as in Neovim, Ctrl+C does not quit, and says what does; unless `[keymap]` binds it: to
        // quit, it quits from anywhere, as in other terminal programs
        if ctrl && k.code == KeyCode::Char('c') {
            match self.keymap.action(&k) {
                Some(Action::Quit) => {
                    self.quit();
                    return;
                }
                None if self.keymap.begins(&k).is_none() => {
                    self.flash(self.keymap.quit_hint());
                    return;
                }
                _ => {}
            }
        }
        // a key that does nothing after the first one says so, and does not do what it is for
        // alone either: it was pressed for something else. Esc takes the first one back, and the
        // first one again (held a little too long, it comes twice) begins again.
        if let Some(first) = begun {
            if !self.begin(&k) && self.keymap.action(&k) != Some(Action::Back) {
                self.flash(format!("{first} {} does nothing", Key::of(&k)));
            }
            return;
        }
        match self.overlay {
            Overlay::Help => {
                self.help_key(self.keymap.action(&k));
                return;
            }
            Overlay::Diff => {
                self.diff_key(k);
                return;
            }
            Overlay::Decoded => {
                self.decoded_key(k);
                return;
            }
            Overlay::Palette => {
                self.palette_key(k);
                return;
            }
            Overlay::ConfirmClear | Overlay::ConfirmDiscard | Overlay::ConfirmClearLogs | Overlay::ConfirmDetach => {
                self.answer(matches!(k.code, KeyCode::Char('y' | 'Y')));
                return;
            }
            Overlay::Apps => {
                if !self.begin(&k) {
                    self.apps_key(k);
                }
                return;
            }
            Overlay::LogFilter => {
                match k.code {
                    KeyCode::Esc => {
                        let before = self.log_filter_before.take().unwrap_or_default();
                        self.log_filter_input = Input::new(before.clone());
                        self.apply_log_filter(&before);
                        self.log_filter_error = None;
                        self.overlay = Overlay::None;
                    }
                    KeyCode::Enter => {
                        self.log_filter_before = None;
                        self.log_filter_error = None;
                        self.overlay = Overlay::None;
                        if self.log_filter_input.value().trim().is_empty() {
                            self.flash("filter cleared: every line of the device");
                        }
                    }
                    _ => {
                        self.log_filter_input.handle_event(&Event::Key(k));
                        self.log_filter_typed();
                    }
                }
                return;
            }
            Overlay::Columns { cursor } => {
                let n = Column::OPTIONAL.len();
                let action = self.keymap.action(&k);
                match action {
                    Some(Action::Up) => self.overlay = Overlay::Columns { cursor: (cursor + n - 1) % n },
                    Some(Action::Down) => self.overlay = Overlay::Columns { cursor: (cursor + 1) % n },
                    Some(Action::Top) => self.overlay = Overlay::Columns { cursor: 0 },
                    Some(Action::Bottom) => self.overlay = Overlay::Columns { cursor: n - 1 },
                    _ if action == Some(Action::Activate) || k.code == KeyCode::Char(' ') => self.toggle_column(cursor),
                    _ => self.overlay = Overlay::None,
                }
                return;
            }
            Overlay::Jq => {
                match k.code {
                    KeyCode::Esc => self.overlay = Overlay::None,
                    KeyCode::Enter => {
                        self.overlay = Overlay::None;
                        self.run_jq();
                    }
                    _ => {
                        self.jq_input.handle_event(&Event::Key(k));
                    }
                }
                return;
            }
            Overlay::Filter => {
                match k.code {
                    KeyCode::Esc => {
                        let before = self.filter_before.take();
                        self.set_filter(before);
                        self.overlay = Overlay::None;
                        self.search_hold = None;
                    }
                    KeyCode::Enter => {
                        self.filter_before = None;
                        self.filter_error = None;
                        self.overlay = Overlay::None;
                        // the filter is done: its searches start now
                        self.search_hold = None;
                        if self.filter_input.value().trim().is_empty() {
                            // also when nothing was typed over a rule's match
                            self.set_filter(None);
                            self.flash("filter cleared");
                        }
                    }
                    _ => {
                        self.filter_input.handle_event(&Event::Key(k));
                        self.filter_typed();
                    }
                }
                return;
            }
            Overlay::Menu => {
                let Some(menu) = &mut self.menu else {
                    self.overlay = Overlay::None;
                    return;
                };
                let n = menu.items.len();
                // an entry's own letter first: the menu shows it, so it wins over the keys that
                // move and close (up to 0.3.1 `q`, `j` and `k` did those instead of running the
                // copy menu's "request body" and "one header" and the value menu's "decode JWT")
                let plain = !k.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
                if let KeyCode::Char(c) = k.code
                    && plain
                    && let Some(item) = menu.items.iter().find(|i| i.key == c)
                {
                    let action = item.action.clone();
                    self.run_menu(action);
                    return;
                }
                match self.keymap.action(&k) {
                    Some(Action::Back | Action::Quit) => {
                        self.overlay = Overlay::None;
                        self.menu = None;
                    }
                    Some(Action::Up) if n > 0 => menu.cursor = (menu.cursor + n - 1) % n,
                    Some(Action::Down) if n > 0 => menu.cursor = (menu.cursor + 1) % n,
                    Some(Action::Top | Action::PageUp | Action::HalfPageUp) => menu.cursor = 0,
                    Some(Action::Bottom | Action::PageDown | Action::HalfPageDown) => menu.cursor = n.saturating_sub(1),
                    Some(Action::Activate) => {
                        if let Some(item) = menu.items.get(menu.cursor) {
                            let action = item.action.clone();
                            self.run_menu(action);
                        }
                    }
                    _ => {}
                }
                return;
            }
            Overlay::Prompt => {
                match k.code {
                    KeyCode::Esc => {
                        self.overlay = Overlay::None;
                        self.prompt = None;
                    }
                    KeyCode::Enter => self.finish_prompt(),
                    _ => {
                        if let Some(p) = &mut self.prompt {
                            p.input.handle_event(&Event::Key(k));
                        }
                    }
                }
                return;
            }
            Overlay::Search => {
                match k.code {
                    KeyCode::Esc => {
                        let before = self.search_before.take().unwrap_or_default();
                        self.search_input = Input::new(before.clone());
                        self.set_search(&before, false);
                        self.overlay = Overlay::None;
                    }
                    KeyCode::Enter => {
                        self.search_before = None;
                        self.overlay = Overlay::None;
                        self.search.to_report = true;
                    }
                    _ => {
                        self.search_input.handle_event(&Event::Key(k));
                        self.search_typed();
                    }
                }
                return;
            }
            Overlay::None => {}
        }

        // a cursor in the text of an open request
        if self.reading_key(&k) {
            return;
        }
        // a text being typed in the rule form takes every key
        let typing = self.form_has_keys() && self.form.as_ref().is_some_and(|f| f.editing.is_some());
        if !typing && self.begin(&k) {
            return;
        }
        // the rule form takes the keys of the Rules view while it is open
        if self.form_has_keys() && self.form_key(k) {
            return;
        }
        if let Some(action) = self.keymap.action(&k) {
            self.run(action);
        } else if k.code == KeyCode::Char('q') && k.modifiers.is_empty() {
            // `q` quit until 2026-10-08 (and does with `quit = "q"`): say what does
            self.flash(self.keymap.quit_hint());
        }
    }

    /// The first of two keys: the footer shows how they go on. False for any other key.
    fn begin(&mut self, k: &KeyEvent) -> bool {
        self.begun = self.keymap.begins(k);
        self.begun.is_some()
    }

    /// The second of two keys: runs their action, as one key alone does.
    fn second_key(&mut self, a: Action) {
        if self.lists_apps() {
            // the keys that opened the list close it
            self.close_dialog();
            if a == Action::Apps {
                return;
            }
        }
        if self.form_has_keys() { self.form_action(a) } else { self.run(a) }
    }

    /// Quits, unless files are being written: then the first quit says so and waits for them to
    /// end, and a second one stops them (their files are removed) and quits at once.
    fn quit(&mut self) {
        if !self.exports.is_empty() && !self.quit_when_written {
            return self.quit_once_written(self.exports.iter().map(|e| e.path.clone()).collect());
        }
        self.stop_exports();
        self.should_quit = true;
    }

    /// Waits with quitting for these files, and says so.
    pub(crate) fn quit_once_written(&mut self, files: Vec<PathBuf>) {
        self.quit_when_written = true;
        let what = match files.as_slice() {
            [one] => format!("{} is written · quit again to stop it", one.display()),
            more => format!("the {} files are written · quit again to stop them", more.len()),
        };
        self.flash(format!("quitting once {what} and quit now"));
    }

    /// Lists what a filter keeps, all without one; the bar shows its source (what was typed, or
    /// the label of a rule's match).
    pub fn set_filter(&mut self, filter: Option<Arc<Filter>>) {
        self.filter_input = Input::new(filter.as_ref().map(|f| f.source.clone()).unwrap_or_default());
        self.use_filter(filter);
    }

    fn use_filter(&mut self, filter: Option<Arc<Filter>>) {
        self.filter_error = None;
        if let Some(f) = &mut self.frozen {
            f.rows.set_filter(filter.clone());
        }
        self.rows.set_filter(filter);
        self.follow_list = self.is_live() && !self.detail_open;
    }

    /// Runs an action, from a key or the command palette.
    pub fn run(&mut self, a: Action) {
        if self.view == View::Logdawg && matches!(self.focus, Focus::List | Focus::Graph) {
            let list = self.focus == Focus::List;
            match a {
                Action::Find => {
                    let text = self.log_filter_input.value();
                    // left where it does not parse, it says so again
                    self.log_filter_error = traffic_police_core::logdawg::filter::LogFilter::parse(text).err();
                    self.log_filter_before = Some(text.to_string());
                    self.overlay = Overlay::LogFilter;
                    self.focus = Focus::List;
                    return;
                }
                Action::Clear => {
                    self.overlay = Overlay::ConfirmClearLogs;
                    return;
                }
                Action::Pause => return self.toggle_log_pause(),
                Action::LogRequests => return self.toggle_logged_requests(),
                Action::Copy if list => return self.logdawg_copy(),
                Action::Collapse
                | Action::Sort
                | Action::SortReverse
                | Action::Columns
                | Action::Pin
                | Action::NewRule
                | Action::Diff
                | Action::Save
                    if list =>
                {
                    let keys = &self.keymap;
                    self.flash(format!(
                        "not in Logdawg{}{}{}{}",
                        keys.note(Action::Find, "filters the log"),
                        keys.note(Action::Activate, "opens a line"),
                        keys.note(Action::Copy, "copies it"),
                        keys.note(Action::ViewConnections, "the requests"),
                    ));
                    return;
                }
                Action::Up
                | Action::Down
                | Action::Top
                | Action::Bottom
                | Action::PageUp
                | Action::PageDown
                | Action::HalfPageUp
                | Action::HalfPageDown
                | Action::Activate
                    if list =>
                {
                    return self.logdawg_action(a);
                }
                _ => {}
            }
        }
        let not_detail = !matches!(self.focus, Focus::Detail | Focus::Preview);
        match a {
            Action::Quit => self.quit(),
            Action::Help => self.overlay = Overlay::Help,
            Action::ViewConnections => self.set_view(View::Connections),
            Action::ViewThreads => self.set_view(View::Threads),
            Action::ViewRules => self.set_view(View::Rules),
            Action::ViewLogdawg => self.set_view(View::Logdawg),
            Action::FocusNext => self.cycle_focus(1),
            Action::FocusPrev => self.cycle_focus(-1),
            Action::Pause if self.view == View::Rules && self.focus == Focus::List => self.toggle_rule(),
            Action::Pause => self.toggle_recording(),
            Action::Freeze => self.toggle_freeze(),
            Action::Live => {
                // a frozen view follows nothing, so it is live again too
                if self.frozen.is_some() {
                    self.toggle_freeze();
                }
                self.graph.pinned_right = None;
                self.graph.cursor = None;
                self.follow_list = true;
                if !self.detail_open {
                    self.list_cursor = self.view_rows().len().saturating_sub(1);
                }
                self.flash("following live");
            }
            Action::ZoomIn => self.zoom(1, None),
            Action::ZoomOut => self.zoom(-1, None),
            Action::ZoomReset => {
                self.set_span(DEFAULT_SPAN, None);
                self.flash("window reset");
            }
            Action::GraphSource => {
                self.graph_source = self.graph_source.toggled();
                self.flash(format!("graph: {}", self.graph_source.label()));
            }
            Action::TimeLabels => {
                self.wall_labels = !self.wall_labels;
                self.flash(if self.wall_labels { "time axis: wall clock" } else { "time axis: since session start" });
            }
            Action::GraphStyle => {
                self.graph_style = self.graph_style.next();
                self.flash(format!("graph style: {}", self.graph_style.name()));
            }
            Action::GraphLayout => {
                self.graph_layout = self.graph_layout.next();
                self.flash(format!("graph layout: {}", self.graph_layout.name()));
            }
            Action::FrameRate => {
                self.frames.visible = !self.frames.visible;
                self.flash(if self.frames.visible { "showing the frame rate" } else { "frame rate hidden" });
            }
            Action::Collapse if not_detail => {
                let on = !self.rows.collapse;
                self.rows.set_collapse(on);
                if let Some(f) = &mut self.frozen {
                    f.rows.set_collapse(on);
                }
                self.flash(if on { "collapsing repeated calls" } else { "showing every call" });
            }
            Action::Columns => self.overlay = Overlay::Columns { cursor: 0 },
            Action::Sort if not_detail => self.cycle_sort(),
            Action::SortReverse if not_detail => {
                let mut s = self.rows.sort;
                s.descending = !s.descending;
                self.set_sort(s);
            }
            Action::Clear => self.overlay = Overlay::ConfirmClear,
            Action::LogRequests => {
                let opens = self.keymap.note(Action::ViewLogdawg, "opens it");
                self.flash(format!("this shows or hides the requests in Logdawg{opens}"));
            }
            Action::Apps => self.open_apps(),
            Action::SwitchApp if self.others.is_some() => self.ask = Some(Ask::Pick),
            Action::SwitchApp => {
                self.flash("another app can be attached in a session on a device, not in the demo or an opened file");
            }
            Action::SelectRange if not_detail => {
                self.focus = Focus::Graph;
                let (_, right) = self.window();
                let c = self.graph.cursor.unwrap_or(right.saturating_sub(self.graph.span / 4));
                self.graph.cursor = Some(c);
                match self.graph.anchor.take() {
                    None => {
                        self.graph.anchor = Some(c);
                        let keys = &self.keymap;
                        let move_its_end = match keys.key_label(Action::Left) + &keys.key_label(Action::Right) {
                            arrows if arrows.is_empty() => arrows,
                            arrows => format!(" · {arrows} move its end"),
                        };
                        self.flash(format!(
                            "a range from here{move_its_end}{}{}",
                            keys.note(Action::SelectRange, "applies it"),
                            keys.note(Action::Back, "cancels"),
                        ));
                    }
                    Some(a) => self.apply_graph_selection(a, c),
                }
            }
            Action::Back => self.back(),
            // from the body box: in the tab below that shows this body
            Action::Find if self.focus == Focus::Preview => {
                self.focus = Focus::Detail;
                self.set_tab(match self.explorer.tab {
                    crate::explorer::BodyTab::Response => Tab::Response,
                    crate::explorer::BodyTab::Request => Tab::Request,
                });
                self.run(Action::Find);
            }
            Action::Find if self.focus != Focus::Detail => {
                let filter = self.rows.filter.clone();
                if filter.as_ref().is_some_and(|f| !f.is_text()) {
                    // a rule's match is no text to change: what is typed takes its place
                    self.filter_input = Input::default();
                }
                self.filter_before = filter;
                // left where it does not parse, it says so again
                self.filter_error = Filter::parse(self.filter_input.value()).err();
                self.overlay = Overlay::Filter;
                if self.focus == Focus::Graph {
                    self.focus = Focus::List;
                }
            }
            Action::Pin => self.toggle_pin(),
            Action::NewRule => self.new_rule_from_selected(),
            Action::Find if self.detail_open => {
                self.search_before = Some(self.search.query.clone());
                self.search_input = Input::new(self.search.query.clone());
                self.overlay = Overlay::Search;
            }
            Action::FindNext | Action::FindPrev if matches!(self.focus, Focus::Detail | Focus::Preview) => {
                self.step_search(if a == Action::FindNext { 1 } else { -1 });
            }
            Action::Find | Action::FindNext | Action::FindPrev => {
                let keys = &self.keymap;
                self.flash(format!(
                    "the search is for an open request{}{}",
                    keys.note(Action::Activate, "opens one"),
                    keys.note(Action::Find, "filters the list"),
                ));
            }
            Action::Copy => self.open_copy_menu(),
            Action::Save => self.open_save_prompt(),
            Action::Export => self.open_export_menu(),
            Action::Diff => self.diff_action(),
            Action::Palette => self.open_palette(),
            Action::BodyBox => self.toggle_body_box(),
            Action::BodyTab if !self.detail_open => {
                self.flash(format!("no request is open{}", self.keymap.note(Action::Activate, "opens one")))
            }
            Action::BodyTab if !self.prefs.body_box => self.flash(self.body_box_hidden()),
            Action::BodyTab => self.toggle_body_tab(),
            _ => match self.focus {
                Focus::Graph => self.graph_action(a),
                Focus::List => match self.view {
                    View::Connections => self.list_action(a),
                    View::Threads => self.threads_action(a),
                    View::Rules => self.rules_action(a),
                    View::Logdawg => self.logdawg_action(a),
                },
                Focus::Preview => self.explorer_action(a),
                Focus::Detail => self.detail_action(a),
            },
        }
    }

    /// Applies filter text as it is typed: a filter that parses replaces the active one; one
    /// that does not is marked where it breaks and the active filter stays.
    pub fn apply_filter(&mut self, text: &str) {
        match Filter::parse(text) {
            Ok(f) => self.use_filter(f.map(Arc::new)),
            Err(e) => self.filter_error = Some(e),
        }
    }

    /// Sets the detail search; `jump` moves to the first match from the cursor on. The next frame
    /// searches, or the key that needs what it finds ([`App::finish_search`]).
    fn set_search(&mut self, q: &str, jump: bool) {
        if q != self.search.query {
            self.search = DetailSearch { query: q.to_string(), to_first: jump, ..Default::default() };
        }
    }

    /// Goes on with the search in what the pane shows, for a slice of time.
    pub fn refresh_search(&mut self, doc: &detail::Doc) {
        self.search_rows(doc, Some(Instant::now() + SEARCH_SLICE));
        if self.search.to_report && !self.search.unfinished() {
            self.report_search();
        }
    }

    /// Searches what is left at once.
    fn finish_search(&mut self) {
        let doc = detail::build_doc(self);
        self.search_rows(&doc, None);
    }

    /// Searches the rows of `doc` that were not searched as they are now, until `until` or to the
    /// end.
    fn search_rows(&mut self, doc: &detail::Doc, until: Option<Instant>) {
        /// The clock is read after this many rows: most take a fraction of a microsecond.
        const ROWS: usize = 256;
        let Some(txn) = self.selected else { return };
        if self.search.query.is_empty() {
            return;
        }
        let (tab, parsed) = (self.detail.tab, (self.detail.parsed, self.detail.pretty));
        let now = Searched { txn, tab, parsed, head: doc.head.len(), len: doc.len(), rev: doc.rev };
        let before = self.search.searched;
        if before == Some((now, now.len)) {
            return;
        }
        let pattern = self.search.pattern.take().or_else(|| {
            regex::RegexBuilder::new(&regex::escape(&self.search.query)).case_insensitive(true).build().ok()
        });
        // none when the text is too long for one: nothing has it
        let Some(pattern) = pattern else {
            self.search.searched = Some((now, now.len));
            return;
        };
        let from = match before {
            Some((what, rows)) if what == now => rows,
            // more messages of a socket, which come at its end; its head counts them
            Some((what, rows))
                if doc.messages
                    && what.len < now.len
                    && rows >= now.head
                    && what == (Searched { len: what.len, ..now }) =>
            {
                let mut found = Vec::new();
                self.find_in_rows(&pattern, doc, 0..now.head, &mut found);
                self.search.put(0..now.head, found);
                rows
            }
            // the same tab, changed: what was found in a row stays until it is searched
            Some((what, _)) if (what.txn, what.tab, what.parsed) == (txn, tab, parsed) => 0,
            _ => {
                self.search.matches.clear();
                self.search.current = None;
                0
            }
        };
        let (mut to, mut found) = (from, Vec::new());
        while to < now.len {
            let rows = to..(to + ROWS).min(now.len);
            to = rows.end;
            self.find_in_rows(&pattern, doc, rows, &mut found);
            if until.is_some_and(|until| Instant::now() >= until) {
                break;
            }
        }
        // at the end, nothing is left of rows that are gone
        self.search.put(from..if to < now.len { to } else { usize::MAX }, found);
        self.search.searched = Some((now, to));
        self.search.pattern = Some(pattern);
        if self.search.to_first {
            let cursor = self.detail.cursor;
            let k = self.search.matches.partition_point(|m| m.row < cursor);
            let any = k < self.search.matches.len();
            if any || to == now.len {
                self.search.to_first = false;
                self.go_to_match(if any { k } else { 0 });
            }
        }
    }

    /// The matches in some rows of `doc`: each row whole, so also where a row wraps.
    fn find_in_rows(
        &mut self,
        pattern: &regex::Regex,
        doc: &detail::Doc,
        rows: std::ops::Range<usize>,
        found: &mut Vec<SearchMatch>,
    ) {
        let Some(txn) = self.selected else { return };
        for row in rows {
            let Some(text) = detail::row_text(self, doc, row, txn) else { continue };
            // columns counted on from the match before: a line can be megabytes long
            let (mut at, mut col) = (0, 0);
            for m in pattern.find_iter(&text) {
                let start = col + cols(&text[at..m.start()]);
                (at, col) = (m.end(), start + cols(m.as_str()));
                found.push(SearchMatch { row, start, end: col });
            }
        }
    }

    /// Whether a request's boxes are on the screen: the log takes all of it.
    pub(crate) fn detail_shown(&self) -> bool {
        self.detail_open && self.selected.is_some() && self.view != View::Logdawg
    }

    fn go_to_match(&mut self, k: usize) {
        let Some(m) = self.search.matches.get(k).copied() else { return };
        self.search.current = Some(k);
        self.focus = Focus::Detail;
        (self.detail.cursor, self.detail.held) = (m.row, true);
        let Some(txn) = self.selected else { return };
        let doc = detail::build_doc(self);
        // the row that the match is on, of a line that wraps or a message of several
        let (part, start) = detail::row_part_at(self, &doc, m.row, txn, self.detail_width.max(1), m.start);
        self.show_detail_row(&doc, txn, part);
        // keep a match on a long line in view
        let (hs, end) = (usize::from(self.detail.hscroll), start + (m.end - m.start));
        if !self.prefs.wrap && (start < hs || end > hs + self.detail_width.max(20)) {
            self.detail.hscroll = start.saturating_sub(10).min(u16::MAX as usize) as u16;
        }
        self.reading_to(m.row, m.start);
    }

    fn step_search(&mut self, dir: i32) {
        if self.search.query.is_empty() {
            let searches = self.keymap.note(Action::Find, "searches this tab");
            self.flash(format!("nothing is searched for{searches}"));
            return;
        }
        let mut to = self.search.step(self.detail.cursor, dir);
        if to.is_none() && self.search.unfinished() {
            // it goes around the end, or to rows not searched yet: that takes all of them
            self.finish_search();
            to = self.search.step(self.detail.cursor, dir);
        }
        let last = self.search.matches.len().saturating_sub(1);
        self.go_to_match(to.unwrap_or(if dir > 0 { 0 } else { last }));
        self.report_search();
    }

    /// Says what the search found, and the keys that go through it.
    fn report_search(&mut self) {
        self.search.to_report = false;
        if self.search.query.is_empty() {
            return;
        }
        if self.search.matches.is_empty() {
            self.flash(format!("no matches for {:?}", self.search.query));
            return;
        }
        let at = if self.search.current.is_some() { "match " } else { "" }.to_string() + &self.search.place();
        let next = self.keymap.note(Action::FindNext, "next");
        let previous = self.keymap.note(Action::FindPrev, "previous");
        self.flash(format!("{at}{next}{previous}"));
    }

    fn toggle_pin(&mut self) {
        let Some(txn) = self.selected else {
            self.flash("select a request to pin it");
            return;
        };
        let on = !self.view_store().txn(txn).pinned;
        self.store.set_pinned(txn, on);
        if let Some(f) = &mut self.frozen {
            f.store.set_pinned(txn, on);
        }
        self.flash(if on { "pinned · is:pinned filters pinned requests" } else { "unpinned" });
    }

    /// `body:` searches the filter is waiting for, ready to run off the UI task: none until typing
    /// pauses ([`SEARCH_PAUSE`]).
    pub fn take_search_jobs(&mut self) -> Vec<SearchBatch> {
        if self.search_hold.is_some_and(|until| Instant::now() < until) {
            return Vec::new();
        }
        self.search_hold = None;
        self.take_search_jobs_now(SEARCHES_PER_TURN)
    }

    /// At most `max` searches of those waiting (for each row model), also while typing. Each
    /// holds its transaction and where its bodies' bytes are, which the worker reads.
    fn take_search_jobs_now(&mut self, max: usize) -> Vec<SearchBatch> {
        let mut batches = Vec::new();
        let mut collect = |rows: &mut RowModel, store: &SessionStore| {
            let (ticket, wanted) = rows.take_body_wanted(max);
            let Some(filter) = rows.filter.clone().filter(|_| !wanted.is_empty()) else { return };
            let needles: Vec<Arc<str>> = filter.needles().iter().map(|n| Arc::from(n.as_str())).collect();
            let jobs = wanted
                .into_iter()
                .filter_map(|(txn, needle)| {
                    let text = needles.get(needle)?.clone();
                    let search = BodySearch::for_txn(store, txn, text);
                    Some(SearchJob { txn, needle, rev: store.txn(txn).rev, search })
                })
                .collect();
            batches.push(SearchBatch { ticket, jobs });
        };
        collect(&mut self.rows, &self.store);
        if let Some(f) = &mut self.frozen {
            collect(&mut f.rows, &f.store);
        }
        batches
    }

    /// Results of `body:` searches; those for other needles than the filter's now are dropped.
    pub fn finish_searches(&mut self, results: &[SearchResult]) {
        for r in results {
            self.rows.set_body_hit(r.generation, r.txn, r.needle, r.rev, r.hit);
            if let Some(f) = &mut self.frozen {
                f.rows.set_body_hit(r.generation, r.txn, r.needle, r.rev, r.hit);
            }
        }
    }

    /// Stops the `body:` searches still running: the session is cleared, or the UI ends.
    pub fn stop_searches(&mut self) {
        self.rows.stop_searches();
        if let Some(f) = &mut self.frozen {
            f.rows.stop_searches();
        }
    }

    /// Esc: one step back (a range being selected, the detail pane, a range, graph focus).
    fn back(&mut self) {
        if self.focus == Focus::Graph && self.clear_graph_selection() {
            return;
        }
        if self.detail_open {
            self.close_detail();
            return;
        }
        if self.clear_graph_selection() {
            return;
        }
        if self.focus == Focus::Graph {
            self.focus = Focus::List;
        }
    }

    pub(crate) fn set_view(&mut self, v: View) {
        self.view = v;
        // the log takes the whole width, so the request's boxes (and their focus) are not shown
        if self.focus == Focus::Graph || v == View::Logdawg {
            self.focus = Focus::List;
        }
    }

    fn cycle_focus(&mut self, dir: i32) {
        let mut order: Vec<Focus> = if self.detail_shown() {
            vec![Focus::Graph, Focus::List, Focus::Preview, Focus::Detail]
        } else {
            vec![Focus::Graph, Focus::List]
        };
        // hidden boxes take no focus
        order.retain(|f| match f {
            Focus::Graph => self.prefs.graph_height != Some(0),
            Focus::Preview => self.prefs.body_box && self.body_box_shown,
            _ => true,
        });
        let i = order.iter().position(|&f| f == self.focus).unwrap_or(1) as i32;
        let n = order.len() as i32;
        self.focus = order[((i + dir).rem_euclid(n)) as usize];
    }

    fn cycle_sort(&mut self) {
        let cols: Vec<Column> = self.columns.clone();
        let cur = self.rows.sort.column;
        let i = cols.iter().position(|&c| c == cur).map_or(0, |i| (i + 1) % cols.len());
        self.set_sort(Sort { column: cols[i], descending: false });
    }

    fn set_sort(&mut self, s: Sort) {
        self.rows.set_sort(s);
        if let Some(f) = &mut self.frozen {
            f.rows.set_sort(s);
        }
        self.follow_list = false;
        let what = if s.column == Column::Timeline { "time".to_string() } else { s.column.title().to_lowercase() };
        self.flash(format!("sorted by {what}{}", if s.descending { ", descending" } else { "" }));
    }

    /// Opens or closes the group of repeated calls on a row of the list; false when it is none.
    fn toggle_group(&mut self, row: usize) -> bool {
        let Some(Row::Group { members, expanded }) = self.view_rows().rows().get(row) else { return false };
        let (first, n, opens) = (members[0], members.len(), !expanded);
        if opens {
            self.list.show_below(row, n);
        }
        self.rows.toggle_group(first);
        // the frozen list has groups of its own
        if let Some(f) = &mut self.frozen {
            f.rows.toggle_group(first);
        }
        true
    }

    /// The wheel over the list: the view moves `by` rows and the cursor stays on it; at the end,
    /// one more turn follows new requests again, as `G` does. While a request is open it stays
    /// open, wherever the list goes.
    fn list_wheel(&mut self, by: isize) {
        let len = self.view_rows().len();
        if len == 0 {
            return;
        }
        let moved = self.list.wheel(by);
        if self.detail_open {
            self.follow_open = false;
            return;
        }
        let to_end = by > 0 && !moved && self.list.scrolls();
        self.select_row(if to_end { len - 1 } else { self.list.nearest(self.list_cursor) });
    }

    fn list_action(&mut self, a: Action) {
        let len = self.view_rows().len();
        if len == 0 {
            return;
        }
        let cur = self.list_cursor;
        match a {
            Action::Up => self.select_row(cur.saturating_sub(1)),
            Action::Down => self.select_row(cur + 1),
            Action::PageUp => self.select_row(cur.saturating_sub(self.list.page())),
            Action::PageDown => self.select_row(cur + self.list.page()),
            Action::HalfPageUp | Action::HalfPageDown => {
                // like Neovim: the view and the cursor move together
                let n = self.half_page(self.list.view);
                let down = a == Action::HalfPageDown;
                self.list.wheel(if down { n as isize } else { -(n as isize) });
                self.select_row(if down { cur + n } else { cur.saturating_sub(n) });
            }
            Action::Top => self.select_row(0),
            Action::Bottom => {
                self.select_row(len - 1);
                // at the bottom, the list follows new requests again, also with a request open
                self.follow_open = self.follow_list && self.detail_open;
            }
            Action::Activate | Action::Right | Action::Left => {
                let open = match self.view_rows().rows()[cur] {
                    Row::Group { expanded, .. } => Some(expanded),
                    _ => None,
                };
                match (a, open) {
                    // on a member, ← closes its group, as in any tree
                    (Action::Left, None) => {
                        let rows = &self.view_rows().rows()[..=cur];
                        if matches!(rows[cur], Row::Member(_))
                            && let Some(group) = rows.iter().rposition(|r| matches!(r, Row::Group { .. }))
                        {
                            self.toggle_group(group);
                            self.select_row(group);
                        }
                    }
                    // → opens and closes, ← closes; Enter opens a group, then its newest request
                    (Action::Right, Some(_)) | (Action::Left, Some(true)) | (Action::Activate, Some(false)) => {
                        self.toggle_group(cur);
                    }
                    (Action::Activate, _) => self.open_detail(),
                    _ => {}
                }
            }
            _ => {}
        }
    }

    /// The bar of a lane that is nearest in time to a request: one that overlaps it, or the one
    /// with the least time between.
    pub(crate) fn bar_near(&self, lane: usize, txn: TxnIdx) -> Option<usize> {
        let (store, now) = (self.view_store(), self.now());
        let span = |i: TxnIdx| (store.txn(i).start, store.txn(i).end.unwrap_or(now));
        let (start, end) = span(txn);
        let away = |b: &Bar| {
            let (s, e) = span(b.txn);
            (s.saturating_sub(end) + start.saturating_sub(e), s.abs_diff(start))
        };
        let in_lane = self.bars.iter().enumerate().filter(|(_, b)| b.lane == lane);
        in_lane.min_by_key(|(_, b)| away(b)).map(|(i, _)| i)
    }

    fn threads_action(&mut self, a: Action) {
        if self.bars.is_empty() {
            return;
        }
        let n = self.bars.len();
        let cur = self.bar_cursor.min(n - 1);
        let (lane, txn) = (self.bars[cur].lane, self.selected.unwrap_or(self.bars[cur].txn));
        // to another lane: its request nearest in time to this one
        let to = |lane: Option<usize>| lane.and_then(|l| self.bar_near(l, txn)).unwrap_or(cur);
        // the page keys go to the lane that many rows away
        let paged = |rows: isize| {
            let row = self.bars[cur].row.saturating_add_signed(rows);
            to(self.bars.iter().min_by_key(|b| b.row.abs_diff(row)).map(|b| b.lane))
        };
        let (page, half) = (self.lanes.page() as isize, self.half_page(self.lanes.view) as isize);
        let next = match a {
            Action::PageUp => paged(-page),
            Action::PageDown => paged(page),
            Action::HalfPageUp => paged(-half),
            Action::HalfPageDown => paged(half),
            Action::Down => to(self.bars.iter().map(|b| b.lane).find(|&l| l > lane)),
            Action::Up => to(self.bars.iter().rev().map(|b| b.lane).find(|&l| l < lane)),
            // the selected request is out of the time shown: first to the one nearest to it
            Action::Right | Action::Left if self.bars[cur].txn != txn => cur,
            Action::Right => (cur + 1).min(n - 1),
            Action::Left => cur.saturating_sub(1),
            Action::Top => 0,
            Action::Bottom => n - 1,
            Action::Activate => {
                self.select_txn(txn);
                self.open_detail();
                return;
            }
            _ => cur,
        };
        self.bar_cursor = next;
        self.lanes.to_cursor();
        let txn = self.bars[next].txn;
        self.select_txn(txn);
    }

    /// Rules the Rules view lists: the file's, or the demo's own.
    pub(crate) fn rule_count(&self) -> usize {
        match &self.rules_file {
            Some(f) => f.entries.len(),
            None => self.rules.as_ref().map_or(0, |r| r.rules.len()),
        }
    }

    fn rules_action(&mut self, a: Action) {
        match a {
            Action::Activate => return self.edit_rule_in_form(),
            Action::EditFile => return self.edit_rules(),
            Action::NewRule | Action::AddItem => return self.new_rule_in_form(),
            Action::MoveUp => return self.move_rule(true),
            Action::MoveDown => return self.move_rule(false),
            _ => {}
        }
        let n = self.rule_count();
        if n == 0 {
            return;
        }
        self.rules_list.to_cursor();
        match a {
            Action::Up => self.rules_cursor = self.rules_cursor.saturating_sub(1),
            Action::Down => self.rules_cursor = (self.rules_cursor + 1).min(n - 1),
            Action::PageUp => self.rules_cursor = self.rules_cursor.saturating_sub(self.rules_list.page()),
            Action::PageDown => self.rules_cursor = (self.rules_cursor + self.rules_list.page()).min(n - 1),
            Action::HalfPageUp => {
                self.rules_cursor = self.rules_cursor.saturating_sub(self.half_page(self.rules_list.view))
            }
            Action::HalfPageDown => {
                self.rules_cursor = (self.rules_cursor + self.half_page(self.rules_list.view)).min(n - 1)
            }
            Action::Top => self.rules_cursor = 0,
            Action::Bottom => self.rules_cursor = n - 1,
            _ => {}
        }
    }

    fn graph_action(&mut self, a: Action) {
        match a {
            Action::Left => self.pan(-0.05),
            Action::Right => self.pan(0.05),
            Action::PageUp => self.pan(-0.5),
            Action::PageDown => self.pan(0.5),
            Action::HalfPageUp => self.pan(-0.25),
            Action::HalfPageDown => self.pan(0.25),
            Action::Activate => {
                if let (Some(a), Some(c)) = (self.graph.anchor.take(), self.graph.cursor) {
                    self.apply_graph_selection(a, c);
                }
            }
            Action::Down => self.focus = Focus::List,
            _ => {}
        }
    }

    fn detail_action(&mut self, a: Action) {
        let Some(txn) = self.selected else { return };
        match a {
            Action::Left => {
                return self.set_tab(Tab::ALL[(self.detail.tab.index() + Tab::ALL.len() - 1) % Tab::ALL.len()]);
            }
            Action::Right => return self.set_tab(Tab::ALL[(self.detail.tab.index() + 1) % Tab::ALL.len()]),
            Action::SelectRange => return self.start_reading(None),
            Action::Parsed if self.detail_lists_messages() => return self.toggle_pretty(),
            Action::Parsed => {
                self.detail.parsed = !self.detail.parsed;
                self.flash(if self.detail.parsed { "parsed view" } else { "source view" });
                return;
            }
            Action::Original => {
                let t = self.view_store().txn(txn);
                if t.rule_modified() {
                    self.detail.original = !self.detail.original;
                    self.flash(if self.detail.original {
                        "showing the original response"
                    } else {
                        "showing what the app received"
                    });
                } else {
                    self.flash("no rule changed this response");
                }
                return;
            }
            Action::Jq => {
                if matches!(self.detail.tab, Tab::Response | Tab::Request) {
                    self.overlay = Overlay::Jq;
                } else {
                    self.flash("jq filters work on the Response and Request tabs");
                }
                return;
            }
            Action::ScrollLeft | Action::ScrollRight if self.prefs.wrap => {
                self.flash("long lines wrap here; with [ui] wrap = false they scroll sideways instead");
                return;
            }
            Action::ScrollLeft => {
                self.detail.hscroll = self.detail.hscroll.saturating_sub(20);
                return;
            }
            Action::ScrollRight => {
                self.detail.hscroll = self.detail.hscroll.saturating_add(20);
                return;
            }
            _ => {}
        }
        let doc = detail::build_doc(self);
        let len = doc.len();
        let cur = self.detail.cursor.min(len.saturating_sub(1));
        let page = self.detail_height.max(2) - 1;
        // down from a WebSocket's newest message goes on with the ones that came since that was drawn
        let follows = self.detail_follows(&doc);
        match a {
            Action::Up | Action::Down => {
                let (top, down) = (self.detail_top(), a == Action::Down);
                let (top, cursor) = self.with_detail_lines(&doc, txn, |l| l.step(top, cur, down));
                self.set_detail_top(top);
                (self.detail.cursor, self.detail.held) = (cursor, !(follows && down) && cursor + 1 < len);
            }
            // the view moves by rows (a page, or half the box), and the cursor with it
            Action::PageUp | Action::PageDown | Action::HalfPageUp | Action::HalfPageDown => {
                let n = if matches!(a, Action::PageUp | Action::PageDown) {
                    page
                } else {
                    self.half_page(self.detail_height)
                };
                let down = matches!(a, Action::PageDown | Action::HalfPageDown);
                let top = self.detail_top();
                let (top, cursor) = self.with_detail_lines(&doc, txn, |l| l.half_page(top, cur, n, down));
                self.set_detail_top(top);
                (self.detail.cursor, self.detail.held) = (cursor, !(follows && down) && cursor + 1 < len);
            }
            Action::Top | Action::Bottom => {
                let cursor = if a == Action::Top { 0 } else { len.saturating_sub(1) };
                (self.detail.cursor, self.detail.held) = (cursor, cursor + 1 < len);
                self.show_detail_row(&doc, txn, 0);
            }
            Action::FoldAll | Action::UnfoldAll => {
                if let Some(dir) = doc.body_dir {
                    let fold = a == Action::FoldAll;
                    if let Some(v) = self.body_view(txn, dir) {
                        if fold { v.fold_all() } else { v.unfold_all() }
                    }
                }
            }
            Action::Activate => match doc.row(cur) {
                Some(DocRow::Body(i)) => {
                    let folded = doc.body_dir.is_some_and(|dir| {
                        self.detail.parsed
                            && self.body_view(txn, dir).is_some_and(|v| v.jq.is_none() && v.toggle_fold(i))
                    });
                    // a value (not a container): the value menu
                    if !folded {
                        self.open_value_menu(txn);
                    }
                }
                Some(DocRow::Message(i)) => self.open_ws_message(txn, i),
                Some(DocRow::Line(_) | DocRow::Hanging(..)) => {
                    if let Some((_, token)) = doc.tokens.iter().find(|(r, _)| *r == cur) {
                        let token = token.clone();
                        self.run_value_action(&crate::share::MenuAction::DecodeJwt(token));
                    } else {
                        self.open_value_menu(txn);
                    }
                }
                Some(DocRow::FrameRun { run }) => {
                    if !self.detail.expanded_runs.remove(&run) {
                        self.detail.expanded_runs.insert(run);
                    }
                }
                Some(DocRow::Frame { index }) => self.open_frame(txn, index),
                _ => {}
            },
            _ => {}
        }
    }

    /// The tab lists messages now: the Response tab of a WebSocket.
    pub(crate) fn detail_lists_messages(&self) -> bool {
        self.detail.tab == Tab::Response && self.selected.is_some_and(|txn| self.view_store().txn(txn).upgraded())
    }

    /// The tab goes on to a WebSocket's new messages as they come.
    pub(crate) fn detail_follows(&self, doc: &detail::Doc) -> bool {
        doc.messages && doc.body_len > 0 && self.prefs.follow && !self.detail.held
    }

    /// `p` where a WebSocket's messages are listed: each in pretty format, or on a row.
    pub(crate) fn toggle_pretty(&mut self) {
        self.detail.pretty = !self.detail.pretty;
        self.flash(if self.detail.pretty { "messages in pretty format" } else { "messages on one row each" });
        // each now has more rows, or fewer: the view begins with the same one
        (self.detail.scroll_part, self.explorer.scroll_part) = (0, 0);
        if let (true, Some(txn)) = (self.detail_lists_messages(), self.selected) {
            let doc = detail::build_doc(self);
            self.show_detail_row(&doc, txn, 0);
        }
        self.show_explorer_cursor();
    }

    /// The detail pane's top: a row, and how many of its rows are above the pane.
    pub(crate) fn detail_top(&self) -> wrap::Top {
        wrap::Top { line: self.detail.scroll, part: self.detail.scroll_part }
    }

    pub(crate) fn set_detail_top(&mut self, top: wrap::Top) {
        self.detail.scroll = top.line;
        self.detail.scroll_part = top.part;
    }

    /// Runs `f` over the detail pane's rows as the view sees them: one screen row each, or
    /// (`[ui] wrap`) the rows each takes at the pane's width.
    pub(crate) fn with_detail_lines<R>(
        &mut self,
        doc: &detail::Doc,
        txn: TxnIdx,
        f: impl FnOnce(&mut wrap::Lines) -> R,
    ) -> R {
        let (width, view) = (self.detail_width.max(1), self.detail_height.max(1));
        let mut rows = |i: usize| detail::row_height(self, doc, i, txn, width);
        let mut lines = wrap::Lines { len: doc.len(), view, rows: &mut rows };
        f(&mut lines)
    }

    /// Brings the cursor's row into view (all of it when it fits; else its row `part`).
    fn show_detail_row(&mut self, doc: &detail::Doc, txn: TxnIdx, part: usize) {
        let (top, cursor) = (self.detail_top(), self.detail.cursor);
        let top = self.with_detail_lines(doc, txn, |l| l.show(top, cursor, part));
        self.set_detail_top(top);
    }

    fn set_tab(&mut self, t: Tab) {
        if self.detail.tab != t {
            self.detail.tab = t;
            (self.detail.cursor, self.detail.held) = (0, false);
            self.set_detail_top(wrap::Top::default());
            self.detail.hscroll = 0;
        }
    }

    fn run_jq(&mut self) {
        let Some(txn) = self.selected else { return };
        let dir = if self.detail.tab == Tab::Request { BodyDir::Request } else { self.response_dir(txn) };
        let filter = self.jq_input.value().trim().to_string();
        let open = self.view_store().txn(txn).state.is_open();
        let Some(view) = self.body_view(txn, dir) else {
            let why = if self.body_decoding(txn, dir) {
                "the body is still being decoded; try again in a moment"
            } else if open {
                "the body has not arrived yet"
            } else {
                "this request has no body to filter"
            };
            self.flash(why);
            return;
        };
        if filter.is_empty() || filter == "." {
            view.clear_jq();
            self.flash("jq filter cleared");
            return;
        }
        let bytes = view.decoded.bytes.clone();
        self.jq_jobs.push(JqJob { txn, dir, filter, bytes });
        self.jq_running += 1;
        self.flash("running jq…");
    }

    /// Filters queued by input, for the event loop to run.
    pub fn take_jq_jobs(&mut self) -> Vec<JqJob> {
        std::mem::take(&mut self.jq_jobs)
    }

    /// Show a filter's result (ignored if the body changed or the user moved on).
    pub fn finish_jq(&mut self, job: JqJob, result: JqResult) {
        self.jq_running = self.jq_running.saturating_sub(1);
        let current = self.jq_input.value().trim() == job.filter;
        let Some(view) = self.body_view(job.txn, job.dir) else { return };
        if !current || view.decoded.bytes != job.bytes {
            return;
        }
        let ok = result.is_ok();
        view.set_jq(job.filter.clone(), result);
        if self.selected == Some(job.txn) {
            self.detail.parsed = true;
            self.detail.cursor = 0;
            self.set_detail_top(wrap::Top::default());
        }
        if ok {
            let edits = self.keymap.note(Action::Jq, "edits it (an empty one clears it)");
            self.flash(format!("jq {}{edits}", job.filter));
        } else {
            self.flash("jq failed; the error is shown in the body");
        }
    }

    /// Whether filters or body decodes are waiting to be run.
    pub fn has_queued_jobs(&self) -> bool {
        !self.jq_jobs.is_empty()
            || !self.export_jobs.is_empty()
            || self.bodies.has_queued()
            || self.rows.has_body_wanted()
            || self.frozen.as_ref().is_some_and(|f| f.rows.has_body_wanted())
            || self.detail_shown() && self.search.unfinished()
    }

    /// Run queued filters and body decodes on this thread, and the rest of a search (tests and
    /// single-frame renders).
    pub fn run_jobs_inline(&mut self) {
        if self.detail_shown() && self.search.unfinished() {
            self.finish_search();
        }
        for batch in self.take_search_jobs_now(usize::MAX) {
            let mut results = Vec::new();
            batch.run(|r| {
                results.extend(r);
                true
            });
            self.finish_searches(&results);
        }
        for job in self.take_body_jobs() {
            let view = job.run();
            self.finish_body(job, view);
        }
        for job in self.take_jq_jobs() {
            let result = (self.jq_runner)(&job.filter, &job.bytes);
            self.finish_jq(job, result);
        }
        for job in self.take_export_jobs() {
            let path = job.path.clone();
            let result = job.run();
            self.finish_export(&path, result);
        }
    }

    /// Whether something on screen changes with time alone (live axis, open requests, a
    /// message that will expire, a running filter).
    pub fn is_time_dependent(&self) -> bool {
        if self.message.as_ref().is_some_and(|(_, at)| at.elapsed() < Duration::from_secs(5))
            || self.jq_running > 0
            || self.search_hold.is_some()
            || self.rows.has_body_wanted()
            || self.frozen.as_ref().is_some_and(|f| f.rows.has_body_wanted())
            || self.bodies.building()
            || self.graph.scale.is_some_and(|s| s.easing())
            || self.graph.send_scale.is_some_and(|s| s.easing())
            || self.detail_shown() && self.search.unfinished()
        {
            return true;
        }
        if self.frozen.is_some() || self.now_override.is_some() {
            return false;
        }
        self.graph.pinned_right.is_none() && self.store.sources().any(|s| s.ended.is_none())
            || self.store.txns().iter().rev().take(256).any(|t| t.state.is_open())
    }

    fn open_frame(&mut self, txn: TxnIdx, index: usize) {
        let t = self.view_store().txn(txn);
        let Some(frame) = t.stack.get(index) else { return };
        let Some(file) = frame.f.clone() else {
            self.flash("this frame has no source file");
            return;
        };
        let line = frame.l.unwrap_or(1).max(1) as u32;
        if self.source_roots.is_empty() {
            self.flash("set source_roots in .traffic-police/project.toml to open frames in $EDITOR");
            return;
        }
        // the package directory first, then any file of that name under the roots
        let pkg: PathBuf = frame.c.rsplit_once('.').map(|(p, _)| p.replace('.', "/")).unwrap_or_default().into();
        let direct = self.source_roots.iter().map(|r| r.join(&pkg).join(&file)).find(|p| p.is_file());
        let found = direct.or_else(|| {
            let mut hits = Vec::new();
            for root in &self.source_roots {
                find_files(root, &file, &mut hits, 0, &mut 0);
            }
            // prefer a path that ends with the package directories
            hits.sort_by_key(|p: &PathBuf| !p.parent().is_some_and(|d| d.ends_with(&pkg)));
            hits.into_iter().next()
        });
        match found {
            Some(path) => self.editor_request = Some((path, line)),
            None => self.flash(format!("{file} not found under the source roots")),
        }
    }

    /// A turn of the wheel: the box under the mouse moves three rows, with the focus where it
    /// was.
    fn wheel(&mut self, m: MouseEvent, down: bool) {
        let by = if down { WHEEL_ROWS } else { -WHEEL_ROWS };
        match self.hits.at(m.column, m.row) {
            // Shift+wheel moves along the time axis; the wheel alone zooms
            Some(Target::Graph) if m.modifiers.contains(KeyModifiers::SHIFT) => {
                self.shift_window(if down { 0.1 } else { -0.1 })
            }
            Some(Target::Graph) => self.zoom(if down { -1 } else { 1 }, self.graph_time_at(m.column)),
            Some(Target::ExplorerLine(_) | Target::ExplorerTab(_) | Target::Pane(Focus::Preview)) => {
                if !self.reading_wheel(Focus::Preview, by) {
                    self.explorer_scroll(by)
                }
            }
            Some(Target::DetailLine(_) | Target::DetailTab(_) | Target::Pane(Focus::Detail)) => {
                if !self.reading_wheel(Focus::Detail, by) {
                    self.detail_scroll(by)
                }
            }
            None | Some(Target::Divider | Target::Pane(Focus::Graph) | Target::Choice(_) | Target::Dialog) => {}
            Some(_) => match self.view {
                View::Connections => self.list_wheel(by),
                View::Threads => {
                    self.lanes.wheel(by);
                }
                View::Rules => match &mut self.form {
                    Some(form) => form.wheel(by),
                    None => {
                        self.rules_list.wheel(by);
                        self.rules_cursor = self.rules_list.nearest(self.rules_cursor);
                        self.rules_list.to_cursor();
                    }
                },
                View::Logdawg => self.logdawg_scroll(by),
            },
        }
    }

    /// The detail tab's view moves `by` rows; the cursor stays on it. In a WebSocket's messages the
    /// wheel up stays there, and one more turn at their end goes on to new ones, as in the log.
    fn detail_scroll(&mut self, by: isize) {
        let Some(txn) = self.selected else { return };
        let doc = detail::build_doc(self);
        let (top, cursor) = (self.detail_top(), self.detail.cursor);
        let (top, cursor, moved) = self.with_detail_lines(&doc, txn, |l| {
            let (top, moved) = l.scroll(top, by);
            (top, l.keep_cursor(top, cursor), moved)
        });
        self.set_detail_top(top);
        self.detail.cursor = cursor;
        if by < 0 && moved > 0 {
            self.detail.held = true;
        } else if by > 0 && moved == 0 && doc.messages {
            (self.detail.cursor, self.detail.held) = (doc.len().saturating_sub(1), false);
        }
    }

    /// A click, and whether it is the second one there.
    fn double_click(&mut self, x: u16, y: u16) -> bool {
        let double = self.last_click.is_some_and(|(at, lx, ly)| at.elapsed() < DOUBLE_CLICK && (lx, ly) == (x, y));
        self.last_click = Some((Instant::now(), x, y));
        double
    }

    pub fn handle_mouse(&mut self, m: MouseEvent) {
        self.refresh();
        // a click or the wheel after the first of two keys takes that back; moving does not
        if m.kind != MouseEventKind::Moved {
            self.begun = None;
        }
        let (x, y) = (m.column, m.row);
        // a box over the screen takes the mouse
        if self.overlay.is_dialog() {
            let in_text = self.overlay == Overlay::Decoded;
            match m.kind {
                MouseEventKind::Down(MouseButton::Left)
                    if in_text && self.decoded.as_ref().is_some_and(|d| d.area.contains((x, y).into())) =>
                {
                    let double = self.double_click(x, y);
                    self.drag = Some(Drag::Text { from: (x, y) });
                    self.decoded_mouse(x, y, double, false);
                }
                MouseEventKind::Drag(MouseButton::Left) if in_text => {
                    let selects = self.decoded.as_ref().is_some_and(|d| d.caret.selection.is_some());
                    if let Some(Drag::Text { from }) = self.drag
                        && (from != (x, y) || selects)
                    {
                        self.decoded_mouse(x, y, false, true);
                    }
                }
                MouseEventKind::Up(MouseButton::Left) => self.drag = None,
                MouseEventKind::Down(MouseButton::Left) => self.dialog_click(self.hits.at(x, y)),
                MouseEventKind::ScrollDown => self.dialog_wheel(WHEEL_ROWS),
                MouseEventKind::ScrollUp => self.dialog_wheel(-WHEEL_ROWS),
                _ => {}
            }
            return;
        }
        match m.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let double = self.double_click(x, y);
                let target = self.hits.at(x, y);
                // pressed on text, it may be drawn over that; a cursor that is in it goes there
                if let Some(text) = target.and_then(|t| match t {
                    Target::DetailLine(_) => Some(Focus::Detail),
                    Target::ExplorerLine(_) => Some(Focus::Preview),
                    _ => None,
                }) {
                    self.drag = Some(Drag::Text { from: (x, y) });
                    if self.focus == text && self.reading_mouse(x, y, double, false) {
                        return;
                    }
                }
                match target {
                    Some(Target::ListRow(r)) => {
                        self.focus = Focus::List;
                        self.select_row(r);
                        if double && !self.toggle_group(r) {
                            self.open_detail();
                        }
                    }
                    Some(Target::ListHeader(c)) => {
                        self.focus = Focus::List;
                        let s = self.rows.sort;
                        self.set_sort(Sort { column: c, descending: s.column == c && !s.descending });
                    }
                    Some(Target::ViewTab(v)) => {
                        self.focus = Focus::List;
                        self.set_view(v);
                    }
                    Some(Target::DetailTab(t)) => {
                        self.focus = Focus::Detail;
                        self.set_tab(t);
                    }
                    Some(Target::ExplorerTab(tab)) => {
                        self.focus = Focus::Preview;
                        self.set_body_tab(tab);
                    }
                    Some(Target::ExplorerLine(i)) => self.explorer_click(i, double),
                    Some(Target::DetailLine(i)) => {
                        self.focus = Focus::Detail;
                        (self.detail.cursor, self.detail.held) = (i, true);
                        if double {
                            self.run(Action::Activate);
                        }
                    }
                    Some(Target::Divider) => self.drag = Some(Drag::Divider),
                    Some(Target::Graph) => {
                        self.focus = Focus::Graph;
                        if let Some(t) = self.graph_time_at(x) {
                            self.graph.cursor = Some(t);
                            self.drag = Some(Drag::Graph { anchor: t });
                        }
                    }
                    Some(Target::ThreadBar(i)) => {
                        self.focus = Focus::List;
                        self.bar_cursor = i;
                        self.lanes.to_cursor();
                        if let Some(b) = self.bars.get(i).copied() {
                            self.select_txn(b.txn);
                            if double {
                                self.open_detail();
                            }
                        }
                    }
                    Some(Target::RuleRow(i)) => {
                        self.focus = Focus::List;
                        self.rules_cursor = i;
                        if double {
                            self.edit_rule_in_form();
                        }
                    }
                    Some(Target::FormRow(i)) => self.form_click(i),
                    Some(Target::FormMethod(i)) => self.form_click_method(i),
                    Some(Target::LogLine(i)) => self.logdawg_click(i, double),
                    Some(Target::Pane(f)) => self.focus = f,
                    Some(Target::Choice(_) | Target::Dialog) | None => {}
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => match self.drag {
                Some(Drag::Divider) => {
                    if self.area.width > 0 {
                        let pct = (u32::from(x.saturating_sub(self.area.x)) * 100 / u32::from(self.area.width)) as u16;
                        self.split_pct = pct.clamp(25, 80);
                    }
                }
                Some(Drag::Graph { anchor }) => {
                    if let Some(t) = self.graph_time_at(x) {
                        self.graph.cursor = Some(t);
                        self.graph.anchor = Some(anchor);
                    }
                }
                Some(Drag::Text { from }) if from != (x, y) || self.reading().is_some() => {
                    self.read_from(from, (x, y));
                }
                Some(Drag::Text { .. }) | None => {}
            },
            MouseEventKind::Up(MouseButton::Left) => {
                if let Some(Drag::Graph { anchor }) = self.drag.take() {
                    self.graph.anchor = None;
                    if let Some(t) = self.graph_time_at(x) {
                        self.apply_graph_selection(anchor, t);
                    }
                }
                self.drag = None;
            }
            MouseEventKind::ScrollLeft | MouseEventKind::ScrollRight => {
                if let Some(Target::Graph) = self.hits.at(x, y) {
                    self.shift_window(if m.kind == MouseEventKind::ScrollRight { 0.1 } else { -0.1 });
                }
            }
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                self.wheel(m, m.kind == MouseEventKind::ScrollDown);
            }
            _ => {}
        }
    }
}

/// A body's content at one moment: its views and scans are made again when it changes (a
/// streaming body grows, a body completes).
pub(crate) fn body_key(meta: &BodyMeta) -> u64 {
    meta.captured * 16 + meta.state as u64
}

/// The Overview looks for JWTs in bodies up to this size, decoded (ARCHITECTURE.md §5.10).
pub const JWT_SCAN_LIMIT: usize = 256 << 10;

/// Files named `name` under `dir` (depth- and size-limited, skipping build and VCS directories).
fn find_files(dir: &std::path::Path, name: &str, out: &mut Vec<PathBuf>, depth: usize, seen: &mut usize) {
    const MAX_DEPTH: usize = 24;
    const MAX_ENTRIES: usize = 200_000;
    if depth > MAX_DEPTH || *seen > MAX_ENTRIES {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        *seen += 1;
        let path = e.path();
        let Ok(kind) = e.file_type() else { continue };
        if kind.is_dir() {
            let skip = path.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                n.starts_with('.') || matches!(n, "build" | "target" | "node_modules" | "intermediates")
            });
            if !skip {
                find_files(&path, name, out, depth + 1, seen);
            }
        } else if path.file_name().is_some_and(|n| n == name) {
            out.push(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use traffic_police_core::event::{RequestStarted, ResponseStarted};
    use traffic_police_core::model::TxnKey;

    use super::*;

    /// An app with one request open on its Response tab: 1,000 lines of text, every tenth with
    /// "needle".
    fn with_text() -> App {
        let key = TxnKey { source: 0, txn: 1 };
        let text: String = (0..1000).map(|i| if i % 10 == 0 { "a needle\n" } else { "hay\n" }).collect();
        let (dir, total) = (BodyDir::Response, text.len() as u64);
        let mut store = SessionStore::new();
        store.apply_all([
            SessionEvent::Request(Box::new(RequestStarted {
                key,
                at: 1,
                call: None,
                hop: 0,
                method: "GET".into(),
                url: "https://api.example.app/text".into(),
                headers: Vec::new(),
                client: None,
                thread: None,
                stack: Vec::new(),
                stack_truncated: false,
                body: None,
                marks: Vec::new(),
                conn: None,
            })),
            SessionEvent::Response(Box::new(ResponseStarted {
                key,
                at: 2,
                status: 200,
                message: "OK".into(),
                protocol: None,
                headers: vec![("Content-Type".into(), "text/plain".into())],
                conn: None,
            })),
            SessionEvent::Body { key, dir, at: 3, offset: 0, bytes: text.into() },
            SessionEvent::BodyEnd { key, dir, at: 4, total, captured: total, state: "complete".into(), decoded: false },
            SessionEvent::Completed { key, at: 4 },
        ]);
        let mut app = App::new(store, Theme::default());
        app.selected = Some(0);
        app.detail_open = true;
        app.focus = Focus::Detail;
        app.detail.tab = Tab::Response;
        app
    }

    /// A long search takes its time over several frames. What it found so far shows, and can be
    /// stepped through; what goes around the end waits for the rest.
    #[test]
    fn a_search_goes_on_from_frame_to_frame() {
        let mut app = with_text();
        let doc = detail::build_doc(&mut app);
        // a slice that is over at once: some rows
        let slice = |app: &mut App, doc: &detail::Doc| app.search_rows(doc, Some(Instant::now()));
        app.set_search("needle", true);
        assert_eq!(app.search.place(), "searching…");
        slice(&mut app, &doc);
        let found = app.search.matches.len();
        assert!(app.search.unfinished() && (20..100).contains(&found), "{found}");
        assert_eq!(app.search.place(), format!("1 of {found}…"));
        assert_eq!(app.detail.cursor, app.search.matches[0].row, "the first one shows already");
        app.step_search(1);
        assert_eq!((app.search.current, app.search.unfinished()), (Some(1), true));
        app.step_search(-1);
        assert_eq!((app.search.current, app.search.unfinished()), (Some(0), true));
        app.step_search(-1);
        assert_eq!(app.search.place(), "100 of 100", "around the start to the last one");

        // the same tab with other rows: what was found stays until they are searched
        let other = detail::Doc { rev: (7, 7), ..doc.clone() };
        slice(&mut app, &other);
        assert_eq!((app.search.place().as_str(), app.search.unfinished()), ("100 of 100…", true));
        app.search_rows(&other, None);
        assert_eq!(app.search.place(), "100 of 100");
        // half of them are gone, and the current match with them
        let half = detail::Doc { body_len: doc.body_len / 2, rev: (8, 8), ..doc };
        app.search_rows(&half, None);
        assert_eq!((app.search.count().as_str(), app.search.current), ("50 matches", None));
        // a text nothing has
        app.set_search("needles", true);
        app.search_rows(&half, None);
        assert_eq!((app.search.place().as_str(), app.search.unfinished()), ("no matches", false));
    }
}
