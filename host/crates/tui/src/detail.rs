//! The detail pane: Overview, Response, Request and Call Stack tabs (ARCHITECTURE.md §5.8).
//!
//! Each tab is a [`Doc`]: a few static rows around a lazily rendered body, so a 200,000-line
//! JSON body costs only the visible rows per frame.

use std::ops::Range;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use traffic_police_core::decode::doc::shown;
use traffic_police_core::fmt;
use traffic_police_core::model::{BodyDir, BodyMeta, BodyState, Transaction, TxnIdx, TxnState, header};
use traffic_police_core::phases::Segments;

use crate::actions::{Action, Keymap};
use crate::app::{App, Focus, Tab, Target};
use crate::caret::{self, Whole};
use crate::cells::{cols, draw_line, line_cols};
use crate::messages::{Message, Row, Rows};
use crate::theme::Theme;
use crate::wrap::{self, Part, Text, Top};
use traffic_police_proto::msg::StackFrame;

/// A WebSocket's messages after its handshake's headers ([`Message`]).
fn ws_rows(theme: &Theme, keymap: &Keymap, t: &Transaction, doc: &mut Doc) {
    let ws = &t.ws;
    let opens = keymap.note(Action::Activate, "opens one");
    doc.head.push(title(theme, format!("Messages ({} · {} sent, {} received{opens})", ws.len(), ws.sent, ws.received)));
    if ws.is_empty() {
        doc.head.push(DocRow::Line(Line::styled(no_messages(t), theme.dim())));
    }
    doc.messages = true;
    doc.body_len = ws.len();
    // more of them only come at the end
    doc.rev = (0, 0);
}

/// What stands in the place of a WebSocket's messages while there are none.
pub(crate) fn no_messages(t: &Transaction) -> &'static str {
    if handshake_only(t) {
        "messages not captured: Dart tells only of a socket's handshake"
    } else if t.state.is_open() {
        "no messages yet"
    } else {
        "no messages"
    }
}

/// A WebSocket of the app's Dart code: dart:io lists its handshake, which is over once the socket
/// is open, and nothing of what then goes over it.
fn handshake_only(t: &Transaction) -> bool {
    t.ws.is_empty() && t.client.as_ref().is_some_and(|c| c.kind == "dart:io")
}

