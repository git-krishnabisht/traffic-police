//! Which rows of a list show when it is longer than its box: one rule for the request list, the
//! threads, the rules, the menus, the palette and the pickers.

use std::ops::Range;

/// The part of a list on screen. It moves no more than it must to keep the cursor's row in it;
/// the wheel moves it alone, and it comes back once the cursor moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scroll {
    /// The first row shown.
    pub top: usize,
    /// The rows the box had when it was last drawn.
    pub view: usize,
    /// The list's rows then.
    pub len: usize,
    /// The wheel moved it: the cursor may be out of sight.
    away: bool,
}

impl Default for Scroll {
    fn default() -> Self {
        Scroll { top: 0, view: 10, len: 0, away: false }
    }
}

impl Scroll {
    /// The first row to draw of a list of `len` rows in a box of `view`, its cursor on row
    /// `cursor`.
    pub fn fit(&mut self, cursor: usize, len: usize, view: usize) -> usize {
        (self.view, self.len) = (view.max(1), len);
        if !self.away {
            if cursor < self.top {
                self.top = cursor;
            } else if cursor >= self.top + self.view {
                self.top = cursor + 1 - self.view;
            }
        }
        self.top = self.top.min(self.last());
        self.top
    }

    /// The last top there is: the list's end at the end of the box.
    fn last(&self) -> usize {
        self.len.saturating_sub(self.view)
    }

    /// Whether some of the list is out of sight.
    pub fn scrolls(&self) -> bool {
        self.len > self.view
    }

    /// The wheel: `by` rows down (up when negative). False when it was at that end already.
    pub fn wheel(&mut self, by: isize) -> bool {
        let top = self.top.saturating_add_signed(by).min(self.last());
        let moved = top != self.top;
        self.top = top;
        self.away |= moved;
        moved
    }

    /// The cursor moved: the view goes with it again.
    pub fn to_cursor(&mut self) {
        self.away = false;
    }

    /// `rows` rows are about to come under the cursor's (a group opens): as many of them as fit
    /// are on screen, and the cursor's row still is.
    pub fn show_below(&mut self, cursor: usize, rows: usize) {
        let last = cursor + rows.min(self.view.saturating_sub(1));
        self.top = self.top.max((last + 1).saturating_sub(self.view));
    }

    /// The row on screen nearest to `cursor`.
    pub fn nearest(&self, cursor: usize) -> usize {
        cursor.clamp(self.top, self.top + self.view.max(1) - 1)
    }

    /// The part of the list on screen, from 0 to 1 (all of it while it is empty).
    pub fn shown(&self) -> Range<f64> {
        if !self.scrolls() {
            return 0.0..1.0;
        }
        let of = |row: usize| row as f64 / self.len as f64;
        of(self.top)..of(self.top + self.view)
    }

    /// Rows a page key moves: one row stays, to read on from.
    pub fn page(&self) -> usize {
        self.view.max(2) - 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_view_moves_no_more_than_the_cursor_makes_it() {
        let mut s = Scroll::default();
        assert_eq!(s.fit(0, 100, 10), 0);
        assert_eq!(s.fit(9, 100, 10), 0);
        assert_eq!(s.fit(10, 100, 10), 1);
        assert_eq!(s.fit(4, 100, 10), 1, "the cursor is in view: nothing moves");
        assert_eq!(s.fit(0, 100, 10), 0);
        assert_eq!(s.fit(99, 100, 10), 90);
        // fewer rows, or a taller box: no empty rows below the end while there are some above
        assert_eq!(s.fit(40, 50, 10), 40);
        assert_eq!(s.fit(40, 50, 30), 20);
        assert_eq!(s.fit(3, 5, 30), 0);
        assert_eq!(s.fit(0, 0, 10), 0);
        assert_eq!(s.page(), 9);
    }

    #[test]
    fn a_group_that_opens_shows_what_is_in_it() {
        let mut s = Scroll::default();
        s.fit(9, 10, 10);
        s.show_below(9, 3);
        assert_eq!(s.fit(9, 13, 10), 3, "all three below the cursor's row");
        s.show_below(9, 50);
        assert_eq!(s.fit(9, 60, 10), 9, "the cursor's row stays, at the top");
        let mut s = Scroll::default();
        s.fit(2, 10, 10);
        s.show_below(2, 3);
        assert_eq!(s.fit(2, 13, 10), 0, "they fit: nothing moves");
    }

    #[test]
    fn the_wheel_moves_the_view_until_the_cursor_moves() {
        let mut s = Scroll::default();
        s.fit(99, 100, 10);
        assert!(s.wheel(-30));
        assert_eq!(s.fit(99, 100, 10), 60, "the cursor's row is out of sight");
        assert_eq!((s.nearest(99), s.nearest(0), s.nearest(65)), (69, 60, 65));
        s.to_cursor();
        assert_eq!(s.fit(98, 100, 10), 89);
        assert!(s.wheel(3));
        assert!(!s.wheel(3), "at the end");
        s.fit(0, 4, 10);
        assert!(!s.scrolls() && !s.wheel(3) && !s.wheel(-3), "all of it shows");
        assert_eq!(s.shown(), 0.0..1.0);
        s.to_cursor();
        s.fit(9, 20, 10);
        assert_eq!(s.shown(), 0.0..0.5);
        s.fit(19, 20, 10);
        assert_eq!(s.shown(), 0.5..1.0, "exactly 1 at the end");
    }
}
