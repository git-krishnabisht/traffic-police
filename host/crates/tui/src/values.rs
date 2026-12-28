//! Enter on a header or a JSON value (ARCHITECTURE.md §5.10): a menu to copy the value, decode it
//! (JWT, base64, URL encoding) or filter by it. Decoded values show in a popup.

use bytes::Bytes;
use crossterm::event::KeyEvent;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use traffic_police_core::decode::doc::{Budget, StyledLine, Tok, cut_line, text_lines};
use traffic_police_core::decode::{hex, message};
use traffic_police_core::model::TxnIdx;
use traffic_police_core::values;

use crate::actions::Action;
use crate::app::{App, Focus, Overlay};
use crate::cells::{cols, draw_line};
use crate::dialog;
use crate::share::{Menu, MenuAction, MenuItem};
use crate::wrap::{self, Top};

/// A decoded value in a popup.
#[derive(Debug, Clone)]
pub struct Decoded {
    pub title: String,
    pub lines: Vec<StyledLine>,
    /// The line at the top, and (`[ui] wrap`) how many of its rows are above the box.
    pub scroll: Top,
    /// The box's rows and width last time, for paging and wrapping.
    pub page: usize,
    pub width: usize,
    /// The widest line's columns, measured once.
    widest: usize,
    /// A WebSocket's message that has JSON is shown in pretty format or as it was sent: `p` goes to
    /// the other one.
    pub other: Option<Other>,
}

/// What a popup shows in place of its lines when `p` is pressed.
#[derive(Debug, Clone)]
pub struct Other {
    lines: Vec<StyledLine>,
    /// These are in pretty format; else as they were sent.
    pub pretty: bool,
    /// The message itself (its lines show a tab as spaces).
    sent: Bytes,
}

impl Decoded {
    pub fn new(title: String, lines: Vec<StyledLine>) -> Decoded {
        let mut d = Decoded { title, lines, scroll: Top::default(), page: 10, width: 60, widest: 0, other: None };
        d.measure();
        d
    }

    fn measure(&mut self) {
        self.widest = self.lines.iter().map(|l| cols(&l.text)).max().unwrap_or(0);
    }

    /// `p`: the other form, from its start, when it has two.
    fn switch(&mut self) {
        if let Some(other) = &mut self.other {
            std::mem::swap(&mut self.lines, &mut other.lines);
            other.pretty = !other.pretty;
            self.scroll = Top::default();
            self.measure();
        }
    }

    /// What `y` copies: the lines as they show, and what was sent to the character.
    fn text(&self) -> String {
        match &self.other {
            Some(other) if other.pretty => String::from_utf8_lossy(&other.sent).into_owned(),
            _ => values::plain_text(&self.lines),
        }
    }

    /// The rows line `i` takes at `width`: later rows start two columns past its indent.
    fn rows(&self, i: usize, width: usize) -> Vec<wrap::Part> {
        let text = &self.lines[i].text;
        wrap::layout(text, width, text.len() - text.trim_start_matches(' ').len() + 2, false)
    }

    /// Runs `f` over the lines as the box sees them (rows each takes when they wrap).
    fn with_lines<R>(&self, wrapping: bool, f: impl FnOnce(&mut wrap::Lines) -> R) -> R {
        let width = self.width.max(1);
        let mut rows = |i: usize| if wrapping { self.rows(i, width).len() } else { 1 };
        let mut lines = wrap::Lines { len: self.lines.len(), view: self.page.max(1), rows: &mut rows };
        f(&mut lines)
    }
}

/// A filter token for a value: quotes cannot be escaped, so the text stops at one; long values
/// are cut (the filter looks for a part anyway).
fn filter_part(s: &str) -> String {
    s.split('"').next().unwrap_or("").chars().take(80).collect()
}

/// Bytes as lines: text (pretty JSON when it is JSON), or a hex dump.
pub(crate) fn byte_lines(bytes: &[u8]) -> Vec<StyledLine> {
    if let Ok(doc) = traffic_police_core::decode::json::parse(bytes) {
        return doc.lines.into_iter().map(|l| l.line).collect();
    }
    match std::str::from_utf8(bytes) {
        Ok(s) => text_lines(s),
        Err(_) => (0..hex::line_count(bytes.len())).map(|r| StyledLine::plain(hex::line(bytes, r))).collect(),
    }
}

