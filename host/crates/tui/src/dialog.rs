//! The boxes over the screen (ARCHITECTURE.md §5.8): menus, questions, the columns, the help.
//! These, the command palette, the diff and a decoded value look and work alike: what is behind
//! fades, the box has the focused border with its title on it and a note below, and its keys are
//! in the footer. A click on a line chooses it, one outside the box closes it, the wheel moves.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use traffic_police_core::rows::Column;

use crate::actions::{ACTIONS, Action, Group};
use crate::app::{App, Overlay, Target};
use crate::cells::{cols, draw_line, pad, truncate};
use crate::scroll::Scroll;
use crate::theme::{Depth, Theme};
use crate::ui::{border_labels, border_note, panel, row_ground, scroll_bar, text, tick};
use crate::wrap::wrap_line;

/// Opens a box at `r`: fades what is behind it, but for the footer, which has the box's keys.
/// Returns where its text goes.
pub(crate) fn open(app: &mut App, buf: &mut Buffer, r: Rect, title: &str) -> Rect {
    let t = &app.theme;
    fade(buf, Rect { height: app.area.height.saturating_sub(1), ..app.area }, t);
    for y in r.top()..r.bottom() {
        for x in r.left()..r.right() {
            if let Some(c) = buf.cell_mut((x, y)) {
                c.reset();
            }
        }
    }
    let inner = panel(buf, r, true, t);
    let title = truncate(title, usize::from(r.width.saturating_sub(6)));
    border_labels(buf, r, r.y, false, vec![vec![Span::styled(title, t.heading(true))]]);
    // what is behind does not take the mouse
    app.hits.clear();
    app.hits.add(r, Target::Dialog);
    inner
}

/// The screen behind a box: its colors half way to the ground where the terminal has the colors
/// for it, else dimmed.
fn fade(buf: &mut Buffer, r: Rect, t: &Theme) {
    for y in r.top()..r.bottom() {
        for x in r.left()..r.right() {
            let Some(c) = buf.cell_mut((x, y)) else { continue };
            if t.depth == Depth::TrueColor {
                (c.fg, c.bg) = (t.behind(c.fg), t.behind(c.bg));
            } else {
                c.modifier.insert(Modifier::DIM);
            }
        }
    }
}

/// `w`×`h` in the middle of the screen, or what of it fits.
pub(crate) fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width.saturating_sub(4));
    let h = h.min(area.height.saturating_sub(2));
    Rect { x: area.x + (area.width - w) / 2, y: area.y + (area.height - h) / 2, width: w, height: h }
}

/// A note at the right end of the box's bottom border: how much there is, or what shows of it.
pub(crate) fn note(buf: &mut Buffer, r: Rect, t: &Theme, text: String) {
    border_note(buf, r, r.bottom().saturating_sub(1), &[], [vec![Span::styled(text, t.dim())]]);
}

/// A line to choose: a click on it does what Enter does. Returns its ground.
pub(crate) fn choice(app: &mut App, buf: &mut Buffer, inner: Rect, y: u16, i: usize, current: bool) -> Style {
    app.hits.add(Rect { x: inner.x - 1, y, width: inner.width + 2, height: 1 }, Target::Choice(i));
    if !current {
        return Style::default();
    }
    let ground = app.theme.selected();
    row_ground(buf, inner, y, ground);
    ground
}

