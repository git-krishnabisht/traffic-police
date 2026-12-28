//! The rule form (ARCHITECTURE.md §5.11.1): one rule of `rules.toml`, made or changed inside the
//! Rules view. Every change is checked at once with the file's own checks, each problem shown at
//! its field, and a rule with problems cannot be saved. The form says how many captured requests
//! the match selects and can show them in the list. Saving writes the rule into the file and
//! leaves the rest of it as it was (comments, blank lines, the other rules); `$EDITOR` stays one
//! key away.

use std::ops::Range;
use std::path::PathBuf;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::Span;
use traffic_police_core::project::DIR;
use traffic_police_core::ruleform::{
    self, ACTION_TYPES, ActionDraft, ActionSlot, BodySource, EXCEPTIONS, Field, HEADER_OPS, METHODS, Matcher,
    PatternDraft, PatternKind, RuleDraft,
};
use traffic_police_core::rules::{self, RulesFile};
use tui_input::Input;
use tui_input::backend::crossterm::EventHandler;

use crate::actions::{Action, Keymap};
use crate::app::{App, Focus, Overlay, Target, View};
use crate::cells::{cols, truncate};
use crate::input;
use crate::rules::gone;
use crate::scroll::Scroll;
use crate::share::{Menu, MenuAction, MenuItem};
use crate::theme::Theme;
use crate::ui::tick;

/// A field of an action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Ms,
    Exception,
    Message,
    Code,
    Reason,
    Op,
    Name,
    Value,
    Source,
    Body,
    ContentType,
    Find,
    With,
    Regex,
}

/// One line of the form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Row {
    Section(&'static str),
    Blank,
    Id,
    Name,
    Enabled,
    CacheRewrites,
    Methods,
    Scheme,
    Host,
    Path,
    Port,
    QueryName(usize),
    QueryValue(usize),
    AddQuery,
    /// An action's type (its first line).
    Action(usize),
    ActionField(usize, Key),
    AddAction,
    Matches,
}

impl Row {
    fn selectable(self) -> bool {
        !matches!(self, Row::Section(_) | Row::Blank)
    }

    /// The field whose problems show on this line.
    fn field(self) -> Option<Field> {
        Some(match self {
            Row::Id => Field::Id,
            Row::Name => Field::Name,
            Row::Enabled => Field::Enabled,
            Row::CacheRewrites => Field::CacheRewrites,
            Row::Methods => Field::Methods,
            Row::Scheme => Field::Scheme,
            Row::Host => Field::Host,
            Row::Path => Field::Path,
            Row::Port => Field::Port,
            Row::QueryName(i) => Field::Query(i),
            Row::Action(i) => Field::Action(i),
            _ => return None,
        })
    }
}

/// The form's state, kept in [`App::form`] while it is open.
#[derive(Debug, Clone)]
pub struct RuleForm {
    pub draft: RuleDraft,
    /// The rule's place among the file's rules; `None` for a new rule (appended on save).
    pub index: Option<usize>,
    /// The rule as it was when the form opened: leaving asks first when they differ.
    opened: RuleDraft,
    pub cursor: usize,
    /// The methods line: which method the cursor is on.
    pub chip: usize,
    /// A field being typed into, and what it held before (Esc puts it back).
    pub editing: Option<(Input, String)>,
    pub problems: Vec<(Field, String)>,
    /// How many captured requests the match selects, or why it cannot be tried here.
    pub matches: Result<(usize, usize), String>,
    /// The part of its lines on screen.
    pub list: Scroll,
    /// Where `.traffic-police/` is (body files are read from there).
    base: PathBuf,
    /// The ids of the file's other rules.
    others: Vec<String>,
}

impl RuleForm {
    fn new(draft: RuleDraft, index: Option<usize>, file: Option<&RulesFile>, base: PathBuf) -> RuleForm {
        let others = file
            .map(|f| {
                f.entries.iter().enumerate().filter(|(i, _)| Some(*i) != index).map(|(_, e)| e.id.clone()).collect()
            })
            .unwrap_or_default();
        let mut form = RuleForm {
            opened: draft.clone(),
            draft,
            index,
            cursor: 0,
            chip: 0,
            editing: None,
            problems: Vec::new(),
            matches: Ok((0, 0)),
            list: Scroll::default(),
            base,
            others,
        };
        form.cursor = form.rows().iter().position(|r| r.selectable()).unwrap_or(0);
        form
    }

    pub fn is_new(&self) -> bool {
        self.index.is_none()
    }

    pub fn changed(&self) -> bool {
        self.draft != self.opened
    }

    /// The lines of the form, from the rule as it is now.
    pub fn rows(&self) -> Vec<Row> {
        let d = &self.draft;
        let mut rows = vec![Row::Section("Rule"), Row::Id, Row::Name, Row::Enabled, Row::CacheRewrites];
        rows.extend([Row::Blank, Row::Section("Match"), Row::Methods, Row::Scheme, Row::Host, Row::Path, Row::Port]);
        for i in 0..d.query.len() {
            rows.extend([Row::QueryName(i), Row::QueryValue(i)]);
        }
        rows.extend([Row::AddQuery, Row::Blank, Row::Section("Actions, in order")]);
        for (i, slot) in d.actions.iter().enumerate() {
            rows.push(Row::Action(i));
            let keys: &[Key] = match &slot.action {
                ActionDraft::Delay { .. } => &[Key::Ms],
                ActionDraft::Fail { .. } => &[Key::Exception, Key::Message],
                ActionDraft::Status { .. } => &[Key::Code, Key::Reason],
                ActionDraft::Header { op, .. } if op == "remove" => &[Key::Op, Key::Name],
                ActionDraft::Header { .. } => &[Key::Op, Key::Name, Key::Value],
                ActionDraft::Body { .. } => &[Key::Source, Key::Body, Key::ContentType],
                ActionDraft::Replace { .. } => &[Key::Find, Key::With, Key::Regex],
            };
            rows.extend(keys.iter().map(|k| Row::ActionField(i, *k)));
        }
        rows.extend([Row::AddAction, Row::Blank, Row::Matches]);
        rows
    }