#[derive(Debug, Clone)]
pub enum DocRow {
    Line(Line<'static>),
    /// A line whose wrapped rows hang at this column (a log line's message).
    Hanging(Line<'static>, usize),
    /// Line `i` of the body view.
    Body(usize),
    /// WebSocket message `i`.
    Message(usize),
    /// An app frame at stack index `index`.
    Frame {
        index: usize,
    },
    /// A collapsed run of framework frames starting at stack index `run`.
    FrameRun {
        run: usize,
    },
    /// The Overview timing bar (drawn to the available width).
    TimingBar,
    /// Row `i` of the [`IMAGE_ROWS`] an inline image takes.
    Image(u16),
}

const IMAGE_ROWS: u16 = 12;

#[derive(Debug, Clone, Default)]
pub struct Doc {
    pub head: Vec<DocRow>,
    pub body_len: usize,
    pub body_dir: Option<BodyDir>,
    /// The `body_len` rows after `head` are a WebSocket's messages ([`DocRow::Message`]; Enter
    /// opens one), not a body's lines.
    pub messages: bool,
    pub tail: Vec<DocRow>,
    /// Rows of `head` that show a JWT (Enter decodes it), with the token.
    pub tokens: Vec<(usize, String)>,
    /// Another one once the rows may be others, though there are as many: the request's change
    /// count, or its body's view's ([`crate::bodyview::BodyView::rev`]).
    pub rev: (u64, u64),
}

impl Doc {
    pub fn len(&self) -> usize {
        self.head.len() + self.body_len + self.tail.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn row(&self, i: usize) -> Option<DocRow> {
        if i < self.head.len() {
            return Some(self.head[i].clone());
        }
        let j = i - self.head.len();
        if j < self.body_len {
            return Some(if self.messages { DocRow::Message(j) } else { DocRow::Body(j) });
        }
        self.tail.get(j - self.body_len).cloned()
    }
}

/// Frames of these packages are collapsed by default (the brief's list plus common libraries).
pub const FRAMEWORK_PREFIXES: [&str; 20] = [
    "java.",
    "javax.",
    "jdk.",
    "sun.",
    "libcore.",
    "dalvik.",
    "android.",
    "androidx.",
    "com.android.",
    "kotlin.",
    "kotlinx.coroutines.",
    "okhttp3.",
    "okio.",
    "retrofit2.",
    "$Proxy",
    "com.bumptech.glide.",
    "coil.",
    "coil3.",
    "io.ktor.",
    "com.squareup.",
];

pub fn is_framework(class: &str) -> bool {
    FRAMEWORK_PREFIXES.iter().any(|p| class.starts_with(p))
}

/// The width of the Overview's label column.
pub const LABEL_W: usize = 18;

fn label_row(theme: &Theme, label: &str, value: Vec<Span<'static>>) -> DocRow {
    let mut spans = vec![Span::styled(format!("{label:<LABEL_W$}"), theme.dim())];
    spans.extend(value);
    DocRow::Line(Line::from(spans))
}

fn plain(theme: &Theme, s: impl Into<String>) -> Vec<Span<'static>> {
    vec![Span::styled(s.into(), theme.text())]
}

fn title(theme: &Theme, s: impl Into<String>) -> DocRow {
    DocRow::Line(Line::styled(s.into(), theme.title()))
}

fn blank() -> DocRow {
    DocRow::Line(Line::default())
}

fn http_version(t: &Transaction) -> String {
    let p =
        t.resp.as_ref().and_then(|r| r.protocol.clone()).or_else(|| t.conn.as_ref().and_then(|c| c.protocol.clone()));
    match p.as_deref() {
        Some("h2") | Some("h2_prior_knowledge") => "HTTP/2".into(),
        Some("h3") | Some("quic") => "HTTP/3".into(),
        Some("http/1.0") => "HTTP/1.0".into(),
        _ => "HTTP/1.1".into(),
    }
}

/// A failure's class, and its message when it has one.
pub(crate) fn with_message(class: &str, message: Option<&str>) -> String {
    message.map_or_else(|| class.to_string(), |m| format!("{class}: {m}"))
}

/// Why a web page's body is not there: Chrome keeps the bodies of a page up to a limit, and those
/// of a page that was left no longer.
fn gone(meta: &BodyMeta) -> String {
    let size = if meta.total > 0 { format!(", {}", fmt::bytes(meta.total)) } else { String::new() };
    format!("the page no longer had this body when it was read (too large, or the page was left){size}")
}

/// What there is to know about a body that is not here whole, or not at all.
pub(crate) fn body_state_note(meta: &BodyMeta, dir: BodyDir, t: &Transaction) -> Option<String> {
    let what = if dir == BodyDir::Request { "request body" } else { "response body" };
    let s = match meta.state {
        BodyState::Truncated => {
            format!("truncated at {} of {}", fmt::bytes(meta.captured), fmt::bytes(meta.total))
        }
        BodyState::ClosedEarly if meta.total == 0 => "not consumed by the app (closed without reading)".into(),
        BodyState::ClosedEarly => format!("closed early by the app after {}", fmt::bytes(meta.total)),
        BodyState::NotCaptured => {
            format!("{what} not captured (capture disabled), {} passed through", fmt::bytes(meta.total))
        }
        BodyState::Gone => gone(meta),
        BodyState::Streaming => format!("streaming… {} so far", fmt::bytes(meta.total)),
        BodyState::Error => format!("{what} ended with an error after {}", fmt::bytes(meta.total)),
        BodyState::Pending if t.state.is_open() => "waiting for the body…".into(),
        BodyState::Pending if t.state == TxnState::Detached => "the app went away before the body arrived".into(),
        _ => return meta.gap.then(|| "part of this body was lost on the device (buffer overflow)".into()),
    };
    Some(if meta.gap { format!("{s}; part of it was lost on the device") } else { s })
}

fn headers_rows(theme: &Theme, rows: &mut Vec<DocRow>, headers: &[(String, String)]) {
    pair_rows(theme, rows, "Headers", headers);
}

/// `Headers (3)` or `Trailers (2)`, then `name: value` rows.
fn pair_rows(theme: &Theme, rows: &mut Vec<DocRow>, what: &str, headers: &[(String, String)]) {
    rows.push(title(theme, format!("{what} ({})", headers.len())));
    for (n, v) in headers {
        rows.push(DocRow::Line(Line::from(vec![
            Span::styled(n.clone(), theme.tok(traffic_police_core::decode::Tok::Key)),
            Span::styled(": ", theme.dim()),
            Span::styled(v.clone(), theme.text()),
        ])));
    }
}

/// Body section rows; returns the body view length for the doc.
fn body_rows(app: &mut App, txn: TxnIdx, dir: BodyDir, rows: &mut Vec<DocRow>) -> usize {
    let theme = app.theme.clone();
    let parsed = app.detail.parsed;
    let (mode, other) = if parsed { ("parsed", "source") } else { ("source", "parsed") };
    let other = app.keymap.note(Action::Parsed, other);
    let edits_jq = app.keymap.note(Action::Jq, "edits it (an empty one clears it)");
    let save = match app.keymap.key_label(Action::Save) {
        k if k.is_empty() => ":save".to_string(),
        k => k,
    };
    let (meta, state_note) = {
        let t = app.view_store().txn(txn);
        let meta = match dir {
            BodyDir::Request => t.req_body.clone(),
            BodyDir::Response => t.resp_body.clone(),
            BodyDir::Delivered => t.delivered_body.clone().unwrap_or_default(),
        };
        let note = body_state_note(&meta, dir, t);
        (meta, note)
    };
    if meta.id.is_none() {
        let msg = match meta.state {
            BodyState::None => "No body".to_string(),
            BodyState::NotCaptured => format!("Body not captured (capture disabled), {}", fmt::bytes(meta.total)),
            _ => state_note.clone().unwrap_or_else(|| "No body captured".into()),
        };
        rows.push(DocRow::Line(Line::styled(msg, theme.dim())));
        return 0;
    }
    let decoding = app.body_decoding(txn, dir);
    let Some(view) = app.body_view(txn, dir) else {
        if decoding {
            rows.push(DocRow::Line(Line::styled(
                format!("Body  decoding {}…", fmt::bytes(meta.captured)),
                theme.dim(),
            )));
        }
        return 0;
    };
    rows.push(DocRow::Line(Line::from(vec![
        Span::styled("Body", theme.title()),
        Span::styled(format!("  {}  ", view.summary()), theme.dim()),
        Span::styled(format!("{mode}{other}"), theme.faint()),
    ])));
    if let Some(n) = &state_note {
        rows.push(DocRow::Line(Line::styled(format!("⚠ {n}"), theme.warn())));
    }
    if let Some(n) = &view.note {
        rows.push(DocRow::Line(Line::styled(format!("⚠ {n}"), theme.warn())));
    }
    if view.partial {
        let n =
            format!("⚠ only the start of this body is shown (it is too long to show whole) · {save} saves all of it");
        rows.push(DocRow::Line(Line::styled(n, theme.warn())));
    }
    if let Some(jq) = &view.jq
        && parsed
    {
        rows.push(DocRow::Line(Line::from(vec![
            Span::styled(format!("jq {}", jq.filter), theme.accent()),
            Span::styled(edits_jq, theme.dim()),
        ])));
    }
    if parsed && view.jq.is_none() && view.image().is_some_and(|i| i.image.is_some()) {
        rows.extend((0..IMAGE_ROWS).map(DocRow::Image));
        return 0;
    }
    view.len(parsed)
}

fn add_body(app: &mut App, txn: TxnIdx, dir: BodyDir, doc: &mut Doc) {
    doc.body_len = body_rows(app, txn, dir, &mut doc.head);
    doc.body_dir = Some(dir);
    if let Some(view) = app.body_view(txn, dir) {
        doc.rev = (0, view.rev);
    }
}

pub fn build_doc(app: &mut App) -> Doc {
    let Some(txn) = app.selected else { return Doc::default() };
    let theme = app.theme.clone();
    let tab = app.detail.tab;
    let mut doc = Doc { rev: (app.view_store().txn(txn).rev, 0), ..Default::default() };
    match tab {
        Tab::Overview => overview_rows(app, txn, &mut doc.head, &mut doc.tokens),
        Tab::Response => {
            let (status_line, rule_note, headers, has_resp) = {
                let t = app.view_store().txn(txn);
                let original = app.detail.original || t.delivered.is_none();
                let (status, message, headers) = match (&t.resp, &t.delivered, original) {
                    (_, Some(d), false) => (Some(d.status), d.message.clone(), d.headers.clone()),
                    (Some(r), _, _) => (Some(r.status), r.message.clone(), r.headers.clone()),
                    _ => (None, String::new(), Vec::new()),
                };
                let status_line = status.map(|s| {
                    Line::from(vec![
                        Span::styled(format!("{} ", http_version(t)), theme.dim()),
                        Span::styled(s.to_string(), theme.status(t.status_class()).add_modifier(Modifier::BOLD)),
                        Span::styled(format!(" {message}"), theme.text()),
                    ])
                });
                let rule_note = t.rule_modified().then(|| {
                    let names: Vec<String> = t
                        .rules
                        .iter()
                        .flat_map(|h| h.rules.iter().map(|r| r.name.clone().unwrap_or_else(|| r.id.clone())))
                        .collect();
                    let names = names.join(", ");
                    let note = |shows: &str| app.keymap.note(Action::Original, shows);
                    match original {
                        true => format!(
                            "✎ the original response: rule \"{names}\" changed what the app received{}",
                            note("shows that")
                        ),
                        false => format!("✎ changed by rule \"{names}\"{}", note("shows the original")),
                    }
                });
                (status_line, rule_note, headers, t.resp.is_some())
            };
            if !has_resp {
                let failure = app.view_store().txn(txn).failure.clone();
                match failure {
                    Some(f) => {
                        let text = format!("No response: {}", with_message(&f.class, f.message.as_deref()));
                        doc.head.push(DocRow::Line(Line::styled(text, theme.error())));
                    }
                    None => doc.head.push(DocRow::Line(Line::styled("Waiting for the response…", theme.dim()))),
                }
                return doc;
            }
            if let Some(l) = status_line {
                doc.head.push(DocRow::Line(l));
            }
            if let Some(n) = rule_note {
                doc.head.push(DocRow::Line(Line::styled(n, theme.marker())));
            }
            doc.head.push(blank());
            headers_rows(&theme, &mut doc.head, &headers);
            doc.head.push(blank());
            let t = app.view_store().txn(txn);
            if t.upgraded() {
                ws_rows(&theme, &app.keymap, t, &mut doc);
                return doc;
            }
            let dir = app.response_dir(txn);
            add_body(app, txn, dir, &mut doc);
            let trailers = app.view_store().txn(txn).trailers.clone();
            if !trailers.is_empty() {
                doc.tail.push(blank());
                pair_rows(&theme, &mut doc.tail, "Trailers", &trailers);
            }
        }
        Tab::Request => {
            let (req_line, query, headers) = {
                let t = app.view_store().txn(txn);
                let target = match &t.url.query {
                    Some(q) => format!("{}?{q}", t.url.path),
                    None => t.url.path.clone(),
                };
                let req_line = Line::from(vec![
                    Span::styled(format!("{} ", t.method), theme.title()),
                    Span::styled(target, theme.text()),
                    Span::styled(format!(" {}", http_version(t)), theme.dim()),
                ]);
                (req_line, t.url.query_pairs(), t.req_headers.clone())
            };
            doc.head.push(DocRow::Line(req_line));
            doc.head.push(blank());
            if !query.is_empty() {
                doc.head.push(title(&theme, format!("Query parameters ({})", query.len())));
                let w = query.iter().map(|(k, _)| k.chars().count()).max().unwrap_or(0).min(28);
                for (k, v) in query {
                    doc.head.push(DocRow::Line(Line::from(vec![
                        Span::styled(format!("{k:<w$}"), theme.tok(traffic_police_core::decode::Tok::Field)),
                        Span::styled(" = ", theme.dim()),
                        Span::styled(v, theme.tok(traffic_police_core::decode::Tok::Str)),
                    ])));
                }
                doc.head.push(blank());
            }
            headers_rows(&theme, &mut doc.head, &headers);
            doc.head.push(blank());
            add_body(app, txn, BodyDir::Request, &mut doc);
        }
        Tab::Logs => logs_rows(app, txn, &mut doc.head),
        Tab::CallStack => {
            let t = app.view_store().txn(txn);
            match &t.thread {
                Some(th) => {
                    let ids = match th.tid {
                        Some(tid) => format!("  (id {}, tid {tid})", th.id),
                        None => format!("  (id {})", th.id),
                    };
                    doc.head.push(DocRow::Line(Line::from(vec![
                        Span::styled("Thread  ", theme.dim()),
                        Span::styled(th.name.clone(), theme.title()),
                        Span::styled(ids, theme.dim()),
                    ])));
                    let origin = match th.origin.as_deref() {
                        Some("call") => "captured when the app called execute() or enqueue(): the real call site",
                        Some("interceptor") => {
                            "captured in the network interceptor (no event listener installed; for enqueue() this is an OkHttp thread)"
                        }
                        Some("huc") => "captured on the thread that opened the HttpURLConnection",
                        Some("isolate") => "made by the app's Dart code: dart:io tells its isolate, and no call stack",
                        Some("page") => "made by a web page in the app's WebView: the script calls that led to it",
                        _ => "origin unknown",
                    };
                    doc.head.push(DocRow::Line(Line::styled(origin.to_string(), theme.faint())));
                }
                None => doc.head.push(DocRow::Line(Line::styled("No thread information", theme.dim()))),
            }
            doc.head.push(blank());
            if t.stack.is_empty() {
                doc.head.push(DocRow::Line(Line::styled("No call stack captured", theme.dim())));
            }
            let mut i = 0;
            while i < t.stack.len() {
                if is_framework(&t.stack[i].c) {
                    let run = i;
                    let mut j = i;
                    while j < t.stack.len() && is_framework(&t.stack[j].c) {
                        j += 1;
                    }
                    if app.detail.expanded_runs.contains(&run) {
                        doc.head.push(DocRow::FrameRun { run });
                        for k in run..j {
                            doc.head.push(DocRow::Frame { index: k });
                        }
                    } else {
                        doc.head.push(DocRow::FrameRun { run });
                    }
                    i = j;
                } else {
                    doc.head.push(DocRow::Frame { index: i });
                    i += 1;
                }
            }
            if t.stack_truncated {
                doc.head.push(DocRow::Line(Line::styled(
                    "… more frames were not captured (stack depth limit)",
                    theme.faint(),
                )));
            }
        }
    }
    doc
}

/// Lines the Logs tab lists at most; Logdawg (view 4) has them all.
const LOG_ROWS: usize = 2000;
/// How far past the request's end the log is read, for lines that came a little out of order.
const LOG_SLACK: u64 = 5 * fmt::NS_PER_SEC;

/// The Logs tab: the app's log lines while the request ran, from its start to its end (or now,
/// while it runs), its thread's marked `▶`. The process that made the request is the app here,
/// and while it is the session's app, so are the app's other processes (its uid).
fn logs_rows(app: &App, txn: TxnIdx, rows: &mut Vec<DocRow>) {
    let theme = &app.theme;
    let store = app.view_store();
    let t = store.txn(txn);
    let logs = store.logs();
    if logs.is_empty() {
        let why = if app.replay.is_some() {
            "This session file has no log."
        } else if logs.info().status.is_none() {
            "No log: Logdawg reads the device's log in a session on a device ([logdawg] enabled)."
        } else {
            "No log lines yet."
        };
        rows.push(DocRow::Line(Line::styled(why, theme.dim())));
        return;
    }
    let source = store.source(t.key.source);
    let pid = source.map(|s| s.pid);
    let current = source.is_some_and(|s| logs.package() == Some(s.package.as_str()));
    let ours = |l: &traffic_police_core::logdawg::Line<'_>| {
        Some(l.pid) == pid || (current && l.uid.is_some() && l.uid == logs.uid())
    };
    // the thread's kernel id: as the capture said it, else the main thread's (the pid)
    let thread = t.thread.as_ref();
    let tid = thread.and_then(|th| th.tid.or(pid.filter(|_| th.name == "main")));
    let (start, end) = (t.start, t.end.unwrap_or_else(|| app.now()));
    let (origin, wall) = (store.origin(), app.wall_labels);
    // the first line at the start: the log comes in time order
    let (mut lo, mut hi) = (logs.first_id(), logs.end_id());
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if logs.get(mid).is_some_and(|l| l.ts < start) {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    let mut lines: Vec<DocRow> = Vec::new();
    let (mut found, mut marked) = (0usize, 0usize);
    for line in logs.iter_from(lo) {
        if line.ts > end.saturating_add(LOG_SLACK) {
            break;
        }
        if line.ts < start || line.ts > end || !ours(&line) {
            continue;
        }
        found += 1;
        let mine = tid.is_some_and(|tid| line.tid == tid && Some(line.pid) == pid);
        marked += usize::from(mine);
        if found > LOG_ROWS {
            continue;
        }
        let (badge, text) = theme.log_level(line.level);
        let message = shown(line.message);
        let mut parts = message.split('\n');
        let time = crate::logdawg::line_time(&line, origin, wall);
        let tag = format!("{} ", shown(line.tag));
        // wrapped rows hang under the message
        let hang = 26 + cols(&tag);
        lines.push(DocRow::Hanging(
            Line::from(vec![
                Span::styled(if mine { "▶ " } else { "  " }, theme.accent()),
                Span::styled(format!("{time:<12} "), theme.dim()),
                Span::styled(format!("{:>6} ", line.tid), if mine { theme.accent() } else { theme.faint() }),
                Span::styled(format!(" {} ", line.level.letter()), badge),
                Span::raw(" "),
                Span::styled(tag, theme.log_tag(line.tag_id)),
                Span::styled(parts.next().unwrap_or_default().to_string(), text),
            ]),
            hang,
        ));
        for rest in parts {
            let row = Line::from(vec![Span::raw(" ".repeat(hang)), Span::styled(rest.to_string(), text)]);
            lines.push(DocRow::Hanging(row, hang));
        }
    }
    let package = source.map_or("the app", |s| s.package.as_str());
    let took = fmt::duration(end.saturating_sub(start));
    let when = if t.end.is_some() { took } else { format!("{took} so far") };
    rows.push(DocRow::Line(Line::from(vec![
        Span::styled(format!("{found} line{} ", if found == 1 { "" } else { "s" }), theme.title()),
        Span::styled(format!("of {package}'s log while the request ran ({when})"), theme.dim()),
    ])));
    rows.push(DocRow::Line(match (thread, tid) {
        (Some(th), Some(tid)) => Line::from(vec![
            Span::styled("▶ ", theme.accent()),
            Span::styled(format!("its thread, {} (tid {tid}): {marked} of them", th.name), theme.dim()),
        ]),
        (Some(_), None) => {
            Line::styled("the capture did not say its thread's kernel id: no line is marked", theme.faint())
        }
        (None, _) => Line::styled("no thread was captured: no line is marked", theme.faint()),
    }));
    rows.push(DocRow::Line(Line::default()));
    if found == 0 {
        rows.push(DocRow::Line(Line::styled("No line of the app's log while it ran.", theme.dim())));
    }
    rows.extend(lines);
    if found > LOG_ROWS {
        rows.push(DocRow::Line(Line::styled(
            format!("… {} more; view 4 (Logdawg) has the whole log", found - LOG_ROWS),
            theme.faint(),
        )));
    }
}

/// What a doc row is drawn as: text that wraps (with its indent, and whether its ` · ` items
/// stay together), a body line, a WebSocket's message, or something one row high.
enum RowKind {
    Text(Text<'static>, usize, bool),
    Body(usize),
    Message(Message),
    Fixed,
}

fn row_kind(app: &mut App, doc: &Doc, i: usize, txn: TxnIdx) -> RowKind {
    match doc.row(i) {
        Some(DocRow::Line(l)) => {
            // a label row continues under its value; the pane's other rows a little indented
            let label =
                l.spans.first().is_some_and(|s| s.content.chars().count() == LABEL_W && s.content.ends_with(' '));
            RowKind::Text(Text::from_line(&l), if label { LABEL_W } else { 2 }, true)
        }
        Some(DocRow::Hanging(l, indent)) => RowKind::Text(Text::from_line(&l), indent, false),
        Some(DocRow::Body(bi)) => RowKind::Body(bi),
        Some(DocRow::Message(mi)) => Message::new(app, txn, mi).map_or(RowKind::Fixed, RowKind::Message),
        Some(DocRow::Frame { index }) => {
            let theme = app.theme.clone();
            let t = app.view_store().txn(txn);
            match t.stack.get(index) {
                Some(f) => {
                    let text = Text::from_line(&frame_line(&theme, f));
                    let indent = text.leading() + 2;
                    RowKind::Text(text, indent, false)
                }
                None => RowKind::Fixed,
            }
        }
        Some(DocRow::FrameRun { run }) => {
            let theme = app.theme.clone();
            let expanded = app.detail.expanded_runs.contains(&run);
            let stack = app.view_store().txn(txn).stack.clone();
            let open = app.keymap.key_label(Action::Activate);
            let text = Text::from_line(&frame_run_line(&theme, &stack, run, (!expanded).then_some(open.as_str())));
            let indent = text.leading() + 2;
            RowKind::Text(text, indent, false)
        }
        Some(DocRow::TimingBar | DocRow::Image(_)) | None => RowKind::Fixed,
    }
}

/// The rows doc row `i` takes in a pane `width` wide: one when nothing wraps (`[ui] wrap`), but for
/// a message in pretty format.
pub fn row_height(app: &mut App, doc: &Doc, i: usize, txn: TxnIdx, width: usize) -> usize {
    let (wrapping, parsed) = (app.prefs.wrap, app.detail.parsed);
    if !wrapping && !(doc.messages && app.detail.pretty) {
        return 1;
    }
    match row_kind(app, doc, i, txn) {
        RowKind::Message(m) => m.height(width, wrapping),
        _ if !wrapping => 1,
        RowKind::Text(text, indent, items) => wrap::layout(&text.text, width, indent, items).len(),
        RowKind::Body(bi) => match doc.body_dir.and_then(|dir| app.body_view(txn, dir)) {
            Some(v) => v.breaks(bi, parsed, width).len(),
            None => 1,
        },
        RowKind::Fixed => 1,
    }
}

/// The lines of doc row `i` as they are drawn: a message in pretty format has several, and what is
/// not text none.
pub(crate) fn row_lines(app: &mut App, doc: &Doc, i: usize, txn: TxnIdx) -> Vec<String> {
    let parsed = app.detail.parsed;
    match row_kind(app, doc, i, txn) {
        RowKind::Text(text, ..) => vec![text.text.into_owned()],
        RowKind::Body(bi) => (doc.body_dir.and_then(|dir| app.body_view(txn, dir)))
            .map(|v| v.text(bi, parsed, None).text.into_owned())
            .into_iter()
            .collect(),
        RowKind::Message(m) => m.texts(),
        RowKind::Fixed => Vec::new(),
    }
}

/// Which line, and which part of it, is on each screen row of doc row `i` in a pane `width` wide.
pub(crate) fn row_breaks(app: &mut App, doc: &Doc, i: usize, txn: TxnIdx, width: usize) -> Vec<(usize, Part)> {
    let (wrapping, parsed, hs) = (app.prefs.wrap, app.detail.parsed, usize::from(app.detail.hscroll));
    let parts = match row_kind(app, doc, i, txn) {
        RowKind::Message(m) => return m.parts(width, wrapping, hs),
        RowKind::Text(text, indent, items) if wrapping => wrap::layout(&text.text, width, indent, items),
        RowKind::Text(text, ..) => vec![text.window(hs, width)],
        RowKind::Body(bi) => match doc.body_dir.and_then(|dir| app.body_view(txn, dir)) {
            Some(v) if wrapping => v.breaks(bi, parsed, width).to_vec(),
            Some(v) => vec![v.text(bi, parsed, None).window(hs, width)],
            None => vec![Part::default()],
        },
        RowKind::Fixed => vec![Part::default()],
    };
    parts.into_iter().map(|p| (0, p)).collect()
}

/// The lines of doc row `i` as they are copied, where that is more than what is drawn.
pub(crate) fn row_whole(app: &mut App, doc: &Doc, i: usize, txn: TxnIdx) -> Option<Vec<Whole>> {
    match doc.row(i)? {
        DocRow::Message(mi) => Some(Message::new(app, txn, mi)?.whole(app.view_store(), txn, mi)),
        DocRow::Body(bi) => {
            let parsed = app.detail.parsed;
            unfolded(app.body_view(txn, doc.body_dir?)?.unfolded(bi, parsed)?)
        }
        _ => None,
    }
}

/// A folded line, copied with what is in it.
pub(crate) fn unfolded((text, cut): (String, usize)) -> Option<Vec<Whole>> {
    Some(vec![Whole { lead: 0, text, cut: Some(cut), rest: false }])
}

/// Where in doc row `i` a cursor begins, when that is not its first text: what a message says, the
/// value after a label.
pub(crate) fn row_start(app: &mut App, doc: &Doc, i: usize, txn: TxnIdx) -> Option<(usize, usize)> {
    match row_kind(app, doc, i, txn) {
        RowKind::Message(m) => Some(m.start()),
        RowKind::Text(text, LABEL_W, _) => {
            text.text.char_indices().nth(LABEL_W).filter(|(b, _)| text.text[..*b].trim() != "").map(|(b, _)| (0, b))
        }
        _ => None,
    }
}

/// Where column `col` of doc row `i` is: on which of its rows (wrapped at `width`), and in which
/// column of its line (a message in pretty format has several).
pub fn row_part_at(app: &mut App, doc: &Doc, i: usize, txn: TxnIdx, width: usize, col: usize) -> (usize, usize) {
    let (wrapping, parsed) = (app.prefs.wrap, app.detail.parsed);
    let parts = match row_kind(app, doc, i, txn) {
        RowKind::Message(m) => return m.place(width, wrapping, col),
        _ if !wrapping => return (0, col),
        RowKind::Text(text, indent, items) => wrap::layout(&text.text, width, indent, items),
        RowKind::Body(bi) => match doc.body_dir.and_then(|dir| app.body_view(txn, dir)) {
            Some(v) => v.breaks(bi, parsed, width).to_vec(),
            None => return (0, col),
        },
        RowKind::Fixed => return (0, col),
    };
    (parts.iter().rposition(|p| p.col <= col).unwrap_or(0), col)
}

/// Rows `from..from + n` of doc row `i`, drawn, with where each one is in the row: wrapped at
/// `width`, or (not wrapping) the columns from the horizontal scroll `hs` on. All of them are what
/// the cursor marks, but for a message in pretty format.
fn row_parts(app: &mut App, doc: &Doc, i: usize, txn: TxnIdx, width: usize, from: usize, n: usize) -> Rows {
    let (wrapping, parsed, hs) = (app.prefs.wrap, app.detail.parsed, usize::from(app.detail.hscroll));
    let theme = app.theme.clone();
    let rows: Vec<(Line<'static>, Part)> = match row_kind(app, doc, i, txn) {
        RowKind::Message(m) => return m.rows(&theme, width, wrapping, hs, from, n),
        RowKind::Text(text, indent, items) => {
            if wrapping {
                let parts = wrap::layout(&text.text, width, indent, items);
                parts.iter().skip(from).take(n).map(|p| (text.part(p), *p)).collect()
            } else {
                let p = text.window(hs, width);
                vec![(text.part(&p), p)]
            }
        }
        RowKind::Body(bi) => match doc.body_dir.and_then(|dir| app.body_view(txn, dir)) {
            Some(v) if wrapping => v.wrapped(bi, parsed, &theme, width, from, n),
            Some(v) => vec![v.window(bi, parsed, &theme, hs, width)],
            None => Vec::new(),
        },
        RowKind::Fixed => Vec::new(),
    };
    Rows { own: rows.len(), rows: rows.into_iter().map(Row::from).collect() }
}

/// A stack frame: `at class.method(file:line)`, app frames in the accent.
fn frame_line(theme: &Theme, f: &StackFrame) -> Line<'static> {
    let app_frame = !is_framework(&f.c);
    let loc = match (&f.f, f.l) {
        (Some(file), Some(l)) => format!("({file}:{l})"),
        (Some(file), None) => format!("({file})"),
        _ => "(Unknown Source)".into(),
    };
    let style = if app_frame { theme.accent().add_modifier(Modifier::BOLD) } else { theme.dim() };
    Line::from(vec![
        Span::styled(if app_frame { "  at " } else { "    at " }, theme.faint()),
        Span::styled(f.name(), style),
        Span::styled(loc, if app_frame { theme.text() } else { theme.faint() }),
    ])
}

/// A run of framework frames: how many, from which packages, and while they are folded the key
/// that shows them (`folded`).
fn frame_run_line(theme: &Theme, stack: &[StackFrame], run: usize, folded: Option<&str>) -> Line<'static> {
    let mut j = run;
    while j < stack.len() && is_framework(&stack[j].c) {
        j += 1;
    }
    let mut pkgs: Vec<String> = Vec::new();
    for f in &stack[run.min(j)..j] {
        let p = FRAMEWORK_PREFIXES
            .iter()
            .find(|p| f.c.starts_with(**p))
            .map(|p| p.trim_end_matches('.').to_string())
            .unwrap_or_default();
        if !pkgs.contains(&p) {
            pkgs.push(p);
        }
    }
    let n = j.saturating_sub(run);
    Line::from(vec![
        Span::styled(if folded.is_some() { "  ▸ " } else { "  ▾ " }, theme.faint()),
        Span::styled(
            format!("{n} framework frame{} ({})", if n == 1 { "" } else { "s" }, pkgs.join(", ")),
            theme.faint(),
        ),
        Span::styled(
            folded.filter(|key| !key.is_empty()).map(|key| format!("  {key} expands")).unwrap_or_default(),
            theme.faint(),
        ),
    ])
}

/// How this request relates to the other hops of the same call (redirects, auth retries).
/// Hops are recorded close together, so only nearby transactions are searched.
fn redirect_note(store: &traffic_police_core::SessionStore, txn: TxnIdx) -> Option<String> {
    const NEAR: usize = 512;
    let t = store.txn(txn);
    t.call?;
    let same_call = |i: usize, hop: u32| {
        let o = store.txn(i as TxnIdx);
        o.key.source == t.key.source && o.call == t.call && o.hop == hop && !o.placeholder
    };
    let i = txn as usize;
    let prev = if t.hop > 0 { (i.saturating_sub(NEAR)..i).rev().find(|&j| same_call(j, t.hop - 1)) } else { None };
    let next = (i + 1..(i + NEAR).min(store.len())).find(|&j| same_call(j, t.hop + 1));
    let describe = |j: usize| {
        let o = store.txn(j as TxnIdx);
        let status = o.status().map(|s| format!(" ({s})")).unwrap_or_default();
        format!("{}{status}", o.url.raw)
    };
    match (prev, next) {
        (Some(p), Some(n)) => {
            Some(format!("hop {} of this call · after {} · then {}", t.hop + 1, describe(p), describe(n)))
        }
        (Some(p), None) => Some(format!("hop {} of this call · after {}", t.hop + 1, describe(p))),
        (None, Some(n)) => Some(format!("followed by {}", describe(n))),
        (None, None) => None,
    }
}

/// JWTs of a request, and where each was: headers (either direction), then small bodies.
fn jwts(app: &mut App, txn: TxnIdx, t: &Transaction) -> Vec<(String, String)> {
    use traffic_police_core::values::find_jwt;
    let mut out: Vec<(String, String)> = Vec::new();
    let mut add = |place: String, text: &str| {
        if let Some(r) = find_jwt(text) {
            let token = text[r].to_string();
            if !out.iter().any(|(_, t)| *t == token) {
                out.push((place, token));
            }
        }
    };
    for (n, v) in &t.req_headers {
        add(format!("request header {n}"), v);
    }
    for (n, v) in t.resp.iter().flat_map(|r| &r.headers) {
        add(format!("response header {n}"), v);
    }
    for (dir, what) in [(BodyDir::Request, "the request body"), (app.response_dir(txn), "the response body")] {
        // a body bigger than that as captured is not even decoded for this
        let small = |m: &&BodyMeta| m.captured > 0 && m.captured <= crate::app::JWT_SCAN_LIMIT as u64;
        let meta = match dir {
            BodyDir::Request => Some(&t.req_body),
            BodyDir::Response => Some(&t.resp_body),
            BodyDir::Delivered => t.delivered_body.as_ref(),
        };
        if let Some(meta) = meta.filter(small)
            && let Some(token) = app.body_jwt(txn, dir, meta)
        {
            add(what.to_string(), &token);
        }
    }
    out
}

fn overview_rows(app: &mut App, txn: TxnIdx, rows: &mut Vec<DocRow>, tokens: &mut Vec<(usize, String)>) {
    let theme = app.theme.clone();
    let now = app.now();
    let origin = app.view_store().origin();
    let (wall, t) = {
        let s = app.view_store();
        let t = s.txn(txn).clone();
        (s.wall_ms(t.start), t)
    };
    rows.push(label_row(&theme, "Request", plain(&theme, t.url.name())));
    rows.push(label_row(&theme, "Method", plain(&theme, t.method.clone())));
    let status = match (t.status(), &t.failure) {
        (_, Some(f)) => vec![Span::styled(
            format!("{}: {}", f.short_class(), f.message.clone().unwrap_or_default()),
            theme.status(t.status_class()),
        )],
        (Some(s), None) => {
            let msg = t
                .delivered
                .as_ref()
                .map(|d| d.message.clone())
                .or(t.resp.as_ref().map(|r| r.message.clone()))
                .unwrap_or_default();
            vec![Span::styled(format!("{s} {msg}"), theme.status(t.status_class()))]
        }
        (None, None) => vec![Span::styled(t.status_text(), theme.dim())],
    };
    rows.push(label_row(&theme, "Status", status));
    if let Some(g) = &t.grpc {
        let mut text = format!("{} ({})", g.name, g.code);
        if let Some(m) = g.message.as_deref().filter(|m| !m.is_empty()) {
            text.push_str(&format!(": {m}"));
        }
        rows.push(label_row(&theme, "gRPC status", vec![Span::styled(text, theme.status(t.status_class()))]));
    }
    rows.push(label_row(&theme, "URL", vec![Span::styled(t.url.raw.clone(), theme.accent())]));
    if let Some(r) = redirect_note(app.view_store(), txn) {
        rows.push(label_row(&theme, "Redirect", plain(&theme, r)));
    }
    rows.push(label_row(&theme, "Request type", plain(&theme, t.request_content_type().unwrap_or("—").to_string())));
    rows.push(label_row(&theme, "Response type", plain(&theme, t.response_content_type().unwrap_or("—").to_string())));
    let dir = app.response_dir(txn);
    let size = if t.resp_body.total > 0 {
        let decoded = app.body_view(txn, dir).map(|v| (v.decoded.bytes.len(), !v.decoded.encodings.is_empty()));
        match decoded {
            Some((d, true)) => {
                format!("{} transferred, {} decoded", fmt::bytes(t.resp_body.total), fmt::bytes(d as u64))
            }
            _ => fmt::bytes(t.resp_body.total),
        }
    } else if t.resp.is_some() {
        "0 B".into()
    } else {
        "—".into()
    };
    // a socket's size is what went each way, on the next row
    if !t.upgraded() {
        rows.push(label_row(&theme, "Response size", plain(&theme, size)));
    } else {
        let ws = &t.ws;
        let state = if t.state.is_open() { "open" } else { "closed" };
        let what = if handshake_only(&t) {
            no_messages(&t).to_string()
        } else {
            format!(
                "{state} · {} sent ({}) · {} received ({}) · the messages are on the Response tab",
                ws.sent,
                fmt::bytes(ws.sent_bytes),
                ws.received,
                fmt::bytes(ws.received_bytes)
            )
        };
        rows.push(label_row(&theme, "WebSocket", plain(&theme, what)));
    }
    if t.req_body.total > 0 {
        rows.push(label_row(&theme, "Request size", plain(&theme, fmt::bytes(t.req_body.total))));
    }
    for (place, token) in jwts(app, txn, &t) {
        let Some(jwt) = traffic_police_core::values::jwt(&token) else { continue };
        let now_ms = app.wall_now_ms();
        let decodes = app.keymap.note(Action::Activate, "decodes");
        tokens.push((rows.len(), token));
        rows.push(label_row(
            &theme,
            "Token",
            vec![
                Span::styled(jwt.summary(now_ms), theme.text()),
                Span::styled(format!("  in {place}{decodes}"), theme.dim()),
            ],
        ));
    }
    if let Some(th) = &t.thread {
        let origin = match th.origin.as_deref() {
            Some("call") => "call site",
            Some("interceptor") => "interceptor thread",
            Some("huc") => "HttpURLConnection",
            Some("isolate") => "Dart code",
            Some("page") => "web page",
            _ => "origin unknown",
        };
        rows.push(label_row(
            &theme,
            "Initiating thread",
            vec![
                Span::styled(th.name.clone(), theme.text()),
                Span::styled(format!("  id {} · {origin}", th.id), theme.dim()),
            ],
        ));
    }
    if let Some(c) = &t.client {
        rows.push(label_row(&theme, "Client", plain(&theme, c.label())));
    }
    let protocol =
        t.resp.as_ref().and_then(|r| r.protocol.clone()).or_else(|| t.conn.as_ref().and_then(|c| c.protocol.clone()));
    if let Some(p) = protocol {
        rows.push(label_row(&theme, "Protocol", plain(&theme, p)));
    }
    if let Some(c) = &t.conn {
        if let Some(r) = &c.remote {
            let addr =
                if r.ip.contains(':') { format!("[{}]:{}", r.ip, r.port) } else { format!("{}:{}", r.ip, r.port) };
            let mut v = vec![Span::styled(addr, theme.text())];
            if let Some(id) = &c.id {
                let reused = if c.reused == Some(true) { "reused" } else { "new" };
                v.push(Span::styled(format!("  connection {id} ({reused})"), theme.dim()));
            }
            if let Some(p) = c.proxy.as_deref().filter(|p| *p != "DIRECT") {
                v.push(Span::styled(format!("  via {p}"), theme.dim()));
            }
            rows.push(label_row(&theme, "Remote address", v));
        }
        if let Some(tls) = &c.tls {
            rows.push(label_row(
                &theme,
                "TLS",
                plain(
                    &theme,
                    format!("{} · {}", tls.version.clone().unwrap_or_default(), tls.cipher.clone().unwrap_or_default()),
                ),
            ));
            if let Some(leaf) = tls.peer.first() {
                let issuer = leaf
                    .issuer
                    .as_deref()
                    .and_then(|i| i.split(',').next())
                    .unwrap_or("")
                    .trim_start_matches("CN=")
                    .to_string();
                let subject = leaf.subject.clone().unwrap_or_default();
                rows.push(label_row(&theme, "Certificate", plain(&theme, format!("{subject} · issued by {issuer}"))));
            }
        }
    }
    let started = fmt::offset(t.start.saturating_sub(origin));
    let started = match wall {
        Some(w) => format!("{started}  ({})", fmt::wall_clock(w)),
        None => started,
    };
    rows.push(label_row(&theme, "Started", plain(&theme, started)));
    rows.push(label_row(
        &theme,
        "Duration",
        plain(&theme, fmt::duration(t.duration(now)) + if t.state.is_open() { " so far" } else { "" }),
    ));
    rows.push(blank());
    rows.push(DocRow::TimingBar);
    let p = t.phases(now);
    let d = |s: Option<(u64, u64)>| s.map_or("—".to_string(), |(a, b)| fmt::duration(b - a));
    let mut parts = vec![];
    if p.queued.is_some() {
        parts.push(format!("queued {}", d(p.queued)));
    }
    parts.push(format!("dns {}", d(p.dns)));
    let tls = p.tls.map(|(a, b)| format!(" (tls {})", fmt::duration(b - a))).unwrap_or_default();
    parts.push(format!("connect {}{tls}", d(p.connect)));
    parts.push(format!("send {}", d(p.send)));
    parts.push(format!("wait {}", d(p.wait)));
    parts.push(format!("receive {}", d(p.receive)));
    rows.push(DocRow::Line(Line::from(vec![
        Span::raw(" ".repeat(LABEL_W)),
        Span::styled(parts.join(" · "), theme.dim()),
    ])));
    if t.rule_modified() {
        rows.push(blank());
        for hit in &t.rules {
            let names: Vec<String> = hit.rules.iter().map(|r| r.name.clone().unwrap_or_else(|| r.id.clone())).collect();
            let changes: Vec<String> = hit
                .changes
                .iter()
                .map(|c| match c.op.as_str() {
                    "status" => format!("status {}→{}", c.from.unwrap_or(0), c.to.unwrap_or(0)),
                    "header_set" => format!("set {}", c.name.clone().unwrap_or_default()),
                    "header_add" => format!("add {}", c.name.clone().unwrap_or_default()),
                    "header_remove" => format!("remove {}", c.name.clone().unwrap_or_default()),
                    "body_replace" => "body replaced".into(),
                    "body_edit" => format!(
                        "body edited ({} match{})",
                        c.matches.unwrap_or(0),
                        if c.matches == Some(1) { "" } else { "es" }
                    ),
                    "delay" => format!("delayed {} ms", c.ms.unwrap_or(0)),
                    "fail" => format!("failed with {}", c.exception.clone().unwrap_or_default()),
                    other => other.to_string(),
                })
                .collect();
            let original = app.keymap.note(Action::Original, "in Response shows the original");
            rows.push(label_row(
                &theme,
                "Rule",
                vec![
                    Span::styled(format!("✎ \"{}\" changed this response: ", names.join(", ")), theme.marker()),
                    Span::styled(changes.join(", "), theme.text()),
                    Span::styled(original, theme.dim()),
                ],
            ));
        }
    }
    if let Some(f) = &t.failure {
        rows.push(blank());
        let phase = f.phase.as_deref().map(|p| format!(" (during {})", p.replace('_', " "))).unwrap_or_default();
        let kind = if f.canceled {
            "Canceled"
        } else if f.simulated {
            "Simulated failure"
        } else {
            "Failed"
        };
        rows.push(label_row(
            &theme,
            kind,
            vec![Span::styled(with_message(&f.class, f.message.as_deref()) + &phase, theme.error())],
        ));
    }
    if t.lossy {
        rows.push(label_row(
            &theme,
            "Note",
            vec![Span::styled("some events of this request were dropped on the device", theme.warn())],
        ));
    }
    if t.placeholder {
        rows.push(label_row(
            &theme,
            "Note",
            vec![Span::styled("the start of this request was not captured", theme.warn())],
        ));
    }
}

/// A row's text as it is drawn (all of it, however it wraps), for search and for finding what the
/// row is; `None` for rows that are not text (the timing bar, images).
pub fn row_text(app: &mut App, doc: &Doc, i: usize, txn: TxnIdx) -> Option<String> {
    match doc.row(i)? {
        DocRow::Line(l) | DocRow::Hanging(l, _) => Some(Text::from_line(&l).text.into_owned()),
        DocRow::Body(bi) => {
            let dir = doc.body_dir?;
            let parsed = app.detail.parsed;
            app.body_view(txn, dir).map(|v| v.plain(bi, parsed))
        }
        DocRow::Frame { .. } | DocRow::FrameRun { .. } => match row_kind(app, doc, i, txn) {
            RowKind::Text(text, ..) => Some(text.text.into_owned()),
            _ => None,
        },
        DocRow::Message(mi) => Message::new(app, txn, mi).map(|m| m.text()),
        DocRow::TimingBar | DocRow::Image(_) => None,
    }
}

/// What the tab's box shows on its border.
pub struct Drawn {
    /// What the cursor is on: its line's JSON path, or which of a WebSocket's messages (drawn over
    /// the last row, it would hide what is there).
    pub place: Option<Span<'static>>,
    /// The part of the tab that shows, for the scroll bar.
    pub shown: Range<f64>,
}

/// Draws the current tab into `area`.
pub fn draw(app: &mut App, area: Rect, buf: &mut Buffer) -> Drawn {
    let nothing = Drawn { place: None, shown: 0.0..1.0 };
    let Some(txn) = app.selected else { return nothing };
    let theme = app.theme.clone();
    let focused = app.focus == Focus::Detail;
    app.detail_height = area.height as usize;
    app.detail_width = area.width as usize;
    app.detail_area = area;
    let doc = build_doc(app);
    let len = doc.len();
    app.go_to_place(txn, doc.body_dir.is_some_and(|dir| app.body_decoding(txn, dir)));
    app.refresh_search(&doc);
    if len == 0 {
        return nothing;
    }
    // borrowed until the end: a search can have hundreds of thousands
    let hits = std::mem::take(&mut app.search.matches);
    let current_hit = app.search.current;
    // on a WebSocket's newest message, until it is moved off that
    let (follows, was) = (app.detail_follows(&doc), app.detail.cursor);
    app.detail.cursor = if follows { len - 1 } else { was.min(len - 1) };
    // the view within the rows as they are now, with the cursor's row on it
    let cursor = app.detail.cursor;
    let top = app.detail_top();
    let top = app.with_detail_lines(&doc, txn, |l| {
        let top = if follows { l.newest(top, was) } else { l.clamp(top) };
        if cursor >= top.line && l.row_of(top, cursor) < l.view { top } else { l.show(top, cursor, 0) }
    });
    app.set_detail_top(top);
    // a block cursor in the text, which the view goes with
    let marked = app.reading_marks(Focus::Detail, Some(&doc));
    let (top, cursor) = (app.detail_top(), app.detail.cursor);
    let shown = app.with_detail_lines(&doc, txn, |l| l.shown(top));
    let parsed = app.detail.parsed;
    let dir = doc.body_dir;
    let now = app.now();
    let (width, view) = (area.width as usize, area.height as usize);
    let mut y = 0;
    let mut i = top.line;
    let mut skip = top.part;
    while y < view && i < len {
        let selected = focused && i == cursor && marked.is_none();
        let row = doc.row(i);
        let Rows { rows: parts, own } = match row {
            Some(DocRow::TimingBar | DocRow::Image(_)) | None => Rows { rows: Vec::new(), own: 1 },
            Some(_) => row_parts(app, &doc, i, txn, width, skip, view - y),
        };
        let base = |k: usize| if selected && k < own { theme.selected() } else { Style::default() };
        let rows = parts.len().max(1);
        for k in 0..rows.min(view - y) {
            let ry = area.y + (y + k) as u16;
            if selected && k < own {
                crate::ui::row_ground(buf, area, ry, theme.selected());
            }
            app.hits.add(crate::ui::whole_row(area, ry), Target::DetailLine(i));
        }
        match row {
            Some(DocRow::TimingBar) => {
                let seg = app.view_store().txn(txn).segments(now);
                draw_timing_bar(buf, Rect { y: area.y + y as u16, height: 1, ..area }, seg, &theme, base(0))
            }
            // fitted into its rows that show: also when the first ones are scrolled out
            Some(DocRow::Image(k)) if k == 0 || y == 0 => {
                if let Some(img) = dir.and_then(|d| app.body_view(txn, d)?.image()?.image.clone()) {
                    let height = (IMAGE_ROWS - k).min((view - y) as u16);
                    let r = Rect { y: area.y + y as u16, width: area.width.min(IMAGE_ROWS * 4), height, ..area };
                    app.images.render(&img, r, buf, app.overlay.is_dialog());
                }
            }
            _ => {}
        }
        // each row of it, the search matches over what it shows, and what is selected
        let first = hits.partition_point(|m| m.row < i);
        for (k, Row { drawn, part, line, before }) in parts.iter().enumerate() {
            let ry = area.y + (y + k) as u16;
            draw_line(buf, area.x, ry, area.width, drawn, base(k));
            let (col, shown) = (before + part.col, line_cols(drawn).saturating_sub(part.lead));
            for (h, m) in hits.iter().enumerate().skip(first).take_while(|(_, m)| m.row == i) {
                let (from, to) = (m.start.max(col), m.end.min(col + shown));
                if from >= to {
                    continue;
                }
                let style = theme.search_hit(current_hit == Some(h));
                for x in part.lead + from - col..(part.lead + to - col).min(width) {
                    if let Some(c) = buf.cell_mut((area.x + x as u16, ry)) {
                        c.set_style(style);
                    }
                }
            }
            if let Some((marks, _)) = &marked {
                let row = caret::Drawn { row: Top { line: i, part: skip + k }, line: *line, part: *part, drawn };
                marks.paint(buf, (area.x, ry), area.width, &row, &theme);
            }
        }
        if let (Some((marks, _)), true) = (&marked, parts.is_empty()) {
            // (the timing bar and a picture have no text: the cursor is at their start)
            let (part, drawn) = (Part::default(), Line::default());
            let row = caret::Drawn { row: Top { line: i, part: 0 }, line: 0, part, drawn: &drawn };
            marks.paint(buf, (area.x, area.y + y as u16), area.width, &row, &theme);
        }
        y += rows;
        skip = 0;
        i += 1;
    }
    app.search.matches = hits;
    let selected = marked.and_then(|(_, selected)| selected).map(|s| Span::styled(s, theme.dim()));
    let place = match (doc.row(cursor), dir) {
        _ if selected.is_some() => selected,
        (Some(DocRow::Message(i)), _) => Some(Span::styled(format!("{}/{}", i + 1, doc.body_len), theme.dim())),
        (Some(DocRow::Body(bi)), Some(dir)) if focused => {
            app.body_view(txn, dir).and_then(|v| v.path_at(bi, parsed)).map(|path| Span::styled(path, theme.accent()))
        }
        _ => None,
    };
    Drawn { place, shown }
}

/// The Overview's timing bar: the request's phases over the box's width, drawn as its bar in the
/// Timeline is.
fn draw_timing_bar(buf: &mut Buffer, r: Rect, seg: Segments, theme: &Theme, base: Style) {
    let label = LABEL_W as u16;
    draw_line(buf, r.x, r.y, label, &Line::styled("Timing", theme.dim()), base);
    let bar = Rect { x: r.x + label, width: r.width.saturating_sub(label), ..r };
    if bar.width >= 4 {
        crate::ui::draw_bar(buf, bar, (seg.start, seg.end.max(seg.start + 1)), seg, theme, false);
    }
}

/// Header value lookup for other modules.
pub fn content_type(t: &Transaction) -> Option<&str> {
    header(t.response_headers()?, "content-type")
}
