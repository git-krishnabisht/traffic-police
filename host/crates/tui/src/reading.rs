//! The block cursor ([`Caret`]) in the boxes of an open request: its tabs, and the body box above
//! them (ARCHITECTURE.md §5.10). There `h` and `l` go to the next tab, so it is not there from the
//! start: `v` puts it into the row that the box's cursor is on, `V` and `Ctrl+V` select from there at
//! once, and so does the mouse, drawn over the text. Esc ends it, as does whatever else the box comes
//! to show. While it is there a WebSocket's new messages do not move the view.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use traffic_police_core::model::{BodyDir, TxnIdx};

use crate::actions::Action;
use crate::app::{App, Focus, Tab};
use crate::caret::{Caret, Did, Marks, Page, Place, Select, View, Whole};
use crate::detail::{self, Doc};
use crate::messages::{self, Message};
use crate::wrap::{Part, Text};

/// The cursor, and what it is in.
#[derive(Debug, Clone)]
pub struct Reading {
    pub caret: Caret,
    of: Shown,
}

/// What a box shows. Once that is something else, the cursor in it is gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Shown {
    /// The tabs' box or the body box.
    focus: Focus,
    txn: TxnIdx,
    tab: Option<Tab>,
    dir: Option<BodyDir>,
    /// The body parsed, messages in pretty format, the response a rule changed as it was.
    forms: (bool, bool, bool),
}

/// The rows of a box as the cursor goes through them.
struct InBox<'a> {
    app: &'a mut App,
    txn: TxnIdx,
    of: Of<'a>,
    width: usize,
}

enum Of<'a> {
    Tab(&'a Doc),
    Body(BodyDir),
    Messages,
}

impl Page for InBox<'_> {
    fn rows(&mut self) -> usize {
        match self.of {
            Of::Tab(doc) => doc.len(),
            Of::Body(dir) => self.app.explorer_len(self.txn, dir),
            Of::Messages => self.app.view_store().txn(self.txn).ws.len(),
        }
    }

    fn lines(&mut self, row: usize) -> Vec<String> {
        match self.of {
            Of::Tab(doc) => detail::row_lines(self.app, doc, row, self.txn),
            Of::Body(dir) => {
                let view = self.app.body_view(self.txn, dir);
                view.map(|v| v.text(row, true, None).text.into_owned()).into_iter().collect()
            }
            Of::Messages => Message::new(self.app, self.txn, row).map_or(Vec::new(), |m| m.texts()),
        }
    }

    fn parts(&mut self, row: usize) -> Vec<(usize, Part)> {
        let (width, wrapping, hs) = (self.width, self.app.prefs.wrap, self.app.explorer.hscroll);
        match self.of {
            Of::Tab(doc) => detail::row_breaks(self.app, doc, row, self.txn, width),
            Of::Body(dir) => match self.app.body_view(self.txn, dir) {
                Some(v) if wrapping => v.breaks(row, true, width).iter().map(|p| (0, *p)).collect(),
                Some(v) => vec![(0, Text::window(&v.text(row, true, None), hs, width))],
                None => vec![(0, Part::default())],
            },
            Of::Messages => Message::new(self.app, self.txn, row).map_or(Vec::new(), |m| m.parts(width, wrapping, hs)),
        }
    }

    fn height(&mut self, row: usize) -> usize {
        match self.of {
            Of::Tab(doc) => detail::row_height(self.app, doc, row, self.txn, self.width),
            _ => self.parts(row).len(),
        }
    }

    fn whole(&mut self, row: usize) -> Option<Vec<Whole>> {
        match self.of {
            Of::Tab(doc) => detail::row_whole(self.app, doc, row, self.txn),
            Of::Body(dir) => detail::unfolded(self.app.body_view(self.txn, dir)?.unfolded(row, true)?),
            Of::Messages => Some(Message::new(self.app, self.txn, row)?.whole(self.app.view_store(), self.txn, row)),
        }
    }

    fn start(&mut self, row: usize) -> Place {
        let start = match self.of {
            Of::Tab(doc) => detail::row_start(self.app, doc, row, self.txn),
            Of::Body(_) => None,
            Of::Messages => Message::new(self.app, self.txn, row).map(|m| m.start()),
        };
        match start {
            Some((line, at)) => Place { row, line, at },
            None => Place { row, line: 0, at: self.lines(row).first().map_or(0, |l| crate::caret::first_text(l)) },
        }
    }
}