impl App {
    /// The value menu for what the detail cursor is on; false when it is on no value.
    pub fn open_value_menu(&mut self, txn: TxnIdx) -> bool {
        let (title, value, filter) = if let Some((name, value)) = self.header_at_cursor(txn) {
            let filter = format!("header:\"{}={}\"", name.to_ascii_lowercase(), filter_part(&value));
            (format!("Header {name}"), value, filter)
        } else if let Some(path) = self.path_at_cursor(txn) {
            let Some(json) = self.json_value(txn, &path) else { return false };
            // strings are decoded as their text; other values as JSON
            let value = match serde_json::from_str::<serde_json::Value>(&json) {
                Ok(serde_json::Value::String(s)) => s,
                _ => json,
            };
            if value.starts_with(['{', '[']) {
                // a container: Enter folds it
                return false;
            }
            let filter = format!("body:\"{}\"", filter_part(&value));
            (format!("Value at {path}"), value, filter)
        } else {
            return false;
        };
        let mut items = vec![MenuItem { key: 'c', label: "copy".into(), action: MenuAction::CopyText(value.clone()) }];
        let jwt = values::jwt(&value).is_some() || values::find_jwt(&value).is_some();
        if jwt {
            items.push(MenuItem { key: 'j', label: "decode JWT".into(), action: MenuAction::DecodeJwt(value.clone()) });
        } else if let Some((bytes, alphabet)) = values::base64(&value) {
            items.push(MenuItem {
                key: 'b',
                label: format!("decode {alphabet} ({} bytes)", bytes.len()),
                action: MenuAction::DecodeBase64(value.clone()),
            });
        }
        if values::url_decode(&value).is_some() {
            items.push(MenuItem { key: 'u', label: "URL-decode".into(), action: MenuAction::DecodeUrl(value.clone()) });
        }
        items.push(MenuItem { key: 'f', label: format!("filter: {filter}"), action: MenuAction::FilterBy(filter) });
        self.menu = Some(Menu::new(title, items));
        self.overlay = Overlay::Menu;
        true
    }

    /// Runs a value-menu choice; false when `action` is not one.
    pub fn run_value_action(&mut self, action: &MenuAction) -> bool {
        match action {
            MenuAction::CopyText(s) => self.copy_text(s.clone()),
            MenuAction::DecodeJwt(s) => {
                let token = values::jwt(s).or_else(|| values::find_jwt(s).and_then(|r| values::jwt(&s[r])));
                match token {
                    Some(j) => {
                        let now = self.wall_now_ms();
                        self.open_decoded(format!("JWT {}", j.alg()), j.lines(now));
                    }
                    None => self.flash("not a JWT"),
                }
            }
            MenuAction::DecodeBase64(s) => match values::base64(s) {
                Some((bytes, alphabet)) => {
                    let mut lines = vec![StyledLine::styled(format!("{alphabet} · {} bytes", bytes.len()), Tok::Meta)];
                    lines.push(StyledLine::new());
                    lines.extend(byte_lines(&bytes));
                    self.open_decoded("base64".into(), lines);
                }
                None => self.flash("not base64"),
            },
            MenuAction::DecodeUrl(s) => match values::url_decode(s) {
                Some(text) => self.open_decoded("URL-decoded".into(), text.lines().map(StyledLine::plain).collect()),
                None => self.flash("nothing to URL-decode"),
            },
            MenuAction::FilterBy(f) => {
                self.filter_input = tui_input::Input::new(f.clone());
                self.apply_filter(f);
                self.focus = Focus::List;
                self.flash(format!("filter: {f}"));
            }
            _ => return false,
        }
        true
    }

    /// A WebSocket message's whole payload (as captured): in pretty format when it has JSON (`p`
    /// goes to what was sent, and back), else text, or hex.
    pub fn open_ws_message(&mut self, txn: TxnIdx, i: usize) {
        let store = self.view_store();
        let t = store.txn(txn);
        let Some(m) = t.ws.messages.get(i).cloned() else { return };
        let data = store.ws_payload(t, &m);
        let dir = if m.out { "sent" } else { "received" };
        let title = format!("message {} · {dir} {} · {}", i + 1, m.op, traffic_police_core::fmt::bytes(m.size));
        if m.op == "close" {
            let (code, reason) = (m.code.map(|c| c.to_string()).unwrap_or_default(), m.reason.unwrap_or_default());
            return self.open_decoded(title, vec![StyledLine::plain(format!("close {code} {reason}"))]);
        }
        let below_note = |lines: Vec<StyledLine>| {
            if !m.truncated {
                return lines;
            }
            let note = format!("the first {} of {} bytes (the capture cap)", data.len(), m.size);
            [StyledLine::styled(note, Tok::Meta), StyledLine::new()].into_iter().chain(lines).collect()
        };
        let mut budget = Budget::default();
        let Some(json) = message::pretty(&data, m.truncated, &mut budget) else {
            return self.open_decoded(title, below_note(byte_lines(&data)));
        };
        let mut lines = text_lines(&json.before);
        lines.extend(json.lines);
        lines.extend(json.cut.then(cut_line));
        let sent = below_note(text_lines(&String::from_utf8_lossy(&data)));
        self.open_decoded(title, below_note(lines));
        if let Some(d) = &mut self.decoded {
            d.other = Some(Other { lines: sent, pretty: false, sent: data });
            if self.detail.as_sent {
                d.switch();
            }
        }
    }

