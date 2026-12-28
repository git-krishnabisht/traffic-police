//! The command palette (`:`): every named action, and settings without a key of their own (graph
//! styles), found by typing part of their names (ARCHITECTURE.md §5.10).

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use tui_input::Input;
use tui_input::backend::crossterm::EventHandler;

use crate::actions::{ACTIONS, Action};
use crate::app::{App, Overlay};
use crate::cells::{cols, draw_line, truncate};
use crate::graph::GraphStyle;
use crate::scroll::Scroll;
use crate::{dialog, input};

/// What a palette entry does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Action(Action),
    GraphStyle(GraphStyle),
}

#[derive(Debug, Clone)]
pub struct Item {
    pub command: Command,
    pub title: String,
    /// The action's name, for `[keymap]`.
    pub name: String,
    pub keys: String,
}

#[derive(Debug, Clone)]
pub struct Palette {
    pub input: Input,
    pub items: Vec<Item>,
    /// Indexes into `items` that match, best first.
    pub shown: Vec<usize>,
    pub cursor: usize,
    /// The part of them on screen.
    pub list: Scroll,
}

/// Actions that make no sense from a list: moving around, and the palette itself.
const LEFT_OUT: [Action; 14] = [
    Action::Up,
    Action::Down,
    Action::Left,
    Action::Right,
    Action::Top,
    Action::Bottom,
    Action::PageUp,
    Action::PageDown,
    Action::HalfPageUp,
    Action::HalfPageDown,
    Action::ScrollLeft,
    Action::ScrollRight,
    Action::Back,
    Action::Palette,
];

/// Neovim's ways out, typed after `:` (`:q`, `:q!`, `:qa`, `:wq`, `:x`, …): Enter on them quits.
pub fn is_quit_command(s: &str) -> bool {
    matches!(
        s.trim(),
        "q" | "q!"
            | "qa"
            | "qa!"
            | "qall"
            | "qall!"
            | "quit"
            | "quit!"
            | "quitall"
            | "quitall!"
            | "wq"
            | "wq!"
            | "wqa"
            | "wqa!"
            | "wqall"
            | "x"
            | "x!"
            | "xa"
            | "xa!"
            | "xall"
            | "exit"
            | "exit!"
    )
}

/// The picker's `:` line (it has no palette): what a key does to it.
#[derive(Debug, PartialEq, Eq)]
pub enum CommandLine {
    /// Still typing (or it was closed with Esc).
    Editing,
    /// Enter on a quit command.
    Quit,
    /// Enter on something else.
    Unknown(String),
}

/// One key on a `:` line being typed: letters add, Backspace removes (and closes it when it is
/// empty, as in Neovim), Esc closes, Enter runs.
pub fn command_line_key(line: &mut Option<String>, k: &KeyEvent) -> CommandLine {
    let Some(text) = line.as_mut() else { return CommandLine::Editing };
    match k.code {
        KeyCode::Enter => {
            let text = line.take().unwrap_or_default();
            if is_quit_command(&text) { CommandLine::Quit } else { CommandLine::Unknown(text) }
        }
        KeyCode::Esc => {
            *line = None;
            CommandLine::Editing
        }
        KeyCode::Backspace => {
            if text.pop().is_none() {
                *line = None;
            }
            CommandLine::Editing
        }
        KeyCode::Char(c) if !k.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
            text.push(c);
            CommandLine::Editing
        }
        _ => CommandLine::Editing,
    }
}

/// How well `query` matches `text` (lower is better): every word of the query must appear, a
/// match at the start of a word counts most; a word that only matches as a subsequence (`cpc`
/// for "copy as cURL") ranks after those.
pub fn score(query: &str, text: &str) -> Option<usize> {
    let text = text.to_lowercase();
    let query = query.to_lowercase();
    let mut total = 0usize;
    for word in query.split_whitespace() {
        let at_word_start = text
            .match_indices(word)
            .find(|(i, _)| *i == 0 || !text[..*i].chars().next_back().is_some_and(char::is_alphanumeric));
        total += match (at_word_start, text.find(word)) {
            (Some((i, _)), _) => i,
            (None, Some(i)) => 100 + i,
            (None, None) => {
                let mut chars = text.chars();
                if !word.chars().all(|w| chars.any(|c| c == w)) {
                    return None;
                }
                1000
            }
        };
    }
    Some(total)
}

