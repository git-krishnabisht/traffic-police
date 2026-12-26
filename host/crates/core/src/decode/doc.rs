//! Styled text lines shared by all body viewers, the characters a screen can show, and the limits
//! on how many lines a body makes.

use std::borrow::Cow;
use std::fmt::Write as _;

/// Text as a screen can show it: a tab is four spaces (stack traces start their lines with one),
/// a carriage return goes, and another control character (an escape sequence an app logged or
/// downloaded) is `�`, since a terminal would act on it. Line ends stay. Copies and saved files
/// keep the text as it was.
pub fn shown(text: &str) -> Cow<'_, str> {
    if may_have_controls(text.as_bytes()) { clean(text, "\n") } else { Cow::Borrowed(text) }
}

/// [`shown`], on one line: a line end is a space.
#[inline]
pub fn shown_line(text: &str) -> Cow<'_, str> {
    if may_have_controls(text.as_bytes()) { clean(text, " ") } else { Cow::Borrowed(text) }
}

fn clean<'a>(text: &'a str, line_end: &str) -> Cow<'a, str> {
    let unshown = |c: char| c.is_control() && !(c == '\n' && line_end == "\n");
    if !text.contains(unshown) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 16);
    for c in text.chars() {
        match c {
            '\t' => out.push_str("    "),
            '\r' => {}
            '\n' => out.push_str(line_end),
            c if c.is_control() => out.push('\u{fffd}'),
            c => out.push(c),
        }
    }
    Cow::Owned(out)
}

/// Whether a byte in it can start a control character: one below the space, DEL, or the first of
/// the two that make U+0080 to U+009F (and ©, é's neighbours: not certain, but rare). Blocks
/// without a branch in them, so a line of megabytes costs little; and nothing to set up for the few
/// bytes that most pieces of a line are.
#[inline]
fn may_have_controls(bytes: &[u8]) -> bool {
    let starts_one = |c: u8| (c < 0x20) | (c == 0x7f) | (c == 0xc2);
    let (blocks, rest) = bytes.as_chunks::<64>();
    rest.iter().any(|&c| starts_one(c)) || blocks.iter().any(|b| b.iter().fold(false, |any, &c| any | starts_one(c)))
}

/// Token kinds a viewer can color.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tok {
    Plain,
    Punct,
    Key,
    Str,
    Num,
    Bool,
    Null,
    Tag,
    Attr,
    AttrValue,
    Comment,
    /// Protobuf field numbers, form keys, multipart part titles.
    Field,
    /// Secondary information (sizes, counts, notes).
    Meta,
    Error,
}

/// One line of text with styled byte ranges. Unstyled ranges render as [`Tok::Plain`]. Its text
/// is [`shown_line`] of what it was made from, so what is measured, searched and drawn is the same.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StyledLine {
    pub text: String,
    /// `(start, end, tok)` byte ranges into `text`, in order, non-overlapping.
    pub spans: Vec<(u32, u32, Tok)>,
}

impl StyledLine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn plain(text: impl Into<String>) -> Self {
        let mut text = text.into();
        if let Cow::Owned(shown) = shown_line(&text) {
            text = shown;
        }
        StyledLine { text, spans: Vec::new() }
    }

    pub fn styled(text: impl Into<String>, tok: Tok) -> Self {
        let mut l = StyledLine::new();
        l.push(&text.into(), tok);
        l
    }

    #[inline]
    pub fn push(&mut self, s: &str, tok: Tok) -> &mut Self {
        let start = self.text.len() as u32;
        self.text.push_str(&shown_line(s));
        let end = self.text.len() as u32;
        if tok != Tok::Plain && end > start {
            self.spans.push((start, end, tok));
        }
        self
    }

    /// Two spaces a level of nesting, up to [`MAX_INDENT`] levels: a deeper line goes no further
    /// and says its depth there (`40› `).
    pub fn indent(&mut self, depth: usize) -> &mut Self {
        self.text.reserve(2 * depth.min(MAX_INDENT) + 24);
        if depth <= MAX_INDENT {
            self.text.push_str(&SPACES[..2 * depth]);
            return self;
        }
        // the digits, `›` and a space
        let mark = depth.ilog10() as usize + 3;
        self.text.push_str(&SPACES[..SPACES.len().saturating_sub(mark)]);
        let start = self.text.len() as u32;
        let _ = write!(self.text, "{depth}› ");
        self.spans.push((start, self.text.len() as u32, Tok::Meta));
        self
    }

    /// The pieces of this line with their token kinds, gaps filled with [`Tok::Plain`].
    pub fn pieces(&self) -> Vec<(&str, Tok)> {
        let mut out = Vec::with_capacity(self.spans.len() * 2 + 1);
        let mut pos = 0usize;
        for &(s, e, tok) in &self.spans {
            let (s, e) = (s as usize, e as usize);
            if s > pos {
                out.push((&self.text[pos..s], Tok::Plain));
            }
            out.push((&self.text[s..e], tok));
            pos = e;
        }
        if pos < self.text.len() {
            out.push((&self.text[pos..], Tok::Plain));
        }
        out
    }
}