    pub fn open_decoded(&mut self, title: String, lines: Vec<StyledLine>) {
        self.decoded = Some(Decoded::new(title, lines));
        self.overlay = Overlay::Decoded;
    }

    /// The mouse wheel over a decoded value: `n` rows down (up when negative).
    pub fn decoded_wheel(&mut self, n: isize) {
        let wrapping = self.prefs.wrap;
        if let Some(d) = &mut self.decoded {
            d.scroll = d.with_lines(wrapping, |l| l.scroll(d.scroll, n).0);
        }
    }

    pub fn decoded_key(&mut self, k: KeyEvent) {
        let half = self.half_page(self.decoded.as_ref().map_or(0, |d| d.page)) as isize;
        let wrapping = self.prefs.wrap;
        let Some(d) = &mut self.decoded else {
            self.overlay = Overlay::None;
            return;
        };
        let page = d.page.max(1) as isize;
        let by = |d: &mut Decoded, n: isize| d.scroll = d.with_lines(wrapping, |l| l.scroll(d.scroll, n).0);
        match self.keymap.action(&k) {
            Some(Action::Down) => by(d, 1),
            Some(Action::Up) => by(d, -1),
            Some(Action::PageDown) => by(d, page),
            Some(Action::PageUp) => by(d, -page),
            Some(Action::HalfPageDown) => by(d, half),
            Some(Action::HalfPageUp) => by(d, -half),
            Some(Action::Top) => d.scroll = Top::default(),
            Some(Action::Bottom) => d.scroll = d.with_lines(wrapping, |l| l.last_top()),
            Some(Action::Copy) => {
                let text = d.text();
                self.copy_text(text);
            }
            Some(Action::Parsed) => {
                d.switch();
                match &d.other {
                    Some(other) => self.detail.as_sent = other.pretty,
                    None => self.flash("nothing to format here"),
                }
            }
            _ => self.overlay = Overlay::None,
        }
    }
}

/// The box of a decoded value: as wide as its widest line (within the screen), long lines
/// wrapped (`[ui] wrap`).
pub fn draw(app: &mut App, area: Rect, buf: &mut Buffer) {
    let Some(mut d) = app.decoded.take() else { return };
    let (wrapping, t) = (app.prefs.wrap, app.theme.clone());
    let most = usize::from(area.width.saturating_sub(8)).max(50);
    d.width = d.widest.saturating_add(4).clamp(50, most) - 4;
    // as tall as its rows, within the screen
    let most = usize::from(area.height.saturating_sub(4));
    let mut total = 0usize;
    for i in 0..d.lines.len() {
        total += if wrapping { d.rows(i, d.width.max(1)).len() } else { 1 };
        if total + 2 > most {
            break;
        }
    }
    let r = dialog::centered(area, d.width as u16 + 4, (total + 2).min(most) as u16);
    let inner = dialog::open(app, buf, r, &d.title);
    let rows = usize::from(inner.height);
    d.page = rows;
    let shown;
    (d.scroll, shown) = d.with_lines(wrapping, |l| {
        let top = l.clamp(d.scroll);
        (top, l.shown(top))
    });
    let (mut y, mut i, mut skip, mut last) = (0, d.scroll.line, d.scroll.part, d.scroll.line);
    while y < rows && i < d.lines.len() {
        let text = crate::bodyview::text_of(&d.lines[i], Some(&t));
        let parts = if wrapping { d.rows(i, d.width.max(1)) } else { vec![text.window(0, inner.width as usize)] };
        for p in parts.iter().skip(skip).take(rows - y) {
            draw_line(buf, inner.x, inner.y + y as u16, inner.width, &text.part(p), Style::default());
            y += 1;
        }
        (last, i, skip) = (i, i + 1, 0);
    }
    if shown != (0.0..1.0) {
        dialog::note(buf, r, &t, format!("lines {}–{} of {}", d.scroll.line + 1, last + 1, d.lines.len()));
    }
    crate::ui::scroll_bar(buf, r, &t, true, shown);
    app.decoded = Some(d);
}
