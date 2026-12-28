//! Colors by meaning, with dark and light palettes, color-depth fallback and NO_COLOR
//! (ARCHITECTURE.md §5.13).

use ratatui::buffer::Cell;
use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::BorderType;
use traffic_police_core::decode::Tok;
use traffic_police_core::model::StatusClass;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Depth {
    TrueColor,
    Ansi256,
    Ansi16,
    /// NO_COLOR: meaning carried by text and modifiers only.
    Mono,
}

impl Depth {
    /// From the environment: `NO_COLOR`, `COLORTERM`, `TERM`.
    pub fn detect() -> Depth {
        if std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()) {
            return Depth::Mono;
        }
        let colorterm = std::env::var("COLORTERM").unwrap_or_default().to_ascii_lowercase();
        if colorterm.contains("truecolor") || colorterm.contains("24bit") {
            return Depth::TrueColor;
        }
        let term = std::env::var("TERM").unwrap_or_default();
        if term.contains("256color") || std::env::var("TERM_PROGRAM").is_ok_and(|p| p == "Apple_Terminal") {
            Depth::Ansi256
        } else if term.is_empty() && cfg!(windows) {
            Depth::TrueColor
        } else {
            Depth::Ansi16
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Palette {
    #[default]
    Dark,
    Light,
}

impl Palette {
    /// From `COLORFGBG` (`"fg;bg"`, set by rxvt, Konsole and others) when present; dark
    /// otherwise.
    pub fn detect() -> Palette {
        let bg = std::env::var("COLORFGBG")
            .ok()
            .and_then(|v| v.rsplit(';').next().and_then(|b| b.trim().parse::<u8>().ok()));
        match bg {
            Some(7 | 9..=15) => Palette::Light,
            _ => Palette::Dark,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Theme {
    pub depth: Depth,
    pub palette: Palette,
    /// How boxes are drawn (`[ui] borders`).
    pub borders: BorderType,
    rgb: RgbSet,
    /// The terminal's background (`[colors] background`), when the user said: the graph's
    /// hanging half can then be drawn with the block glyphs every font has.
    background: Option<(u8, u8, u8)>,
}

/// `[ui] borders`: rounded (the default), plain, double or thick.
pub fn parse_borders(s: &str) -> Option<BorderType> {
    match s.trim().to_ascii_lowercase().as_str() {
        "rounded" => Some(BorderType::Rounded),
        "plain" => Some(BorderType::Plain),
        "double" => Some(BorderType::Double),
        "thick" => Some(BorderType::Thick),
        _ => None,
    }
}

/// `#rrggbb` (or `rrggbb`).
pub fn parse_hex(s: &str) -> Option<(u8, u8, u8)> {
    let h = s.trim().trim_start_matches('#');
    if h.len() != 6 || !h.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let v = |i: usize| u8::from_str_radix(&h[i..i + 2], 16).ok();
    Some((v(0)?, v(2)?, v(4)?))
}

#[derive(Debug, Clone, Copy)]
struct RgbSet {
    fg: (u8, u8, u8),
    dim: (u8, u8, u8),
    faint: (u8, u8, u8),
    accent: (u8, u8, u8),
    sel_bg: (u8, u8, u8),
    border: (u8, u8, u8),
    recv: (u8, u8, u8),
    send: (u8, u8, u8),
    wait: (u8, u8, u8),
    ok: (u8, u8, u8),
    redirect: (u8, u8, u8),
    client_err: (u8, u8, u8),
    server_err: (u8, u8, u8),
    marker: (u8, u8, u8),
    key: (u8, u8, u8),
    string: (u8, u8, u8),
    number: (u8, u8, u8),
    keyword: (u8, u8, u8),
    tag: (u8, u8, u8),
    attr: (u8, u8, u8),
    graph_sel: (u8, u8, u8),
    /// Search matches in the detail pane, and the current one (with its text).
    hit_bg: (u8, u8, u8),
    hit_current_bg: (u8, u8, u8),
    hit_current_fg: (u8, u8, u8),
    log: [(u8, u8, u8); 6],
}

/// The colors `[colors]` can set, by name, with what each one paints.
pub const COLOR_SLOTS: &[(&str, &str)] = &[
    ("text", "text"),
    ("dim", "labels and secondary text"),
    ("faint", "hints and the least important text"),
    ("accent", "the focused box, links, highlights"),
    ("selection", "the selected row's background"),
    ("border", "the borders of boxes without focus (the focused one is the accent)"),
    ("receiving", "received bytes: the graph, timing bars"),
    ("sending", "sent bytes: the graph, timing bars"),
    ("waiting", "waiting for the server: timing bars"),
    ("ok", "2xx statuses"),
    ("redirect", "1xx and 3xx statuses"),
    ("client-error", "4xx statuses, warnings"),
    ("server-error", "5xx statuses, failures, errors"),
    ("marker", "timeline markers"),
    ("key", "JSON keys, form fields, header names"),
    ("string", "strings"),
    ("number", "numbers"),
    ("keyword", "true, false, null"),
    ("tag", "XML and HTML tags"),
    ("attribute", "XML and HTML attributes"),
    ("graph-selection", "the selected range on the graph"),
    (
        "background",
        "your terminal's background; set it if the graph's sending half or the timeline bars show boxes (a font without the upper- and right-eighth blocks)",
    ),
    ("search-match", "search matches"),
    ("search-current", "the current search match"),
    ("search-current-text", "the current search match's text"),
    ("log-verbose", "Logdawg: verbose lines' level"),
    ("log-debug", "Logdawg: debug lines' level"),
    ("log-info", "Logdawg: info lines' level"),
    ("log-warning", "Logdawg: warnings"),
    ("log-error", "Logdawg: errors"),
    ("log-assert", "Logdawg: asserts (wtf)"),
];

impl RgbSet {
    fn slot(&mut self, name: &str) -> Option<&mut (u8, u8, u8)> {
        Some(match name {
            "text" => &mut self.fg,
            "dim" => &mut self.dim,
            "faint" => &mut self.faint,
            "accent" => &mut self.accent,
            "selection" => &mut self.sel_bg,
            "border" => &mut self.border,
            "receiving" => &mut self.recv,
            "sending" => &mut self.send,
            "waiting" => &mut self.wait,
            "ok" => &mut self.ok,
            "redirect" => &mut self.redirect,
            "client-error" => &mut self.client_err,
            "server-error" => &mut self.server_err,
            "marker" => &mut self.marker,
            "key" => &mut self.key,
            "string" => &mut self.string,
            "number" => &mut self.number,
            "keyword" => &mut self.keyword,
            "tag" => &mut self.tag,
            "attribute" => &mut self.attr,
            "graph-selection" => &mut self.graph_sel,
            "search-match" => &mut self.hit_bg,
            "search-current" => &mut self.hit_current_bg,
            "search-current-text" => &mut self.hit_current_fg,
            "log-verbose" => &mut self.log[0],
            "log-debug" => &mut self.log[1],
            "log-info" => &mut self.log[2],
            "log-warning" => &mut self.log[3],
            "log-error" => &mut self.log[4],
            "log-assert" => &mut self.log[5],
            _ => return None,
        })
    }
}

const DARK: RgbSet = RgbSet {
    fg: (220, 223, 228),
    dim: (140, 146, 156),
    faint: (92, 98, 108),
    accent: (97, 175, 239),
    sel_bg: (38, 62, 110),
    // the borders of boxes without focus, as bright as the text (the focused one is the accent)
    border: (220, 223, 228),
    recv: (74, 158, 255),
    send: (242, 166, 72),
    wait: (120, 126, 136),
    ok: (106, 190, 120),
    redirect: (86, 182, 194),
    client_err: (229, 192, 90),
    server_err: (232, 96, 96),
    marker: (198, 120, 221),
    key: (224, 108, 180),
    string: (152, 195, 121),
    number: (97, 175, 239),
    keyword: (229, 170, 90),
    tag: (224, 108, 117),
    attr: (209, 154, 102),
    graph_sel: (52, 58, 80),
    hit_bg: (110, 92, 40),
    hit_current_bg: (229, 192, 90),
    hit_current_fg: (20, 20, 20),
    // Android Studio's Logcat: grey, blue, green, yellow, red, purple
    log: [(150, 156, 166), (97, 175, 239), (106, 190, 120), (229, 192, 90), (232, 96, 96), (198, 120, 221)],
};

const LIGHT: RgbSet = RgbSet {
    fg: (36, 41, 47),
    dim: (95, 103, 112),
    faint: (150, 156, 163),
    accent: (9, 105, 218),
    sel_bg: (206, 226, 255),
    border: (190, 196, 204),
    recv: (9, 105, 218),
    send: (207, 110, 10),
    wait: (140, 146, 156),
    ok: (26, 127, 55),
    redirect: (5, 120, 140),
    client_err: (154, 103, 0),
    server_err: (207, 34, 46),
    marker: (130, 80, 223),
    key: (163, 21, 113),
    string: (10, 120, 50),
    number: (5, 80, 174),
    keyword: (180, 80, 0),
    tag: (160, 30, 50),
    attr: (150, 90, 20),
    graph_sel: (222, 230, 246),
    hit_bg: (255, 236, 170),
    hit_current_bg: (255, 196, 60),
    hit_current_fg: (20, 20, 20),
    log: [(120, 126, 136), (9, 105, 218), (26, 127, 55), (154, 103, 0), (207, 34, 46), (130, 80, 223)],
};

fn ansi256((r, g, b): (u8, u8, u8)) -> u8 {
    // grey ramp for near-greys, else the 6x6x6 cube
    if r.abs_diff(g) < 12 && g.abs_diff(b) < 12 {
        let v = (u16::from(r) + u16::from(g) + u16::from(b)) / 3;
        if v < 8 {
            return 16;
        }
        if v > 238 {
            return 231;
        }
        return 232 + ((v - 8) * 24 / 231) as u8;
    }
    let q = |c: u8| -> u8 {
        if c < 48 {
            0
        } else if c < 115 {
            1
        } else {
            (c - 35) / 40
        }
    };
    16 + 36 * q(r) + 6 * q(g) + q(b)
}

fn ansi16((r, g, b): (u8, u8, u8)) -> Color {
    let bright = u16::from(r) + u16::from(g) + u16::from(b) > 450;
    let (hr, hg, hb) = (r > 140, g > 140, b > 150);
    match (hr, hg, hb) {
        (true, false, false) => {
            if bright {
                Color::LightRed
            } else {
                Color::Red
            }
        }
        (false, true, false) => {
            if bright {
                Color::LightGreen
            } else {
                Color::Green
            }
        }
        (false, false, true) => {
            if bright {
                Color::LightBlue
            } else {
                Color::Blue
            }
        }
        (true, true, false) => Color::Yellow,
        (false, true, true) => Color::Cyan,
        (true, false, true) => Color::Magenta,
        (true, true, true) => Color::White,
        (false, false, false) => {
            if bright {
                Color::Gray
            } else {
                Color::DarkGray
            }
        }
    }
}

impl Theme {
    pub fn new(palette: Palette, depth: Depth) -> Self {
        Theme {
            depth,
            palette,
            background: None,
            borders: BorderType::Rounded,
            rgb: if palette == Palette::Light { LIGHT } else { DARK },
        }
    }

    /// Sets one color by its `[colors]` name (see [`COLOR_SLOTS`]); false for an unknown name.
    pub fn set_color(&mut self, name: &str, rgb: (u8, u8, u8)) -> bool {
        if name == "background" {
            self.background = Some(rgb);
            return true;
        }
        match self.rgb.slot(name) {
            Some(slot) => {
                *slot = rgb;
                true
            }
            None => false,
        }
    }

    /// The terminal's background, when `[colors] background` named it.
    pub fn background(&self) -> Option<Color> {
        self.background.filter(|_| !self.mono()).map(|rgb| self.c(rgb))
    }

    /// A series' color faded toward the palette's ground (black for the dark palette, white for
    /// the light one) by `fade` (0: the color itself, 1: the ground): the solid graph's gradient.
    pub fn faded(&self, color: (u8, u8, u8), fade: f64) -> Color {
        let ground = if self.palette == Palette::Light { 255.0 } else { 0.0 };
        let fade = fade.clamp(0.0, 1.0);
        let mix = |c: u8| (f64::from(c) + (ground - f64::from(c)) * fade).round() as u8;
        self.c((mix(color.0), mix(color.1), mix(color.2)))
    }

    /// A color behind a box over the screen: half way to the ground.
    pub fn behind(&self, color: Color) -> Color {
        match color {
            Color::Rgb(r, g, b) => self.faded((r, g, b), 0.55),
            other => other,
        }
    }

    pub fn recv_rgb(&self) -> (u8, u8, u8) {
        self.rgb.recv
    }

    pub fn send_rgb(&self) -> (u8, u8, u8) {
        self.rgb.send
    }

    fn c(&self, rgb: (u8, u8, u8)) -> Color {
        match self.depth {
            Depth::TrueColor => Color::Rgb(rgb.0, rgb.1, rgb.2),
            Depth::Ansi256 => Color::Indexed(ansi256(rgb)),
            Depth::Ansi16 => ansi16(rgb),
            Depth::Mono => Color::Reset,
        }
    }

    fn fg(&self, rgb: (u8, u8, u8)) -> Style {
        if self.depth == Depth::Mono { Style::default() } else { Style::default().fg(self.c(rgb)) }
    }

    pub fn mono(&self) -> bool {
        self.depth == Depth::Mono
    }

    pub fn text(&self) -> Style {
        self.fg(self.rgb.fg)
    }
    pub fn dim(&self) -> Style {
        if self.mono() { Style::default().add_modifier(Modifier::DIM) } else { self.fg(self.rgb.dim) }
    }
    pub fn faint(&self) -> Style {
        if self.mono() { Style::default().add_modifier(Modifier::DIM) } else { self.fg(self.rgb.faint) }
    }
    pub fn accent(&self) -> Style {
        if self.mono() { Style::default().add_modifier(Modifier::BOLD) } else { self.fg(self.rgb.accent) }
    }
    pub fn title(&self) -> Style {
        self.text().add_modifier(Modifier::BOLD)
    }
    /// A box's title and its active tab: bold, in the accent while the box has the focus.
    pub fn heading(&self, focused: bool) -> Style {
        if focused { self.accent().add_modifier(Modifier::BOLD) } else { self.title() }
    }
    /// A tab on a box's border.
    pub fn tab(&self, active: bool, focused: bool) -> Style {
        if active { self.heading(focused) } else { self.dim() }
    }
    pub fn border(&self, focused: bool) -> Style {
        if focused { self.accent() } else { self.fg(self.rgb.border) }
    }
    pub fn selected(&self) -> Style {
        if self.mono() {
            Style::default().add_modifier(Modifier::REVERSED)
        } else {
            Style::default().bg(self.c(self.rgb.sel_bg))
        }
    }
    /// The selected row of a list: on a softer ground while another box has the focus, its text
    /// as bright as ever. (Until 0.5.2 the text was dimmed instead, which left the open request's
    /// row the hardest one to read.)
    pub fn selected_row(&self, focused: bool) -> Style {
        match (focused, self.mono()) {
            (true, _) => self.selected(),
            (false, true) => self.selected().add_modifier(Modifier::DIM),
            (false, false) => Style::default().bg(self.faded(self.rgb.sel_bg, 0.45)),
        }
    }
    /// Marks a cell of a text: it is selected, or a block cursor is on it. (Without colors the
    /// cursor turns around what the cell has, so that it stands out of a selection too.)
    pub fn mark_text(&self, cell: &mut Cell, cursor: bool) {
        match (cursor, self.mono()) {
            (true, true) => cell.modifier.toggle(Modifier::REVERSED),
            (true, false) => (cell.fg, cell.bg) = (self.c(self.ground()), self.c(self.rgb.fg)),
            (false, true) => cell.modifier.insert(Modifier::REVERSED),
            (false, false) => cell.bg = self.c(self.rgb.sel_bg),
        }
    }

    /// Text on a color as bright as text is.
    fn ground(&self) -> (u8, u8, u8) {
        if self.palette == Palette::Light { (255, 255, 255) } else { (24, 26, 30) }
    }

    pub fn graph_selection_bg(&self) -> Option<Color> {
        (!self.mono()).then(|| self.c(self.rgb.graph_sel))
    }
    pub fn recv(&self) -> Color {
        if self.mono() { Color::Reset } else { self.c(self.rgb.recv) }
    }
    pub fn send(&self) -> Color {
        if self.mono() { Color::Reset } else { self.c(self.rgb.send) }
    }
    pub fn wait(&self) -> Color {
        if self.mono() { Color::Reset } else { self.c(self.rgb.wait) }
    }
    /// A search match; the current one stands out more.
    pub fn search_hit(&self, current: bool) -> Style {
        if self.mono() {
            return if current {
                Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD)
            } else {
                Style::default().add_modifier(Modifier::UNDERLINED)
            };
        }
        let bg = if current { self.rgb.hit_current_bg } else { self.rgb.hit_bg };
        let fg = if current { self.rgb.hit_current_fg } else { self.rgb.fg };
        let s = Style::default().bg(self.c(bg)).fg(self.c(fg));
        if current { s.add_modifier(Modifier::BOLD) } else { s }
    }
    pub fn marker(&self) -> Style {
        if self.mono() { Style::default().add_modifier(Modifier::BOLD) } else { self.fg(self.rgb.marker) }
    }
    pub fn marker_color(&self) -> Color {
        if self.mono() { Color::Reset } else { self.c(self.rgb.marker) }
    }
    pub fn error(&self) -> Style {
        if self.mono() { Style::default().add_modifier(Modifier::BOLD) } else { self.fg(self.rgb.server_err) }
    }
    pub fn warn(&self) -> Style {
        if self.mono() { Style::default().add_modifier(Modifier::BOLD) } else { self.fg(self.rgb.client_err) }
    }
    pub fn ok(&self) -> Style {
        self.fg(self.rgb.ok)
    }

    /// Logdawg: a level's badge (the letter on its color) and its lines' text. Without colors
    /// the badge is reversed from warnings up and the text bold from errors up.
    pub fn log_level(&self, level: traffic_police_core::logdawg::Level) -> (Style, Style) {
        use traffic_police_core::logdawg::Level;
        let i = level as usize;
        if self.mono() {
            let badge = if level >= Level::Warn { Modifier::REVERSED | Modifier::BOLD } else { Modifier::BOLD };
            let text = if level >= Level::Error { Modifier::BOLD } else { Modifier::empty() };
            return (Style::default().add_modifier(badge), Style::default().add_modifier(text));
        }
        let badge = Style::default().bg(self.c(self.rgb.log[i])).fg(self.c(self.ground())).add_modifier(Modifier::BOLD);
        let text = match level {
            Level::Verbose => self.faint(),
            Level::Debug | Level::Info => self.text(),
            Level::Warn | Level::Error => self.fg(self.rgb.log[i]),
            Level::Assert => self.fg(self.rgb.log[i]).add_modifier(Modifier::BOLD),
        };
        (badge, text)
    }

    /// Logdawg: a tag's color, the same for the same tag (from the theme's syntax colors).
    pub fn log_tag(&self, tag_id: u32) -> Style {
        if self.mono() {
            return Style::default();
        }
        let r = &self.rgb;
        let colors = [r.accent, r.ok, r.redirect, r.key, r.client_err, r.attr, r.marker, r.string];
        self.fg(colors[(tag_id as usize).wrapping_mul(7) % colors.len()])
    }

    pub fn status(&self, class: StatusClass) -> Style {
        let s = match class {
            StatusClass::Success => self.fg(self.rgb.ok),
            StatusClass::Redirect | StatusClass::Informational => self.fg(self.rgb.redirect),
            StatusClass::ClientError => self.fg(self.rgb.client_err),
            StatusClass::ServerError | StatusClass::Failed => self.fg(self.rgb.server_err),
            StatusClass::Pending => self.dim(),
        };
        if self.mono() && matches!(class, StatusClass::ServerError | StatusClass::Failed | StatusClass::ClientError) {
            s.add_modifier(Modifier::BOLD)
        } else {
            s
        }
    }

    pub fn tok(&self, tok: Tok) -> Style {
        if self.mono() {
            return match tok {
                Tok::Key | Tok::Tag | Tok::Field => Style::default().add_modifier(Modifier::BOLD),
                Tok::Comment | Tok::Meta | Tok::Punct => Style::default().add_modifier(Modifier::DIM),
                Tok::Error => Style::default().add_modifier(Modifier::REVERSED),
                _ => Style::default(),
            };
        }
        match tok {
            Tok::Plain => self.text(),
            Tok::Punct => self.dim(),
            Tok::Key => self.fg(self.rgb.key),
            Tok::Str | Tok::AttrValue => self.fg(self.rgb.string),
            Tok::Num => self.fg(self.rgb.number),
            Tok::Bool | Tok::Null => self.fg(self.rgb.keyword),
            Tok::Tag => self.fg(self.rgb.tag),
            Tok::Attr => self.fg(self.rgb.attr),
            Tok::Comment | Tok::Meta => self.faint(),
            Tok::Field => self.fg(self.rgb.key),
            Tok::Error => self.error(),
        }
    }
}

impl Default for Theme {
    fn default() -> Self {
        Theme::new(Palette::Dark, Depth::TrueColor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_and_borders_parse() {
        assert_eq!(parse_hex("#61afef"), Some((0x61, 0xaf, 0xef)));
        assert_eq!(parse_hex("61AFEF"), Some((0x61, 0xaf, 0xef)));
        assert_eq!(parse_hex("#61afe"), None);
        assert_eq!(parse_hex("blue"), None);
        assert_eq!(parse_borders("Double"), Some(BorderType::Double));
        assert_eq!(parse_borders("dotted"), None);
    }

    #[test]
    fn every_named_color_can_be_set() {
        let mut t = Theme::new(Palette::Dark, Depth::TrueColor);
        for (name, _) in COLOR_SLOTS {
            assert!(t.set_color(name, (1, 2, 3)), "{name}");
        }
        assert!(!t.set_color("colour", (1, 2, 3)));
        assert_eq!(t.text().fg, Some(Color::Rgb(1, 2, 3)));
        assert_eq!(t.recv(), Color::Rgb(1, 2, 3));
        assert_eq!(t.selected().bg, Some(Color::Rgb(1, 2, 3)));
    }
}
