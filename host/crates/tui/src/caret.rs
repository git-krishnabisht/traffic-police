//! A block cursor in the text of a box, with Neovim's keys: it moves by characters, words, lines
//! and pages, `v`, `V` and `Ctrl+V` select from where it is, and `y` copies (ARCHITECTURE.md
//! §5.10). An opened message, a decoded value and a line of the log have it from the start; in the
//! tabs of an open request and in the body box `v` or `V` puts it on the cursor's row.
//!
//! The text is only read, so the keys that would change it do nothing. Where an action of the
//! keymap moves (`j`, or what `[keymap]` has in its place), that key moves here too.

use std::ops::Range;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::Line;
use unicode_segmentation::UnicodeSegmentation;

use crate::actions::Action;
use crate::cells::{clusters, cols};
use crate::theme::Theme;
use crate::wrap::{Lines, Part, Top};

/// A place in the text of a box: one of its rows (a message counts as one, however many lines it
/// shows), one of that row's lines, and the byte where a character of it begins.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Place {
    pub row: usize,
    pub line: usize,
    pub at: usize,
}

/// What a selection takes: the characters from its one end to the other, whole lines, or the
/// columns between the two.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Select {
    Chars,
    Lines,
    Block,
}

/// The text of a box as the cursor goes through it.
pub(crate) trait Page {
    fn rows(&mut self) -> usize;
    /// A row's lines; none when it is not text (a picture).
    fn lines(&mut self, row: usize) -> Vec<String>;
    /// How the box shows a row: which of its lines, and which part of it, is on each screen row.
    fn parts(&mut self, row: usize) -> Vec<(usize, Part)>;
    /// How many screen rows a row takes.
    fn height(&mut self, row: usize) -> usize {
        self.parts(row).len()
    }
    /// A row's lines as they are copied, where the box shows them in another way.
    fn whole(&mut self, _row: usize) -> Option<Vec<Whole>> {
        None
    }
    /// Where the cursor begins in a row.
    fn start(&mut self, row: usize) -> Place {
        let lines = self.lines(row);
        let text = lines.first().map_or("", |l| l);
        Place { row, line: 0, at: first_text(text) }
    }
}

/// A line as it is copied: a list indents the lines of its messages, and cuts them where they are
/// long.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Whole {
    /// So many bytes of the line on screen come before its text.
    pub lead: usize,
    pub text: String,
    /// The byte of the line on screen where it is cut, if it is.
    pub cut: Option<usize>,
    /// It stands for all the lines that are not shown: they are copied with any part of it.
    pub rest: bool,
}

/// Where a box is in its text, and how many screen rows it has.
#[derive(Debug, Clone, Copy)]
pub(crate) struct View {
    pub top: Top,
    pub height: usize,
    /// What `Ctrl+D` moves by.
    pub half: usize,
}

/// What a key came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Did {
    /// The cursor or the selection changed, or a command waits for its next key.
    Moved,
    Copied(String),
    /// `Y`: all there is, which the box knows better.
    CopyAll,
    /// Esc, with nothing left to end.
    Leave,
    /// `Enter` without a selection.
    Enter,
    /// It is none of the cursor's keys.
    Other,
}

/// `f`, `F`, `t` or `T` and what it looks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Find {
    what: char,
    back: bool,
    /// `t`, `T`: up to it.
    before: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Motion {
    Left,
    Right,
    Up,
    Down,
    Word {
        big: bool,
    },
    WordBack {
        big: bool,
    },
    WordEnd {
        big: bool,
    },
    LineStart,
    FirstText,
    LineEnd,
    Top,
    Bottom,
    Partner,
    /// `H`, `M`, `L`: the first, the middle and the last row of the box.
    OnScreen(char),
    Find(Find, bool),
}

/// What `y` takes when a motion follows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Takes {
    /// Up to where it goes, without the character there.
    UpTo,
    With,
    Lines,
}

/// A command that is not complete yet.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Typed {
    count: Option<usize>,
    /// `y` without a selection: it copies what the next keys go over.
    copies: bool,
    /// `f`, `i` and the like, which wait for one more character.
    first: Option<char>,
}

/// More than this in front of a motion is no more than all of it.
const MOST: usize = 1_000_000;

/// The cursor.
#[derive(Debug, Clone, Default)]
pub struct Caret {
    pub at: Place,
    /// The column that up and down go for, also past shorter lines (`usize::MAX` after `$`).
    want: Option<usize>,
    /// Where the selection began, and what it takes.
    pub selection: Option<(Place, Select)>,
    typed: Typed,
    found: Option<Find>,
}

/// The lines of a page, those of the last row kept.
struct Text<'a> {
    page: &'a mut dyn Page,
    rows: usize,
    row: usize,
    lines: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Blank,
    Word,
    Other,
}

/// What a character is to `w`, and to `W` (`big`), whose words end only at blanks.
fn kind(c: &str, big: bool) -> Kind {
    match c.chars().next() {
        None => Kind::Blank,
        Some(c) if c.is_whitespace() => Kind::Blank,
        Some(c) if big || c.is_alphanumeric() || c == '_' => Kind::Word,
        Some(_) => Kind::Other,
    }
}

/// The character at a byte of a line (nothing at its end).
fn char_at(text: &str, at: usize) -> &str {
    text.get(at..).and_then(|t| clusters(t).next()).map_or("", |(_, c, _)| c)
}

/// Where the character before a byte begins.
fn before(text: &str, at: usize) -> Option<usize> {
    text[..at].graphemes(true).next_back().map(|c| at - c.len())
}

fn last(text: &str) -> usize {
    before(text, text.len()).unwrap_or(0)
}

/// Where the characters of one kind from `at` on end.
fn run_end(text: &str, at: usize, big: bool, of: Kind) -> usize {
    clusters(&text[at..]).find(|(_, c, _)| kind(c, big) != of).map_or(text.len(), |(b, ..)| at + b)
}

/// The first character of a line that is no blank (its last one, when all are).
pub(crate) fn first_text(text: &str) -> usize {
    run_end(text, 0, false, Kind::Blank).min(last(text))
}

/// Where the characters of one kind before `at` begin.
fn run_start(text: &str, mut at: usize, big: bool, of: Kind) -> usize {
    while let Some(b) = before(text, at).filter(|&b| kind(&text[b..at], big) == of) {
        at = b;
    }
    at
}

/// The character at a column of a line, or its last one.
fn at_col(text: &str, col: usize) -> usize {
    if text.is_ascii() {
        return col.min(text.len().saturating_sub(1));
    }
    let mut from = 0;
    for (b, _, w) in clusters(text) {
        from += w;
        if col < from {
            return b;
        }
    }
    last(text)
}

/// The strings of a line, without their quotes; none where the quotes do not come in pairs.
fn strings(text: &str) -> Vec<Range<usize>> {
    let quotes = quotes(text, '"');
    let paired = quotes.len().is_multiple_of(2);
    quotes.as_chunks::<2>().0.iter().filter(|_| paired).map(|q| q[0] + 1..q[1]).collect()
}

/// A bracket of a line, and where it is.
type Bracket = (usize, u8);

fn all_brackets(text: &str) -> impl Iterator<Item = Bracket> {
    let is = |b: &u8| matches!(b, b'(' | b')' | b'[' | b']' | b'{' | b'}' | b'<' | b'>');
    text.bytes().enumerate().filter(move |(_, b)| is(b))
}

/// The brackets of a line that are not in a string: `"a [b"` has none.
fn brackets(text: &str) -> Vec<Bracket> {
    let strings = strings(text);
    let mut strings = strings.iter().peekable();
    let outside = |(i, _): &Bracket| {
        while strings.peek().is_some_and(|s| s.end <= *i) {
            strings.next();
        }
        !strings.peek().is_some_and(|s| s.contains(i))
    };
    all_brackets(text).filter(outside).collect()
}

/// The brackets in the string that a place of a line is in: they belong to each other.
fn in_string(text: &str, at: usize) -> Vec<Bracket> {
    let string = strings(text).into_iter().find(|s| s.contains(&at));
    string.map_or(Vec::new(), |s| all_brackets(text).filter(|(i, _)| s.contains(i)).collect())
}

/// Goes through brackets to the one that belongs to the first of them.
fn partner_in(brackets: impl Iterator<Item = Bracket>, bracket: u8, open: &mut usize) -> Option<usize> {
    let (other, _) = partner_of(bracket);
    for (at, b) in brackets {
        match b {
            b if b == bracket => *open += 1,
            b if b == other => *open -= 1,
            _ => continue,
        }
        if *open == 0 {
            return Some(at);
        }
    }
    None
}

/// The bracket among these that belongs to the one at `at`.
fn partner_among(brackets: &[Bracket], at: usize, bracket: u8) -> Option<usize> {
    let mut open = 0;
    match partner_of(bracket) {
        (_, true) => partner_in(brackets.iter().copied().filter(|(i, _)| *i >= at), bracket, &mut open),
        (_, false) => partner_in(brackets.iter().copied().filter(|(i, _)| *i <= at).rev(), bracket, &mut open),
    }
}

