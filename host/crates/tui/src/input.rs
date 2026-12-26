//! One-line inputs (the filters, the search, jq, the prompts, the command palette, the rule
//! form's fields): a paste into one, and the part of a long one that shows.

use std::ops::Range;

use tui_input::Input;

use crate::cells::{clusters, cols};

/// Puts `text` in at the cursor, as if typed at once, without its control characters: the line
/// end a copied line comes with would otherwise be Enter.
pub fn insert(input: &mut Input, text: &str) {
    let text: String = text.chars().filter(|c| !c.is_control()).collect();
    if text.is_empty() {
        return;
    }
    let at = cursor_byte(input);
    let value = input.value();
    let cursor = input.cursor() + text.chars().count();
    *input = Input::new(format!("{}{text}{}", &value[..at], &value[at..])).with_cursor(cursor);
}

/// The bytes of the input's text that show in `width` columns with the cursor among them, and
/// the cursor's column there: all of a short text, else the end of what is before the cursor.
pub fn window(input: &Input, width: usize) -> (Range<usize>, usize) {
    let (value, at) = (input.value(), cursor_byte(input));
    let mut col = cols(&value[..at]);
    let mut from = 0;
    // the cursor takes a column too
    for (b, cluster, w) in clusters(&value[..at]) {
        if col < width.max(1) {
            break;
        }
        col -= w;
        from = b + cluster.len();
    }
    let mut room = width;
    let mut to = from;
    for (b, cluster, w) in clusters(&value[from..]) {
        if w > room {
            break;
        }
        room -= w;
        to = from + b + cluster.len();
    }
    (from..to, col)
}

fn cursor_byte(input: &Input) -> usize {
    let value = input.value();
    value.char_indices().nth(input.cursor()).map_or(value.len(), |(b, _)| b)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(input: &Input, width: usize) -> (&str, usize) {
        let (r, x) = window(input, width);
        (&input.value()[r], x)
    }

    #[test]
    fn a_paste_goes_in_at_the_cursor_without_its_line_ends() {
        let mut i = Input::new("ad".into()).with_cursor(1);
        insert(&mut i, "bé\r\nc\t");
        assert_eq!((i.value(), i.cursor()), ("abécd", 4));
        insert(&mut i, "\n");
        assert_eq!((i.value(), i.cursor()), ("abécd", 4));
        // as much as a body, at once
        insert(&mut i, &"x".repeat(1 << 20));
        assert_eq!(i.cursor(), 4 + (1 << 20));
    }

    #[test]
    fn the_part_that_shows_has_the_cursor_in_it() {
        let i = Input::new("status:200".into());
        assert_eq!(shown(&i, 20), ("status:200", 10));
        // the cursor's own column counts
        assert_eq!(shown(&i, 10), ("tatus:200", 9));
        assert_eq!(shown(&i, 4), ("200", 3));
        assert_eq!(shown(&i.clone().with_cursor(3), 4), ("stat", 3));
        assert_eq!(shown(&i.clone().with_cursor(0), 4), ("stat", 0));
        assert_eq!(shown(&i, 0).1, 0);
        let wide = Input::new("日本語e\u{301}x".into());
        assert_eq!(shown(&wide, 5), ("語e\u{301}x", 4));
        assert_eq!(shown(&wide.with_cursor(1), 5), ("日本", 2));
    }
}
