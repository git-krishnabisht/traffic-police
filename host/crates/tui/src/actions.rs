//! Named actions and the keymap (ARCHITECTURE.md §5.13). Every command has a name (used by the
//! user config's `[keymap]` and the command palette), a description, and default keys; the help
//! screen, the key hints in the footer and the palette are all built from this table. A binding is
//! one key, or two pressed one after the other (`ctrl+t l`).

use std::collections::HashMap;
use std::fmt;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// Everything the user can do from the keyboard. Navigation actions (`Up`, `Left`, `Activate`,
/// ...) mean what the focused panel makes of them; the others do the same thing everywhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Action {
    Up,
    Down,
    Left,
    Right,
    Top,
    Bottom,
    PageUp,
    PageDown,
    HalfPageUp,
    HalfPageDown,
    Activate,
    Back,
    FocusNext,
    FocusPrev,
    ViewConnections,
    ViewThreads,
    ViewRules,
    ViewLogdawg,
    LogRequests,
    Pause,
    Freeze,
    Live,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    SelectRange,
    GraphSource,
    TimeLabels,
    GraphStyle,
    GraphLayout,
    Collapse,
    Sort,
    SortReverse,
    Columns,
    Find,
    FindNext,
    FindPrev,
    Pin,
    NewRule,
    Diff,
    Copy,
    Save,
    Export,
    Parsed,
    Original,
    BodyTab,
    BodyBox,
    Jq,
    ScrollLeft,
    ScrollRight,
    FoldAll,
    UnfoldAll,
    Palette,
    Help,
    Clear,
    Apps,
    SwitchApp,
    FrameRate,
    MoveUp,
    MoveDown,
    AddItem,
    RemoveItem,
    SaveRule,
    EditFile,
    Quit,
}

/// Where an action is listed in the help screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Group {
    Move,
    Views,
    Live,
    Graph,
    List,
    Detail,
    Rules,
    Session,
}

impl Group {
    pub const ALL: [Group; 8] = [
        Group::Move,
        Group::Views,
        Group::List,
        Group::Detail,
        Group::Rules,
        Group::Live,
        Group::Graph,
        Group::Session,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Group::Move => "Move",
            Group::Views => "Views",
            Group::Live => "Live",
            Group::Graph => "Graph",
            Group::List => "List",
            Group::Detail => "Detail",
            Group::Rules => "Rules",
            Group::Session => "Session",
        }
    }
}

pub struct Info {
    pub action: Action,
    /// For `[keymap]` and the palette: `pause`, `copy`, `graph-style`.
    pub name: &'static str,
    /// What it does, in the help screen and the palette.
    pub title: &'static str,
    /// Short label in the footer's key hints.
    pub hint: &'static str,
    pub group: Group,
    /// As `[keymap]` writes them; quit's `":q"` is Neovim's quit commands, typed after `:`.
    pub keys: &'static [&'static str],
}

macro_rules! info {
    ($a:ident, $name:literal, $group:ident, $hint:literal, $title:literal, [$($k:literal),*]) => {
        Info { action: Action::$a, name: $name, title: $title, hint: $hint, group: Group::$group, keys: &[$($k),*] }
    };
}