impl App {
    /// What the box shows that has the focus, when it is one of an open request.
    fn shown_in(&self, focus: Focus) -> Option<Shown> {
        let txn = self.selected.filter(|_| self.detail_shown())?;
        let forms = (self.detail.parsed, self.detail.pretty, self.detail.original);
        let (tab, dir) = match focus {
            Focus::Detail => (Some(self.detail.tab), None),
            Focus::Preview => (None, Some(self.explorer_body()?.1)),
            _ => return None,
        };
        Some(Shown { focus, txn, tab, dir, forms })
    }

    /// The cursor in the box that has the focus, if there is one.
    pub(crate) fn reading(&self) -> Option<&Caret> {
        self.reading.as_ref().filter(|r| Some(r.of) == self.shown_in(self.focus)).map(|r| &r.caret)
    }

    /// Runs `f` with the cursor, over the box it is in; none once that shows something else. `doc`: the
    /// tab's rows, when they are made already.
    fn read_box<R>(
        &mut self,
        doc: Option<&Doc>,
        f: impl FnOnce(&mut Caret, &mut dyn Page, &mut View) -> R,
    ) -> Option<R> {
        let mut reading = self.reading.take()?;
        let (focus, txn) = (reading.of.focus, reading.of.txn);
        if self.focus != focus || self.shown_in(focus) != Some(reading.of) {
            return None;
        }
        let tabs = focus == Focus::Detail;
        let area = if tabs { self.detail_area } else { self.explorer.area };
        let (width, height) = (usize::from(area.width.max(1)), usize::from(area.height.max(1)));
        let made = if tabs && doc.is_none() { detail::build_doc(self) } else { Doc::default() };
        let of = match (tabs, reading.of.dir) {
            (true, _) => Of::Tab(doc.unwrap_or(&made)),
            (false, Some(dir)) if !self.lists_messages(txn, dir) => Of::Body(dir),
            _ => Of::Messages,
        };
        let top = if tabs { self.detail_top() } else { self.explorer_top() };
        let mut view = View { top, height, half: self.half_page(height) };
        let mut page = InBox { app: self, txn, of, width };
        if page.rows() == 0 {
            return None;
        }
        let out = f(&mut reading.caret, &mut page, &mut view);
        let hs = if tabs { usize::from(page.app.detail.hscroll) } else { page.app.explorer.hscroll };
        let hs = if page.app.prefs.wrap { hs } else { reading.caret.sideways(&mut page, hs, width) };
        // the box's own cursor is where this one is, and stays there
        let row = reading.caret.at.row;
        if tabs {
            self.set_detail_top(view.top);
            (self.detail.cursor, self.detail.held) = (row, true);
            self.detail.hscroll = hs.min(usize::from(u16::MAX)) as u16;
        } else {
            self.set_explorer_top(view.top);
            (self.explorer.cursor, self.explorer.held, self.explorer.hscroll) = (row, true, hs);
        }
        self.reading = Some(reading);
        Some(out)
    }

    /// Puts the cursor into the row that the box's own is on, and selects from there when asked to.
    pub(crate) fn start_reading(&mut self, select: Option<Select>) {
        let Some(of) = self.shown_in(self.focus) else { return };
        let row = if of.focus == Focus::Detail { self.detail.cursor } else { self.explorer.cursor };
        // the open request stays, also where it went on to each new one
        self.hold_open();
        self.reading = Some(Reading { caret: Caret::default(), of });
        let on = self.read_box(None, |caret, page, view| {
            let last = page.rows() - 1;
            *caret = Caret::begin(row.min(last), page, view);
            if let Some(select) = select {
                caret.select(select);
            }
        });
        if on.is_none() {
            self.flash("nothing to select here");
        }
    }

    /// The box's own cursor goes on from where this one was.
    fn end_reading(&mut self) {
        let Some(reading) = self.reading.take() else { return };
        let row = reading.caret.at.row;
        match reading.of.focus {
            Focus::Detail => {
                let len = detail::build_doc(self).len();
                self.detail.held = row + 1 < len;
            }
            _ => {
                let len = reading.of.dir.map_or(0, |dir| self.explorer_len(reading.of.txn, dir));
                (self.explorer.held, self.explorer.hscroll) = (row + 1 < len, 0);
            }
        }
    }