/// A menu (copy, export, a value's): each entry with its key.
pub(crate) fn draw_menu(app: &mut App, area: Rect, buf: &mut Buffer) {
    let Some(mut menu) = app.menu.take() else { return };
    let t = app.theme.clone();
    const KEY_W: usize = 3;
    let widest = menu.items.iter().map(|i| cols(&i.label)).max().unwrap_or(0);
    let w = (widest + KEY_W + 4).clamp(44, usize::from(area.width.saturating_sub(8)).max(44));
    // each label after its key, wrapped under itself (`[ui] wrap`; else cut)
    let label_w = w - KEY_W - 4;
    let labels: Vec<Vec<Line>> = (menu.items.iter())
        .map(|item| match app.prefs.wrap {
            true => wrap_line(&Line::styled(item.label.clone(), t.text()), label_w, 0),
            false => vec![Line::styled(truncate(&item.label, label_w), t.text())],
        })
        .collect();
    let rows: usize = labels.iter().map(Vec::len).sum();
    let r = centered(area, w as u16, (rows + 2).min(usize::from(area.height)) as u16);
    let inner = open(app, buf, r, &menu.title);
    // all of the current entry's rows show, or as many as there is room for
    let view = usize::from(inner.height);
    let first: usize = labels.iter().take(menu.cursor).map(Vec::len).sum();
    let last = first + labels.get(menu.cursor).map_or(1, Vec::len).max(1) - 1;
    menu.list.fit(last, rows, view);
    let top = menu.list.fit(first, rows, view);
    let mut lines = (menu.items.iter().zip(&labels).enumerate())
        .flat_map(|(i, (item, rows))| {
            rows.iter().enumerate().map(move |(k, line)| (i, (k == 0).then_some(item.key), line))
        })
        .skip(top);
    for y in inner.top()..inner.bottom() {
        let Some((i, key, line)) = lines.next() else { break };
        let ground = choice(app, buf, inner, y, i, i == menu.cursor);
        let key = pad(&key.map(String::from).unwrap_or_default(), KEY_W);
        let mut spans = vec![Span::styled(key, t.heading(true).patch(ground))];
        spans.extend(line.spans.iter().map(|s| Span::styled(s.content.clone(), s.style.patch(ground))));
        text(buf, inner.x, y, inner.width, spans);
    }
    scroll_bar(buf, r, &t, true, menu.list.shown());
    app.menu = Some(menu);
}

/// The columns the list can have, ticked when it has them.
pub(crate) fn draw_columns(app: &mut App, area: Rect, buf: &mut Buffer, cursor: usize) {
    let t = app.theme.clone();
    let r = centered(area, 44, Column::OPTIONAL.len() as u16 + 2);
    let inner = open(app, buf, r, "Columns");
    for ((y, i), c) in (inner.top()..inner.bottom()).zip(0..).zip(Column::OPTIONAL) {
        let ground = choice(app, buf, inner, y, i, i == cursor);
        let on = app.columns.contains(&c);
        let style = if on || i == cursor { t.text() } else { t.dim() };
        let spans = vec![
            Span::styled(format!("{} ", tick(on)), if on { t.accent() } else { t.dim() }.patch(ground)),
            Span::styled(c.title(), style.patch(ground)),
        ];
        text(buf, inner.x, y, inner.width, spans);
    }
}

/// A list's cursor after a turn of the wheel: a line on or back, among `len`.
pub(crate) fn step(cursor: usize, by: isize, len: usize) -> usize {
    cursor.saturating_add_signed(by.signum()).min(len.saturating_sub(1))
}

/// What a question asks: the box's title, the question, and what yes and no do.
fn question(app: &App) -> Option<[String; 4]> {
    let asks = match app.overlay {
        Overlay::ConfirmClear => ["Clear the session", "Discard every captured request?", "discard them", "keep them"],
        Overlay::ConfirmClearLogs => {
            ["Clear the log", "Discard the log's lines? The requests stay.", "discard them", "keep them"]
        }
        Overlay::ConfirmDiscard => ["Rule form", "Leave without saving the changes?", "leave", "stay in the form"],
        Overlay::ConfirmDetach => return app.detach_question(),
        _ => return None,
    };
    Some(asks.map(String::from))
}

/// A question: `y` is yes, any other key no.
pub(crate) fn draw_question(app: &mut App, area: Rect, buf: &mut Buffer) {
    let Some([title, asks, yes, no]) = question(app) else { return };
    let t = app.theme.clone();
    let r = centered(area, 56, 6);
    let inner = open(app, buf, r, &title);
    text(buf, inner.x, inner.y, inner.width, vec![Span::styled(asks, t.text())]);
    for (i, (key, what)) in [("y", yes), ("n", no)].into_iter().enumerate() {
        let y = inner.y + 2 + i as u16;
        let ground = choice(app, buf, inner, y, i, false);
        let spans = vec![
            Span::styled(format!("{key}  "), t.heading(true).patch(ground)),
            Span::styled(what, t.text().patch(ground)),
        ];
        text(buf, inner.x, y, inner.width, spans);
    }
}