impl Palette {
    fn new(app: &App) -> Palette {
        // Quit is the palette's `:q`: with `:q` turned off in `[keymap]` it is not here
        let mut items: Vec<Item> = ACTIONS
            .iter()
            .filter(|i| !LEFT_OUT.contains(&i.action))
            .filter(|i| i.action != Action::Quit || app.keymap.colon_q())
            .map(|i| Item {
                command: Command::Action(i.action),
                title: i.title.to_string(),
                name: i.name.to_string(),
                keys: app.keymap.labels(i.action).join(" "),
            })
            .collect();
        for g in GraphStyle::ALL {
            let current = if g == app.graph_style { " (current)" } else { "" };
            items.push(Item {
                command: Command::GraphStyle(g),
                title: format!("Graph style: {}{current}", g.name()),
                name: "graph-style".into(),
                keys: String::new(),
            });
        }
        let shown = (0..items.len()).collect();
        let mut p = Palette { input: Input::default(), shown, items, cursor: 0, list: Scroll::default() };
        p.refilter();
        p
    }

    /// Types `s` into the query (a paste).
    pub fn insert(&mut self, s: &str) {
        crate::input::insert(&mut self.input, s);
        self.cursor = 0;
        self.refilter();
    }

    fn refilter(&mut self) {
        let q = self.input.value().trim().to_string();
        let mut scored: Vec<(usize, usize)> = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(i, it)| score(&q, &format!("{} {} {}", it.title, it.name, it.keys)).map(|s| (s, i)))
            .collect();
        scored.sort();
        self.shown = scored.into_iter().map(|(_, i)| i).collect();
        // `:q`, `:wq`, `:x` and the like: Quit first, so Enter quits as in Neovim; nothing when
        // `:q` does not quit, and Enter says what does
        if is_quit_command(&q) {
            match self.items.iter().position(|it| it.command == Command::Action(Action::Quit)) {
                Some(quit) => {
                    self.shown.retain(|&i| i != quit);
                    self.shown.insert(0, quit);
                }
                None => self.shown.clear(),
            }
        }
        self.cursor = self.cursor.min(self.shown.len().saturating_sub(1));
    }
}

impl App {
    pub fn open_palette(&mut self) {
        self.palette = Some(Palette::new(self));
        self.overlay = Overlay::Palette;
    }

    /// Runs the command the cursor is on.
    pub(crate) fn run_palette(&mut self) {
        let Some(p) = self.palette.take() else { return };
        self.overlay = Overlay::None;
        match p.shown.get(p.cursor).map(|&i| p.items[i].command) {
            Some(Command::Action(a)) => self.run(a),
            Some(Command::GraphStyle(g)) => {
                self.graph_style = g;
                self.flash(format!("graph style: {}", g.name()));
            }
            None if is_quit_command(p.input.value()) => self.flash(self.keymap.quit_hint()),
            None => self.flash("no command matches"),
        }
    }

    pub fn palette_key(&mut self, k: KeyEvent) {
        let Some(p) = &mut self.palette else {
            self.overlay = Overlay::None;
            return;
        };
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        // letters type into the query; other keys move as `[keymap]` says (Ctrl+P and Ctrl+N
        // too, as in most pickers), and Esc and Enter always close and run
        let typed =
            matches!(k.code, KeyCode::Char(_)) && !k.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        let action = if typed { None } else { self.keymap.action(&k) };
        let last = p.shown.len().saturating_sub(1);
        match k.code {
            KeyCode::Char('p') if ctrl => p.cursor = p.cursor.saturating_sub(1),
            KeyCode::Char('n') if ctrl => p.cursor = (p.cursor + 1).min(last),
            _ if k.code == KeyCode::Esc || action == Some(Action::Back) => self.close_dialog(),
            _ if k.code == KeyCode::Enter || action == Some(Action::Activate) => self.run_palette(),
            _ if action == Some(Action::Up) => p.cursor = p.cursor.saturating_sub(1),
            _ if action == Some(Action::Down) => p.cursor = (p.cursor + 1).min(last),
            _ if action == Some(Action::PageUp) => p.cursor = p.cursor.saturating_sub(p.list.page()),
            _ if action == Some(Action::PageDown) => p.cursor = (p.cursor + p.list.page()).min(last),
            _ => {
                let before = p.input.value().to_string();
                p.input.handle_event(&Event::Key(k));
                if p.input.value() != before {
                    p.cursor = 0;
                    p.refilter();
                }
            }
        }
    }
}