    fn row(&self) -> Row {
        let rows = self.rows();
        rows.get(self.cursor.min(rows.len().saturating_sub(1))).copied().unwrap_or(Row::Id)
    }

    /// The text of a line that is typed into, `None` for the others.
    fn text_of(&self, row: Row) -> Option<String> {
        let d = &self.draft;
        Some(match row {
            Row::Id => d.id.clone(),
            Row::Name => d.name.clone(),
            Row::Host => d.host.text.clone(),
            Row::Path => d.path.text.clone(),
            Row::Port => d.port.clone(),
            Row::QueryName(i) => d.query.get(i)?.0.clone(),
            Row::QueryValue(i) => d.query.get(i)?.1.text.clone(),
            Row::ActionField(i, k) => {
                let a = &d.actions.get(i)?.action;
                match (a, k) {
                    (ActionDraft::Delay { ms }, Key::Ms) => ms.clone(),
                    (ActionDraft::Fail { message, .. }, Key::Message) => message.clone(),
                    (ActionDraft::Status { code, .. }, Key::Code) => code.clone(),
                    (ActionDraft::Status { reason, .. }, Key::Reason) => reason.clone(),
                    (ActionDraft::Header { name, .. }, Key::Name) => name.clone(),
                    (ActionDraft::Header { value, .. }, Key::Value) => value.clone(),
                    (ActionDraft::Body { value, .. }, Key::Body) => value.clone(),
                    (ActionDraft::Body { content_type, .. }, Key::ContentType) => content_type.clone(),
                    (ActionDraft::Replace { find, .. }, Key::Find) => find.clone(),
                    (ActionDraft::Replace { with, .. }, Key::With) => with.clone(),
                    _ => return None,
                }
            }
            _ => return None,
        })
    }

    fn set_text(&mut self, row: Row, v: String) {
        let d = &mut self.draft;
        match row {
            Row::Id => d.id = v,
            Row::Name => d.name = v,
            Row::Host => d.host.text = v,
            Row::Path => d.path.text = v,
            Row::Port => d.port = v,
            Row::QueryName(i) => {
                if let Some(q) = d.query.get_mut(i) {
                    q.0 = v;
                }
            }
            Row::QueryValue(i) => {
                if let Some(q) = d.query.get_mut(i) {
                    q.1.text = v;
                }
            }
            Row::ActionField(i, k) => {
                let Some(slot) = d.actions.get_mut(i) else { return };
                match (&mut slot.action, k) {
                    (ActionDraft::Delay { ms }, Key::Ms) => *ms = v,
                    (ActionDraft::Fail { message, .. }, Key::Message) => *message = v,
                    (ActionDraft::Status { code, .. }, Key::Code) => *code = v,
                    (ActionDraft::Status { reason, .. }, Key::Reason) => *reason = v,
                    (ActionDraft::Header { name, .. }, Key::Name) => *name = v,
                    (ActionDraft::Header { value, .. }, Key::Value) => *value = v,
                    (ActionDraft::Body { value, .. }, Key::Body) => *value = v,
                    (ActionDraft::Body { content_type, .. }, Key::ContentType) => *content_type = v,
                    (ActionDraft::Replace { find, .. }, Key::Find) => *find = v,
                    (ActionDraft::Replace { with, .. }, Key::With) => *with = v,
                    _ => {}
                }
            }
            _ => {}
        }
    }

    /// How the text of a line matches (the host, the path and a query parameter's value), shown
    /// before it.
    fn pattern_kind(&self, row: Row) -> Option<PatternKind> {
        let d = &self.draft;
        match row {
            Row::Host => Some(d.host.kind),
            Row::Path => Some(d.path.kind),
            Row::QueryValue(i) => d.query.get(i).map(|q| q.1.kind),
            _ => None,
        }
    }