    /// A key while the focus is on a box of an open request: the cursor's, or one that begins it. False
    /// for any other.
    pub(crate) fn reading_key(&mut self, k: &KeyEvent) -> bool {
        let action = self.keymap.action(k);
        let Some(did) = self.read_box(None, |caret, page, view| caret.key(k, action, page, view)) else {
            // (`v` is the keymap's: it selects a range in the graph)
            let select = match k.code {
                KeyCode::Char('V') => Select::Lines,
                KeyCode::Char('v') if k.modifiers.contains(KeyModifiers::CONTROL) => Select::Block,
                _ => return false,
            };
            let here = action.is_none() && self.keymap.begins(k).is_none() && self.shown_in(self.focus).is_some();
            if here {
                self.start_reading(Some(select));
            }
            return here;
        };
        match did {
            Did::Moved => {}
            Did::Copied(text) => self.copy_text(text),
            Did::CopyAll => {
                if let Some(text) = self.read_all() {
                    self.copy_text(text);
                }
            }
            Did::Leave => self.end_reading(),
            Did::Enter => self.run(Action::Activate),
            Did::Other => match action {
                // the same row in its other form
                Some(Action::Parsed) => {
                    self.run(Action::Parsed);
                    self.start_reading(None);
                }
                None if k.code == KeyCode::Char('q') && self.keymap.begins(k).is_none() => self.end_reading(),
                _ => return false,
            },
        }
        true
    }

    /// `Y`: all of the message the cursor is in, of the body, or of the rows above or below that.
    fn read_all(&mut self) -> Option<String> {
        let messages = match self.focus {
            Focus::Preview => self.explorer_lists_messages(),
            _ => self.detail_lists_messages(),
        };
        let tabs = self.focus == Focus::Detail;
        let doc = if tabs { detail::build_doc(self) } else { Doc::default() };
        let body = doc.head.len()..doc.head.len() + doc.body_len;
        let (row, txn) = (self.reading()?.at.row, self.selected?);
        if messages && (!tabs || body.contains(&row)) {
            return messages::said(self.view_store(), txn, row - body.start, self.detail.pretty);
        }
        self.read_box(tabs.then_some(&doc), |_, page, _| {
            let rows = match () {
                _ if !tabs => 0..page.rows(),
                _ if row < body.start => 0..body.start,
                _ if row < body.end => body.clone(),
                _ => body.end..page.rows(),
            };
            Caret::text_of(rows, page)
        })
    }

    /// The mouse in a box's text: pressed on it (`drawn` over it since), or twice at the same place
    /// (`double`), which selects the word. False when there is no cursor in it.
    pub(crate) fn reading_mouse(&mut self, x: u16, y: u16, double: bool, drawn: bool) -> bool {
        let area = if self.focus == Focus::Detail { self.detail_area } else { self.explorer.area };
        self.read_box(None, |caret, page, view| {
            caret.point(area, (x, y), drawn, page, view);
            if double && !drawn {
                caret.select_word(page);
            }
        })
        .is_some()
    }

    /// The mouse is drawn over the text from where it was pressed: that is selected.
    pub(crate) fn read_from(&mut self, from: (u16, u16), to: (u16, u16)) {
        if self.reading().is_none() {
            let Some(of) = self.shown_in(self.focus) else { return };
            self.hold_open();
            self.reading = Some(Reading { caret: Caret::default(), of });
            self.reading_mouse(from.0, from.1, false, false);
        }
        self.reading_mouse(to.0, to.1, false, true);
    }

    /// The wheel over the box the cursor is in; false when it is in none.
    pub(crate) fn reading_wheel(&mut self, focus: Focus, by: isize) -> bool {
        self.focus == focus && self.read_box(None, |caret, page, view| caret.wheel(by, page, view)).is_some()
    }

    /// The cursor goes to a column of its row, as a search counts them: over all the lines of a message,
    /// with one between them.
    pub(crate) fn reading_to(&mut self, row: usize, col: usize) {
        self.read_box(None, |caret, page, view| caret.go_to(row, col, page, view));
    }

    /// What to mark in a box as it is drawn, and how much is selected.
    pub(crate) fn reading_marks(&mut self, focus: Focus, doc: Option<&Doc>) -> Option<(Marks, Option<String>)> {
        if self.reading.as_ref()?.of.focus != focus {
            return None;
        }
        self.read_box(doc, |caret, page, view| (caret.marks(page, view), caret.note(page)))
    }
}