/// Goes back through brackets to the one of the kind `open` that is not closed among them.
fn opened_in(brackets: impl Iterator<Item = Bracket>, open: u8, closed: &mut usize) -> Option<usize> {
    let (close, _) = partner_of(open);
    for (at, b) in brackets {
        match b {
            b if b == open && *closed == 0 => return Some(at),
            b if b == open => *closed -= 1,
            b if b == close => *closed += 1,
            _ => {}
        }
    }
    None
}

/// Where a line has this quote, without the ones after a `\`.
fn quotes(text: &str, quote: char) -> Vec<usize> {
    let (mut escaped, mut found) = (false, Vec::new());
    for (i, c) in text.char_indices() {
        if c == quote && !escaped {
            found.push(i);
        }
        escaped = c == '\\' && !escaped;
    }
    found
}

/// The bracket that belongs to this one, and whether that comes after it.
fn partner_of(bracket: u8) -> (u8, bool) {
    match bracket {
        b'(' => (b')', true),
        b')' => (b'(', false),
        b'[' => (b']', true),
        b']' => (b'[', false),
        b'{' => (b'}', true),
        b'}' => (b'{', false),
        b'<' => (b'>', true),
        _ => (b'<', false),
    }
}

impl<'a> Text<'a> {
    fn new(page: &'a mut dyn Page) -> Text<'a> {
        let rows = page.rows().max(1);
        Text { page, rows, row: usize::MAX, lines: Vec::new() }
    }

    fn row(&mut self, row: usize) -> &[String] {
        if self.row != row {
            self.lines = self.page.lines(row);
            if self.lines.is_empty() {
                self.lines.push(String::new());
            }
            self.row = row;
        }
        &self.lines
    }

    fn line(&mut self, p: Place) -> &str {
        self.row(p.row).get(p.line).map_or("", |l| l)
    }

    /// The start of the next line.
    fn after(&mut self, p: Place) -> Option<Place> {
        if p.line + 1 < self.row(p.row).len() {
            return Some(Place { line: p.line + 1, at: 0, ..p });
        }
        (p.row + 1 < self.rows).then_some(Place { row: p.row + 1, line: 0, at: 0 })
    }

    /// The start of the line before.
    fn before(&mut self, p: Place) -> Option<Place> {
        if p.line > 0 {
            return Some(Place { line: p.line - 1, at: 0, ..p });
        }
        let row = p.row.checked_sub(1)?;
        Some(Place { row, line: self.row(row).len() - 1, at: 0 })
    }

    fn last_line(&mut self) -> Place {
        let row = self.rows - 1;
        Place { row, line: self.row(row).len() - 1, at: 0 }
    }

    /// The place in the text as it is now: that may have changed.
    fn clamp(&mut self, p: Place) -> Place {
        if p.row >= self.rows {
            let end = self.last_line();
            return Place { at: last(self.line(end)), ..end };
        }
        let line = p.line.min(self.row(p.row).len() - 1);
        let text = self.line(Place { line, ..p });
        let at = p.at.min(last(text));
        // (in the middle of a character, once the text is another one)
        let at = if text.is_ascii() {
            at
        } else {
            clusters(text).map(|(b, ..)| b).take_while(|b| *b <= at).last().unwrap_or(0)
        };
        Place { row: p.row, line, at }
    }

    /// `w`: an empty line is a word too. Without a next word: the end of the text, past its last
    /// character.
    fn word(&mut self, from: Place, big: bool) -> Place {
        let (mut p, text) = (from, self.line(from));
        let on = kind(char_at(text, p.at), big);
        p.at = if on == Kind::Blank { p.at } else { run_end(text, p.at, big, on) };
        loop {
            let text = self.line(p);
            let at = run_end(text, p.at, big, Kind::Blank);
            let to = Place { at, ..p };
            if at < text.len() {
                return to;
            }
            let Some(next) = self.after(p) else { return to };
            p = next;
            if self.line(p).is_empty() {
                return p;
            }
        }
    }

    /// `e`
    fn word_end(&mut self, from: Place, big: bool) -> Place {
        let mut p = from;
        // a character on at least
        p.at += char_at(self.line(from), from.at).len();
        loop {
            let text = self.line(p);
            let start = run_end(text, p.at, big, Kind::Blank);
            if start < text.len() {
                let end = run_end(text, start, big, kind(char_at(text, start), big));
                return Place { at: before(text, end).unwrap_or(start), ..p };
            }
            let end = Place { at: last(text), ..p };
            let Some(next) = self.after(p) else { return end };
            p = next;
        }
    }

    /// `b`
    fn word_back(&mut self, from: Place, big: bool) -> Place {
        let mut p = from;
        loop {
            let text = self.line(p);
            let end = run_start(text, p.at, big, Kind::Blank);
            if let Some(last) = before(text, end) {
                return Place { at: run_start(text, end, big, kind(&text[last..end], big)), ..p };
            }
            let Some(previous) = self.before(p) else { return Place { at: 0, ..p } };
            p = Place { at: self.line(previous).len(), ..previous };
            if p.at == 0 {
                return p;
            }
        }
    }

    /// The bracket at or after the cursor on its line, and where the one that belongs to it is. In a
    /// string that has brackets, one of those.
    fn partner(&mut self, from: Place) -> Option<Place> {
        let next = |all: &[Bracket]| all.iter().copied().find(|(i, b)| *i >= from.at && !matches!(b, b'<' | b'>'));
        let text = self.line(from);
        let inside = in_string(text, from.at);
        if let Some((at, bracket)) = next(&inside)
            && let Some(to) = partner_among(&inside, at, bracket)
        {
            return Some(Place { at: to, ..from });
        }
        let (at, bracket) = next(&brackets(text))?;
        self.partner_from(Place { at, ..from }, bracket)
    }

    /// Where the bracket is that belongs to the one at `from`, on whatever line.
    fn partner_from(&mut self, from: Place, bracket: u8) -> Option<Place> {
        let (_, forward) = partner_of(bracket);
        let (mut p, mut open) = (from, 0);
        loop {
            let all = brackets(self.line(p));
            let on = |(i, _): &Bracket| {
                (p.row, p.line) != (from.row, from.line) || if forward { *i >= from.at } else { *i <= from.at }
            };
            let all = all.into_iter().filter(on);
            let found =
                if forward { partner_in(all, bracket, &mut open) } else { partner_in(all.rev(), bracket, &mut open) };
            if let Some(at) = found {
                return Some(Place { at, ..p });
            }
            p = if forward { self.after(p)? } else { self.before(p)? };
        }
    }

    /// The brackets of this kind around the cursor, or that it is on: in the string it is in, else
    /// around that.
    fn around(&mut self, from: Place, open: u8) -> Option<(Place, Place)> {
        let (close, _) = partner_of(open);
        // on the closing one, those that it ends
        let here = |(i, b): &Bracket| *i < from.at || *i == from.at && *b != close;
        let inside = in_string(self.line(from), from.at);
        if let Some(at) = opened_in(inside.iter().copied().filter(here).rev(), open, &mut 0)
            && let Some(to) = partner_among(&inside, at, open)
        {
            return Some((Place { at, ..from }, Place { at: to, ..from }));
        }
        let (mut p, mut closed) = (from, 0);
        let start = loop {
            let same = (p.row, p.line) == (from.row, from.line);
            let all = brackets(self.line(p)).into_iter().filter(|b| !same || here(b));
            if let Some(at) = opened_in(all.rev(), open, &mut closed) {
                break Place { at, ..p };
            }
            p = self.before(p)?;
        };
        Some((start, self.partner_from(start, open)?))
    }

    /// What `i` or `a` (`all`) and this character name around the cursor: a word, what is between
    /// quotes or brackets. Its first and its last character; none when it is empty or not there.
    fn object(&mut self, from: Place, what: char, all: bool) -> Option<(Place, Place)> {
        let text = self.line(from);
        match what {
            'w' | 'W' => {
                let big = what == 'W';
                let on = kind(char_at(text, from.at), big);
                let (mut start, mut end) = (run_start(text, from.at, big, on), run_end(text, from.at, big, on));
                if all {
                    // with the blanks after it, or else those before it (on blanks: the word after)
                    let next = kind(char_at(text, end), big);
                    match on {
                        Kind::Blank => end = run_end(text, end, big, next),
                        _ if next == Kind::Blank && end < text.len() => end = run_end(text, end, big, Kind::Blank),
                        _ => start = run_start(text, start, big, Kind::Blank),
                    }
                }
                Some((Place { at: start, ..from }, Place { at: before(text, end)?, ..from }))
            }
            '"' | '\'' | '`' => {
                let quotes = quotes(text, what);
                // the pair that it is in, or else the next one of the line
                let pair = quotes.as_chunks::<2>().0.iter().find(|q| q[1] >= from.at)?;
                let (start, end) = if all { (pair[0], pair[1]) } else { (pair[0] + 1, before(text, pair[1])?) };
                (start <= end).then_some((Place { at: start, ..from }, Place { at: end, ..from }))
            }
            '(' | ')' | 'b' | '[' | ']' | '{' | '}' | 'B' | '<' | '>' => {
                let open = match what {
                    '(' | ')' | 'b' => b'(',
                    '[' | ']' => b'[',
                    '{' | '}' | 'B' => b'{',
                    _ => b'<',
                };
                let (mut start, mut end) = self.around(from, open)?;
                if all {
                    return Some((start, end));
                }
                // without the brackets, and without the lines that have nothing else
                start.at += 1;
                if start.at >= self.line(start).len() && (start.row, start.line) != (end.row, end.line) {
                    start = self.after(start)?;
                }
                let text = self.line(end);
                if text[..end.at].trim().is_empty() && (start.row, start.line) != (end.row, end.line) {
                    end = self.before(end)?;
                    end.at = last(self.line(end));
                } else {
                    end.at = before(text, end.at)?;
                }
                (start <= end).then_some((start, end))
            }
            _ => None,
        }
    }

    /// The `n`th place after the cursor (or before it) where the line has the character.
    fn find(&mut self, from: Place, find: Find, again: bool, n: usize) -> Option<Place> {
        let text = self.line(from);
        let Find { what, back, before: up_to } = find;
        let what = what.to_string();
        let there = |b: usize| if back { b < from.at } else { b > from.at };
        let mut all: Vec<usize> = clusters(text).filter(|(b, c, _)| *c == what && there(*b)).map(|(b, ..)| b).collect();
        if back {
            all.reverse();
        }
        // `;` after `t`: from there on it would find the same one again
        let next_to = |b: usize| if back { b + what.len() == from.at } else { before(text, b) == Some(from.at) };
        let over = up_to && again && all.first().is_some_and(|&b| next_to(b));
        let b = *all.get(n - 1 + usize::from(over))?;
        let at = match (up_to, back) {
            (false, _) => b,
            (true, true) => b + what.len(),
            (true, false) => before(text, b)?,
        };
        Some(Place { at, ..from })
    }

    /// The lines from one place to another as they are copied, the whole text of each.
    fn copied(&mut self, from: Place, to: Place, mut part: impl FnMut(Place, &str) -> Range<usize>) -> String {
        let (mut out, mut p, mut first) = (String::new(), Place { at: 0, ..from }, true);
        let mut whole: Option<(usize, Option<Vec<Whole>>)> = None;
        loop {
            if whole.as_ref().is_none_or(|(row, _)| *row != p.row) {
                whole = Some((p.row, self.page.whole(p.row)));
            }
            let own = whole.as_ref().and_then(|(_, w)| w.as_ref()?.get(p.line));
            // (a line that says there is more, where only the lines above it are cut)
            let nothing = own.is_some_and(|w| w.rest && w.text.is_empty());
            if !std::mem::take(&mut first) && !nothing {
                out.push('\n');
            }
            let text = self.row(p.row).get(p.line).map_or("", |l| l);
            let taken = part(p, text);
            match own {
                Some(w) if w.rest => out.push_str(&w.text),
                Some(w) => {
                    let start = taken.start.saturating_sub(w.lead).min(w.text.len());
                    let end = if w.cut.is_some_and(|cut| taken.end > cut) {
                        w.text.len()
                    } else {
                        taken.end.saturating_sub(w.lead).min(w.text.len())
                    };
                    out.push_str(w.text.get(start..end.max(start)).unwrap_or(""));
                }
                None => out.push_str(&text[taken]),
            }
            if (p.row, p.line) >= (to.row, to.line) {
                return out;
            }
            match self.after(p) {
                Some(next) => p = next,
                None => return out,
            }
        }
    }

    /// The text from one place up to another.
    fn between(&mut self, from: Place, to: Place) -> String {
        self.copied(from, to, |p, text| {
            let start = if (p.row, p.line) == (from.row, from.line) { from.at } else { 0 };
            let end = if (p.row, p.line) == (to.row, to.line) { to.at } else { text.len() };
            start..end.max(start)
        })
    }

    /// What a selection from `a` to `b` has, both with their characters. `to_end`: a block takes
    /// each line to its end.
    fn selected(&mut self, a: Place, b: Place, select: Select, to_end: bool) -> String {
        let (from, mut to) = (a.min(b), a.max(b));
        match select {
            Select::Lines => self.copied(from, to, |_, text| 0..text.len()),
            Select::Chars => {
                to.at += char_at(self.line(to), to.at).len();
                self.between(from, to)
            }
            Select::Block => {
                let columns = self.columns(a, b, to_end);
                self.copied(from, to, |_, text| block(text, &columns))
            }
        }
    }

    /// The columns of a block between two places.
    fn columns(&mut self, a: Place, b: Place, to_end: bool) -> Range<usize> {
        let mut of = |p: Place| {
            let text = self.line(p);
            let from = cols(&text[..p.at]);
            (from, from + cols(char_at(text, p.at)).max(1))
        };
        let (a, b) = (of(a), of(b));
        a.0.min(b.0)..if to_end { usize::MAX } else { a.1.max(b.1) }
    }
}

/// The bytes of a line that are in these columns.
fn block(text: &str, columns: &Range<usize>) -> Range<usize> {
    let (mut col, mut from, mut to) = (0, None, 0);
    for (b, c, w) in clusters(text) {
        if col >= columns.end {
            break;
        }
        if col + w > columns.start {
            from = from.or(Some(b));
            to = b + c.len();
        }
        col += w;
    }
    from.map_or(0..0, |from| from..to)
}

/// Runs `f` over a page's rows as a box of this height sees them.
pub(crate) fn over<R>(page: &mut dyn Page, height: usize, f: impl FnOnce(&mut Lines) -> R) -> R {
    let len = page.rows();
    let mut rows = |i: usize| page.height(i);
    f(&mut Lines { len, view: height.max(1), rows: &mut rows })
}

/// The screen row a place is on (as [`Lines`] counts them), and its column there.
fn on_screen(page: &mut dyn Page, p: Place) -> (Top, usize) {
    let parts = page.parts(p.row);
    let k = parts.iter().rposition(|(line, part)| (*line, part.start) <= (p.line, p.at)).unwrap_or(0);
    let x = parts.get(k).map_or(0, |(line, part)| {
        let lines = page.lines(p.row);
        let text = lines.get(*line).map_or("", |l| l);
        part.lead + text.get(part.start..p.at.min(part.end)).map_or(0, cols)
    });
    (Top { line: p.row, part: k }, x)
}

/// The place at a column of a screen row, or its last one.
fn at_screen(page: &mut dyn Page, row: Top, x: usize) -> Place {
    let parts = page.parts(row.line);
    let Some((line, part)) = parts.get(row.part.min(parts.len().saturating_sub(1))) else {
        return Place { row: row.line, ..Place::default() };
    };
    let lines = page.lines(row.line);
    let text = lines.get(*line).and_then(|l| l.get(part.start..part.end)).unwrap_or("");
    Place { row: row.line, line: *line, at: part.start + at_col(text, x.saturating_sub(part.lead)) }
}

impl Caret {
    /// A cursor where a row begins, or on the first of its rows on the screen.
    pub(crate) fn begin(row: usize, page: &mut dyn Page, view: &View) -> Caret {
        let mut at = page.start(row);
        let (on, _) = on_screen(page, at);
        if on < view.top && view.top.line == row {
            at = at_screen(page, view.top, 0);
        }
        Caret { at, ..Caret::default() }
    }

