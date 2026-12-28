//! Inline images through kitty, iTerm2 or sixel graphics, with half-blocks as the fallback
//! (ARCHITECTURE.md §5.8). Protocols are built once per (image, cell size) and cached.

use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::Duration;

use image::DynamicImage;
use ratatui::buffer::Buffer;
use ratatui::layout::{Rect, Size};
use ratatui::widgets::Widget;
use ratatui_image::picker::cap_parser::QueryStdioOptions;
use ratatui_image::picker::{Picker, ProtocolType};
use ratatui_image::protocol::Protocol;
use ratatui_image::{Image, Resize};

pub struct Images {
    picker: Picker,
    cache: HashMap<Key, (Weak<DynamicImage>, Protocol)>,
    pub label: &'static str,
}

/// An image as it was drawn: its address, the size, and whether half-blocks were asked for. The
/// address stays the image's own as long as the cache's `Weak` is there: a new image could get a
/// dropped one's, and was then drawn as the old one until 0.5.2.
type Key = (usize, u16, u16, bool);

impl Images {
    /// Images drawn as `picker` says.
    pub fn new(picker: Picker) -> Self {
        let label = match picker.protocol_type() {
            ProtocolType::Halfblocks => "half-blocks",
            ProtocolType::Sixel => "sixel",
            ProtocolType::Kitty => "kitty",
            ProtocolType::Iterm2 => "iTerm2",
        };
        Images { picker, cache: HashMap::new(), label }
    }

    /// Images drawn the same way, for another session on this terminal.
    pub fn like(&self) -> Self {
        Images::new(self.picker.clone())
    }

    /// Half-blocks only (tests, `--dump-frame`, tmux by default).
    pub fn halfblocks() -> Self {
        Images::new(Picker::halfblocks())
    }

    /// Ask the terminal which graphics protocol it speaks. Call after entering the alternate
    /// screen and before reading input events (the probe reads stdin).
    pub fn detect() -> Self {
        let in_tmux = std::env::var_os("TMUX").is_some() || std::env::var("TERM").is_ok_and(|t| t.starts_with("tmux"));
        if in_tmux && std::env::var("TRAFFIC_POLICE_IMAGES").map_or(true, |v| v != "auto") {
            // the probe would switch on tmux's allow-passthrough as a side effect
            return Images::halfblocks();
        }
        let opts = QueryStdioOptions { timeout: Duration::from_millis(300), ..Default::default() };
        Picker::from_query_stdio_with_options(opts).map_or_else(|_| Images::halfblocks(), Images::new)
    }

    /// Draws `img` fitted into `area`, `behind` a box over the screen with half-blocks: those
    /// fade as the rest of the screen does, and the cells under the box are drawn again when it
    /// closes. (sixel and iTerm2 send an image with its first cell and leave the others alone, so
    /// what had covered them stayed on it until 0.5.2; and kitty's cells have the image's id as
    /// their color, which does not fade.)
    pub fn render(&mut self, img: &Arc<DynamicImage>, area: Rect, buf: &mut Buffer, behind: bool) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let blocks = behind && self.picker.protocol_type() != ProtocolType::Halfblocks;
        let key = (Arc::as_ptr(img) as usize, area.width, area.height, blocks);
        if !self.cache.contains_key(&key) {
            self.cache.retain(|_, (img, _)| img.strong_count() > 0);
            if self.cache.len() > 16 {
                self.cache.clear();
            }
            let mut picker = self.picker.clone();
            if blocks {
                picker.set_protocol_type(ProtocolType::Halfblocks);
            }
            let size = Size::new(area.width, area.height);
            let Ok(p) = picker.new_protocol((**img).clone(), size, Resize::Fit(None)) else { return };
            self.cache.insert(key, (Arc::downgrade(img), p));
        }
        if let Some((_, p)) = self.cache.get(&key) {
            Image::new(p).render(area, buf);
        }
    }
}

#[cfg(test)]
mod tests {
    use image::{Rgb, RgbImage};
    use ratatui::buffer::CellDiffOption;
    use ratatui::style::Color;

    use super::*;

    fn image(rgb: [u8; 3]) -> Arc<DynamicImage> {
        Arc::new(DynamicImage::ImageRgb8(RgbImage::from_pixel(40, 40, Rgb(rgb))))
    }

    /// Images one after the other, each in the last one's memory: every one is drawn as itself.
    #[test]
    fn an_image_in_a_dropped_ones_place_is_drawn_as_itself() {
        let area = Rect::new(0, 0, 4, 2);
        let mut images = Images::halfblocks();
        for i in 0..20u8 {
            let img = image([i * 10, 0, 0]);
            let mut buf = Buffer::empty(area);
            images.render(&img, area, &mut buf, false);
            assert_eq!(buf[(0, 0)].bg, Color::Rgb(i * 10, 0, 0), "image {i}");
        }
        assert!(images.cache.len() <= 2, "the dropped ones go");
    }

    /// Behind a box an image is made of plain cells, whatever the terminal can show: sixel's and
    /// iTerm2's cells are left out of what is drawn again, and a kitty image's color is its id.
    #[test]
    fn behind_a_box_an_image_is_half_blocks() {
        let area = Rect::new(0, 0, 8, 4);
        let img = image([200, 0, 0]);
        for protocol in [ProtocolType::Sixel, ProtocolType::Kitty, ProtocolType::Iterm2] {
            let mut picker = Picker::halfblocks();
            picker.set_protocol_type(protocol);
            let mut images = Images::new(picker);
            // the cells that are the protocol's: left out of a redraw, or of its own symbols
            let mut special = |behind: bool| {
                let mut buf = Buffer::empty(area);
                images.render(&img, area, &mut buf, behind);
                let own = |s: &str| s.contains(['\u{1b}', '\u{10eeee}']);
                buf.content.iter().filter(|c| c.diff_option == CellDiffOption::Skip || own(c.symbol())).count()
            };
            assert_eq!(special(false), 8, "{protocol:?}");
            assert_eq!(special(true), 0, "{protocol:?}");
        }
    }
}
