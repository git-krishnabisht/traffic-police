//! A WebSocket's messages, as the Response tab and the body box list them: a row for each, with the
//! start of what it says; or (`p`) each that has JSON in pretty format, below its row.
//!
//! A message is laid out when it is drawn or scrolled past, not before: a busy socket has hundreds
//! of thousands (up to 0.5.1 every one's row was made for every frame).

use std::collections::HashMap;
use std::sync::Arc;

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use traffic_police_core::SessionStore;
use traffic_police_core::decode::doc::{Budget, StyledLine, Tok, shown_line, text_lines};
use traffic_police_core::decode::message;
use traffic_police_core::fmt::{self, Ts};
use traffic_police_core::model::{Transaction, TxnIdx, WsMessage};
use traffic_police_core::values::plain_text;

use crate::actions::Action;
use crate::app::App;
use crate::bodyview::text_of;
use crate::caret::Whole;
use crate::cells::{cols, truncate};
use crate::theme::Theme;
use crate::wrap::{self, Part, Text};

/// Where a message's row goes on when it wraps, and where its JSON is below it.
const INDENT: usize = 2;
/// Of one message the list shows at most so many lines, each so many columns wide (a picture as
/// base64 is one line of hundreds of KB): Enter shows all of it.
const LINES: usize = 200;
const COLUMNS: usize = 400;
/// How much of a message is read for that.
const READ: u64 = 4 << 20;
/// A message from this size on is not formatted anew for every frame that shows it.
const LONG: u64 = 4 << 10;
/// How many of those are kept.
const KEPT: usize = 256;

/// A message's JSON as the list shows it.
struct Json {
    /// What stands before it, which the message's row says.
    before: String,
    lines: Vec<StyledLine>,
    /// Some of it is not in them: the last one says so.
    more: bool,
}

/// The long messages that were formatted last: by their request, when they came, and where they are
/// among its messages (they never change).
#[derive(Default)]
pub struct Formatted(HashMap<(TxnIdx, Ts, u64, u64), Option<Arc<Json>>>);

/// One message of the list: its row, and what is below it.
pub(crate) struct Message {
    row: Text<'static>,
    /// Where in the row what the message says begins, and the `…` where the row leaves out the rest.
    says: usize,
    cut: Option<usize>,
    json: Option<Arc<Json>>,
}

/// A row of the screen: what is drawn, and where that is in its text.
pub(crate) struct Row {
    pub drawn: Line<'static>,
    pub part: Part,
    /// Which line of a message it is of, and the columns before that one in all its text
    /// ([`Message::text`]).
    pub line: usize,
    pub before: usize,
}