/// Split plain text into lines (of `\r\n` too), dropping a final empty line; within the default
/// [`Budget`].
pub fn text_lines(s: &str) -> Vec<StyledLine> {
    text_lines_in(s, &mut Budget::default())
}

/// [`text_lines`] within `budget`.
pub fn text_lines_in(s: &str, budget: &mut Budget) -> Vec<StyledLine> {
    let mut v = Vec::new();
    for l in s.split('\n') {
        // not made at all when it cannot fit; as shown it can be longer (tabs)
        let line = (l.len() <= budget.room()).then(|| StyledLine::plain(l));
        let Some(line) = line.filter(|l| budget.take(l.text.len())) else {
            budget.spend();
            v.push(cut_line());
            return v;
        };
        v.push(line);
    }
    if v.last().is_some_and(|l| l.text.is_empty()) {
        v.pop();
    }
    v
}

/// Nesting shown as indentation, at most: two columns a level, so 64 columns. Up to 0.5.1 every
/// level indented further, and 255 KB of `<a>` (85,000 levels) made 7 GB of spaces.
pub const MAX_INDENT: usize = 32;

/// The indentation of a line that deep. (Until 2026-12-26 a line got its spaces one at a time,
/// which took more of the time of a nested body than anything else.)
const SPACES: &str = match std::str::from_utf8(&[b' '; 2 * MAX_INDENT]) {
    Ok(spaces) => spaces,
    Err(_) => unreachable!(),
};
/// The most lines a formatter makes of one body.
pub const MAX_LINES: usize = 1_000_000;
/// The most text a formatter makes of one body, its lines added up (in bytes).
pub const MAX_TEXT: usize = 64 << 20;

/// What a formatter may still make of one body: lines, and bytes of text. A body of short lines
/// or of deep nesting makes many times its size in lines (each line costs about 50 bytes besides
/// its text); past the budget the rest is left out, and the last line, [`cut_line`], says so.
/// Bodies in parts (multipart) share one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    lines: usize,
    text: usize,
    spent: bool,
}

impl Default for Budget {
    fn default() -> Self {
        Budget::new(MAX_LINES, MAX_TEXT)
    }
}

impl Budget {
    pub fn new(lines: usize, text: usize) -> Budget {
        Budget { lines, text, spent: false }
    }

    /// Room for one more line of `len` bytes. Once a line does not fit the budget is spent, and
    /// no later line fits either (even a shorter one), so a body is cut in one place.
    pub fn take(&mut self, len: usize) -> bool {
        if self.spent || self.lines == 0 || len > self.text {
            self.spent = true;
            return false;
        }
        self.lines -= 1;
        self.text -= len;
        true
    }

    /// Bytes of text still allowed (a formatter can check a long line before it makes it).
    pub fn room(&self) -> usize {
        if self.spent { 0 } else { self.text }
    }

    /// Spends what is left: the formatter stops here.
    pub fn spend(&mut self) {
        self.spent = true;
    }

    /// Whether a line did not fit: what was made ends where it stopped.
    pub fn spent(&self) -> bool {
        self.spent
    }
}