/// The table: default keys follow the brief, plus `T` (graph source).
pub const ACTIONS: &[Info] = &[
    info!(Up, "up", Move, "up", "Move up", ["up", "k"]),
    info!(Down, "down", Move, "down", "Move down", ["down", "j"]),
    info!(Left, "left", Move, "left", "Left: previous tab, collapse a group, earlier on the graph", ["left", "h"]),
    info!(Right, "right", Move, "right", "Right: next tab, expand a group, later on the graph", ["right", "l"]),
    info!(Top, "top", Move, "top", "Go to the top", ["g", "home"]),
    info!(
        Bottom,
        "bottom",
        Move,
        "bottom",
        "Go to the bottom; in the list, follow new requests again",
        ["G", "end", "ctrl+g"]
    ),
    info!(PageUp, "page-up", Move, "page up", "Page up", ["pgup"]),
    info!(PageDown, "page-down", Move, "page down", "Page down", ["pgdn"]),
    info!(
        HalfPageUp,
        "half-page-up",
        Move,
        "½ page up",
        "Up half a box, like Neovim's Ctrl+U ([ui] scroll sets the jump)",
        ["ctrl+u", "ctrl+p"]
    ),
    info!(
        HalfPageDown,
        "half-page-down",
        Move,
        "½ page down",
        "Down half a box, like Neovim's Ctrl+D ([ui] scroll sets the jump)",
        ["ctrl+d"]
    ),
    info!(
        Activate,
        "open",
        Move,
        "open/decode",
        "Open the request; fold or unfold; on a header or value, copy, decode or filter by it",
        ["enter"]
    ),
    info!(Back, "back", Move, "back", "Close, cancel or clear, one step back", ["esc"]),
    info!(FocusNext, "focus-next", Move, "next panel", "Focus the next panel", ["tab"]),
    info!(FocusPrev, "focus-previous", Move, "previous panel", "Focus the previous panel", ["backtab"]),
    info!(ViewConnections, "view-connections", Views, "connections", "Connection View", ["1"]),
    info!(ViewThreads, "view-threads", Views, "threads", "Thread View", ["2"]),
    info!(ViewRules, "view-rules", Views, "rules", "Rules", ["3"]),
    info!(ViewLogdawg, "view-logdawg", Views, "logdawg", "Logdawg: the device's log (logcat)", ["4"]),
    info!(
        LogRequests,
        "log-requests",
        Views,
        "requests in the log",
        "Logdawg: show or hide the requests among the lines",
        ["R"]
    ),
    info!(Pause, "pause", Live, "pause", "Pause or resume recording on the device (in Logdawg, the log)", ["space"]),
    info!(Freeze, "freeze", Live, "freeze", "Freeze the view (capture continues)", ["F"]),
    info!(Live, "live", Live, "live", "Back to live", ["L"]),
    info!(ZoomIn, "zoom-in", Live, "zoom in", "Zoom in (shorter time window)", ["+", "="]),
    info!(ZoomOut, "zoom-out", Live, "zoom out", "Zoom out (longer time window)", ["-"]),
    info!(ZoomReset, "zoom-reset", Live, "reset zoom", "Reset the zoom", ["0"]),
    info!(
        SelectRange,
        "select-range",
        Live,
        "range",
        "Select a time range (again to apply); in an open request, a cursor to select text with",
        ["v"]
    ),
    info!(GraphSource, "graph-source", Graph, "source", "Graph: whole-app traffic or captured requests", ["T"]),
    info!(TimeLabels, "time-labels", Graph, "clock", "Time axis: since start or wall clock", ["t"]),
    info!(GraphStyle, "graph-style", Graph, "style", "Graph style: smooth, curves, heavy, lines, braille", []),
    info!(
        GraphLayout,
        "graph-layout",
        Graph,
        "layout",
        "Graph layout: mirror (sending below the zero line) or overlay",
        []
    ),
    info!(Collapse, "collapse", List, "collapse", "Collapse repeated calls", ["c"]),
    info!(Sort, "sort", List, "sort", "Sort by the next column", ["s"]),
    info!(SortReverse, "sort-reverse", List, "reverse", "Reverse the sort", ["S"]),
    info!(Columns, "columns", List, "columns", "Choose columns", ["C"]),
    info!(Find, "find", List, "filter", "Filter the list, or search the body in the detail pane", ["/"]),
    info!(FindNext, "find-next", Detail, "next match", "Next search match", ["n"]),
    info!(FindPrev, "find-previous", Detail, "previous match", "Previous search match", ["N"]),
    info!(Pin, "pin", List, "pin", "Pin or unpin the request", ["m"]),
    info!(
        NewRule,
        "new-rule",
        List,
        "new rule",
        "New rule matching the request (in .traffic-police/rules.toml)",
        ["r"]
    ),
    info!(Diff, "diff", List, "diff", "Mark for diff (the second mark opens the diff)", ["d"]),
    info!(Copy, "copy", Session, "copy", "Copy: cURL, URL, headers, body, value", ["y"]),
    info!(Save, "save", Session, "save body", "Save a body to a file", ["w"]),
    info!(Export, "export", Session, "export", "Export: HAR or session file", ["e"]),
    info!(
        Parsed,
        "parsed",
        Detail,
        "parsed/source",
        "Parsed or source view of the body; pretty format of WebSocket messages",
        ["p"]
    ),
    info!(Original, "original", Detail, "original", "Original or rule-modified response", ["o"]),
    info!(BodyTab, "body-tab", Detail, "req/resp body", "Body box: the response body or the request body", ["b"]),
    info!(
        BodyBox,
        "body-box",
        Detail,
        "body box",
        "Show or hide the body box above the tabs ([ui] body_box sets it at start)",
        ["B"]
    ),
    info!(Jq, "jq", Detail, "jq", "jq filter on the body (empty clears)", ["|"]),
    info!(ScrollLeft, "scroll-left", Detail, "scroll left", "Scroll long lines left ([ui] wrap = false)", ["<"]),
    info!(ScrollRight, "scroll-right", Detail, "scroll right", "Scroll long lines right ([ui] wrap = false)", [">"]),
    info!(FoldAll, "fold-all", Detail, "fold all", "Fold every JSON node", ["["]),
    info!(UnfoldAll, "unfold-all", Detail, "unfold all", "Unfold every JSON node", ["]"]),
    info!(Palette, "palette", Session, "commands", "Command palette", [":"]),
    info!(Help, "help", Session, "help", "Help: every key", ["?"]),
    info!(Clear, "clear", Session, "clear", "Clear the session (asks first)", ["x"]),
    info!(
        Apps,
        "apps",
        Session,
        "attached apps",
        "Attached apps: go to one, as you left it, or attach another",
        ["ctrl+t l"]
    ),
    info!(
        SwitchApp,
        "switch-app",
        Session,
        "another app",
        "Another app, attached beside the ones there are (the device and app picker)",
        ["A"]
    ),
    info!(FrameRate, "frame-rate", Session, "fps", "Show or hide the frame rate (fps)", []),
    info!(MoveUp, "move-up", Rules, "move up", "Move the rule up (rules apply in order), or the form's action", ["K"]),
    info!(MoveDown, "move-down", Rules, "move down", "Move the rule down, or the form's action", ["J"]),
    info!(AddItem, "add", Rules, "add", "A new rule, or in the rule form a new action", ["a"]),
    info!(
        RemoveItem,
        "remove",
        Rules,
        "remove",
        "Rule form: remove the action or query parameter; attached apps: detach one",
        ["delete", "backspace"]
    ),
    info!(SaveRule, "save-rule", Rules, "save", "Rule form: save the rule to rules.toml", ["ctrl+s"]),
    info!(EditFile, "edit-file", Rules, "$EDITOR", "Open rules.toml in $EDITOR at the rule", ["E"]),
    // `:q` only, as in Neovim (2026-10-08); `[keymap]` can set keys, with or without `:q` (2026-10-12)
    info!(Quit, "quit", Session, "quit", "Quit", [":q"]),
];

