//! The body explorer: the top of the detail pane shows the response body or, on its second tab,
//! the request body (`h` and `l` switch, as the tabs below; also `b` or a click on the tab).
//! With focus `j`/`k` move through it, Ctrl+D and Ctrl+U by half the box, Enter folds or opens
//! the value menu on a single value, `[` `]` fold and unfold all. Long lines wrap (`[ui] wrap`).
//! `B` hides the box and shows it again (`[ui] body_box = false` starts without it).
//!
//! A WebSocket has no body: the box lists its messages, as the log its lines (the newest in view
//! while the cursor is on it, `[ui] follow`), Enter opens one, and `p` shows them in pretty format.
//! (Until 0.5.3 it said "waiting for the body…" while the socket was open; the messages were only
//! below the headers of the Response tab.)

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use traffic_police_core::fmt;
use traffic_police_core::model::{BodyDir, TxnIdx};

use crate::actions::Action;
use crate::app::{App, Focus, Target};
use crate::cells::{cols, draw_line, truncate};
use crate::messages::{Message, Row, Rows};
use crate::{caret, detail, wrap};

/// Which body the box shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BodyTab {
    #[default]
    Response,
    Request,
}

impl BodyTab {
    pub const ALL: [BodyTab; 2] = [BodyTab::Response, BodyTab::Request];

    pub fn title(self) -> &'static str {
        match self {
            BodyTab::Response => "Response body",
            BodyTab::Request => "Request body",
        }
    }

    /// `[ui] body`: `response` or `request`.
    pub fn parse(s: &str) -> Option<BodyTab> {
        match s.trim().to_ascii_lowercase().as_str() {
            "response" => Some(BodyTab::Response),
            "request" => Some(BodyTab::Request),
            _ => None,
        }
    }
}

/// Where the explorer is.
#[derive(Debug, Clone, Default)]
pub struct Explorer {
    /// The request and body the cursor belongs to (it starts over for another).
    shown: Option<(TxnIdx, BodyDir)>,
    /// The body shown; it stays as chosen when another request is selected.
    pub tab: BodyTab,
    pub cursor: usize,
    /// The cursor stays where it is when a WebSocket has new messages: it was moved off the last
    /// one, or put there with a click.
    pub(crate) held: bool,
    /// Without wrapping: the first column that shows, for a block cursor on a long line.
    pub(crate) hscroll: usize,
    /// The line at the top of the box, and (`[ui] wrap`) how many of its rows are above it.
    pub scroll: usize,
    pub scroll_part: usize,
    /// The box's size last time, for paging and wrapping, and where its text was drawn.
    pub height: usize,
    pub width: usize,
    pub area: Rect,
}

impl App {
    /// The body the explorer shows: the request body on its second tab, else the response as
    /// the app received it (or the original, `o`).
    pub fn explorer_body(&self) -> Option<(TxnIdx, BodyDir)> {
        let txn = self.selected?;
        Some(match self.explorer.tab {
            BodyTab::Request => (txn, BodyDir::Request),
            BodyTab::Response => (txn, self.response_dir(txn)),
        })
    }

    /// The box lists messages now: those of a WebSocket.
    pub(crate) fn explorer_lists_messages(&self) -> bool {
        self.explorer_body().is_some_and(|(txn, dir)| self.lists_messages(txn, dir))
    }

    pub(crate) fn lists_messages(&self, txn: TxnIdx, dir: BodyDir) -> bool {
        dir != BodyDir::Request && self.view_store().txn(txn).upgraded()
    }

    /// The box's lines: the body's, or one for each message.
    pub(crate) fn explorer_len(&mut self, txn: TxnIdx, dir: BodyDir) -> usize {
        if self.lists_messages(txn, dir) {
            return self.view_store().txn(txn).ws.len();
        }
        self.body_view(txn, dir).map_or(0, |v| v.len(true))
    }

    /// The box goes on to a WebSocket's new messages as they come.
    fn explorer_follows(&self, txn: TxnIdx, dir: BodyDir) -> bool {
        self.lists_messages(txn, dir) && self.prefs.follow && !self.explorer.held
    }