impl From<(Line<'static>, Part)> for Row {
    fn from((drawn, part): (Line<'static>, Part)) -> Row {
        Row { drawn, part, line: 0, before: 0 }
    }
}

/// Rows of a message as they are drawn.
#[derive(Default)]
pub(crate) struct Rows {
    pub rows: Vec<Row>,
    /// How many of them are the message's own row: those that the cursor marks (all of a long
    /// message would be the whole box).
    pub own: usize,
}

impl Message {
    /// Message `i` of a WebSocket.
    pub fn new(app: &mut App, txn: TxnIdx, i: usize) -> Option<Message> {
        let store = app.view_store();
        let t = store.txn(txn);
        let m = t.ws.messages.get(i)?;
        let mut new = None;
        let json = if !app.detail.pretty || m.op == "close" {
            None
        } else if m.len < LONG {
            json(app, store, t, m).map(Arc::new)
        } else {
            let key = (txn, m.at, m.offset, m.len);
            match app.formatted.0.get(&key) {
                Some(json) => json.clone(),
                None => {
                    let json = json(app, store, t, m).map(Arc::new);
                    new = Some((key, json.clone()));
                    json
                }
            }
        };
        let (line, says, more) = row(&app.theme, store, t, m, json.as_ref().map(|j| j.before.as_str()));
        let row = Text::from_line(&line);
        let start = |span: usize| row.runs.get(span).map_or(row.text.len(), |r| r.0);
        let (says, cut) = (start(says), more.then(|| start(says + 1)));
        if let Some((key, json)) = new {
            if app.formatted.0.len() >= KEPT {
                app.formatted.0.clear();
            }
            app.formatted.0.insert(key, json);
        }
        Some(Message { row, says, cut, json })
    }

    fn below(&self) -> &[StyledLine] {
        self.json.as_ref().map_or(&[], |j| &j.lines)
    }

    /// Its lines, each with where it goes on when it wraps, and whether ` · ` parts it.
    fn lines(&self) -> impl Iterator<Item = (&str, usize, bool)> {
        let below = self.below().iter().map(|l| {
            let text = l.text.as_str();
            (text, text.len() - text.trim_start_matches(' ').len() + 2, false)
        });
        std::iter::once((&*self.row.text, INDENT, true)).chain(below)
    }

    /// How many rows it takes.
    pub fn height(&self, width: usize, wrapping: bool) -> usize {
        if !wrapping {
            return 1 + self.below().len();
        }
        self.lines().map(|(text, indent, items)| wrap::layout(text, width, indent, items).len()).sum()
    }

    /// Rows `from..from + n` of it: wrapped at `width`, or (not wrapping) each line's columns from
    /// `hs` on.
    pub fn rows(&self, theme: &Theme, width: usize, wrapping: bool, hs: usize, from: usize, n: usize) -> Rows {
        let mut out = Rows::default();
        let (mut skip, mut col) = (from, 0);
        for (k, (line, indent, items)) in self.lines().enumerate() {
            let left = n - out.rows.len();
            if left == 0 {
                break;
            }
            let styled = k.checked_sub(1).map(|k| text_of(&self.below()[k], Some(theme)));
            let text = styled.as_ref().unwrap_or(&self.row);
            let parts = if wrapping { wrap::layout(line, width, indent, items) } else { vec![text.window(hs, width)] };
            let shown = parts.iter().skip(skip).take(left);
            out.rows.extend(shown.map(|p| Row { drawn: text.part(p), part: *p, line: k, before: col }));
            if k == 0 {
                out.own = out.rows.len();
            }
            skip = skip.saturating_sub(parts.len());
            col += cols(line) + 1;
        }
        out
    }

    /// All its text, for a search: its lines with a space between them.
    pub fn text(&self) -> String {
        self.lines().map(|(text, ..)| text).collect::<Vec<_>>().join(" ")
    }

    /// Its lines' texts.
    pub fn texts(&self) -> Vec<String> {
        self.lines().map(|(text, ..)| text.to_string()).collect()
    }

    /// Which of its lines, and which part of it, is on each of its rows.
    pub fn parts(&self, width: usize, wrapping: bool, hs: usize) -> Vec<(usize, Part)> {
        let mut out = Vec::new();
        for (k, (text, indent, items)) in self.lines().enumerate() {
            if wrapping {
                out.extend(wrap::layout(text, width, indent, items).into_iter().map(|p| (k, p)));
            } else {
                out.push((k, Text { text: text.into(), ..Text::default() }.window(hs, width)));
            }
        }
        out
    }

    /// Where what it says begins: the line, and the byte of it.
    pub fn start(&self) -> (usize, usize) {
        match &self.json {
            Some(json) if json.before.is_empty() => (1, INDENT),
            _ => (0, self.says),
        }
    }

    /// Its lines as they are copied: without their indent in the list, and whole where that cuts them.
    /// (Message `i` of a socket, which this is.)
    pub fn whole(&self, store: &SessionStore, txn: TxnIdx, i: usize) -> Vec<Whole> {
        let t = store.txn(txn);
        let Some(m) = t.ws.messages.get(i) else { return Vec::new() };
        let mut row = Whole { lead: 0, text: self.row.text.to_string(), cut: self.cut, rest: false };
        if self.cut.is_some() && self.json.is_none() {
            row.text.truncate(self.says);
            let data = store.ws_payload(t, m);
            match m.op.as_str() {
                "text" => row.text.push_str(&shown_line(&String::from_utf8_lossy(&data))),
                _ => row.text.push_str(&hex(&data)),
            }
        }
        let mut out = vec![row];
        let Some(json) = &self.json else { return out };
        // made again without the list's limits
        let all = json.more.then(|| message::pretty(&store.ws_payload(t, m), m.truncated, &mut Budget::default()));
        let all = all.flatten().map(|p| p.lines);
        for (k, shown) in json.lines.iter().enumerate() {
            let own = &shown.text[INDENT.min(shown.text.len())..];
            let whole = |text: String, cut: Option<usize>, rest: bool| Whole { lead: INDENT, text, cut, rest };
            out.push(match &all {
                None => whole(own.into(), None, false),
                Some(all) if k + 1 == json.lines.len() => {
                    let rest: Vec<&str> = all.iter().skip(k).map(|l| l.text.as_str()).collect();
                    whole(rest.join("\n"), None, true)
                }
                Some(all) => {
                    let line = all.get(k).map_or(own, |l| &l.text);
                    let cut = (line != own).then(|| shown.text.len() - '…'.len_utf8());
                    whole(line.into(), cut, false)
                }
            });
        }
        out
    }

    /// Where column `col` of [`Message::text`] is: on which of its rows, and in which column of its
    /// line.
    pub fn place(&self, width: usize, wrapping: bool, col: usize) -> (usize, usize) {
        let (mut row, mut from) = (0, 0);
        for (text, indent, items) in self.lines() {
            let parts = if wrapping { wrap::layout(text, width, indent, items) } else { vec![Part::default()] };
            let next = from + cols(text) + 1;
            if col < next {
                let col = col - from;
                return (row + parts.iter().rposition(|p| p.col <= col).unwrap_or(0), col);
            }
            (row, from) = (row + parts.len(), next);
        }
        (0, col)
    }
}

/// All that message `i` of a WebSocket says: in pretty format when it has JSON, else (or without
/// `pretty`) as it was sent.
pub(crate) fn said(store: &SessionStore, txn: TxnIdx, i: usize, pretty: bool) -> Option<String> {
    let t = store.txn(txn);
    let m = t.ws.messages.get(i)?;
    if m.op == "close" {
        return Some(closed(m));
    }
    let data = store.ws_payload(t, m);
    if pretty && let Some(made) = message::pretty(&data, m.truncated, &mut Budget::default()) {
        let before = if made.before.is_empty() { Vec::new() } else { text_lines(&made.before) };
        return Some(plain_text(&[before, made.lines].concat()));
    }
    Some(if m.op == "text" { String::from_utf8_lossy(&data).into_owned() } else { hex(&data) })
}

/// What a close message says: `1000 going away`.
fn closed(m: &WsMessage) -> String {
    let code = m.code.map(|c| c.to_string()).unwrap_or_default();
    format!("{code} {}", m.reason.as_deref().unwrap_or_default())
}

fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(" ")
}