    /// The whole text of some rows.
    pub(crate) fn text_of(rows: Range<usize>, page: &mut dyn Page) -> String {
        let mut text = Text::new(page);
        let Some(last) = rows.end.checked_sub(1).filter(|last| *last >= rows.start) else { return String::new() };
        let to = Place { row: last, line: text.row(last).len() - 1, at: 0 };
        text.selected(Place { row: rows.start, ..Place::default() }, to, Select::Lines, false)
    }

    /// Goes to a column of a row, counted over all its lines with one between them (as a search does).
    pub(crate) fn go_to(&mut self, row: usize, col: usize, page: &mut dyn Page, view: &mut View) {
        let (lines, mut from, mut at) = (page.lines(row), 0, Place { row, ..Place::default() });
        for (line, text) in lines.iter().enumerate() {
            let next = from + cols(text) + 1;
            if col < next {
                at = Place { row, line, at: at_col(text, col - from) };
                break;
            }
            from = next;
        }
        (self.at, self.want, self.typed) = (at, None, Typed::default());
        let (row, _) = on_screen(page, at);
        view.top = over(page, view.height, |l| l.reveal(view.top, row));
    }

    /// `v`, `V` or `Ctrl+V`: selects from the cursor on; again, it stops; another of them changes what
    /// is taken.
    pub fn select(&mut self, select: Select) {
        self.selection = match self.selection {
            Some((_, now)) if now == select => None,
            Some((from, _)) => Some((from, select)),
            None => Some((self.at, select)),
        };
    }

    /// A command waits for its next key: its keys so far, and what may come.
    pub fn waits(&self) -> Option<(String, Vec<(&'static str, &'static str)>)> {
        let Typed { count, copies, first } = self.typed;
        let next: Vec<(&str, &str)> = match first {
            Some('i' | 'a') => vec![("w", "word"), ("\"", "in quotes"), ("{ [ (", "in brackets")],
            Some(_) => vec![("any key", "goes to it")],
            None if copies => {
                vec![("y", "the line"), ("w", "to the next word"), ("$", "to the line's end"), ("i\"", "in quotes")]
            }
            None => return None,
        };
        let keys = [count.map(|n| n.to_string()), copies.then(|| "y".into()), first.map(String::from)];
        Some((keys.into_iter().flatten().collect(), next))
    }