/// The palette: a box near the top with the typed text and the matching commands, as tall as
/// all of them, so that it stands still while its list gets shorter.
pub fn draw(f: &mut Frame, app: &mut App, area: Rect) {
    let Some(mut p) = app.palette.take() else { return };
    let t = app.theme.clone();
    let w = area.width.saturating_sub(8).min(96);
    let h = (p.items.len() + 4).min(usize::from(area.height.saturating_sub(6))) as u16;
    let r = Rect { x: area.x + (area.width - w) / 2, y: area.y + 3, width: w, height: h };
    let buf = f.buffer_mut();
    let inner = dialog::open(app, buf, r, "Commands");
    let prompt = ": ";
    let room = usize::from(inner.width).saturating_sub(prompt.len());
    let (typed, x) = input::window(&p.input, room);
    let line = Line::from(vec![
        Span::styled(prompt, t.heading(true)),
        Span::styled(p.input.value()[typed].to_string(), t.text()),
    ]);
    draw_line(buf, inner.x, inner.y, inner.width, &line, Style::default());
    let list = Rect { y: inner.y + 2, height: inner.height.saturating_sub(2), ..inner };
    if p.shown.is_empty() {
        // `:q` turned off in `[keymap]`: what quits instead
        let none =
            if is_quit_command(p.input.value()) { app.keymap.quit_hint() } else { "No command matches.".to_string() };
        draw_line(buf, list.x, list.y, list.width, &Line::styled(none, t.dim()), Style::default());
    }
    p.list.to_cursor();
    let top = p.list.fit(p.cursor, p.shown.len(), usize::from(list.height));
    for (y, (row, &i)) in (list.top()..list.bottom()).zip(p.shown.iter().enumerate().skip(top)) {
        let it = &p.items[i];
        let ground = dialog::choice(app, buf, inner, y, row, row == p.cursor);
        let keys_w = cols(&it.keys) as u16;
        // its name after it, for `[keymap]`, where there is the room
        let room = list.width.saturating_sub(keys_w + 2);
        let mut left = vec![Span::styled(truncate(&it.title, usize::from(room)), t.text().patch(ground))];
        if cols(&it.title) + 2 + cols(&it.name) <= usize::from(room) {
            left.push(Span::styled(format!("  {}", it.name), t.faint().patch(ground)));
        }
        draw_line(buf, list.x, y, room, &Line::from(left), ground);
        let keys = Line::styled(it.keys.clone(), t.accent().patch(ground));
        draw_line(buf, list.x + list.width - keys_w, y, keys_w, &keys, ground);
    }
    dialog::note(buf, r, &t, format!("{} of {}", p.shown.len(), p.items.len()));
    // beside the list, below the line typed
    let beside = Rect { y: list.y - 1, height: list.height + 2, ..r };
    crate::ui::scroll_bar(buf, beside, &t, true, p.list.shown());
    app.palette = Some(p);
    f.set_cursor_position(Position::new(inner.x + (prompt.len() + x) as u16, inner.y));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neovims_quit_commands() {
        for c in ["q", "q!", " q ", "qa", "qall!", "quit", "wq", "wqa", "x", "xa!", "exit"] {
            assert!(is_quit_command(c), "{c}");
        }
        for c in ["", "w", "qq", "quitter", "jq", "copy"] {
            assert!(!is_quit_command(c), "{c}");
        }
    }

    #[test]
    fn a_command_line_types_runs_and_closes() {
        let key = |c: KeyCode| KeyEvent::new(c, KeyModifiers::NONE);
        let mut line = Some(String::new());
        for c in "wq".chars() {
            assert_eq!(command_line_key(&mut line, &key(KeyCode::Char(c))), CommandLine::Editing);
        }
        assert_eq!(line.as_deref(), Some("wq"));
        assert_eq!(command_line_key(&mut line, &key(KeyCode::Enter)), CommandLine::Quit);
        assert_eq!(line, None);
        let mut line = Some("w".to_string());
        assert_eq!(command_line_key(&mut line, &key(KeyCode::Enter)), CommandLine::Unknown("w".into()));
        // Backspace on an empty line closes it, as in Neovim; Esc does too
        let mut line = Some("q".to_string());
        command_line_key(&mut line, &key(KeyCode::Backspace));
        assert_eq!(line.as_deref(), Some(""));
        command_line_key(&mut line, &key(KeyCode::Backspace));
        assert_eq!(line, None);
        let mut line = Some("q".to_string());
        command_line_key(&mut line, &key(KeyCode::Esc));
        assert_eq!(line, None);
    }

    /// What the guide says to type for the attached apps and for another one (docs/guide).
    #[test]
    fn the_commands_for_apps() {
        let app = App::new(Default::default(), Default::default());
        for (typed, action) in [("app", Action::SwitchApp), ("apps", Action::Apps), ("attached", Action::Apps)] {
            let mut p = Palette::new(&app);
            p.insert(typed);
            assert_eq!(p.shown.first().map(|&i| p.items[i].command), Some(Command::Action(action)), "{typed}");
        }
    }

    #[test]
    fn words_match_anywhere_and_word_starts_rank_first() {
        assert!(score("", "anything").is_some());
        assert!(score("har", "Export HAR").is_some());
        assert!(score("style heavy", "Graph style: heavy").is_some());
        assert!(score("heavy style", "Graph style: heavy").is_some(), "any order");
        assert!(score("zzz", "Copy").is_none());
        assert!(score("cpc", "Copy as cURL").is_some(), "a subsequence still matches");
        assert!(score("cop", "Copy") < score("cop", "Scope"), "a word start beats the middle");
        assert!(score("cop", "Scope") < score("cpy", "Copy"), "a substring beats a subsequence");
    }
}