    /// What left and right go through on a line; `None` where they do nothing.
    fn choices(&self, row: Row) -> Option<&'static str> {
        Some(match row {
            Row::Methods => "the methods",
            Row::Scheme => "any, http, https",
            Row::Host | Row::Path | Row::QueryValue(_) => "exact, glob, regex",
            Row::Action(_) => "another type",
            Row::ActionField(_, Key::Exception) => "another one",
            Row::ActionField(_, Key::Op) => "set, add, remove",
            Row::ActionField(_, Key::Source) => "text, a file in .traffic-police/, base64",
            _ => return None,
        })
    }

    /// The keys that do something where the cursor is, and what (for the footer).
    pub(crate) fn hints(&self) -> Vec<(&'static [Action], &'static str)> {
        use Action as A;
        let row = self.row();
        let mut hints: Vec<(&'static [Action], &'static str)> = vec![(&[A::Up, A::Down], "move")];
        if self.choices(row).is_some() {
            hints.push((&[A::Left, A::Right], "choose"));
        }
        let enter = match row {
            Row::AddQuery | Row::AddAction => "add",
            Row::Matches => "list them",
            Row::Enabled | Row::CacheRewrites | Row::Methods | Row::ActionField(_, Key::Regex) => "on/off",
            r if self.multi_line(r) => "",
            r if self.text_of(r).is_some() => "edit",
            _ => "",
        };
        if !enter.is_empty() {
            hints.push((&[A::Activate], enter));
        }
        hints.extend([(&[A::SaveRule] as &[_], "save"), (&[A::Back], "leave"), (&[A::AddItem], "add an action")]);
        if matches!(row, Row::Action(_) | Row::ActionField(..)) {
            hints.extend([(&[A::RemoveItem] as &[_], "remove"), (&[A::MoveUp, A::MoveDown], "move the action")]);
        } else if matches!(row, Row::QueryName(_) | Row::QueryValue(_)) {
            hints.push((&[A::RemoveItem], "remove"));
        }
        hints.extend([(&[A::EditFile] as &[_], "$EDITOR"), (&[A::Help], "help")]);
        hints
    }

    /// The text being typed goes into its field.
    fn typed(&mut self) {
        let row = self.row();
        if let Some(v) = self.editing.as_ref().map(|(input, _)| input.value().to_string()) {
            self.set_text(row, v);
        }
    }

    /// The cursor on line `i`; typing in another line ends, its text kept.
    pub fn click(&mut self, i: usize) {
        if i != self.cursor {
            self.editing = None;
        }
        if self.rows().get(i).is_some_and(|r| r.selectable()) {
            self.cursor = i;
        }
    }

    /// The wheel: the cursor goes `by` lines, and the view with it. Not while a field is typed
    /// in.
    pub(crate) fn wheel(&mut self, by: isize) {
        if self.editing.is_none() {
            self.move_cursor(by.signum(), by.unsigned_abs());
        }
    }

    /// The cursor on a line that can be chosen, after lines went: where it is, or the last one
    /// before it.
    fn settle(&mut self) {
        let rows = self.rows();
        let last = self.cursor.min(rows.len().saturating_sub(1));
        self.cursor = (0..=last).rev().find(|&i| rows[i].selectable()).unwrap_or(0);
    }

    /// A text that cannot be typed into on one line (a body with line breaks): `$EDITOR` it is.
    fn multi_line(&self, row: Row) -> bool {
        self.text_of(row).is_some_and(|t| t.contains('\n'))
    }

    /// Left and right on a line with choices: the previous or next one.
    fn cycle(&mut self, row: Row, dir: isize) -> bool {
        fn step<T: Copy + PartialEq>(all: &[T], cur: T, dir: isize) -> T {
            let i = all.iter().position(|x| *x == cur).unwrap_or(0) as isize;
            all[(i + dir).rem_euclid(all.len() as isize) as usize]
        }
        let d = &mut self.draft;
        match row {
            Row::Scheme => d.scheme = step(&["", "http", "https"], d.scheme.as_str(), dir).to_string(),
            Row::Host => d.host.kind = step(&PatternKind::ALL, d.host.kind, dir),
            Row::Path => d.path.kind = step(&PatternKind::ALL, d.path.kind, dir),
            Row::QueryValue(i) => {
                if let Some(q) = d.query.get_mut(i) {
                    q.1.kind = step(&PatternKind::ALL, q.1.kind, dir);
                }
            }
            Row::Action(i) => {
                let Some(slot) = d.actions.get_mut(i) else { return false };
                let kind = step(&ACTION_TYPES, slot.action.kind(), dir);
                slot.action = ActionDraft::new(kind);
            }
            Row::ActionField(i, k) => {
                let Some(slot) = d.actions.get_mut(i) else { return false };
                match (&mut slot.action, k) {
                    (ActionDraft::Fail { exception, .. }, Key::Exception) => {
                        *exception = step(&EXCEPTIONS, exception.as_str(), dir).to_string()
                    }
                    (ActionDraft::Header { op, .. }, Key::Op) => *op = step(&HEADER_OPS, op.as_str(), dir).to_string(),
                    (ActionDraft::Body { source, value, .. }, Key::Source) => {
                        *source = step(&BodySource::ALL, *source, dir);
                        value.clear();
                    }
                    _ => return false,
                }
            }
            _ => return false,
        }
        true
    }

    /// Space or Enter on an on/off line.
    fn toggle(&mut self, row: Row) -> bool {
        let d = &mut self.draft;
        match row {
            Row::Enabled => d.enabled = !d.enabled,
            Row::CacheRewrites => d.cache_rewrites = !d.cache_rewrites,
            Row::Methods => {
                let all = method_chips(d);
                let Some(m) = all.get(self.chip.min(all.len().saturating_sub(1))).cloned() else { return false };
                match d.methods.iter().position(|x| *x == m) {
                    Some(i) => {
                        d.methods.remove(i);
                    }
                    None => {
                        d.methods.push(m);
                        // in the checklist's order
                        d.methods.sort_by_key(|x| all.iter().position(|a| a == x).unwrap_or(usize::MAX));
                    }
                }
            }
            Row::ActionField(i, Key::Regex) => {
                if let Some(ActionSlot { action: ActionDraft::Replace { regex, .. }, .. }) = d.actions.get_mut(i) {
                    *regex = !*regex;
                }
            }
            _ => return false,
        }
        true
    }

    /// The checks again, and the match tried on the captured requests.
    pub(crate) fn recheck(&mut self, store: &traffic_police_core::store::SessionStore) {
        let others: Vec<&str> = self.others.iter().map(String::as_str).collect();
        self.problems = self.draft.problems(&others, &self.base);
        self.matches = self.matcher().map(|m| (store.txns().iter().filter(|t| m.matches(t)).count(), store.len()));
    }

    /// The match as it is now, or why it cannot be tried here.
    fn matcher(&self) -> Result<Matcher, String> {
        self.draft.wire_match().ok_or_else(|| "the match has a problem".to_string()).and_then(|m| Matcher::new(&m))
    }

    fn move_cursor(&mut self, dir: isize, steps: usize) {
        let rows = self.rows();
        let mut c = self.cursor as isize;
        for _ in 0..steps.max(1) {
            let mut next = c + dir;
            while next >= 0 && (next as usize) < rows.len() && !rows[next as usize].selectable() {
                next += dir;
            }
            if next < 0 || next as usize >= rows.len() {
                break;
            }
            c = next;
        }
        self.cursor = c as usize;
    }

    /// The cursor on the first line of what `pred` picks.
    fn go_to(&mut self, pred: impl Fn(Row) -> bool) {
        if let Some(i) = self.rows().into_iter().position(pred) {
            self.cursor = i;
        }
    }
}