    /// Whether the next key belongs to a command, whatever it is.
    pub fn takes_any(&self) -> bool {
        self.typed.first.is_some()
    }

    /// A key; `action` is what the keymap has for it.
    pub(crate) fn key(&mut self, k: &KeyEvent, action: Option<Action>, page: &mut dyn Page, view: &mut View) -> Did {
        let mut text = Text::new(page);
        self.at = text.clamp(self.at);
        if let Some((from, _)) = &mut self.selection {
            *from = text.clamp(*from);
        }
        let did = self.command(k, action, &mut text, view);
        let at = self.at;
        let (row, _) = on_screen(text.page, at);
        view.top = over(text.page, view.height, |l| l.reveal(view.top, row));
        did
    }

    fn command(&mut self, k: &KeyEvent, action: Option<Action>, text: &mut Text, view: &mut View) -> Did {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let c = match k.code {
            KeyCode::Char(c) if !ctrl && !k.modifiers.contains(KeyModifiers::ALT) => Some(c),
            _ => None,
        };
        let typed = std::mem::take(&mut self.typed);
        let n = typed.count.unwrap_or(1);
        // the second key of two
        if let Some(first) = typed.first {
            let Some(c) = c else { return Did::Moved };
            if matches!(first, 'i' | 'a') {
                return self.object(c, first == 'a', typed.copies, text);
            }
            let find = Find { what: c, back: matches!(first, 'F' | 'T'), before: matches!(first, 't' | 'T') };
            self.found = Some(find);
            return self.go(Motion::Find(find, false), typed, text, view);
        }
        if let Some(digit) = c.and_then(|c| c.to_digit(10)).filter(|d| *d > 0 || typed.count.is_some()) {
            let count = (typed.count.unwrap_or(0) * 10 + digit as usize).min(MOST);
            self.typed = Typed { count: Some(count), ..typed };
            return Did::Moved;
        }
        // what moves everywhere, by the keymap
        let moves = match action {
            Some(Action::Up) => Some(Motion::Up),
            Some(Action::Down) => Some(Motion::Down),
            Some(Action::Left) => Some(Motion::Left),
            Some(Action::Right) => Some(Motion::Right),
            Some(Action::Top) => Some(Motion::Top),
            Some(Action::Bottom) => Some(Motion::Bottom),
            _ => None,
        };
        // (`Home` and `End` are the line's here, as in Neovim)
        let moves = match k.code {
            KeyCode::Home if !ctrl => Some(Motion::LineStart),
            KeyCode::End if !ctrl => Some(Motion::LineEnd),
            _ => moves,
        };
        if let Some(motion) = moves {
            return self.go(motion, typed, text, view);
        }
        match action {
            Some(Action::PageDown) => return self.page(view.height.max(2) - 1, n, true, text, view),
            Some(Action::PageUp) => return self.page(view.height.max(2) - 1, n, false, text, view),
            Some(Action::HalfPageDown) => return self.page(view.half, n, true, text, view),
            Some(Action::HalfPageUp) => return self.page(view.half, n, false, text, view),
            Some(Action::Copy) => return self.copy(typed, text),
            Some(Action::Back | Action::Quit) => {
                return if typed != Typed::default() || self.selection.take().is_some() {
                    Did::Moved
                } else {
                    Did::Leave
                };
            }
            Some(Action::Activate) => {
                return if self.selection.is_some() { self.copy(typed, text) } else { Did::Enter };
            }
            _ => {}
        }
        if ctrl {
            match k.code {
                KeyCode::Char('v') => self.select(Select::Block),
                KeyCode::Char('f') => return self.page(view.height.max(2) - 1, n, true, text, view),
                KeyCode::Char('b') => return self.page(view.height.max(2) - 1, n, false, text, view),
                KeyCode::Char('e') => self.scroll(n as isize, text, view),
                KeyCode::Char('y') => self.scroll(-(n as isize), text, view),
                _ => return Did::Other,
            }
            return Did::Moved;
        }
        let Some(c) = c else { return Did::Other };
        let motion = match c {
            'h' => Motion::Left,
            'j' => Motion::Down,
            'k' => Motion::Up,
            'l' => Motion::Right,
            'w' | 'W' => Motion::Word { big: c == 'W' },
            'b' | 'B' => Motion::WordBack { big: c == 'B' },
            'e' | 'E' => Motion::WordEnd { big: c == 'E' },
            '0' => Motion::LineStart,
            '^' => Motion::FirstText,
            '$' => Motion::LineEnd,
            'g' => Motion::Top,
            'G' => Motion::Bottom,
            '%' => Motion::Partner,
            'H' | 'M' | 'L' => Motion::OnScreen(c),
            ';' | ',' => match self.found {
                Some(f) => Motion::Find(Find { back: f.back != (c == ','), ..f }, true),
                None => return Did::Moved,
            },
            'f' | 'F' | 't' | 'T' => {
                self.typed = Typed { first: Some(c), ..typed };
                return Did::Moved;
            }
            'i' | 'a' if typed.copies || self.selection.is_some() => {
                self.typed = Typed { first: Some(c), ..typed };
                return Did::Moved;
            }
            'v' => {
                self.select(Select::Chars);
                return Did::Moved;
            }
            'V' => {
                self.select(Select::Lines);
                return Did::Moved;
            }
            'o' | 'O' => {
                if let Some((from, _)) = &mut self.selection {
                    std::mem::swap(from, &mut self.at);
                    self.want = None;
                }
                return Did::Moved;
            }
            'y' => return self.copy(typed, text),
            'Y' => return Did::CopyAll,
            _ => return Did::Other,
        };
        self.go(motion, typed, text, view)
    }

    /// Where a motion goes, and what `y` takes up to there; none when it goes nowhere.
    fn target(&mut self, motion: Motion, n: Option<usize>, text: &mut Text, view: &View) -> Option<(Place, Takes)> {
        let (at, times) = (self.at, n.unwrap_or(1));
        let to = match motion {
            Motion::Left => {
                let line = text.line(at);
                let to = (0..times).try_fold(at.at, |b, _| before(line, b).ok_or(b)).unwrap_or_else(|b| b);
                (Place { at: to, ..at }, Takes::UpTo)
            }
            Motion::Right => {
                // (past the last character: `yl` there copies it)
                let line = text.line(at);
                let step = |b: usize| if b < line.len() { Ok(b + char_at(line, b).len()) } else { Err(b) };
                let to = (0..times).try_fold(at.at, |b, _| step(b)).unwrap_or_else(|b| b);
                (Place { at: to, ..at }, Takes::UpTo)
            }
            Motion::Up | Motion::Down => {
                let down = motion == Motion::Down;
                if n.is_none()
                    && let Some(to) = self.in_tall_line(down, text, view)
                {
                    return Some((to, Takes::Lines));
                }
                let mut to = at;
                for _ in 0..times {
                    let Some(next) = (if down { text.after(to) } else { text.before(to) }) else { break };
                    to = next;
                }
                (self.at_wanted(to, text), Takes::Lines)
            }
            Motion::Word { big } => ((0..times).fold(at, |p, _| text.word(p, big)), Takes::UpTo),
            Motion::WordBack { big } => ((0..times).fold(at, |p, _| text.word_back(p, big)), Takes::UpTo),
            Motion::WordEnd { big } => ((0..times).fold(at, |p, _| text.word_end(p, big)), Takes::With),
            Motion::LineStart => (Place { at: 0, ..at }, Takes::UpTo),
            Motion::FirstText => (Place { at: first_text(text.line(at)), ..at }, Takes::UpTo),
            Motion::LineEnd => {
                let mut to = at;
                for _ in 1..times {
                    to = text.after(to).unwrap_or(to);
                }
                self.want = Some(usize::MAX);
                (Place { at: last(text.line(to)), ..to }, Takes::With)
            }
            Motion::Top | Motion::Bottom => {
                let to = match (n, motion) {
                    (Some(n), _) => Place { row: (n - 1).min(text.rows - 1), line: 0, at: 0 },
                    (None, Motion::Top) => Place::default(),
                    (None, _) => text.last_line(),
                };
                (self.at_wanted(to, text), Takes::Lines)
            }
            Motion::Partner => (text.partner(at)?, Takes::With),
            Motion::OnScreen(c) => {
                let row = over(text.page, view.height, |l| {
                    let shown = (0..view.height).take_while(|y| l.at(view.top, *y).is_some()).count().max(1);
                    let y = match c {
                        'H' => (times - 1).min(shown - 1),
                        'L' => shown.saturating_sub(times),
                        _ => (shown - 1) / 2,
                    };
                    l.at(view.top, y).unwrap_or(view.top)
                });
                (at_screen(text.page, row, 0), Takes::Lines)
            }
            Motion::Find(find, again) => {
                (text.find(at, find, again, times)?, if find.back { Takes::UpTo } else { Takes::With })
            }
        };
        Some(to)
    }

    /// `j` and `k` in a line that is taller than the box go through it a row at a time, so that all of
    /// it can be read; from line to line else, however many rows one takes.
    fn in_tall_line(&self, down: bool, text: &mut Text, view: &View) -> Option<Place> {
        let parts = text.page.parts(self.at.row);
        if parts.iter().filter(|(line, _)| *line == self.at.line).count() <= view.height {
            return None;
        }
        let (row, x) = on_screen(text.page, self.at);
        let part = if down { row.part + 1 } else { row.part.checked_sub(1)? };
        parts.get(part).filter(|(line, _)| *line == self.at.line)?;
        Some(at_screen(text.page, Top { part, ..row }, x))
    }