    /// The cursor goes there; on a WebSocket's last message it goes on to the new ones. (`on`: it
    /// did, and moved down: ones that came since that was drawn do not end it.)
    fn set_explorer_cursor(&mut self, cursor: usize, len: usize, on: bool) {
        self.explorer.cursor = cursor;
        self.explorer.held = !on && cursor + 1 < len;
    }

    /// Starts over when the request or body changed.
    fn explorer_sync(&mut self) -> Option<(TxnIdx, BodyDir)> {
        let now = self.explorer_body();
        if self.explorer.shown != now {
            let e = &self.explorer;
            let (tab, height, width, area) = (e.tab, e.height, e.width, e.area);
            self.explorer = Explorer { shown: now, tab, height, width, area, ..Explorer::default() };
        }
        now
    }

    /// `b`: the other body.
    pub fn toggle_body_tab(&mut self) {
        let next = match self.explorer.tab {
            BodyTab::Response => BodyTab::Request,
            BodyTab::Request => BodyTab::Response,
        };
        self.set_body_tab(next);
    }

    pub fn set_body_tab(&mut self, tab: BodyTab) {
        self.explorer.tab = tab;
        self.explorer_sync();
    }

    /// `B`: hides the body box or shows it again; a hidden box leaves the focus cycle, and its
    /// focus goes to the tabs below.
    pub fn toggle_body_box(&mut self) {
        self.prefs.body_box = !self.prefs.body_box;
        if self.prefs.body_box {
            return self.flash("showing the body box");
        }
        self.body_box_shown = false;
        if self.focus == Focus::Preview {
            self.focus = Focus::Detail;
        }
        self.flash(self.body_box_hidden());
    }

    /// What the footer says while the body box is hidden: how to show it.
    pub(crate) fn body_box_hidden(&self) -> String {
        match self.keymap.key_label(Action::BodyBox) {
            k if k.is_empty() => "body box hidden; :body-box shows it".into(),
            k => format!("body box hidden; {k} shows it"),
        }
    }

    pub fn explorer_action(&mut self, a: Action) {
        let Some((txn, dir)) = self.explorer_sync() else { return };
        let len = self.explorer_len(txn, dir);
        let last = len.saturating_sub(1);
        let cur = self.explorer.cursor.min(last);
        let follows = self.explorer_follows(txn, dir);
        match a {
            Action::Back => return self.close_detail(),
            // the two bodies, as the tabs below are switched
            Action::Left => return self.set_body_tab(BodyTab::Response),
            Action::Right => return self.set_body_tab(BodyTab::Request),
            Action::Parsed if self.lists_messages(txn, dir) => return self.toggle_pretty(),
            Action::SelectRange => return self.start_reading(None),
            Action::Up | Action::Down => {
                let (top, down) = (self.explorer_top(), a == Action::Down);
                let (top, cursor) = self.with_explorer_lines(txn, dir, |l| l.step(top, cur, down));
                self.set_explorer_top(top);
                return self.set_explorer_cursor(cursor, len, follows && down);
            }
            Action::PageUp | Action::PageDown | Action::HalfPageUp | Action::HalfPageDown => {
                // the view moves by rows (a page, or half the box), and the cursor with it
                let n = if matches!(a, Action::PageUp | Action::PageDown) {
                    self.explorer.height.max(2) - 1
                } else {
                    self.half_page(self.explorer.height)
                };
                let down = matches!(a, Action::PageDown | Action::HalfPageDown);
                let top = self.explorer_top();
                let (top, cursor) = self.with_explorer_lines(txn, dir, |l| l.half_page(top, cur, n, down));
                self.set_explorer_top(top);
                return self.set_explorer_cursor(cursor, len, follows && down);
            }
            _ => {}
        }
        let mut value_menu = false;
        let next = match a {
            Action::Top => 0,
            Action::Bottom => last,
            Action::Activate if self.lists_messages(txn, dir) => return self.open_ws_message(txn, cur),
            _ => {
                let Some(v) = self.body_view(txn, dir) else { return };
                match a {
                    Action::Activate => value_menu = !v.toggle_fold(cur),
                    Action::FoldAll => v.fold_all(),
                    Action::UnfoldAll => v.unfold_all(),
                    _ => {}
                }
                if a == Action::FoldAll { 0 } else { cur }
            }
        };
        self.set_explorer_cursor(next, len, false);
        if matches!(a, Action::Top | Action::Bottom | Action::FoldAll) {
            self.show_explorer_cursor();
        }
        if value_menu {
            self.open_value_menu(txn);
        }
    }