impl Action {
    pub fn info(self) -> &'static Info {
        ACTIONS.iter().find(|i| i.action == self).expect("every action is in the table")
    }

    pub fn by_name(name: &str) -> Option<Action> {
        ACTIONS.iter().find(|i| i.name == name).map(|i| i.action)
    }
}

/// One key with its modifiers, as the user writes it (`ctrl+r`, `shift+tab`, `F`, `?`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Key {
    pub code: KeyCode,
    pub mods: KeyModifiers,
}

impl Key {
    /// The key of a terminal event. Shift is folded into the character for printable keys, so
    /// `G` and `shift+g` are the same key.
    pub fn of(k: &KeyEvent) -> Key {
        let mut mods = k.modifiers & (KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT);
        let code = match k.code {
            KeyCode::Char(c) => {
                mods.remove(KeyModifiers::SHIFT);
                KeyCode::Char(c)
            }
            KeyCode::BackTab => {
                mods.remove(KeyModifiers::SHIFT);
                KeyCode::BackTab
            }
            other => other,
        };
        Key { code, mods }
    }

    pub fn parse(s: &str) -> Result<Key, String> {
        let mut mods = KeyModifiers::NONE;
        let mut rest = s.trim();
        loop {
            let lower = rest.to_ascii_lowercase();
            if let Some(r) = lower.strip_prefix("ctrl+") {
                mods |= KeyModifiers::CONTROL;
                rest = &rest[rest.len() - r.len()..];
            } else if let Some(r) = lower.strip_prefix("alt+") {
                mods |= KeyModifiers::ALT;
                rest = &rest[rest.len() - r.len()..];
            } else if let Some(r) = lower.strip_prefix("shift+") {
                mods |= KeyModifiers::SHIFT;
                rest = &rest[rest.len() - r.len()..];
            } else {
                break;
            }
        }
        let code = match rest.to_ascii_lowercase().as_str() {
            "space" => KeyCode::Char(' '),
            "enter" | "return" => KeyCode::Enter,
            "esc" | "escape" => KeyCode::Esc,
            "tab" if mods.contains(KeyModifiers::SHIFT) => {
                mods.remove(KeyModifiers::SHIFT);
                KeyCode::BackTab
            }
            "tab" => KeyCode::Tab,
            "backtab" => KeyCode::BackTab,
            "up" => KeyCode::Up,
            "down" => KeyCode::Down,
            "left" => KeyCode::Left,
            "right" => KeyCode::Right,
            "home" => KeyCode::Home,
            "end" => KeyCode::End,
            "pgup" | "pageup" => KeyCode::PageUp,
            "pgdn" | "pagedown" => KeyCode::PageDown,
            "backspace" => KeyCode::Backspace,
            "delete" | "del" => KeyCode::Delete,
            f if f.len() > 1 && f.starts_with('f') && f[1..].parse::<u8>().is_ok_and(|n| (1..=12).contains(&n)) => {
                KeyCode::F(f[1..].parse().expect("checked"))
            }
            _ => {
                let mut chars = rest.chars();
                match (chars.next(), chars.next()) {
                    (Some(c), None) => {
                        let c = if mods.contains(KeyModifiers::SHIFT) { c.to_ascii_uppercase() } else { c };
                        mods.remove(KeyModifiers::SHIFT);
                        KeyCode::Char(c)
                    }
                    _ => return Err(format!("unknown key {s:?}")),
                }
            }
        };
        Ok(Key { code, mods })
    }
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.mods.contains(KeyModifiers::CONTROL) {
            f.write_str("Ctrl+")?;
        }
        if self.mods.contains(KeyModifiers::ALT) {
            f.write_str("Alt+")?;
        }
        if self.mods.contains(KeyModifiers::SHIFT) {
            f.write_str("Shift+")?;
        }
        match self.code {
            KeyCode::Char(' ') => f.write_str("Space"),
            KeyCode::Char(c) => write!(f, "{c}"),
            KeyCode::Enter => f.write_str("Enter"),
            KeyCode::Esc => f.write_str("Esc"),
            KeyCode::Tab => f.write_str("Tab"),
            KeyCode::BackTab => f.write_str("Shift+Tab"),
            KeyCode::Up => f.write_str("↑"),
            KeyCode::Down => f.write_str("↓"),
            KeyCode::Left => f.write_str("←"),
            KeyCode::Right => f.write_str("→"),
            KeyCode::Home => f.write_str("Home"),
            KeyCode::End => f.write_str("End"),
            KeyCode::PageUp => f.write_str("PgUp"),
            KeyCode::PageDown => f.write_str("PgDn"),
            KeyCode::Backspace => f.write_str("Backspace"),
            KeyCode::Delete => f.write_str("Del"),
            KeyCode::F(n) => write!(f, "F{n}"),
            other => write!(f, "{other:?}"),
        }
    }
}