/// The last line of a body whose [`Budget`] ran out.
pub fn cut_line() -> StyledLine {
    StyledLine::styled("… the rest is not shown: a view holds 1,000,000 lines and 64 MB of text at most", Tok::Meta)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What an app sends or logs never acts on the terminal, wherever a line gets its text.
    #[test]
    fn a_screen_never_gets_a_control_character() {
        assert_eq!(shown("plain"), "plain");
        assert!(matches!(shown("a\nb © é"), Cow::Borrowed(_)), "nothing to change, nothing copied");
        assert_eq!(shown("FATAL\n\tat a.B(C.kt:1)"), "FATAL\n    at a.B(C.kt:1)");
        assert_eq!(shown("a\r\nb\u{1b}[32mgreen"), "a\nb\u{fffd}[32mgreen");
        // DEL, and the one-character forms of ESC [ and ESC ] that some terminals take
        assert_eq!(shown("\u{7f}\u{9b}2J\u{9d}0;t\u{9c}"), "\u{fffd}\u{fffd}2J\u{fffd}0;t\u{fffd}");
        assert_eq!(shown_line("one\r\ntwo\tthree"), "one two    three");
        // past the first block of bytes too
        assert_eq!(shown(&format!("{}\u{7}", "x".repeat(200))), format!("{}\u{fffd}", "x".repeat(200)));

        let mut l = StyledLine::plain("a\tb");
        l.push("\u{1b}]52;c;eA==\u{7}", Tok::Str).push("\r", Tok::Num).push("c", Tok::Plain);
        assert_eq!(l.text, "a    b\u{fffd}]52;c;eA==\u{fffd}c");
        assert_eq!(l.pieces()[1], ("\u{fffd}]52;c;eA==\u{fffd}", Tok::Str), "styles stay on their text");
        assert_eq!(l.pieces().len(), 3);
        assert_eq!(StyledLine::styled("x\ny", Tok::Meta).text, "x y");
        let lines = text_lines("a\r\n\tb\n\u{1b}c\n");
        assert_eq!(lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(), ["a", "    b", "\u{fffd}c"]);
        // tabs count as the spaces they become
        let mut budget = Budget::new(10, 8);
        assert_eq!(text_lines_in("\t\t\n\t", &mut budget).len(), 2);
        let mut budget = Budget::new(10, 7);
        assert_eq!(text_lines_in("\t\t", &mut budget), [cut_line()]);
    }

    #[test]
    fn deep_lines_stop_at_the_indent_limit_and_say_how_deep() {
        let mut l = StyledLine::new();
        l.indent(3).push("x", Tok::Plain);
        assert_eq!(l.text, "      x");
        let mut l = StyledLine::new();
        l.indent(MAX_INDENT).push("x", Tok::Plain);
        assert_eq!(l.text.len(), 2 * MAX_INDENT + 1);
        let mut l = StyledLine::new();
        l.indent(40).push("x", Tok::Plain);
        assert_eq!(l.text, format!("{}40› x", " ".repeat(60)));
        assert_eq!(l.pieces()[1], ("40› ", Tok::Meta));
        let mut l = StyledLine::new();
        l.indent(85_000);
        assert_eq!(l.text.chars().count(), 2 * MAX_INDENT, "{:?}", l.text);
    }

    #[test]
    fn text_lines_stop_at_the_budget_and_say_so() {
        assert_eq!(text_lines("a\r\nb\n").len(), 2);
        let mut budget = Budget::new(3, 100);
        let lines = text_lines_in(&"x\n".repeat(10), &mut budget);
        assert!(budget.spent());
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[3], cut_line());
        // by text too, and nothing after the first line that does not fit
        let mut budget = Budget::new(100, 10);
        let lines = text_lines_in("12345\n123456789\nab", &mut budget);
        assert_eq!(lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(), ["12345", &cut_line().text]);
        assert!(!budget.take(1));
        // a million empty lines (about 50 MB of lines from 1 MB) stop at the default budget
        let lines = text_lines(&"\n".repeat(1 << 20));
        assert_eq!(lines.len(), MAX_LINES + 1);
        assert_eq!((MAX_LINES, MAX_TEXT), (1_000_000, 64 << 20), "as cut_line says");
    }
}