    /// Brings the cursor's line into view: all of it when it fits.
    pub(crate) fn show_explorer_cursor(&mut self) {
        let Some((txn, dir)) = self.explorer_sync() else { return };
        let (top, cursor) = (self.explorer_top(), self.explorer.cursor);
        let top = self.with_explorer_lines(txn, dir, |l| l.show(top, cursor, 0));
        self.set_explorer_top(top);
    }

    pub(crate) fn explorer_top(&self) -> wrap::Top {
        wrap::Top { line: self.explorer.scroll, part: self.explorer.scroll_part }
    }

    pub(crate) fn set_explorer_top(&mut self, top: wrap::Top) {
        self.explorer.scroll = top.line;
        self.explorer.scroll_part = top.part;
    }

    /// Runs `f` over the body's lines (or the messages) as the box sees them: one row each, or
    /// (`[ui] wrap`, a message in pretty format) the rows each takes at the box's width.
    fn with_explorer_lines<R>(&mut self, txn: TxnIdx, dir: BodyDir, f: impl FnOnce(&mut wrap::Lines) -> R) -> R {
        let (width, view, wrapping) = (self.explorer.width.max(1), self.explorer.height.max(1), self.prefs.wrap);
        let (len, messages) = (self.explorer_len(txn, dir), self.lists_messages(txn, dir));
        let one_row = !wrapping && !(messages && self.detail.pretty);
        let mut rows = |i: usize| {
            if one_row {
                1
            } else if messages {
                Message::new(self, txn, i).map_or(1, |m| m.height(width, wrapping))
            } else {
                self.body_view(txn, dir).map_or(1, |v| v.breaks(i, true, width).len())
            }
        };
        let mut lines = wrap::Lines { len, view, rows: &mut rows };
        f(&mut lines)
    }

    /// The mouse wheel over the explorer: the view moves three rows, the cursor stays on it. In a
    /// WebSocket's messages the wheel up stays there, and one more turn at their end goes on to new
    /// ones, as in the log.
    pub fn explorer_scroll(&mut self, by: isize) {
        let Some((txn, dir)) = self.explorer_sync() else { return };
        let (top, cursor) = (self.explorer_top(), self.explorer.cursor);
        let (top, cursor, moved) = self.with_explorer_lines(txn, dir, |l| {
            let (top, moved) = l.scroll(top, by);
            (top, l.keep_cursor(top, cursor), moved)
        });
        self.set_explorer_top(top);
        self.explorer.cursor = cursor;
        if by < 0 && moved > 0 {
            self.explorer.held = true;
        } else if by > 0 && moved == 0 && self.lists_messages(txn, dir) {
            let last = self.explorer_len(txn, dir).saturating_sub(1);
            (self.explorer.cursor, self.explorer.held) = (last, false);
        }
    }

    /// A click on explorer line `i`: the cursor stays on it, also on a WebSocket's newest message.
    pub fn explorer_click(&mut self, i: usize, double: bool) {
        self.explorer_sync();
        self.focus = Focus::Preview;
        (self.explorer.cursor, self.explorer.held) = (i, true);
        if double {
            self.explorer_action(Action::Activate);
        }
    }
}