/// What is pressed for an action: a key, or two one after the other, as `[keymap]` writes them
/// (`ctrl+t l`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Binding {
    pub key: Key,
    pub then: Option<Key>,
}

impl Binding {
    pub fn parse(s: &str) -> Result<Binding, String> {
        let mut keys = s.split_whitespace();
        let (key, then) = (keys.next().unwrap_or_default(), keys.next());
        if keys.next().is_some() {
            return Err(format!("{s:?} is more than two keys"));
        }
        Ok(Binding { key: Key::parse(key)?, then: then.map(Key::parse).transpose()? })
    }

    /// Whether both cannot be there: the same keys, or one is the first key of the other, which
    /// then would never come to its second.
    fn clashes(&self, other: &Binding) -> bool {
        self.key == other.key && (self.then == other.then || self.then.is_none() || other.then.is_none())
    }
}

impl From<Key> for Binding {
    fn from(key: Key) -> Binding {
        Binding { key, then: None }
    }
}

impl fmt::Display for Binding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.key.fmt(f)?;
        match &self.then {
            Some(then) => write!(f, " {then}"),
            None => Ok(()),
        }
    }
}

/// An action's keys as `[keymap]` writes them, and whether they include `":q"`: only quit takes
/// that, and `":wq"`, `":x"` and Neovim's other quit commands mean the same. `":"` alone is the key.
fn bindings(action: Action, written: &[String]) -> Result<(Vec<Binding>, bool), String> {
    let mut keys = Vec::new();
    let mut colon_q = false;
    for w in written {
        match w.trim().strip_prefix(':') {
            Some(command) if !command.is_empty() => {
                if action != Action::Quit {
                    return Err(format!("{w:?} is not a key; only quit takes a command (\":q\")"));
                }
                if !crate::palette::is_quit_command(command) {
                    return Err(format!("{w:?} is not a command that quits; use \":q\" (or :wq, :x, as in Neovim)"));
                }
                colon_q = true;
            }
            _ => keys.push(Binding::parse(w)?),
        }
    }
    Ok((keys, colon_q))
}