/// The methods the checklist shows: the usual ones, then any other the rule names.
fn method_chips(d: &RuleDraft) -> Vec<String> {
    let mut all: Vec<String> = METHODS.iter().map(|m| m.to_string()).collect();
    for m in &d.methods {
        if !all.contains(m) {
            all.push(m.clone());
        }
    }
    all
}

impl App {
    /// The `.traffic-police` directory, made in the working directory when there is none.
    fn rules_dir_or_create(&mut self) -> Option<PathBuf> {
        if let Some(d) = &self.rules_dir {
            return Some(d.clone());
        }
        let dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")).join(DIR);
        if let Err(e) = std::fs::create_dir_all(&dir) {
            self.flash(format!("cannot create {}: {e}", dir.display()));
            return None;
        }
        self.rules_dir = Some(dir.clone());
        Some(dir)
    }

    fn open_form(&mut self, draft: RuleDraft, index: Option<usize>) {
        let base = self.rules_dir.clone().unwrap_or_else(|| PathBuf::from(DIR));
        let mut form = RuleForm::new(draft, index, self.rules_file.as_ref(), base);
        form.recheck(self.view_store());
        self.form = Some(form);
        self.set_view(View::Rules);
        self.focus = crate::app::Focus::List;
    }

    /// Enter in the Rules view: the selected rule in the form.
    pub fn edit_rule_in_form(&mut self) {
        let Some(f) = &self.rules_file else {
            self.flash("these rules are built into the demo; a project's come from .traffic-police/rules.toml");
            return;
        };
        if f.entries.is_empty() {
            return self.new_rule_in_form();
        }
        let index = self.rules_cursor.min(f.entries.len() - 1);
        match RuleDraft::read(&f.text, index) {
            Ok(d) => self.open_form(d, Some(index)),
            Err(e) => {
                self.flash(format!("rules.toml does not read ({e}); opening it in $EDITOR"));
                self.edit_rules();
            }
        }
    }

    /// `r` in the Rules view: a new, empty rule in the form.
    pub fn new_rule_in_form(&mut self) {
        if self.rules_dir_or_create().is_none() {
            return;
        }
        let file = self.rules_path().map(|p| rules::load(&p)).unwrap_or_default();
        self.open_form(RuleDraft::blank(&file), None);
    }

    /// `r` on a request: a new rule that matches it, in the form (nothing is written until it is
    /// saved).
    pub fn new_rule_for_request(&mut self, txn: traffic_police_core::model::TxnIdx) {
        if self.rules_dir_or_create().is_none() {
            return;
        }
        let file = self.rules_path().map(|p| rules::load(&p)).unwrap_or_default();
        let t = self.view_store().txn(txn);
        let draft = RuleDraft::for_request(&file, t);
        // what the app's other sides send is read from outside, and cannot be changed
        let out_of_reach = match t.client.as_ref().map(|c| c.kind.as_str()) {
            Some("dart:io") => Some("Flutter (Dart) code"),
            Some("webview") => Some("web pages"),
            _ => None,
        };
        self.open_form(draft, None);
        if let Some(what) = out_of_reach {
            self.flash(format!("rules do not reach the app's {what}, only its Java and Kotlin code"));
            return;
        }
        self.flash(format!(
            "a rule that matches the request{}{}",
            self.keymap.note(Action::AddItem, "adds what it does"),
            self.keymap.note(Action::SaveRule, "saves it"),
        ));
    }

    /// A paste while a field of the form is typed in goes into it.
    pub(crate) fn form_paste(&mut self, text: &str) {
        let Some(form) = &mut self.form else { return };
        let Some((input, _)) = &mut form.editing else { return };
        input::insert(input, text);
        form.typed();
        self.form_recheck();
    }