/// `↑ +1.204 s  text    27 B  {"type":"subscribe"}`, or what is `before` its JSON, which is below.
/// Also: which of the spans is what the message says, and whether that is its start only (the next
/// span is the `…`).
fn row(
    theme: &Theme,
    store: &SessionStore,
    t: &Transaction,
    m: &WsMessage,
    before: Option<&str>,
) -> (Line<'static>, usize, bool) {
    let arrow = if m.out {
        Span::styled("↑ ", Style::default().fg(theme.send()))
    } else {
        Span::styled("↓ ", Style::default().fg(theme.recv()))
    };
    // the payload's start only: what the row shows
    const READ: u64 = 1024;
    const HEX: u64 = 24;
    let start = |text: &str, more: bool| -> (String, bool) {
        let mut chars = text.chars().map(|c| if c == '\n' || c == '\r' { ' ' } else { c });
        let start = chars.by_ref().take(240).collect();
        (start, more || chars.next().is_some())
    };
    let (says, more) = match (m.op.as_str(), before) {
        ("close", _) => (closed(m), false),
        (_, Some(before)) => start(before, false),
        ("text", _) => start(&String::from_utf8_lossy(&store.ws_payload_start(t, m, READ)), m.len > READ),
        _ => (hex(&store.ws_payload_start(t, m, HEX)), m.len > HEX),
    };
    let size = if m.op == "close" { String::new() } else { fmt::bytes(m.size) };
    let mut spans = vec![
        arrow,
        Span::styled(format!("+{:<9}", fmt::duration(m.at.saturating_sub(t.start))), theme.dim()),
        Span::styled(format!("{:<7}", m.op), theme.title()),
        Span::styled(format!("{size:>8}  "), theme.dim()),
        Span::styled(says, theme.text()),
    ];
    let said = spans.len() - 1;
    if more {
        spans.push(Span::styled("…", theme.dim()));
    }
    if m.truncated {
        spans.push(Span::styled(" (truncated)".to_string(), theme.warn()));
    }
    (Line::from(spans), said, more)
}