/// Keys to actions. Built from the defaults, then the user's `[keymap]`: naming an action
/// there replaces its default keys.
#[derive(Debug, Clone)]
pub struct Keymap {
    by_key: HashMap<Binding, Action>,
    by_action: HashMap<Action, Vec<Binding>>,
    /// `":q"` among quit's keys (see [`Keymap::colon_q`]).
    colon_q: bool,
}

impl Default for Keymap {
    fn default() -> Self {
        let mut m = Keymap { by_key: HashMap::new(), by_action: HashMap::new(), colon_q: false };
        for i in ACTIONS {
            let written: Vec<String> = i.keys.iter().map(|k| k.to_string()).collect();
            let (keys, colon_q) = bindings(i.action, &written).expect("default keys parse");
            if i.action == Action::Quit {
                m.colon_q = colon_q;
            }
            m.set(i.action, keys);
        }
        m
    }
}

impl Keymap {
    fn set(&mut self, action: Action, keys: Vec<Binding>) {
        for old in self.by_action.remove(&action).unwrap_or_default() {
            self.by_key.remove(&old);
        }
        for k in keys {
            // a key moved to this action leaves the action that had it, and so does one that is
            // now the first of two, or that two began with
            let gone: Vec<Binding> = self.by_key.keys().filter(|b| b.clashes(&k)).copied().collect();
            for b in gone {
                if let Some(v) = self.by_key.remove(&b).and_then(|had| self.by_action.get_mut(&had)) {
                    v.retain(|x| *x != b);
                }
            }
            self.by_key.insert(k, action);
            self.by_action.entry(action).or_default().push(k);
        }
    }

    /// Apply `[keymap]` entries: `name = "key"` or `name = ["key", "key"]` (an empty list
    /// unbinds). Errors name the line's problem and the valid action names.
    pub fn apply(&mut self, entries: &[(String, Vec<String>)]) -> Vec<String> {
        let mut errors = Vec::new();
        for (name, keys) in entries {
            let Some(action) = Action::by_name(name) else {
                let names: Vec<&str> = ACTIONS.iter().map(|i| i.name).collect();
                errors.push(format!("unknown action {name:?}; valid names: {}", names.join(", ")));
                continue;
            };
            match bindings(action, keys) {
                Ok((keys, colon_q)) => {
                    if action == Action::Quit {
                        self.colon_q = colon_q;
                    }
                    self.set(action, keys);
                }
                Err(e) => errors.push(format!("{name}: {e}")),
            }
        }
        errors
    }

    pub fn action(&self, k: &KeyEvent) -> Option<Action> {
        self.by_key.get(&Key::of(k).into()).copied()
    }

    /// The key, when it is the first of two for some action.
    pub fn begins(&self, k: &KeyEvent) -> Option<Key> {
        let key = Key::of(k);
        self.by_key.keys().any(|b| b.key == key && b.then.is_some()).then_some(key)
    }

    /// The action of `first` and then this key, also with the first one's Ctrl or Alt still held
    /// (`Ctrl+t Ctrl+l` for `Ctrl+t l`).
    pub fn after(&self, first: Key, k: &KeyEvent) -> Option<Action> {
        let then = Key::of(k);
        let let_go = Key { mods: then.mods.difference(first.mods), ..then };
        [then, let_go].iter().find_map(|&then| self.by_key.get(&Binding { key: first, then: Some(then) }).copied())
    }