    /// Keys while the form is open in the Rules view (the caller checked); true when used.
    pub fn form_key(&mut self, k: KeyEvent) -> bool {
        let Some(form) = &mut self.form else { return false };
        let row = form.row();
        if let Some((input, before)) = &mut form.editing {
            match k.code {
                KeyCode::Esc => {
                    let before = before.clone();
                    form.set_text(row, before);
                    form.editing = None;
                }
                KeyCode::Enter | KeyCode::Tab => {
                    form.editing = None;
                    if k.code == KeyCode::Tab {
                        form.move_cursor(1, 1);
                    }
                }
                _ => {
                    input.handle_event(&Event::Key(k));
                    form.typed();
                }
            }
            self.form_recheck();
            return true;
        }
        // Space toggles, as in any checklist
        if k.code == KeyCode::Char(' ') && !k.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) {
            if form.toggle(row) {
                self.form_recheck();
            }
            return true;
        }
        let Some(a) = self.keymap.action(&k) else { return true };
        self.form_action(a);
        true
    }

    /// A click on a line: the cursor goes there, and on the line it is on already the click does
    /// what Enter does.
    pub(crate) fn form_click(&mut self, i: usize) {
        self.focus = Focus::List;
        let Some(form) = &mut self.form else { return };
        let again = form.cursor == i && form.editing.is_none();
        form.click(i);
        if again {
            self.form_action(Action::Activate);
        }
    }

    /// A click on a method: ticked, or not any more.
    pub(crate) fn form_click_method(&mut self, method: usize) {
        self.focus = Focus::List;
        let Some(form) = &mut self.form else { return };
        form.editing = None;
        form.go_to(|r| r == Row::Methods);
        form.chip = method;
        self.form_action(Action::Pause);
    }

    pub(crate) fn form_action(&mut self, a: Action) {
        let page = usize::from(self.area.height / 2).max(1);
        let Some(form) = &mut self.form else { return };
        let row = form.row();
        let mut changed = false;
        match a {
            Action::Up | Action::FocusPrev => form.move_cursor(-1, 1),
            Action::Down | Action::FocusNext => form.move_cursor(1, 1),
            Action::PageUp | Action::HalfPageUp => form.move_cursor(-1, page),
            Action::PageDown | Action::HalfPageDown => form.move_cursor(1, page),
            Action::Top => form.move_cursor(-1, usize::MAX >> 1),
            Action::Bottom => form.move_cursor(1, usize::MAX >> 1),
            Action::Left | Action::Right => {
                let dir = if a == Action::Left { -1 } else { 1 };
                if row == Row::Methods {
                    let n = method_chips(&form.draft).len();
                    form.chip = (form.chip as isize + dir).clamp(0, n as isize - 1) as usize;
                } else {
                    changed = form.cycle(row, dir);
                }
            }
            Action::Activate => match row {
                Row::AddQuery => {
                    form.draft.query.push((String::new(), PatternDraft { kind: PatternKind::Glob, text: "*".into() }));
                    let i = form.draft.query.len() - 1;
                    form.go_to(|r| r == Row::QueryName(i));
                    form.editing = Some((Input::new(String::new()), String::new()));
                    changed = true;
                }
                Row::AddAction => return self.form_choose_action(),
                Row::Matches => return self.form_show_matches(),
                r if form.multi_line(r) => {
                    let edits = self.keymap.note(Action::EditFile, "edits it in $EDITOR");
                    self.flash(format!("this text has line breaks{edits}"));
                    return;
                }
                r => match form.text_of(r) {
                    Some(t) => form.editing = Some((Input::new(t.clone()), t)),
                    None => changed = form.toggle(r) || form.cycle(r, 1),
                },
            },
            Action::Pause => changed = form.toggle(row),
            Action::AddItem => return self.form_choose_action(),
            Action::RemoveItem => match row {
                Row::Action(i) | Row::ActionField(i, _) => {
                    form.draft.actions.remove(i);
                    // on the action that took its place, or the one before it
                    let i = i.min(form.draft.actions.len().saturating_sub(1));
                    form.go_to(|r| r == Row::Action(i) || r == Row::AddAction);
                    changed = true;
                }
                Row::QueryName(i) | Row::QueryValue(i) => {
                    form.draft.query.remove(i);
                    form.settle();
                    changed = true;
                }
                _ => {}
            },
            Action::MoveUp | Action::MoveDown => {
                if let Row::Action(i) | Row::ActionField(i, _) = row {
                    let j = if a == Action::MoveUp { i.checked_sub(1) } else { Some(i + 1) };
                    if let Some(j) = j.filter(|j| *j < form.draft.actions.len()) {
                        form.draft.actions.swap(i, j);
                        form.go_to(|r| r == Row::Action(j));
                        changed = true;
                    }
                }
            }
            Action::SaveRule => return self.form_save(),
            Action::EditFile => {
                if form.changed() {
                    let keys = &self.keymap;
                    self.flash(format!(
                        "the form has changes the file does not{}{}",
                        keys.note(Action::SaveRule, "saves them"),
                        keys.note(Action::Back, "leaves the form"),
                    ));
                    return;
                }
                let line =
                    form.index.and_then(|i| self.rules_file.as_ref().and_then(|f| f.entries.get(i))).map(|e| e.line);
                self.form = None;
                if let Some(line) = line
                    && let Some(path) = self.rules_path()
                {
                    self.editor_request = Some((path, line as u32));
                } else {
                    self.edit_rules();
                }
                return;
            }
            Action::Back | Action::Quit => return self.form_leave(),
            Action::Help | Action::Palette => return self.run(a),
            // the form stays open, and is there when this app comes back
            Action::Apps | Action::SwitchApp => return self.run(a),
            Action::ViewConnections | Action::ViewThreads | Action::ViewLogdawg => return self.run(a),
            _ => {}
        }
        if changed {
            self.form_recheck();
        }
    }

    /// The action type to add, as a menu (`a`, or Enter on "add an action").
    fn form_choose_action(&mut self) {
        let items = ACTION_TYPES
            .iter()
            .map(|t| {
                let (key, what) = match *t {
                    "delay" => ('d', "delay: wait before the request goes out"),
                    "fail" => ('f', "fail: an IOException instead of a response"),
                    "status" => ('s', "status: another status code and reason"),
                    "header" => ('h', "header: add, set or remove a response header"),
                    "body" => ('b', "body: another response body"),
                    _ => ('r', "replace: find and replace in the response body"),
                };
                MenuItem { key, label: what.to_string(), action: MenuAction::AddRuleAction(t) }
            })
            .collect();
        self.menu = Some(Menu::new("Add an action", items));
        self.overlay = Overlay::Menu;
    }

    /// The menu's choice: a new action of that type, after the one the cursor is on.
    pub(crate) fn form_add_action(&mut self, kind: &str) {
        let Some(form) = &mut self.form else { return };
        let at = match form.row() {
            Row::Action(i) | Row::ActionField(i, _) => i + 1,
            _ => form.draft.actions.len(),
        };
        form.draft.actions.insert(at, ActionSlot { action: ActionDraft::new(kind), origin: None });
        form.go_to(|r| r == Row::Action(at));
        // straight to its first value
        form.move_cursor(1, 1);
        self.form_recheck();
    }

    /// Enter on the match line: the Connection View lists just what the match selects.
    fn form_show_matches(&mut self) {
        let Some(form) = &self.form else { return };
        let m = match form.matcher() {
            Ok(m) => m,
            Err(e) => return self.flash(format!("{e}: no requests to list")),
        };
        let label = format!("(the rule form's match: {})", form.draft.id);
        let filter = traffic_police_core::filter::Filter::rule_match(&label, m);
        self.set_filter(Some(std::sync::Arc::new(filter)));
        self.set_view(View::Connections);
        self.flash(format!(
            "the requests the rule's match selects{}{}",
            self.keymap.note(Action::ViewRules, "goes back to the form"),
            self.keymap.note(Action::Find, "filters by something else"),
        ));
    }

    fn form_leave(&mut self) {
        let Some(form) = &self.form else { return };
        if form.changed() {
            self.overlay = Overlay::ConfirmDiscard;
        } else {
            self.form = None;
        }
    }

    /// `y` in the "discard your changes?" question.
    pub(crate) fn form_discard(&mut self) {
        self.form = None;
        self.flash("the changes were left unsaved");
    }

    /// Ctrl+S: the rule into `rules.toml`, if it has no problems.
    fn form_save(&mut self) {
        let Some(form) = &mut self.form else { return };
        form.editing = None;
        if !form.problems.is_empty() {
            let n = form.problems.len();
            let first = form.problems[0].1.clone();
            self.flash(format!("{n} problem{} to fix first: {first}", if n == 1 { "" } else { "s" }));
            return;
        }
        let Some(dir) = self.rules_dir_or_create() else { return };
        let Some(form) = self.form.clone() else { return };
        let leaves = self.keymap.note(Action::Back, "leaves the form");
        let opens = self.keymap.note(Action::EditFile, "opens it in $EDITOR");
        let saved = self.change_rules(&dir.join(rules::FILE), |now| {
            // the file may have changed since the form opened (an edit in $EDITOR): the rule is the
            // one with the id it had then, or, renamed there, the one in its place that is new
            let index = form.index.and_then(|i| {
                let renamed = || now.entries.get(i).filter(|e| !form.others.contains(&e.id)).map(|_| i);
                now.entries.iter().position(|e| e.id == form.opened.id).or_else(renamed)
            });
            if form.index.is_some() && index.is_none() && now.is_valid() {
                return Err(format!("{}{leaves}", gone(now)));
            }
            let text = form.draft.save_into(&now.text, index);
            let text = text.map_err(|e| format!("rules.toml does not read ({e}){opens}"))?;
            match rules::parse(&text, &dir).problems.first() {
                Some(p) => Err(format!("not saved: {p}")),
                None => Ok(text),
            }
        });
        if let Err(why) = saved {
            return self.flash(why);
        }
        let id = form.draft.id;
        if let Some(i) = self.rules_file.as_ref().and_then(|f| f.entries.iter().position(|e| e.id == id)) {
            self.rules_cursor = i;
        }
        self.form = None;
        self.flash(format!("rule {id} saved to rules.toml"));
    }

    /// `K` / `J` in the Rules view: the selected rule up or down in the file (rules apply in
    /// file order).
    pub fn move_rule(&mut self, up: bool) {
        let Some(f) = &self.rules_file else {
            self.flash("these rules are built into the demo; a project's come from .traffic-police/rules.toml");
            return;
        };
        let n = f.entries.len();
        let from = self.rules_cursor.min(n.saturating_sub(1));
        let Some(to) = (if up { from.checked_sub(1) } else { Some(from + 1).filter(|t| *t < n) }) else { return };
        let (path, id, other) = (f.path.clone(), f.entries[from].id.clone(), f.entries[to].id.clone());
        // past the same neighbor, wherever the two are in the file by now
        let place = |now: &RulesFile, id: &str| now.entries.iter().position(|e| e.id == *id).ok_or_else(|| gone(now));
        let moved = self.change_rules(&path, |now| {
            ruleform::move_rule(&now.text, place(now, &id)?, place(now, &other)?)
                .map_err(|e| format!("rules.toml does not read ({e})"))
        });
        if let Err(why) = moved {
            return self.flash(why);
        }
        if let Some(i) = self.rules_file.as_ref().and_then(|f| place(f, &id).ok()) {
            self.rules_cursor = i;
        }
        self.flash(format!("rule {id} moved {} (rules apply in this order)", if up { "up" } else { "down" }));
    }
}