    /// The place on a line at the column that up and down keep.
    fn at_wanted(&mut self, line: Place, text: &mut Text) -> Place {
        let want = self.want.unwrap_or_else(|| cols(&text.line(self.at)[..self.at.at]));
        self.want = Some(want);
        Place { at: at_col(text.line(line), want), ..line }
    }

    /// Goes there, or (after `y`) copies what is on the way.
    fn go(&mut self, motion: Motion, typed: Typed, text: &mut Text, view: &View) -> Did {
        let vertical = matches!(motion, Motion::Up | Motion::Down | Motion::Top | Motion::Bottom | Motion::LineEnd);
        if !vertical {
            self.want = None;
        }
        let from = self.at;
        let Some((to, takes)) = self.target(motion, typed.count, text, view) else { return Did::Moved };
        if !typed.copies {
            self.at = text.clamp(to);
            return Did::Moved;
        }
        self.want = None;
        let (first, mut end) = (from.min(to), from.max(to));
        self.at = first;
        match takes {
            Takes::Lines => return Did::Copied(text.selected(first, end, Select::Lines, false)),
            Takes::With => return Did::Copied(text.selected(first, end, Select::Chars, false)),
            Takes::UpTo => {}
        }
        // where it ends at the start of a line, the line break before that is not copied: `yw` on the
        // last word of a line has that word
        let on_line = &text.line(end)[..end.at];
        let at_start = on_line.is_empty() || matches!(motion, Motion::Word { .. }) && on_line.trim().is_empty();
        if at_start && (end.row, end.line) > (first.row, first.line) {
            end = text.before(end).unwrap_or(end);
            end.at = text.line(end).len();
        }
        match text.between(first, end) {
            nothing if nothing.is_empty() => Did::Moved,
            copied => Did::Copied(copied),
        }
    }

    /// `y`: the selection, which ends; without one it waits for what to copy (`yy`: the line).
    fn copy(&mut self, typed: Typed, text: &mut Text) -> Did {
        if let Some((from, select)) = self.selection.take() {
            let copied = text.selected(from, self.at, select, self.want == Some(usize::MAX));
            self.at = from.min(self.at);
            self.want = None;
            return Did::Copied(copied);
        }
        if !typed.copies {
            self.typed = Typed { copies: true, ..typed };
            return Did::Moved;
        }
        let mut end = self.at;
        for _ in 1..typed.count.unwrap_or(1) {
            end = text.after(end).unwrap_or(end);
        }
        Did::Copied(text.selected(self.at, end, Select::Lines, false))
    }

    /// `i` or `a` and what: selects it, or copies it after `y`.
    fn object(&mut self, what: char, all: bool, copies: bool, text: &mut Text) -> Did {
        self.want = None;
        let Some((from, to)) = text.object(self.at, what, all) else { return Did::Moved };
        if copies {
            self.at = from;
            return Did::Copied(text.selected(from, to, Select::Chars, false));
        }
        self.at = to;
        self.selection = Some((from, Select::Chars));
        Did::Moved
    }

    /// The view and the cursor with it, by so many screen rows.
    fn page(&mut self, rows: usize, times: usize, down: bool, text: &mut Text, view: &mut View) -> Did {
        let (row, x) = on_screen(text.page, self.at);
        let n = rows.saturating_mul(times);
        let (top, to) = over(text.page, view.height, |l| {
            let y = l.rows_above(view.top, row).min(l.view - 1);
            let (top, moved) = l.scroll(view.top, if down { n as isize } else { -(n as isize) });
            let rest = n - moved;
            let y = if down { y.saturating_add(rest).min(l.view - 1) } else { y.saturating_sub(rest) };
            let y = (0..=y).rev().find_map(|y| l.at(top, y));
            (top, y.unwrap_or(top))
        });
        (view.top, self.want) = (top, None);
        self.at = at_screen(text.page, to, x);
        Did::Moved
    }

    /// The view alone; the cursor stays on it.
    fn scroll(&mut self, by: isize, text: &mut Text, view: &mut View) {
        let (row, x) = on_screen(text.page, self.at);
        let (top, to) = over(text.page, view.height, |l| {
            let (top, _) = l.scroll(view.top, by);
            let end = (0..l.view).rev().find_map(|y| l.at(top, y)).unwrap_or(top);
            (top, row.clamp(top, end.max(top)))
        });
        view.top = top;
        if to != row {
            self.at = at_screen(text.page, to, x);
        }
    }

    /// The wheel: so many rows down (up when negative).
    pub(crate) fn wheel(&mut self, by: isize, page: &mut dyn Page, view: &mut View) {
        let mut text = Text::new(page);
        self.at = text.clamp(self.at);
        self.scroll(by, &mut text, view);
    }

    /// The mouse at a place of the screen, the text being in `area`. Drawn past the text's first or last
    /// row, it moves the view on.
    pub(crate) fn point(&mut self, area: Rect, at: (u16, u16), select: bool, page: &mut dyn Page, view: &mut View) {
        let by = match at.1 {
            y if select && y < area.y => -1,
            y if select && y >= area.bottom() => 1,
            _ => 0,
        };
        view.top = over(page, view.height, |l| l.scroll(view.top, by).0);
        let (x, y) = (at.0.saturating_sub(area.x), at.1.saturating_sub(area.y).min(area.height.saturating_sub(1)));
        self.mouse(usize::from(x), usize::from(y), select, page, view);
    }

    /// The mouse at a column and a row of the box: the cursor goes there. `select`: from where it was
    /// pressed on, what is between is selected.
    fn mouse(&mut self, x: usize, y: usize, select: bool, page: &mut dyn Page, view: &View) {
        let to = over(page, view.height, |l| (0..=y).rev().find_map(|y| l.at(view.top, y)));
        let at = at_screen(page, to.unwrap_or(view.top), x);
        self.typed = Typed::default();
        if !select {
            self.selection = None;
        } else if self.selection.is_none() && at != self.at {
            self.selection = Some((self.at, Select::Chars));
        }
        (self.at, self.want) = (at, None);
    }

    /// Selects the word the cursor is on (a double click).
    pub(crate) fn select_word(&mut self, page: &mut dyn Page) {
        self.object('w', false, false, &mut Text::new(page));
    }

    /// The first column that a box of lines that do not wrap shows, so that the cursor is on it: moved
    /// as little as it can, and a little further where it must.
    pub(crate) fn sideways(&self, page: &mut dyn Page, from: usize, width: usize) -> usize {
        const MORE: usize = 10;
        let mut text = Text::new(page);
        let line = text.line(self.at);
        let col = cols(line.get(..self.at.at).unwrap_or(line));
        let end = col + cols(char_at(line, self.at.at)).max(1);
        if col < from {
            col.saturating_sub(MORE.min(width / 4))
        } else if end > from + width {
            (end + MORE.min(width / 4)).min(cols(line).max(end)) - width
        } else {
            from
        }
    }

    /// What to mark in the box. The view, within the rows as they are now, has the cursor on it.
    pub(crate) fn marks(&mut self, page: &mut dyn Page, view: &mut View) -> Marks {
        let mut text = Text::new(page);
        self.at = text.clamp(self.at);
        let (row, _) = on_screen(text.page, self.at);
        view.top = over(text.page, view.height, |l| l.reveal(view.top, row));
        let selected = self.selection.map(|(from, select)| {
            let from = text.clamp(from);
            let columns = match select {
                Select::Block => text.columns(from, self.at, self.want == Some(usize::MAX)),
                _ => 0..0,
            };
            Selected { from: from.min(self.at), to: from.max(self.at), select, columns }
        });
        let (row, x) = on_screen(text.page, self.at);
        let wide = cols(char_at(text.line(self.at), self.at.at)).max(1);
        Marks { selected, row, x, wide }
    }

    /// How much is selected, for the box's border.
    pub(crate) fn note(&self, page: &mut dyn Page) -> Option<String> {
        /// More rows than this are not looked through for every frame.
        const ROWS: usize = 100;
        let (from, select) = self.selection?;
        let (a, b) = (from.min(self.at), from.max(self.at));
        let of = |n: usize, what: &str| format!("{n} {what}{} selected", if n == 1 { "" } else { "s" });
        if b.row - a.row > ROWS {
            return Some(of(b.row - a.row + 1, "row"));
        }
        let mut text = Text::new(page);
        if select == Select::Chars && (a.row, a.line) == (b.row, b.line) {
            let line = text.line(a);
            let end = (b.at + char_at(line, b.at).len()).min(line.len());
            return Some(of(clusters(line.get(a.at..end)?).count(), "character"));
        }
        let lines = (a.row..=b.row).map(|row| {
            let first = if row == a.row { a.line } else { 0 };
            let end = if row == b.row { b.line + 1 } else { text.row(row).len() };
            end.saturating_sub(first)
        });
        Some(of(lines.sum(), "line"))
    }
}

struct Selected {
    from: Place,
    to: Place,
    select: Select,
    columns: Range<usize>,
}

/// What is marked in a box: the selection, and the character the cursor is on.
pub(crate) struct Marks {
    selected: Option<Selected>,
    /// The screen row of the cursor, its column there, and how many it takes.
    row: Top,
    x: usize,
    wide: usize,
}

/// A row as a box has drawn it.
pub(crate) struct Drawn<'a> {
    /// Where it is among the page's rows, and which line's part it shows.
    pub row: Top,
    pub line: usize,
    pub part: Part,
    pub drawn: &'a Line<'static>,
}

