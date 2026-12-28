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
use traffic_police_core::decode::doc::{Budget, StyledLine, Tok};
use traffic_police_core::decode::message;
use traffic_police_core::fmt::{self, Ts};
use traffic_police_core::model::{Transaction, TxnIdx, WsMessage};

use crate::actions::Action;
use crate::app::App;
use crate::bodyview::text_of;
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
}

/// The long messages that were formatted last: by their request, when they came, and where they are
/// among its messages (they never change).
#[derive(Default)]
pub struct Formatted(HashMap<(TxnIdx, Ts, u64, u64), Option<Arc<Json>>>);

/// One message of the list: its row, and what is below it.
pub(crate) struct Message {
    row: Text<'static>,
    json: Option<Arc<Json>>,
}

/// Rows of a message as they are drawn, with where each one is in its text.
#[derive(Default)]
pub(crate) struct Rows {
    pub rows: Vec<(Line<'static>, Part)>,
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
        let row = Text::from_line(&row(&app.theme, store, t, m, json.as_ref().map(|j| j.before.as_str())));
        if let Some((key, json)) = new {
            if app.formatted.0.len() >= KEPT {
                app.formatted.0.clear();
            }
            app.formatted.0.insert(key, json);
        }
        Some(Message { row, json })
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
            out.rows.extend(shown.map(|p| (text.part(p), Part { col: col + p.col, ..*p })));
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

/// `↑ +1.204 s  text    27 B  {"type":"subscribe"}`, or what is `before` its JSON, which is below.
fn row(theme: &Theme, store: &SessionStore, t: &Transaction, m: &WsMessage, before: Option<&str>) -> Line<'static> {
    let arrow = if m.out {
        Span::styled("↑ ", Style::default().fg(theme.send()))
    } else {
        Span::styled("↓ ", Style::default().fg(theme.recv()))
    };
    let start = |text: &str| -> String {
        text.chars().map(|c| if c == '\n' || c == '\r' { ' ' } else { c }).take(240).collect()
    };
    let says = match (m.op.as_str(), before) {
        ("close", _) => {
            format!("{} {}", m.code.map(|c| c.to_string()).unwrap_or_default(), m.reason.clone().unwrap_or_default())
        }
        (_, Some(before)) => start(before),
        // the payload's start only: what the row shows
        ("text", _) => start(&String::from_utf8_lossy(&store.ws_payload_start(t, m, 1024))),
        _ => store.ws_payload_start(t, m, 24).iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(" "),
    };
    let size = if m.op == "close" { String::new() } else { fmt::bytes(m.size) };
    let mut spans = vec![
        arrow,
        Span::styled(format!("+{:<9}", fmt::duration(m.at.saturating_sub(t.start))), theme.dim()),
        Span::styled(format!("{:<7}", m.op), theme.title()),
        Span::styled(format!("{size:>8}  "), theme.dim()),
        Span::styled(says, theme.text()),
    ];
    if m.truncated {
        spans.push(Span::styled(" (truncated)".to_string(), theme.warn()));
    }
    Line::from(spans)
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
        lines.push(indented(&StyledLine::styled(how, Tok::Meta), &mut more));
    }
    Some(Json { before: made.before, lines })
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