// --- drawing ---------------------------------------------------------------------------------

/// The labels' columns.
const LABEL_W: u16 = 18;
/// The columns of how a text matches, before it (`glob  `).
const KIND_W: usize = 6;

/// The columns a line has for its value.
fn field_width(box_w: u16) -> usize {
    usize::from(box_w.saturating_sub(LABEL_W + 2))
}

/// What the bottom border says of the form: its problems, or that it was changed, and how many
/// captured requests the match selects; then that part alone, for when both have no room.
pub(crate) fn notes(form: &RuleForm, t: &Theme) -> [Vec<Span<'static>>; 2] {
    let n = form.problems.len();
    let state = match n {
        0 if form.changed() && !form.is_new() => vec![Span::styled("changed", t.accent())],
        0 => Vec::new(),
        n => vec![Span::styled(format!("{n} problem{}", if n == 1 { "" } else { "s" }), t.error())],
    };
    let matches = match &form.matches {
        Ok((_, 0)) => Span::styled("no requests captured yet to try the match on", t.dim()),
        Ok((0, of)) => Span::styled(format!("the match selects none of the {of} captured requests"), t.dim()),
        Ok((n, of)) => Span::styled(format!("the match selects {n} of the {of} captured requests"), t.text()),
        Err(e) => Span::styled(e.clone(), t.warn()),
    };
    if state.is_empty() {
        return [vec![matches], Vec::new()];
    }
    [[state.clone(), vec![Span::styled(" · ", t.dim()), matches]].concat(), state]
}