/// The JSON of a message, if it has some.
fn json(app: &App, store: &SessionStore, t: &Transaction, m: &WsMessage) -> Option<Json> {
    let long = m.len > READ;
    // (each line is as long as it is until it is cut below)
    let mut budget = Budget::new(LINES, 4 * READ as usize);
    let made = message::pretty(&store.ws_payload_start(t, m, READ), m.truncated || long, &mut budget)?;
    let mut more = made.cut || long;
    let mut lines: Vec<StyledLine> = made.lines.iter().map(|l| indented(l, &mut more)).collect();
    if more {
        let open = app.keymap.key_label(Action::Activate);
        let how = if open.is_empty() { "…".into() } else { format!("… {open} shows all of it") };
        lines.push(indented(&StyledLine::styled(how, Tok::Meta), &mut false));
    }
    Some(Json { before: made.before, lines, more })
}

/// A line below a message's row; `cut` is set when it is too long to be shown whole.
fn indented(l: &StyledLine, cut: &mut bool) -> StyledLine {
    let mut out = StyledLine::plain(" ".repeat(INDENT));
    if l.text.len() <= COLUMNS {
        l.pieces().into_iter().for_each(|(text, tok)| _ = out.push(text, tok));
        return out;
    }
    let short = truncate(&l.text, COLUMNS);
    let kept = if short == l.text { short.len() } else { short.len() - '…'.len_utf8() };
    let mut left = kept;
    for (text, tok) in l.pieces() {
        let n = text.len().min(left);
        out.push(&text[..n], tok);
        left -= n;
    }
    if kept < l.text.len() {
        out.push("…", Tok::Meta);
        *cut = true;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_line_of_json_is_cut_with_its_styles() {
        let mut l = StyledLine::new();
        l.indent(2).push("\"image\"", Tok::Key).push(": ", Tok::Punct);
        l.push(&format!("\"{}\"", "é".repeat(500)), Tok::Str).push(",", Tok::Punct);
        let mut cut = false;
        let short = indented(&l, &mut cut);
        assert!(cut);
        assert_eq!(cols(&short.text), INDENT + COLUMNS);
        let pieces = short.pieces();
        assert_eq!(pieces[1], ("\"image\"", Tok::Key), "{pieces:?}");
        assert!(pieces[3].0.starts_with("\"éé") && pieces[3].1 == Tok::Str, "{pieces:?}");
        assert_eq!(pieces.last(), Some(&("…", Tok::Meta)));
        // more bytes than columns, but not too long
        let (fits, mut cut) = (StyledLine::plain("é".repeat(300)), false);
        assert_eq!(indented(&fits, &mut cut).text, format!("  {}", "é".repeat(300)));
        assert!(!cut);
    }
}