impl Marks {
    /// Marks a row that was drawn at (`x`, `y`), `width` columns wide.
    pub fn paint(&self, buf: &mut Buffer, (x, y): (u16, u16), width: u16, row: &Drawn, theme: &Theme) {
        let Drawn { row: at, line, part, drawn } = row;
        let mut mark = |from: usize, to: usize, caret: bool| {
            for col in from..to.min(usize::from(width)) {
                if let Some(cell) = buf.cell_mut((x + col as u16, y)) {
                    theme.mark_text(cell, caret);
                }
            }
        };
        if let Some(s) = &self.selected {
            let here = (at.line, *line);
            if here >= (s.from.row, s.from.line) && here <= (s.to.row, s.to.line) {
                let (from, to) = self.taken(s, here, part, drawn);
                mark(from, to, false);
            }
        }
        if *at == self.row {
            // (on a blank where the line was broken: at the end of the row, or on its last cell)
            let from = self.x.min(usize::from(width).saturating_sub(self.wide));
            mark(from, from + self.wide, true);
        }
    }

    /// The columns of a drawn row that are selected.
    fn taken(&self, s: &Selected, here: (usize, usize), part: &Part, drawn: &Line<'static>) -> (usize, usize) {
        let first = if s.select == Select::Chars && here == (s.from.row, s.from.line) { s.from.at } else { 0 };
        let last = if s.select == Select::Chars && here == (s.to.row, s.to.line) { s.to.at } else { usize::MAX };
        // (its indent is spaces, one column each)
        let (mut byte, mut col, mut lead) = (part.start, part.lead, part.lead);
        let (mut from, mut to) = (None, 0);
        // where the row is in its line, for a block
        let mut in_line = part.col;
        for span in &drawn.spans {
            let text = span.content.get(lead.min(span.content.len())..).unwrap_or("");
            lead = lead.saturating_sub(span.content.len());
            for (_, c, w) in clusters(text) {
                let taken = match s.select {
                    Select::Block => in_line + w > s.columns.start && in_line < s.columns.end,
                    _ => byte >= first && byte <= last,
                };
                if taken {
                    from = from.or(Some(col));
                    to = col + w;
                }
                (byte, col, in_line) = (byte + c.len(), col + w, in_line + w);
            }
        }
        match from {
            Some(from) => (from, to),
            // an empty line that is among them
            None if part.start == part.end && s.select != Select::Block => (part.lead, part.lead + 1),
            None => (0, 0),
        }
    }
}

#[cfg(test)]
mod tests {
    use ratatui::style::Style;

    use super::*;
    use crate::actions::Keymap;
    use crate::cells::draw_line;
    use crate::theme::{Depth, Palette};
    use crate::wrap;

    /// Rows of lines in a box `width` wide.
    struct Lined {
        rows: Vec<Vec<String>>,
        width: usize,
        whole: Option<Vec<Whole>>,
    }

    impl Page for Lined {
        fn rows(&mut self) -> usize {
            self.rows.len()
        }
        fn lines(&mut self, row: usize) -> Vec<String> {
            self.rows[row].clone()
        }
        fn parts(&mut self, row: usize) -> Vec<(usize, Part)> {
            let of = |(i, l): (usize, &String)| wrap::layout(l, self.width, 2, false).into_iter().map(move |p| (i, p));
            self.rows[row].iter().enumerate().flat_map(of).collect()
        }
        fn whole(&mut self, _: usize) -> Option<Vec<Whole>> {
            self.whole.clone()
        }
    }

    /// A cursor in a text, with the keys as they are by default.
    struct On {
        page: Lined,
        caret: Caret,
        view: View,
        keymap: Keymap,
        copied: Vec<String>,
    }

    impl On {
        fn new(lines: &[&str]) -> On {
            On::sized(lines, 200, 40)
        }

        fn sized(lines: &[&str], width: usize, height: usize) -> On {
            let rows = lines.iter().map(|l| vec![l.to_string()]).collect();
            On {
                page: Lined { rows, width, whole: None },
                caret: Caret::default(),
                view: View { top: Top::default(), height, half: height / 2 },
                keymap: Keymap::default(),
                copied: Vec::new(),
            }
        }

        fn press(&mut self, keys: &str) -> Did {
            let mut did = Did::Moved;
            for k in crate::parse_keys(keys).expect("keys") {
                did = self.caret.key(&k, self.keymap.action(&k), &mut self.page, &mut self.view);
                if let Did::Copied(text) = &did {
                    self.copied.push(text.clone());
                }
            }
            did
        }

        /// The row and the column the cursor is at after these keys.
        fn at(&mut self, keys: &str) -> (usize, usize) {
            self.press(keys);
            let Place { row, line, at } = self.caret.at;
            (row, cols(&self.page.rows[row][line][..at]))
        }

        /// What these keys copy.
        fn copies(&mut self, keys: &str) -> String {
            self.copied.clear();
            self.press(keys);
            assert_eq!(self.copied.len(), 1, "{keys} copied {:?}", self.copied);
            self.copied.remove(0)
        }
    }

    const JSON: [&str; 9] = [
        r#"{"#,
        r#"  "event": "order.updated","#,
        r#"  "data": {"#,
        r#"    "id": 4711,"#,
        r#"    "note": "leave at the door (left side)","#,
        r#"    "tags": ["new", "paid"]"#,
        r#"  },"#,
        r#"  "ok": true"#,
        r#"}"#,
    ];

    #[test]
    fn it_moves_by_characters_words_and_lines() {
        let mut on = On::new(&JSON);
        assert_eq!(on.at("j^"), (1, 2));
        assert_eq!(on.at("w"), (1, 3), "event");
        assert_eq!(on.at("e"), (1, 7));
        assert_eq!(on.at("w"), (1, 8), "the quote and the colon are one word");
        assert_eq!(on.at("b"), (1, 3));
        assert_eq!(on.at("0W"), (1, 2));
        assert_eq!(on.at("W"), (1, 11), "words between blanks");
        assert_eq!(on.at("E"), (1, 26));
        assert_eq!(on.at("$"), (1, 26));
        assert_eq!(on.at("w"), (2, 2), "on to the next line");
        assert_eq!(on.at("b"), (1, 25));
        assert_eq!(on.at("B"), (1, 11));
        assert_eq!(on.at("gg"), (0, 0));
        assert_eq!(on.at("h"), (0, 0));
        assert_eq!(on.at("k"), (0, 0));
        assert_eq!(on.at("G"), (8, 0));
        assert_eq!(on.at("lj"), (8, 0));
        assert_eq!(on.at("3G"), (2, 0));
        assert_eq!(on.at("2jl"), (4, 1));
        assert_eq!(on.at("10l"), (4, 11));
        assert_eq!(on.at("<Home>"), (4, 0));
        assert_eq!(on.at("<End>"), (4, 43));
        assert_eq!(on.at("GW"), (8, 0), "the end");
    }

    #[test]
    fn up_and_down_keep_the_column() {
        let mut on = On::new(&["a long line", "ab", "", "another one"]);
        assert_eq!(on.at("6l"), (0, 6));
        assert_eq!(on.at("j"), (1, 1));
        assert_eq!(on.at("j"), (2, 0));
        assert_eq!(on.at("j"), (3, 6));
        assert_eq!(on.at("k"), (2, 0));
        assert_eq!(on.at("hk"), (1, 0), "a move sideways ends that");
        // after `$` the ends of the lines
        assert_eq!(on.at("gg$"), (0, 10));
        assert_eq!(on.at("jjj"), (3, 10));
        // a wide character is one step, and its column the one it begins at
        let mut on = On::new(&["日本語 text", "abcdefgh", "e\u{301}e\u{301}x"]);
        assert_eq!(on.at("ll"), (0, 4));
        assert_eq!(on.at("j"), (1, 4));
        assert_eq!(on.at("hk"), (0, 2));
        assert_eq!(on.at("G0l"), (2, 1), "with its accent");
        assert_eq!(on.copies("vly"), "e\u{301}x");
    }