/// The form in the Rules view's box; returns the part of it that shows.
pub fn draw(app: &mut App, r: Rect, buf: &mut Buffer) -> Range<f64> {
    let t = app.theme.clone();
    let Some(form) = &mut app.form else { return 0.0..1.0 };
    let rows = form.rows();
    form.cursor = form.cursor.min(rows.len().saturating_sub(1));
    let width = field_width(r.width);
    // problems show on the line after their field's, so a field and its problem stay together
    let mut lines: Vec<(Option<usize>, Vec<Span<'static>>)> = Vec::new();
    let mut cursor_line = 0;
    for (i, row) in rows.iter().enumerate() {
        let selected = i == form.cursor;
        if selected {
            cursor_line = lines.len();
        }
        lines.push((Some(i), row_spans(form, *row, selected, &t, &app.keymap, width)));
        let own = row.field().filter(|_| !form.problems.is_empty());
        for (_, p) in form.problems.iter().filter(|(f, _)| Some(*f) == own || (*row == Row::Id && *f == Field::Rule)) {
            let at = " ".repeat(usize::from(LABEL_W));
            lines.push((None, vec![Span::raw(at), Span::styled(format!("✗ {p}"), t.error())]));
        }
    }
    // keep the cursor in view
    let top = form.list.fit(cursor_line, lines.len(), usize::from(r.height).max(1));
    let mut hits = Vec::new();
    for (y, (row, spans)) in (r.top()..r.bottom()).zip(lines.into_iter().skip(top)) {
        if row == Some(form.cursor) {
            crate::ui::row_ground(buf, r, y, t.selected_row(app.focus == Focus::List));
        }
        crate::ui::text(buf, r.x, y, r.width, spans);
        let Some(i) = row else { continue };
        hits.push((crate::ui::whole_row(r, y), Target::FormRow(i)));
        if rows[i] == Row::Methods {
            let mut x = r.x + LABEL_W;
            for (k, m) in method_chips(&form.draft).iter().enumerate() {
                let w = cols(&chip(m, false)) as u16;
                if x + w > r.right() {
                    break;
                }
                hits.push((Rect { x, y, width: w, height: 1 }, Target::FormMethod(k)));
                x += w + CHIP_GAP.len() as u16;
            }
        }
    }
    let shown = form.list.shown();
    // the cursor of the field being typed
    let kind_w = if form.pattern_kind(form.row()).is_some() { KIND_W } else { 0 };
    let typing = form.editing.as_ref().map(|(input, _)| {
        let (_, x) = input::window(input, width.saturating_sub(kind_w));
        (r.x + LABEL_W + (kind_w + x) as u16, r.y + (cursor_line - top) as u16)
    });
    for (rect, target) in hits {
        app.hits.add(rect, target);
    }
    if typing.is_some() {
        app.cursor_position = typing;
    }
    shown
}

/// Between two methods of the checklist.
const CHIP_GAP: &str = "  ";

/// A method on the checklist.
fn chip(method: &str, on: bool) -> String {
    format!("{} {method}", tick(on))
}

fn row_spans(
    form: &RuleForm,
    row: Row,
    selected: bool,
    t: &Theme,
    keymap: &Keymap,
    width: usize,
) -> Vec<Span<'static>> {
    let d = &form.draft;
    let label_style = if selected { t.accent() } else { t.dim() };
    let label = |s: &str| Span::styled(format!("  {:<16}", truncate(s, 15)), label_style);
    let value = |s: String| Span::styled(truncate(&s, width), t.text());
    let faint = |s: &str| Span::styled(s.to_string(), t.faint());
    // an on/off line, as the methods are
    let ticked = |on: bool, what: &str| {
        let style = if on { t.text() } else { t.dim() };
        vec![Span::styled(format!("{} {}", tick(on), if on { "yes" } else { "no" }), style), faint(what)]
    };
    let pattern = |p: &PatternDraft| -> Vec<Span<'static>> {
        let kind = Span::styled(format!("{:<KIND_W$}", p.kind.name()), t.accent());
        match p.text.is_empty() {
            // the kind matters once there is a text
            true if !selected => vec![faint("any")],
            true => vec![kind, faint("any")],
            false => vec![kind, Span::styled(truncate(&p.text, width.saturating_sub(KIND_W)), t.text())],
        }
    };
    let mut spans = match row {
        Row::Section(s) => return vec![Span::styled(s.to_string(), t.title())],
        Row::Blank => return vec![],
        Row::Id => vec![label("id"), value(d.id.clone())],
        Row::Name => vec![label("name"), if d.name.is_empty() { faint("(none)") } else { value(d.name.clone()) }],
        Row::Enabled => [vec![label("on")], ticked(d.enabled, "")].concat(),
        Row::CacheRewrites => {
            let what = match d.cache_rewrites {
                true => "  (the app's HTTP cache may keep what a rule changed)",
                false => "  (a changed response gets Cache-Control: no-store)",
            };
            [vec![label("cache rewrites")], ticked(d.cache_rewrites, what)].concat()
        }
        Row::Methods => {
            let mut s = vec![label("methods")];
            for (i, m) in method_chips(d).iter().enumerate() {
                let on = d.methods.contains(m);
                let style = if selected && i == form.chip {
                    t.accent().add_modifier(Modifier::REVERSED)
                } else if on {
                    t.text()
                } else {
                    t.faint()
                };
                s.push(Span::styled(chip(m, on), style));
                s.push(Span::raw(CHIP_GAP));
            }
            if d.methods.is_empty() {
                s.push(faint("(none ticked: any method)"));
            }
            s
        }
        Row::Scheme => vec![label("scheme"), if d.scheme.is_empty() { faint("any") } else { value(d.scheme.clone()) }],
        Row::Host => [vec![label("host")], pattern(&d.host)].concat(),
        Row::Path => [vec![label("path")], pattern(&d.path)].concat(),
        Row::Port => vec![label("port"), if d.port.is_empty() { faint("any") } else { value(d.port.clone()) }],
        Row::QueryName(i) => {
            vec![label("query parameter"), value(d.query.get(i).map(|q| q.0.clone()).unwrap_or_default())]
        }
        Row::QueryValue(i) => {
            let p = d.query.get(i).map(|q| q.1.clone()).unwrap_or_default();
            [vec![label("  its value")], pattern(&p)].concat()
        }
        Row::AddQuery => vec![Span::styled("  + a query parameter", if selected { t.accent() } else { t.faint() })],
        Row::Action(i) => {
            let kind = d.actions.get(i).map(|a| a.action.kind()).unwrap_or("");
            vec![label(&format!("{}.", i + 1)), Span::styled(kind.to_string(), t.title())]
        }
        Row::ActionField(i, k) => {
            let a = d.actions.get(i).map(|s| s.action.clone());
            let (name, shown): (&str, Vec<Span<'static>>) = match (a, k) {
                (Some(ActionDraft::Delay { ms }), Key::Ms) => ("ms", vec![value(ms)]),
                (Some(ActionDraft::Fail { exception, .. }), Key::Exception) => ("exception", vec![value(exception)]),
                (Some(ActionDraft::Fail { message, .. }), Key::Message) => {
                    ("message", vec![if message.is_empty() { faint("(the exception's own)") } else { value(message) }])
                }
                (Some(ActionDraft::Status { code, .. }), Key::Code) => ("code", vec![value(code)]),
                (Some(ActionDraft::Status { reason, .. }), Key::Reason) => {
                    ("reason", vec![if reason.is_empty() { faint("(the code's usual)") } else { value(reason) }])
                }
                (Some(ActionDraft::Header { op, .. }), Key::Op) => ("op", vec![value(op)]),
                (Some(ActionDraft::Header { name, .. }), Key::Name) => ("header", vec![value(name)]),
                (Some(ActionDraft::Header { value: v, .. }), Key::Value) => ("value", vec![value(v)]),
                (Some(ActionDraft::Body { source, .. }), Key::Source) => ("from", vec![value(source.key().into())]),
                (Some(ActionDraft::Body { value: v, source, .. }), Key::Body) => {
                    let mut lines = v.lines();
                    match (lines.next(), lines.count()) {
                        (Some(first), more) if v.contains('\n') => {
                            let edits = keymap.note(Action::EditFile, "edits it in $EDITOR");
                            let more = format!("  … {} lines{edits}", more + 1);
                            let first = truncate(first, width.saturating_sub(cols(&more)));
                            (source.key(), vec![Span::styled(first, t.text()), faint(&more)])
                        }
                        _ => (source.key(), vec![value(v)]),
                    }
                }
                (Some(ActionDraft::Body { content_type, .. }), Key::ContentType) => (
                    "content type",
                    vec![if content_type.is_empty() { faint("(the response's)") } else { value(content_type) }],
                ),
                (Some(ActionDraft::Replace { find, .. }), Key::Find) => ("find", vec![value(find)]),
                (Some(ActionDraft::Replace { with, .. }), Key::With) => ("with", vec![value(with)]),
                (Some(ActionDraft::Replace { regex, .. }), Key::Regex) => {
                    ("as a regex", ticked(regex, if regex { "" } else { "  (the text as it is)" }))
                }
                _ => ("", vec![]),
            };
            [vec![Span::styled(format!("    {name:<14}"), label_style)], shown].concat()
        }
        Row::AddAction => vec![Span::styled("  + an action", if selected { t.accent() } else { t.faint() })],
        Row::Matches => vec![Span::styled("  ▸ the captured requests the match selects", label_style)],
    };
    // what left and right go through, where the cursor is
    if let Some(choices) = form.choices(row).filter(|_| selected && row != Row::Methods && form.editing.is_none()) {
        let (left, right) = (keymap.key_label(Action::Left), keymap.key_label(Action::Right));
        spans.push(faint(&format!("  ({})", format!("{left}{right} {choices}").trim_start())));
    }
    if let Some((input, _)) = form.editing.as_ref().filter(|_| selected)
        && form.text_of(row).is_some()
    {
        spans.truncate(1);
        let mut width = width;
        if let Some(kind) = form.pattern_kind(row) {
            spans.push(Span::styled(format!("{:<KIND_W$}", kind.name()), t.accent()));
            width = width.saturating_sub(KIND_W);
        }
        let (shown, _) = input::window(input, width);
        spans.push(Span::styled(input.value()[shown].to_string(), t.text().add_modifier(Modifier::UNDERLINED)));
    }
    spans
}