/// The columns of a group's name in the help.
const GROUP_W: usize = 9;

/// Every key and what it does, a paragraph for each group: "keys what · keys what", wrapped to
/// `width`.
fn help_lines(app: &App, width: usize) -> Vec<Line<'static>> {
    let t = &app.theme;
    let mut groups: Vec<(&str, Vec<(String, &str)>)> = Group::ALL
        .iter()
        .map(|g| {
            let items = (ACTIONS.iter().filter(|i| i.group == *g))
                .filter_map(|i| {
                    // quit's include the palette's `:q` (and `:wq`, `:x`, …) when it quits
                    let keys = app.keymap.labels(i.action);
                    (!keys.is_empty()).then(|| (keys.join("/"), i.hint))
                })
                .collect();
            (g.title(), items)
        })
        .collect();
    groups.push((
        "Text",
        vec![
            (
                app.keymap.key_label(Action::SelectRange),
                "a cursor in the open request's text (an opened message has one)",
            ),
            ("v V Ctrl+V".into(), "select characters, lines, a block"),
            ("w b e 0 ^ $ f t % iw i\" i{".into(), "as in Neovim"),
            ("o".into(), "the other end"),
            (app.keymap.key_label(Action::Copy), "copies it, or what the next keys go over"),
            ("Y".into(), "all of it"),
        ],
    ));
    groups.push((
        "Mouse",
        vec![
            ("click".into(), "a row, a tab, a column's title"),
            ("double-click".into(), "opens"),
            ("wheel".into(), "scrolls (zooms on the graph; Shift+wheel moves in time)"),
            ("drag".into(), "the graph or a text to select, the border between boxes to resize"),
        ],
    ));
    let mut lines: Vec<Line> = Vec::new();
    for (title, items) in groups {
        let mut row: Vec<Span> = vec![Span::styled(pad(title, GROUP_W), t.accent())];
        let mut used = 0usize;
        for (i, (keys, what)) in items.into_iter().enumerate() {
            let item_w = cols(&keys) + 1 + cols(what);
            let mut sep = if i == 0 { "" } else { " · " };
            if used > 0 && used + cols(sep) + item_w > width.saturating_sub(GROUP_W) {
                lines.push(Line::from(std::mem::take(&mut row)));
                row.push(Span::raw(" ".repeat(GROUP_W)));
                (used, sep) = (0, "");
            }
            row.push(Span::styled(sep, t.faint()));
            row.push(Span::styled(keys, t.title()));
            row.push(Span::styled(format!(" {what}"), t.dim()));
            used += cols(sep) + item_w;
        }
        lines.push(Line::from(row));
    }
    lines
}

/// The help. It scrolls where the screen is too low for all of it.
pub(crate) fn draw_help(app: &mut App, area: Rect, buf: &mut Buffer) {
    let t = app.theme.clone();
    let w = area.width.saturating_sub(8).min(118);
    let lines = help_lines(app, usize::from(w).saturating_sub(4));
    let r = centered(area, w, (lines.len() + 2).min(usize::from(area.height)) as u16);
    let inner = open(app, buf, r, "Keys");
    // it has no cursor: the view moves alone
    let top = app.help.fit(0, lines.len(), usize::from(inner.height));
    for (y, line) in (inner.top()..inner.bottom()).zip(&lines[top..]) {
        draw_line(buf, inner.x, y, inner.width, line, Style::default());
    }
    scroll_bar(buf, r, &t, true, app.help.shown());
}

impl App {
    /// The answer to the question on the screen.
    pub(crate) fn answer(&mut self, yes: bool) {
        let asked = std::mem::replace(&mut self.overlay, Overlay::None);
        match asked {
            Overlay::ConfirmClear if yes => self.clear_session(),
            Overlay::ConfirmClearLogs if yes => self.clear_logs(),
            Overlay::ConfirmDiscard if yes => self.form_discard(),
            Overlay::ConfirmDetach => self.detach_answered(yes),
            _ => {}
        }
    }