    #[test]
    fn it_finds_characters_in_a_line() {
        let mut on = On::new(&[r#""a": "b", "c": "d""#, ""]);
        assert_eq!(on.at("f:"), (0, 3));
        assert_eq!(on.at(";"), (0, 13));
        assert_eq!(on.at(";"), (0, 13), "no more of them");
        assert_eq!(on.at(","), (0, 3));
        assert_eq!(on.at("0t:"), (0, 2));
        assert_eq!(on.at(";"), (0, 12));
        assert_eq!(on.at("$F\""), (0, 15));
        assert_eq!(on.at("T:"), (0, 14));
        assert_eq!(on.at("03f\""), (0, 7), "the third after it");
        assert_eq!(on.at("fx"), (0, 7));
        assert_eq!(on.at("f<Esc>"), (0, 7), "Esc takes it back");
        assert!(on.caret.waits().is_none());
        assert_eq!(on.at("jf:"), (1, 0));
        assert_eq!(on.copies("ggyf,"), r#""a": "b","#);
        assert_eq!(on.copies("yt,"), r#""a": "b""#);
        assert_eq!(on.copies("$yT "), "\"d");
    }

    #[test]
    fn a_bracket_leads_to_the_one_that_belongs_to_it() {
        let mut on = On::new(&JSON);
        assert_eq!(on.at("%"), (8, 0));
        assert_eq!(on.at("%"), (0, 0));
        assert_eq!(on.at("jj%"), (6, 2), "the first one of the line");
        assert_eq!(on.at("%"), (2, 10));
        assert_eq!(on.at("5G^%"), (4, 4), "one in a string is text");
        assert_eq!(on.at("j%"), (5, 26));
        assert_eq!(on.copies("ggjj$y%"), JSON[2..7].join("\n")[10..].trim_end_matches(',').to_string());
        // quotes that are not in pairs: all brackets count
        assert_eq!(On::new(&["it\" (is) so"]).at("%"), (0, 7));
        assert_eq!(On::new(&["(never closed"]).at("%"), (0, 0));
    }

    #[test]
    fn a_selection_takes_characters_lines_or_columns() {
        let mut on = On::new(&JSON);
        assert_eq!(on.copies("jwwvey"), "event");
        assert_eq!(on.at(""), (1, 3), "the cursor is where it began");
        assert!(on.caret.selection.is_none());
        assert_eq!(on.copies("vjy"), "event\": \"order.updated\",\n  \"d");
        assert_eq!(on.copies("Vjy"), JSON[1..3].join("\n"));
        assert_eq!(on.copies("Vky"), JSON[0..2].join("\n"), "upwards too");
        // the other end, and another kind of selection
        assert_eq!(on.copies("gg02jwwveohy"), "\"data");
        assert_eq!(on.copies("wvVy"), JSON[2]);
        // v again ends it, and so does Esc, which then leaves
        assert_eq!(on.press("vlv"), Did::Moved);
        assert!(on.caret.selection.is_none());
        assert_eq!(on.press("vl<Esc>"), Did::Moved);
        assert!(on.caret.selection.is_none());
        assert_eq!(on.press("<Esc>"), Did::Leave);
        // Enter copies it as well
        assert_eq!(on.copies("gg0jwwve<Enter>"), "event");
        assert_eq!(on.press("<Enter>"), Did::Enter);
        // a block
        let mut on = On::new(&["id   name", "1    Ada", "", "22   日本", "333"]);
        assert_eq!(on.copies("5l<C-v>jl$y"), "name\nAda");
        assert_eq!(on.copies("gg0j5l<C-v>klllly"), "name\nAda");
        assert_eq!(on.copies("gg0<C-v>4jly"), "id\n1 \n\n22\n33");
        assert_eq!(on.copies("gg05l<C-v>3jy"), "na\nAd\n\n日", "as wide as the character it is on");
    }

    #[test]
    fn y_copies_what_a_motion_goes_over() {
        let mut on = On::new(&JSON);
        assert_eq!(on.copies("jyy"), JSON[1]);
        assert_eq!(on.copies("2yy"), JSON[1..3].join("\n"));
        assert_eq!(on.copies("yj"), JSON[1..3].join("\n"));
        assert_eq!(on.copies("yk"), JSON[0..2].join("\n"));
        assert_eq!(on.at(""), (0, 0));
        assert_eq!(on.copies("yG"), JSON.join("\n"));
        assert_eq!(on.copies("ggjwwyw"), "event");
        assert_eq!(on.copies("y$"), "event\": \"order.updated\",");
        assert_eq!(on.copies("ye"), "event");
        assert_eq!(on.copies("y3l"), "eve");
        assert_eq!(on.copies("yl"), "e");
        assert_eq!(on.copies("$yl"), ",");
        assert_eq!(on.copies("yh"), "\"");
        assert_eq!(on.copies("y^"), &JSON[1][2..25]);
        // the last word of a line, and of the text
        assert_eq!(on.copies("4G$byw"), "4711");
        assert_eq!(on.copies("4G0EEyW"), ",");
        assert_eq!(on.copies("8G0WWyw"), "true");
        assert_eq!(on.copies("Gyw"), "}");
        assert_eq!(on.copies("7G0yb"), "\"]", "not the line break before it");
        let mut on = On::new(&["one two", "  three"]);
        assert_eq!(on.copies("wyw"), "two");
        assert_eq!(on.copies("gg0y2w"), "one two");
        assert_eq!(on.copies("gg0y3w"), "one two\n  three");
        assert_eq!(on.copies("Gwyw"), "three");
        assert_eq!(on.press("gg0yh"), Did::Moved, "nothing before the first character");
        assert_eq!(on.press("Y"), Did::CopyAll);
        // it waits for what to copy, and says so
        on.press("y");
        assert_eq!(on.caret.waits().map(|(keys, _)| keys), Some("y".into()));
        on.press("2");
        assert_eq!(on.press("i"), Did::Moved);
        assert_eq!(on.caret.waits().map(|(keys, _)| keys), Some("2yi".into()));
        assert_eq!(on.press("<Esc>"), Did::Moved);
        assert_eq!(on.press("<Esc>"), Did::Leave);
    }

    #[test]
    fn words_quotes_and_brackets_are_taken_whole() {
        let mut on = On::new(&JSON);
        assert_eq!(on.copies("jwwllyiw"), "event");
        assert_eq!(on.at(""), (1, 3));
        assert_eq!(on.copies("yiW"), "\"event\":");
        assert_eq!(on.copies("yi\""), "event");
        assert_eq!(on.copies("ya\""), "\"event\"");
        assert_eq!(on.copies("0yi\""), "event", "the next ones of the line");
        assert_eq!(on.copies("$hyi\""), "order.updated");
        assert_eq!(on.copies("5G$bbbyi("), "left side");
        assert_eq!(on.copies("ya("), "(left side)");
        assert_eq!(on.copies("4GWyi{"), JSON[3..6].join("\n"));
        assert_eq!(on.copies("4GWya{"), JSON[2..7].join("\n")[10..].trim_end_matches(',').to_string());
        assert_eq!(on.copies("5G$bbbyi{"), JSON[3..6].join("\n"), "around the string");
        assert_eq!(on.copies("6G0f[lyi["), "\"new\", \"paid\"");
        assert_eq!(on.copies("6G0f]yi["), "\"new\", \"paid\"", "on its end");
        assert_eq!(on.copies("ggyi{"), JSON[1..8].join("\n"));
        // selected first, then copied; and a word with the blanks after it
        assert_eq!(on.copies("5G0WWllvi\"y"), "leave at the door (left side)");
        assert_eq!(on.copies("yaw"), "leave ");
        // JSON in a string
        let mut on = On::new(&[r#"{"message": "{\"a\": [1, 2]}", "b": 1}"#]);
        assert_eq!(on.copies("f1yi["), "1, 2");
        assert_eq!(on.copies("0f1yi{"), r#"\"a\": [1, 2]"#);
        assert_eq!(on.at("0f\\%"), (0, 26), "the string's array");
        assert_eq!(On::new(&["one two"]).copies("$yaw"), " two");
        assert_eq!(On::new(&[r#""say \"hi\"" "#]).copies("yi\""), r#"say \"hi\""#);
        // nothing of the kind here
        assert_eq!(On::new(&["no brackets"]).press("yi["), Did::Moved);
        assert_eq!(On::new(&["\"\""]).press("yi\""), Did::Moved);
        assert_eq!(On::new(&[""]).press("yiw"), Did::Moved);
    }

    #[test]
    fn a_long_line_is_gone_through_by_its_rows_when_it_does_not_fit() {
        let long = "word ".repeat(60);
        let mut on = On::sized(&["first", &long, "last"], 20, 5);
        assert_eq!(on.at("j"), (1, 0));
        assert_eq!(on.at("j"), (1, 20), "taller than the box: a row on");
        let last = on.page.parts(1).len() - 1;
        assert_eq!(on.at(&"j".repeat(last - 1)).0, 1);
        assert_eq!(on.view.top, Top { line: 1, part: last - 4 });
        assert_eq!(on.at("j").0, 2);
        assert_eq!(on.at("k").0, 1);
        // one that fits is one step, on however many rows it is
        let mut on = On::sized(&["first", &long, "last"], 80, 5);
        assert_eq!(on.at("jj"), (2, 0));
        assert_eq!(on.at("kk"), (0, 0));
    }

    #[test]
    fn pages_move_the_view_and_the_cursor() {
        let lines: Vec<String> = (0..50).map(|i| format!("line {i}")).collect();
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        let mut on = On::sized(&lines, 40, 10);
        assert_eq!((on.at("3l<C-d>"), on.view.top.line), ((5, 3), 5));
        assert_eq!((on.at("<PgDn>"), on.view.top.line), ((14, 3), 14));
        assert_eq!((on.at("<C-u>"), on.view.top.line), ((9, 3), 9));
        assert_eq!((on.at("<PgUp>"), on.view.top.line), ((0, 3), 0));
        assert_eq!((on.at("<C-f><C-b>"), on.view.top.line), ((0, 3), 0));
        // at an end the cursor goes the rest
        assert_eq!((on.at("G<C-d>"), on.view.top.line), ((49, 3), 40));
        // the view alone, which takes the cursor along at its edge
        assert_eq!((on.at("gg0<C-e><C-e>"), on.view.top.line), ((2, 0), 2));
        assert_eq!((on.at("<C-y>"), on.view.top.line), ((2, 0), 1));
        assert_eq!(on.at("L"), (10, 0));
        assert_eq!(on.at("H"), (1, 0));
        assert_eq!(on.at("M"), (5, 0));
        // selected across pages
        assert_eq!(on.copies("ggV<PgDn>y"), lines[..10].join("\n"));
    }

    #[test]
    fn what_a_list_cuts_is_copied_whole() {
        let mut on = On::new(&[]);
        let lines = ["↓ text  {", "    \"image\": \"abcd…", "  … Enter shows all of it"];
        on.page.rows = vec![lines.map(String::from).to_vec()];
        let whole = |lead: usize, text: &str, cut: Option<usize>| Whole { lead, text: text.into(), cut, rest: false };
        let mut rest = whole(2, "  \"last\": 1\n}", None);
        rest.rest = true;
        on.page.whole = Some(vec![
            whole(0, "↓ text  {", None),
            whole(2, "  \"image\": \"abcdefgh\"", Some("    \"image\": \"abcd".len())),
            rest,
        ]);
        assert_eq!(on.copies("Vjjy"), "↓ text  {\n  \"image\": \"abcdefgh\"\n  \"last\": 1\n}");
        assert_eq!(on.copies("jyy"), "  \"image\": \"abcdefgh\"");
        assert_eq!(on.copies("wwyw"), "image");
        assert_eq!(on.copies("wwly$"), "abcdefgh\"", "to the end of the line as it is");
        assert_eq!(on.copies("yl"), "a");
        assert_eq!(on.copies("0v2ly"), " ", "without the list's indent");
    }

    #[test]
    fn the_mouse_puts_it_and_selects() {
        let long = "word ".repeat(10);
        let mut on = On::sized(&["first line", &long, "last"], 20, 5);
        on.caret.mouse(3, 0, false, &mut on.page, &on.view);
        assert_eq!(on.at(""), (0, 3));
        on.caret.mouse(8, 0, true, &mut on.page, &on.view);
        assert_eq!(on.copies("y"), "st lin");
        // on the second row of a line that wraps, and past the end of the text
        on.caret.mouse(4, 2, false, &mut on.page, &on.view);
        assert_eq!(on.at(""), (1, 22));
        on.caret.mouse(90, 90, false, &mut on.page, &on.view);
        assert_eq!(on.at(""), (2, 3));
        on.caret.mouse(7, 0, false, &mut on.page, &on.view);
        on.caret.select_word(&mut on.page);
        assert_eq!(on.copies("y"), "line");
    }

    /// What is drawn: `[` before the cursor's cell, `^` under a selected one.
    fn drawn(on: &mut On, depth: Depth) -> Vec<String> {
        let theme = Theme::new(Palette::Dark, depth);
        let (width, height) = (on.page.width as u16, on.view.height as u16);
        let mut buf = Buffer::empty(Rect::new(0, 0, width, height));
        let marks = on.caret.marks(&mut on.page, &mut on.view);
        let (mut y, mut row, mut skip) = (0, on.view.top.line, on.view.top.part);
        while row < on.page.rows.len() && y < height {
            for (k, (line, part)) in on.page.parts(row).into_iter().enumerate().skip(skip) {
                let text = wrap::Text::from_line(&Line::raw(on.page.rows[row][line].clone()));
                let drawn = text.part(&part);
                draw_line(&mut buf, 0, y, width, &drawn, Style::default());
                let at = Drawn { row: Top { line: row, part: k }, line, part, drawn: &drawn };
                marks.paint(&mut buf, (0, y), width, &at, &theme);
                y += 1;
            }
            (row, skip) = (row + 1, 0);
        }
        let plain = Buffer::empty(Rect::new(0, 0, 1, 1))[(0, 0)].clone();
        let (mut selected, mut cursor) = (plain.clone(), plain.clone());
        theme.mark_text(&mut selected, false);
        theme.mark_text(&mut cursor, true);
        let of = |c: &ratatui::buffer::Cell| (c.fg, c.bg, c.modifier);
        let mark = |c: &ratatui::buffer::Cell| match of(c) {
            m if m == of(&cursor) => 'C',
            m if m == of(&selected) => 's',
            m if m == of(&plain) => '.',
            _ => '?',
        };
        (0..height).map(|y| (0..width).map(|x| mark(&buf[(x, y)])).collect()).collect()
    }

    #[test]
    fn the_cursor_and_the_selection_are_marked() {
        for depth in [Depth::TrueColor, Depth::Ansi256, Depth::Ansi16] {
            let mut on = On::sized(&["one two three", "", "日本 x"], 9, 5);
            assert_eq!(drawn(&mut on, depth), ["C........", ".........", ".........", ".........", "........."]);
            on.press("wv");
            // "one two", then "three" two columns in
            on.press("w");
            assert_eq!(drawn(&mut on, depth), ["....sss..", "..C......", ".........", ".........", "........."]);
            // an empty line that is selected shows that; a wide character is marked whole
            on.press("jj0l");
            assert_eq!(drawn(&mut on, depth), ["....sss..", "..sssss..", "s........", "ssCC.....", "........."]);
            on.press("<Esc>V");
            assert_eq!(drawn(&mut on, depth)[3], "ssCCss...");
            // a block over the columns of the rows that one line takes
            on.press("<Esc>gg05l<C-v>jj");
            assert_eq!(drawn(&mut on, depth), [".....s...", ".........", ".........", ".....C...", "........."]);
        }
        // on a blank where the row ends: at its end
        let mut on = On::sized(&["one two three"], 7, 3);
        on.press("7l");
        assert_eq!(drawn(&mut on, Depth::TrueColor), ["......C", ".......", "......."]);
        // without colors both turn a cell around, and the cursor in a selection turns it back
        let mut on = On::sized(&["abc"], 5, 1);
        let mut cells = |keys: &str| {
            on.press(keys);
            drawn(&mut on, Depth::Mono)
        };
        assert_eq!(cells("l"), [".C..."]);
        assert_eq!(cells("vh"), [".C..."]);
    }

    /// Any keys in any text: the cursor stays on a character of it and on the box, and what is
    /// copied is in the text.
    #[test]
    fn any_keys_in_any_text() {
        let mut seed = 0x2545_F491_4F6C_DD1D_u64;
        let mut next = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        let words = [
            "{",
            "}",
            "[\"a\"",
            "]",
            "\"key\": ",
            "日本語",
            "e\u{301}",
            "👩\u{200d}👧",
            "\u{200b}",
            " ",
            "  ",
            "\\\"",
            "'",
            "(x)",
            "1234567890",
            "<b>",
            "नमस्ते",
        ];
        let keys = [
            "h", "j", "k", "l", "w", "b", "e", "W", "B", "E", "0", "^", "$", "g", "G", "%", "H", "M", "L", "v", "V",
            "<C-v>", "o", "y", "Y", "<Esc>", "<Enter>", "f", "t", "F", "T", ";", ",", "i", "a", "\"", "{", "(", "2",
            "7", "<C-d>", "<C-u>", "<PgDn>", "<PgUp>", "<C-e>", "<C-y>", "<Home>", "<End>", "<Up>", "<Down>",
        ];
        for round in 0..400 {
            let rows: Vec<Vec<String>> = (0..next(8))
                .map(|_| (0..1 + next(3)).map(|_| (0..next(12)).map(|_| words[next(words.len())]).collect()).collect())
                .collect();
            let mut on = On::sized(&[], 1 + next(24), 1 + next(8));
            on.page.rows = rows.clone();
            let text = rows.iter().flatten().cloned().collect::<Vec<_>>().join("\n");
            let mut pressed = String::new();
            for _ in 0..60 {
                let key = keys[next(keys.len())];
                pressed.push_str(key);
                if rows.is_empty() {
                    // (a box without a row has no cursor)
                    break;
                }
                on.copied.clear();
                on.press(key);
                let Place { row, line, at } = on.caret.at;
                let line = &rows[row][line];
                assert!(at == 0 || at < line.len(), "{round} {pressed}: {at} in {line:?}");
                assert!(line.is_char_boundary(at), "{round} {pressed}");
                assert!(clusters(line).any(|(b, ..)| b == at) || line.is_empty(), "{round} {pressed}: {at} {line:?}");
                for copied in &on.copied {
                    let whole = copied.lines().all(|l| text.contains(l));
                    assert!(whole, "{round} {pressed}: {copied:?}");
                }
                let height = on.view.height;
                let (row, _) = on_screen(&mut on.page, on.caret.at);
                let y = over(&mut on.page, height, |l| l.rows_above(on.view.top, row));
                assert!(row >= on.view.top && y < height, "{round} {pressed}: {row:?} from {:?}", on.view.top);
                drawn(&mut on, Depth::TrueColor);
            }
        }
    }
}
