//! Text in cells: the columns it takes, cutting it to a width, and drawing it.
//!
//! A terminal gives its columns to grapheme clusters: an accent, a vowel sign or a joined emoji
//! goes into the cell of the character before it. So everything here counts clusters, and what a
//! line measures is what it takes when it is drawn (until 0.5.2 each `char` had a cell of its own,
//! and the text after a mark was drawn a column further than it was measured). A control
//! character takes one column and never reaches a cell, where the terminal would act on it: what
//! an app sends goes through [`shown`](traffic_police_core::decode::doc::shown) first, and
//! [`draw_line`] makes sure.

use ratatui::buffer::{Buffer, CellWidth};
use ratatui::style::Style;
use ratatui::text::Line;
use unicode_segmentation::UnicodeSegmentation;

/// The clusters of `text`: the byte each one starts at, the cluster, and its columns (none for
/// one that shows nothing, as a zero-width space).
pub fn clusters(text: &str) -> Clusters<'_> {
    Clusters { text, at: 0 }
}

#[derive(Debug, Clone)]
pub struct Clusters<'a> {
    text: &'a str,
    at: usize,
}

impl<'a> Iterator for Clusters<'a> {
    type Item = (usize, &'a str, usize);

    fn next(&mut self) -> Option<Self::Item> {
        let at = self.at;
        let bytes = self.text.as_bytes();
        let first = *bytes.get(at)?;
        // an ASCII character before another one (or at the end) is a cluster of its own: what
        // joins it would be a character of more bytes
        let len = if first.is_ascii() && bytes.get(at + 1).is_none_or(u8::is_ascii) {
            1
        } else {
            self.text[at..].graphemes(true).next().map_or(1, str::len)
        };
        self.at = at + len;
        let cluster = &self.text[at..self.at];
        let cols = if len == 1 || is_control(cluster) { 1 } else { usize::from(cluster.cell_width()) };
        Some((at, cluster, cols))
    }
}

fn is_control(cluster: &str) -> bool {
    cluster.starts_with(char::is_control)
}

/// The columns `text` takes when it is drawn.
pub fn cols(text: &str) -> usize {
    if text.is_ascii() { text.len() } else { clusters(text).map(|(_, _, w)| w).sum() }
}

/// The columns a line takes when it is drawn.
pub fn line_cols(line: &Line<'_>) -> usize {
    line.spans.iter().map(|s| cols(&s.content)).sum()
}

/// `text` within `width` columns: cut at the end, which `…` then says.
pub fn truncate(text: &str, width: usize) -> String {
    let (mut used, mut cut) = (0, 0);
    for (at, cluster, w) in clusters(text) {
        if used + w > width {
            return format!("{}…", &text[..cut]);
        }
        used += w;
        if used < width {
            cut = at + cluster.len();
        }
    }
    text.to_string()
}

/// `text` within `width` columns: cut at the start, for what says more at its end (a path, a
/// process name).
pub fn truncate_start(text: &str, width: usize) -> String {
    let mut over = cols(text);
    if over <= width {
        return text.to_string();
    }
    for (at, _, w) in clusters(text) {
        if over < width {
            return format!("…{}", &text[at..]);
        }
        over -= w;
    }
    "…".into()
}

/// `text` within `width` columns: cut in the middle, for what is known by its start and told
/// apart by its end (the names of a pool's threads).
pub fn truncate_middle(text: &str, width: usize) -> String {
    if cols(text) <= width {
        return text.to_string();
    }
    let (room, mut used, mut cut) = (width.saturating_sub(1) / 3, 0, 0);
    for (at, cluster, w) in clusters(text) {
        if used + w > room {
            break;
        }
        (used, cut) = (used + w, at + cluster.len());
    }
    format!("{}{}", &text[..cut], truncate_start(&text[cut..], width - used))
}

/// `text` in exactly `width` columns: filled up with spaces, or [`truncate`]d.
pub fn pad(text: &str, width: usize) -> String {
    fill_up(truncate(text, width), width)
}

/// `text` at the right end of `width` columns, or [`truncate`]d.
pub fn right(text: &str, width: usize) -> String {
    let text = truncate(text, width);
    " ".repeat(width.saturating_sub(cols(&text))) + &text
}

/// [`pad`], cut at the start ([`truncate_start`]).
pub fn pad_start(text: &str, width: usize) -> String {
    fill_up(truncate_start(text, width), width)
}

fn fill_up(mut text: String, width: usize) -> String {
    text.extend(std::iter::repeat_n(' ', width.saturating_sub(cols(&text))));
    text
}

/// Draws `line` from column `x` on, at most `width` columns of it.
pub fn draw_line(buf: &mut Buffer, x: u16, y: u16, width: u16, line: &Line<'_>, base: Style) {
    let mut at = x;
    let end = x + width;
    for span in &line.spans {
        let style = base.patch(line.style).patch(span.style);
        for (_, cluster, w) in clusters(&span.content) {
            let w = w as u16;
            if w == 0 {
                continue;
            }
            if at + w > end {
                return;
            }
            let symbol = match cluster {
                "\t" => " ",
                c if is_control(c) => "\u{fffd}",
                c => c,
            };
            for k in 0..w {
                // the cells a wide cluster covers hold nothing of their own
                if let Some(cell) = buf.cell_mut((at + k, y)) {
                    cell.set_symbol(if k == 0 { symbol } else { "" }).set_style(style);
                }
            }
            at += w;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::layout::Rect;
    use ratatui::text::Span;

    fn drawn(text: &str, width: u16) -> Vec<String> {
        let mut buf = Buffer::empty(Rect::new(0, 0, width, 1));
        draw_line(&mut buf, 0, 0, width, &Line::from(Span::raw(text)), Style::default());
        (0..width).map(|x| buf[(x, 0)].symbol().to_string()).collect()
    }

    #[test]
    fn clusters_take_the_columns_a_terminal_gives_them() {
        for (text, want) in [
            ("abc", 3),
            ("e\u{301}t", 2),
            ("日本", 4),
            ("👩\u{200d}👩\u{200d}👧!", 3),
            ("🇮🇳🇯🇵", 4),
            ("a\u{200b}b", 2),
            ("नमस्ते", 4),
            ("a\u{1b}b\r\n", 5),
        ] {
            assert_eq!(cols(text), want, "{text:?}");
            // drawn, it takes as many
            let cells = drawn(&format!("{text}|"), 20);
            assert_eq!(cells.iter().position(|c| c == "|"), Some(want), "{text:?}: {cells:?}");
        }
        assert_eq!(drawn("e\u{301}t", 3), ["e\u{301}", "t", " "]);
        assert_eq!(drawn("👩\u{200d}👧x", 4), ["👩\u{200d}👧", "", "x", " "]);
        // half of a wide character is not drawn
        assert_eq!(drawn("a日", 2), ["a", " "]);
    }

    #[test]
    fn a_control_character_is_drawn_as_a_mark() {
        assert_eq!(
            drawn("a\tb\u{1b}[\u{7f}\u{9b}\n", 8),
            ["a", " ", "b", "\u{fffd}", "[", "\u{fffd}", "\u{fffd}", "\u{fffd}"]
        );
    }

    #[test]
    fn cutting_keeps_whole_clusters_and_the_width() {
        assert_eq!(truncate("abcdef", 6), "abcdef");
        assert_eq!(truncate("abcdefg", 6), "abcde…");
        assert_eq!(truncate("日本語", 5), "日本…");
        assert_eq!(truncate("日本語", 4), "日…");
        assert_eq!(truncate("e\u{301}e\u{301}e\u{301}", 2), "e\u{301}…");
        assert_eq!(truncate("", 0), "");
        assert_eq!(truncate_start("com.google.android.gms.persistent", 12), "….persistent");
        assert_eq!(truncate_start("short", 12), "short");
        assert_eq!(truncate_start("日本語", 5), "…本語");
        assert_eq!(truncate_start("日本語", 4), "…語");
        assert_eq!(pad("ab", 4), "ab  ");
        assert_eq!(pad("日本語", 4), "日… ");
        assert_eq!(pad_start("com.google.android.gms.persistent", 14), "…ms.persistent");
        assert_eq!(pad_start("system_server", 14), "system_server ");
        assert_eq!(truncate_middle("DefaultDispatcher-worker-12", 17), "Defau…r-worker-12");
        assert_eq!(truncate_middle("main", 17), "main");
        for w in 1..12 {
            for text in [
                "com.example.shop",
                "日本語のテキスト",
                "e\u{301}\u{301}abc\u{200b}defghijkl",
                "👩\u{200d}👧👩\u{200d}👧x👧👧👧",
            ] {
                assert!(cols(&truncate(text, w)) <= w, "{text:?} in {w}");
                assert!(cols(&truncate_middle(text, w)) <= w, "{text:?} in {w}");
                assert!(cols(&truncate_start(text, w)) <= w, "{text:?} in {w}, from its end");
                assert_eq!((cols(&pad(text, w)), cols(&pad_start(text, w))), (w, w), "{text:?} padded to {w}");
            }
        }
    }
}