    /// A key while the help shows: the keys that move scroll it when some of it is out of
    /// sight, any other closes it.
    pub(crate) fn help_key(&mut self, action: Option<Action>) {
        let (page, half) = (self.help.page() as isize, self.half_page(self.help.view) as isize);
        let by = match action {
            Some(Action::Down) => 1,
            Some(Action::Up) => -1,
            Some(Action::PageDown) => page,
            Some(Action::PageUp) => -page,
            Some(Action::HalfPageDown) => half,
            Some(Action::HalfPageUp) => -half,
            Some(Action::Top) => isize::MIN,
            Some(Action::Bottom) => isize::MAX,
            _ => 0,
        };
        if by == 0 || !self.help.scrolls() {
            return self.close_dialog();
        }
        self.help.wheel(by);
    }

    /// Adds the `i`th optional column to the list, or takes it away.
    pub(crate) fn toggle_column(&mut self, i: usize) {
        let Some(&column) = Column::OPTIONAL.get(i) else { return };
        if let Some(at) = self.columns.iter().position(|&c| c == column) {
            self.columns.remove(at);
        } else {
            let at = self.columns.iter().position(|&c| c == Column::Timeline).unwrap_or(self.columns.len());
            self.columns.insert(at, column);
        }
    }

    /// Closes the box over the screen, as Esc does.
    pub(crate) fn close_dialog(&mut self) {
        match self.overlay {
            Overlay::Menu => self.menu = None,
            Overlay::Palette => self.palette = None,
            Overlay::Diff => self.diff = None,
            Overlay::Help => self.help = Scroll::default(),
            Overlay::Apps => self.apps = None,
            // back to the list it was asked from
            Overlay::ConfirmDetach => return self.detach_answered(false),
            _ => {}
        }
        self.overlay = Overlay::None;
    }

    /// A click on the `i`th line of the box over the screen.
    pub(crate) fn dialog_click(&mut self, target: Option<Target>) {
        let i = match target {
            Some(Target::Choice(i)) => i,
            // in the box, but not on a line to choose
            Some(Target::Dialog) if self.overlay != Overlay::Help => return,
            _ => return self.close_dialog(),
        };
        match self.overlay {
            Overlay::ConfirmClear | Overlay::ConfirmClearLogs | Overlay::ConfirmDiscard | Overlay::ConfirmDetach => {
                self.answer(i == 0)
            }
            Overlay::Apps => self.choose_app(i),
            Overlay::Columns { .. } => {
                self.overlay = Overlay::Columns { cursor: i };
                self.toggle_column(i);
            }
            Overlay::Menu => {
                if let Some(item) = self.menu.as_ref().and_then(|m| m.items.get(i)) {
                    let action = item.action.clone();
                    self.run_menu(action);
                }
            }
            Overlay::Palette => {
                if let Some(p) = &mut self.palette {
                    p.cursor = i;
                }
                self.run_palette();
            }
            _ => {}
        }
    }

    /// The wheel over the screen while a box is open: a text scrolls, a list's cursor moves.
    pub(crate) fn dialog_wheel(&mut self, by: isize) {
        match self.overlay {
            Overlay::Diff => self.diff_wheel(by),
            Overlay::Decoded => self.decoded_wheel(by),
            Overlay::Help => {
                self.help.wheel(by);
            }
            Overlay::Columns { cursor } => {
                self.overlay = Overlay::Columns { cursor: step(cursor, by, Column::OPTIONAL.len()) };
            }
            Overlay::Menu => {
                if let Some(m) = &mut self.menu {
                    m.cursor = step(m.cursor, by, m.items.len());
                }
            }
            Overlay::Palette => {
                if let Some(p) = &mut self.palette {
                    p.cursor = step(p.cursor, by, p.shown.len());
                }
            }
            Overlay::Apps => self.apps_wheel(by),
            _ => {}
        }
    }
}