    /// The keys that go on after `first`, and what they do, for the footer.
    pub fn after_labels(&self, first: Key) -> Vec<(String, &'static str)> {
        let then = |i: &'static Info| {
            let seconds = self.keys(i.action).iter().filter(move |b| b.key == first).filter_map(|b| b.then);
            seconds.map(|then| (then.to_string(), i.hint))
        };
        ACTIONS.iter().flat_map(then).collect()
    }

    pub fn keys(&self, action: Action) -> &[Binding] {
        self.by_action.get(&action).map_or(&[], |v| v.as_slice())
    }

    /// Whether `:q` quits (and `:q!`, `:wq`, `:x`, … as in Neovim): when quit's keys in
    /// `[keymap]` include `":q"`, as by default, and whenever no key quits, so that something
    /// always does (`quit = []`, or its last key taken by another action).
    pub fn colon_q(&self) -> bool {
        self.colon_q || self.keys(Action::Quit).is_empty()
    }

    /// An action's keys as hints show them, and for quit `:q` when it quits.
    pub fn labels(&self, action: Action) -> Vec<String> {
        let mut labels: Vec<String> = self.keys(action).iter().map(ToString::to_string).collect();
        if action == Action::Quit && self.colon_q() {
            labels.push(":q".into());
        }
        labels
    }

    /// The first of an action's labels, for hints ("" when it has none).
    pub fn key_label(&self, action: Action) -> String {
        self.labels(action).into_iter().next().unwrap_or_default()
    }

    /// An action's key and what it does there, for the end of a text (` · Esc clears`); nothing
    /// when the action has no key.
    pub fn note(&self, action: Action, does: &str) -> String {
        match self.key_label(action) {
            key if key.is_empty() => String::new(),
            key => format!(" · {key} {does}"),
        }
    }

    /// What keys do, as a sentence after another (` / changes the filter, Esc clears the range.`):
    /// of the actions that have a key, and nothing when none has.
    pub fn ways(&self, does: &[(Action, &str)]) -> String {
        let keyed = does.iter().map(|&(action, does)| (self.key_label(action), does));
        let ways: Vec<String> =
            keyed.filter(|(key, _)| !key.is_empty()).map(|(key, does)| format!("{key} {does}")).collect();
        if ways.is_empty() { String::new() } else { format!(" {}.", ways.join(", ")) }
    }

    /// What quits, said when `q` or Ctrl+C does not.
    pub fn quit_hint(&self) -> String {
        let keys: Vec<String> = self.keys(Action::Quit).iter().map(ToString::to_string).collect();
        match (keys.join(" or "), self.colon_q()) {
            (keys, _) if keys.is_empty() => "type :q and press Enter to quit".into(),
            (keys, false) => format!("press {keys} to quit"),
            (keys, true) => format!("press {keys}, or type :q and press Enter, to quit"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, mods)
    }

    #[test]
    fn default_keys_resolve() {
        let m = Keymap::default();
        assert_eq!(m.action(&ev(KeyCode::Char('j'), KeyModifiers::NONE)), Some(Action::Down));
        assert_eq!(m.action(&ev(KeyCode::Char(' '), KeyModifiers::NONE)), Some(Action::Pause));
        // terminals report capital letters with or without SHIFT
        assert_eq!(m.action(&ev(KeyCode::Char('G'), KeyModifiers::SHIFT)), Some(Action::Bottom));
        assert_eq!(m.action(&ev(KeyCode::Char('G'), KeyModifiers::NONE)), Some(Action::Bottom));
        assert_eq!(m.action(&ev(KeyCode::BackTab, KeyModifiers::SHIFT)), Some(Action::FocusPrev));
        assert_eq!(m.key_label(Action::Pause), "Space");
        // Neovim's half-page jumps (Ctrl+P too), and Ctrl+G to the bottom
        assert_eq!(m.action(&ev(KeyCode::Char('d'), KeyModifiers::CONTROL)), Some(Action::HalfPageDown));
        assert_eq!(m.action(&ev(KeyCode::Char('u'), KeyModifiers::CONTROL)), Some(Action::HalfPageUp));
        assert_eq!(m.action(&ev(KeyCode::Char('p'), KeyModifiers::CONTROL)), Some(Action::HalfPageUp));
        assert_eq!(m.action(&ev(KeyCode::Char('g'), KeyModifiers::CONTROL)), Some(Action::Bottom));
        assert_eq!(m.action(&ev(KeyCode::Char('b'), KeyModifiers::NONE)), Some(Action::BodyTab));
        assert_eq!(m.action(&ev(KeyCode::Char('B'), KeyModifiers::SHIFT)), Some(Action::BodyBox));
    }

    #[test]
    fn every_action_has_a_unique_name() {
        let mut names: Vec<&str> = ACTIONS.iter().map(|i| i.name).collect();
        names.sort();
        let n = names.len();
        names.dedup();
        assert_eq!(names.len(), n);
    }

    #[test]
    fn keymap_overrides_replace_and_steal_keys() {
        let mut m = Keymap::default();
        let errors = m.apply(&[
            ("pause".into(), vec!["ctrl+p".into()]),
            ("freeze".into(), vec!["space".into()]),
            ("quit".into(), vec![]),
            ("fly".into(), vec!["f".into()]),
            ("copy".into(), vec!["ctrl+shift+notakey".into()]),
        ]);
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(errors[0].contains("unknown action \"fly\""));
        assert_eq!(m.action(&ev(KeyCode::Char('p'), KeyModifiers::CONTROL)), Some(Action::Pause));
        assert_eq!(m.action(&ev(KeyCode::Char(' '), KeyModifiers::NONE)), Some(Action::Freeze));
        assert_eq!(m.action(&ev(KeyCode::Char('q'), KeyModifiers::NONE)), None);
        assert_eq!(m.action(&ev(KeyCode::Char('F'), KeyModifiers::NONE)), None, "freeze's old key is gone");
        assert!(m.keys(Action::Pause).iter().all(|k| k.key.code != KeyCode::Char(' ')));
        assert_eq!(Key::parse("shift+tab").unwrap().code, KeyCode::BackTab);
        assert_eq!(Key::parse("shift+g").unwrap(), Key::parse("G").unwrap());
    }

    #[test]
    fn two_keys_one_after_the_other() {
        let ctrl_t = ev(KeyCode::Char('t'), KeyModifiers::CONTROL);
        let l = ev(KeyCode::Char('l'), KeyModifiers::NONE);
        let mut m = Keymap::default();
        assert_eq!(m.key_label(Action::Apps), "Ctrl+t l");
        assert_eq!(m.action(&ctrl_t), None, "the first key alone does nothing");
        assert_eq!(m.begins(&l), None);
        let first = m.begins(&ctrl_t).expect("the first of two");
        assert_eq!(m.after(first, &l), Some(Action::Apps));
        assert_eq!(m.after(first, &ev(KeyCode::Char('l'), KeyModifiers::CONTROL)), Some(Action::Apps), "Ctrl held");
        assert_eq!(m.after(first, &ev(KeyCode::Char('L'), KeyModifiers::SHIFT)), None);
        assert_eq!(m.after(first, &ctrl_t), None);
        assert_eq!(m.after_labels(first), [("l".to_string(), "attached apps")]);
        assert_eq!(m.action(&l), Some(Action::Right), "a second key keeps what it does alone");
        // more on the same first key, and one that ends in a key with Ctrl
        let two = |keys: &[&str]| keys.iter().map(|k| k.to_string()).collect::<Vec<_>>();
        let errors = m.apply(&[
            ("switch-app".into(), two(&["A", "ctrl+t a"])),
            ("copy".into(), two(&["ctrl+t ctrl+l"])),
            ("pause".into(), two(&["ctrl+t l x"])),
        ]);
        assert_eq!(errors, ["pause: \"ctrl+t l x\" is more than two keys"]);
        assert_eq!(m.after(first, &ev(KeyCode::Char('a'), KeyModifiers::NONE)), Some(Action::SwitchApp));
        assert_eq!(m.after(first, &ev(KeyCode::Char('l'), KeyModifiers::CONTROL)), Some(Action::Copy));
        assert_eq!(m.after(first, &l), Some(Action::Apps));
        assert_eq!(m.labels(Action::SwitchApp), ["A", "Ctrl+t a"]);
        // a key alone takes the ones that began with it, and the first of two takes the key alone
        assert!(m.apply(&[("freeze".into(), two(&["ctrl+t"])), ("find".into(), two(&["g f"]))]).is_empty());
        assert_eq!((m.action(&ctrl_t), m.begins(&ctrl_t)), (Some(Action::Freeze), None));
        assert!(m.keys(Action::Apps).is_empty() && m.keys(Action::Copy).is_empty());
        assert_eq!(m.labels(Action::SwitchApp), ["A"]);
        let g = ev(KeyCode::Char('g'), KeyModifiers::NONE);
        assert_eq!(m.action(&g), None);
        assert_eq!(m.labels(Action::Top), ["Home"]);
        assert_eq!(m.after(Key::of(&g), &ev(KeyCode::Char('f'), KeyModifiers::NONE)), Some(Action::Find));
    }

    /// No default binding is lost to another one.
    #[test]
    fn the_default_keys_do_not_clash() {
        let m = Keymap::default();
        for i in ACTIONS {
            let written = i.keys.iter().filter(|k| !k.starts_with(":") || k.len() == 1).count();
            assert_eq!(m.keys(i.action).len(), written, "{}", i.name);
        }
    }

    #[test]
    fn quit_takes_keys_and_colon_q() {
        let q = ev(KeyCode::Char('q'), KeyModifiers::NONE);
        let ctrl_c = ev(KeyCode::Char('c'), KeyModifiers::CONTROL);
        let quit = |keys: &[&str]| {
            let mut m = Keymap::default();
            let errors = m.apply(&[("quit".into(), keys.iter().map(|k| k.to_string()).collect())]);
            assert!(errors.is_empty(), "{errors:?}");
            m
        };
        // by default `:q` alone, as in Neovim
        let m = Keymap::default();
        assert!(m.colon_q());
        assert_eq!(m.action(&q), None);
        assert_eq!(m.labels(Action::Quit), [":q"]);
        assert_eq!(m.quit_hint(), "type :q and press Enter to quit");
        assert_eq!(m.note(Action::Back, "clears"), " · Esc clears");
        // `q` instead
        let m = quit(&["q"]);
        assert_eq!(m.action(&q), Some(Action::Quit));
        assert!(!m.colon_q());
        assert_eq!(m.labels(Action::Quit), ["q"]);
        assert_eq!(m.quit_hint(), "press q to quit");
        // keys and `:q` (`:wq` and the other quit commands mean the same), Ctrl+C among them
        let m = quit(&["q", "ctrl+c", ":wq"]);
        assert_eq!(m.action(&ctrl_c), Some(Action::Quit));
        assert!(m.colon_q());
        assert_eq!(m.key_label(Action::Quit), "q");
        assert_eq!(m.labels(Action::Quit).len(), 3);
        assert_eq!(m.quit_hint(), "press q or Ctrl+c, or type :q and press Enter, to quit");
        assert!(quit(&[":q"]).colon_q() && quit(&[":q"]).keys(Action::Quit).is_empty());
        // something always quits: with no key left, `:q` does
        assert!(quit(&[]).colon_q());
        let mut m = quit(&["q"]);
        assert!(m.apply(&[("pause".into(), vec!["q".into()])]).is_empty());
        assert_eq!(m.action(&q), Some(Action::Pause));
        assert!(m.colon_q(), "quit's only key went to pause");
        // only quit takes a command, and only one that quits; `":"` alone is a key
        let mut m = quit(&["q"]);
        let errors = m.apply(&[
            ("copy".into(), vec![":q".into()]),
            ("quit".into(), vec![":w".into()]),
            ("palette".into(), vec![":".into()]),
        ]);
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(errors[0].starts_with("copy: \":q\" is not a key"), "{}", errors[0]);
        assert!(errors[1].starts_with("quit: \":w\" is not a command that quits"), "{}", errors[1]);
        assert_eq!(m.action(&q), Some(Action::Quit), "a wrong entry leaves quit as it was");
        assert!(!m.colon_q());
        assert_eq!(m.action(&ev(KeyCode::Char(':'), KeyModifiers::NONE)), Some(Action::Palette));
    }
}