/// The explorer's box: the request's name, its two bodies as tabs (a WebSocket's messages in place
/// of the first), and what the body is on its border.
pub fn draw(app: &mut App, r: Rect, buf: &mut Buffer) {
    let Some((txn, dir)) = app.explorer_sync() else { return };
    let t = app.theme.clone();
    let focused = app.focus == Focus::Preview;
    let content = crate::ui::panel(buf, r, focused, &t);
    app.hits.add(r, Target::Pane(Focus::Preview));
    let upgraded = app.view_store().txn(txn).upgraded();
    let (name, qualifier) = {
        let tx = app.view_store().txn(txn);
        let qualifier = match dir {
            BodyDir::Delivered => " (as delivered)",
            BodyDir::Response if tx.rule_modified() => " (original)",
            _ => "",
        };
        (tx.url.name(), qualifier)
    };
    // the request's name, then the two bodies as tabs (as the detail tabs are drawn); the tabs
    // keep their room, and the name gets what is left
    let tabs = |qualified: bool| -> Vec<Vec<Span<'static>>> {
        BodyTab::ALL
            .into_iter()
            .map(|tab| {
                let title = if upgraded && tab == BodyTab::Response { "Messages" } else { tab.title() };
                let mut label = vec![Span::styled(title, t.tab(app.explorer.tab == tab, focused))];
                if qualified && app.explorer.tab == tab && tab == BodyTab::Response && !qualifier.is_empty() {
                    label.push(Span::styled(qualifier, t.dim()));
                }
                label
            })
            .collect()
    };
    let width = |labels: &[Vec<Span<'static>>]| -> usize {
        labels.iter().map(|l| l.iter().map(|s| cols(&s.content)).sum::<usize>() + 3).sum()
    };
    let room_w = usize::from(r.width).saturating_sub(4);
    let mut tab_labels = tabs(true);
    if width(&tab_labels) + 10 > room_w {
        tab_labels = tabs(false);
    }
    let name_w = room_w.saturating_sub(width(&tab_labels) + 3).min(28);
    let mut labels = Vec::new();
    if name_w >= 6 {
        labels.push(vec![Span::styled(truncate(&name, name_w), t.heading(focused))]);
    }
    let named = !labels.is_empty();
    labels.extend(tab_labels);
    app.explorer.height = content.height as usize;
    app.explorer.width = content.width as usize;
    app.explorer.area = content;
    let messages = app.lists_messages(txn, dir);
    let message = |app: &App| -> Option<String> {
        let tx = app.view_store().txn(txn);
        if messages {
            return Some(detail::no_messages(tx).into());
        }
        let has_body = match dir {
            BodyDir::Request => tx.req_body.id.is_some(),
            _ => tx.resp_body.id.is_some() || tx.delivered_body.is_some(),
        };
        if has_body {
            return app.body_decoding(txn, dir).then(|| "decoding…".to_string());
        }
        let request = dir == BodyDir::Request;
        let (what, meta) = if request { ("request", &tx.req_body) } else { ("response", &tx.resp_body) };
        Some(match &tx.failure {
            Some(f) if !request => {
                format!("no response · {}", detail::with_message(f.short_class(), f.message.as_deref()))
            }
            None if !request && tx.resp.is_none() && tx.state.is_open() => "waiting for the response…".into(),
            // (until 0.5.3 one that was not captured was "no response body")
            _ => detail::body_state_note(meta, dir, tx).unwrap_or_else(|| match meta.total {
                0 => format!("no {what} body"),
                n => format!("{what} body not captured ({})", fmt::bytes(n)),
            }),
        })
    };
    let note = message(app);
    // the tabs are mouse targets; what the body is goes to the right, as much of it as fits
    let title = |app: &mut App, buf: &mut Buffer, labels: Vec<Vec<Span<'static>>>, info: &[String]| {
        let at = crate::ui::border_labels(buf, r, r.y, false, labels);
        for (rect, tab) in at.iter().skip(usize::from(named)).zip(BodyTab::ALL) {
            app.hits.add(*rect, Target::ExplorerTab(tab));
        }
        let notes = (0..info.len()).map(|from| vec![Span::styled(info[from..].join(" · "), t.dim())]);
        crate::ui::border_note(buf, r, r.y, &at, notes);
    };
    let len = app.explorer_len(txn, dir);
    let (mut info, mut partial) = (Vec::new(), false);
    if messages && len > 0 {
        let ws = &app.view_store().txn(txn).ws;
        info.push(format!("{} sent, {} received", ws.sent, ws.received));
    } else if let Some(view) = app.body_view(txn, dir) {
        info = vec![view.decoded.kind.label().to_string(), fmt::bytes(view.decoded.bytes.len() as u64)];
        // the last line says what is not shown
        partial = view.partial;
        if let Some(img) = view.image().and_then(|i| i.image.clone()) {
            title(app, buf, labels, &info);
            app.images.render(&img, content, buf, app.overlay.is_dialog());
            return;
        }
    } else {
        title(app, buf, labels, &[]);
        let l = Line::styled(note.unwrap_or_default(), t.dim());
        draw_line(buf, content.x, content.y, content.width, &l, Style::default());
        return;
    }
    let last = len.saturating_sub(1);
    let (follows, was) = (app.explorer_follows(txn, dir), app.explorer.cursor);
    let cursor = if follows { last } else { was.min(last) };
    app.explorer.cursor = cursor;
    // the view within the lines as they are now, with the cursor's line on it
    let top = app.explorer_top();
    let top = app.with_explorer_lines(txn, dir, |l| {
        let top = if follows { l.newest(top, was) } else { l.clamp(top) };
        if cursor >= top.line && l.row_of(top, cursor) < l.view { top } else { l.show(top, cursor, 0) }
    });
    app.set_explorer_top(top);
    // a block cursor in the text, which the view goes with
    let marked = app.reading_marks(Focus::Preview, None);
    let (top, cursor) = (app.explorer_top(), app.explorer.cursor);
    let shown = app.with_explorer_lines(txn, dir, |l| l.shown(top));
    crate::ui::scroll_bar(buf, r, &t, focused, shown);
    let (width, height, wrapping) = (usize::from(content.width), usize::from(content.height), app.prefs.wrap);
    let hs = if marked.is_some() { app.explorer.hscroll } else { 0 };
    // the rows on screen: each line's rows from the top on, and whether the cursor marks them
    let mut rows: Vec<(wrap::Top, Row, bool)> = Vec::new();
    let (mut i, mut skip) = (top.line, top.part);
    while rows.len() < height && i < len {
        let left = height - rows.len();
        let Rows { rows: parts, own } = if messages {
            let Some(m) = Message::new(app, txn, i) else { break };
            m.rows(&t, width, wrapping, hs, skip, left)
        } else {
            let Some(view) = app.body_view(txn, dir) else { return };
            let parts = match wrapping {
                true => view.wrapped(i, true, &t, width, skip, left),
                false => vec![view.window(i, true, &t, hs, width)],
            };
            Rows { own: parts.len(), rows: parts.into_iter().map(Row::from).collect() }
        };
        let at = |k: usize| wrap::Top { line: i, part: skip + k };
        rows.extend(parts.into_iter().enumerate().map(|(k, row)| (at(k), row, k < own)));
        (i, skip) = (i + 1, 0);
    }
    for (y, (at, Row { drawn, part, line, .. }, own)) in (content.y..).zip(&rows) {
        let selected = focused && at.line == cursor && *own && marked.is_none();
        let base = if selected { t.selected() } else { Style::default() };
        if selected {
            crate::ui::row_ground(buf, content, y, t.selected());
        }
        draw_line(buf, content.x, y, content.width, drawn, base);
        if let Some((marks, _)) = &marked {
            let row = caret::Drawn { row: *at, line: *line, part: *part, drawn };
            marks.paint(buf, (content.x, y), content.width, &row, &t);
        }
        app.hits.add(crate::ui::whole_row(content, y), Target::ExplorerLine(at.line));
    }
    info.extend(marked.and_then(|(_, selected)| selected));
    if len > content.height as usize {
        info.push(format!("{}/{len}", cursor + 1));
    }
    title(app, buf, labels, &info);
    // a body shown in part: how to have all of it (its keys are in the footer)
    let save = app.keymap.key_label(Action::Save);
    if partial && !save.is_empty() {
        let hint = vec![Span::styled(format!("{save} saves all of it"), t.dim())];
        crate::ui::border_note(buf, r, r.y + r.height.saturating_sub(1), &[], [hint]);
    }
}
