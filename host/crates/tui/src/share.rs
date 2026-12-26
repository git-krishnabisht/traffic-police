//! Getting data out: the clipboard, the copy menu (`y`), saving a body (`w`), and the export
//! menu (`e`) (ARCHITECTURE.md §5.10). Files are written on a worker ([`ExportJob`]).

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use base64::Engine;
use traffic_police_core::SessionStore;
use traffic_police_core::decode::doc::shown_line;
use traffic_police_core::decode::{decode_body, encoding};
use traffic_police_core::export::curl::{CurlBody, curl};
use traffic_police_core::export::har::write_har;
use traffic_police_core::fmt::Ts;
use traffic_police_core::model::{BodyDir, Headers, TxnIdx, TxnKey, header};
use traffic_police_core::session::SessionLog;
use traffic_police_core::store::BodyPieces;
use tui_input::Input;

use crate::app::{App, Focus, Overlay, Tab};
use crate::scroll::Scroll;

/// Where copied text goes (`clipboard` in the user config).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ClipboardMode {
    /// OSC 52 over SSH or when no clipboard tool is found, the system clipboard otherwise.
    #[default]
    Auto,
    Osc52,
    Native,
    /// Keep it in traffic-police only (tests; `clipboard = "off"`).
    Off,
}

impl ClipboardMode {
    pub fn parse(s: &str) -> Option<ClipboardMode> {
        match s {
            "auto" => Some(ClipboardMode::Auto),
            "osc52" => Some(ClipboardMode::Osc52),
            "native" => Some(ClipboardMode::Native),
            "off" => Some(ClipboardMode::Off),
            _ => None,
        }
    }
}

fn over_ssh() -> bool {
    ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"].iter().any(|v| std::env::var_os(v).is_some())
}

/// The system clipboard's command, if one is installed.
fn native_tool() -> Option<(&'static str, &'static [&'static str])> {
    let candidates: &[(&str, &[&str])] = if cfg!(target_os = "macos") {
        &[("pbcopy", &[])]
    } else if cfg!(windows) {
        &[("clip", &[])]
    } else if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        &[("wl-copy", &[]), ("xclip", &["-selection", "clipboard"]), ("xsel", &["--clipboard", "--input"])]
    } else {
        &[("xclip", &["-selection", "clipboard"]), ("xsel", &["--clipboard", "--input"])]
    };
    candidates.iter().copied().find(|(cmd, _)| which(cmd))
}

fn which(cmd: &str) -> bool {
    let exe = if cfg!(windows) { format!("{cmd}.exe") } else { cmd.to_string() };
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(&exe).is_file()))
}

fn copy_native(tool: (&str, &[&str]), text: &str) -> Result<(), String> {
    let mut child = Command::new(tool.0)
        .args(tool.1)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("{}: {e}", tool.0))?;
    child.stdin.take().expect("piped").write_all(text.as_bytes()).map_err(|e| e.to_string())?;
    let status = child.wait().map_err(|e| e.to_string())?;
    if status.success() { Ok(()) } else { Err(format!("{} exited with {status}", tool.0)) }
}

/// OSC 52: the terminal (or the one at the other end of SSH) sets its clipboard.
fn copy_osc52(text: &str) -> Result<(), String> {
    let b64 = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
    let mut out = std::io::stdout();
    write!(out, "\x1b]52;c;{b64}\x07").and_then(|_| out.flush()).map_err(|e| e.to_string())
}

/// Copies text; returns how, for the message.
pub fn copy(mode: ClipboardMode, text: &str) -> Result<&'static str, String> {
    match mode {
        ClipboardMode::Off => Ok("kept in traffic-police (clipboard is off)"),
        ClipboardMode::Osc52 => copy_osc52(text).map(|_| "copied (OSC 52)"),
        ClipboardMode::Native => {
            let tool = native_tool().ok_or("no clipboard tool found (pbcopy, wl-copy, xclip, xsel or clip)")?;
            copy_native(tool, text).map(|_| "copied")
        }
        ClipboardMode::Auto => {
            if !over_ssh()
                && let Some(tool) = native_tool()
                && copy_native(tool, text).is_ok()
            {
                return Ok("copied");
            }
            copy_osc52(text).map(|_| {
                if std::env::var_os("TMUX").is_some() {
                    "copied with OSC 52 (inside tmux this needs `set -g set-clipboard on`)"
                } else {
                    "copied (OSC 52)"
                }
            })
        }
    }
}

/// What `y` would copy with, without copying (for `doctor`).
pub fn describe(mode: ClipboardMode) -> Result<String, String> {
    let tmux = if std::env::var_os("TMUX").is_some() { " (inside tmux: `set -g set-clipboard on`)" } else { "" };
    match mode {
        ClipboardMode::Off => Ok("off: copies stay inside traffic-police".into()),
        ClipboardMode::Osc52 => Ok(format!("OSC 52 through the terminal{tmux}")),
        ClipboardMode::Native => native_tool()
            .map(|(t, _)| format!("native ({t})"))
            .ok_or_else(|| "no clipboard tool found (pbcopy, wl-copy, xclip, xsel or clip)".to_string()),
        ClipboardMode::Auto => Ok(match native_tool() {
            Some((t, _)) if !over_ssh() => format!("native ({t})"),
            Some(_) => format!("OSC 52 through the terminal (over SSH){tmux}"),
            None => format!("OSC 52 through the terminal (no clipboard tool found){tmux}"),
        }),
    }
}

/// What a menu entry does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MenuAction {
    CopyCurl,
    CopyUrl,
    CopyRequestHeaders,
    CopyResponseHeaders,
    CopyBody(BodyDir),
    CopyHeader(String, String),
    CopyValue(String),
    ExportHar(Scope),
    ExportSession(Scope),
    /// The value menu (Enter on a header or JSON value): copy this text, decode it, filter by it.
    CopyText(String),
    DecodeJwt(String),
    DecodeBase64(String),
    DecodeUrl(String),
    FilterBy(String),
    /// The rule form: a new action of this type.
    AddRuleAction(&'static str),
}

/// Which requests an export covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    All,
    Listed,
    Selected,
}

#[derive(Debug, Clone)]
pub struct MenuItem {
    pub key: char,
    pub label: String,
    pub action: MenuAction,
}

#[derive(Debug, Clone)]
pub struct Menu {
    pub title: String,
    pub items: Vec<MenuItem>,
    pub cursor: usize,
    /// The part of it on screen.
    pub list: Scroll,
}

impl Menu {
    pub fn new(title: impl Into<String>, items: Vec<MenuItem>) -> Menu {
        Menu { title: title.into(), items, cursor: 0, list: Scroll::default() }
    }
}

/// What a path typed in the bottom line is for.
#[derive(Debug, Clone)]
pub enum PromptAction {
    SaveBody(TxnIdx, BodyDir),
    Har(Vec<TxnIdx>),
    /// `None`: every request.
    Session(Option<Vec<TxnIdx>>),
}

#[derive(Debug, Clone)]
pub struct Prompt {
    pub label: &'static str,
    pub input: Input,
    pub action: PromptAction,
}

/// A file to write off the UI task, with a snapshot of what it needs, so that the UI and the
/// capture go on meanwhile: up to 0.5.1 a HAR or session file of a big session was made on the UI
/// task, which stood still for seconds (50,000 requests: 0.6 to 3.4 s for a HAR), and so did
/// the reading of the backends' events.
pub struct ExportJob {
    pub path: PathBuf,
    what: Export,
    /// Stops the export (quitting before it ends); the file is then removed.
    pub cancel: Arc<AtomicBool>,
}

enum Export {
    /// A body, decoded, from where its bytes are (read on the worker).
    Body { raw: BodyPieces, headers: Option<Headers> },
    /// These requests as HAR, from a copy of the store (the transactions are shared, and the
    /// bodies' bytes too).
    Har { store: Box<SessionStore>, txns: Vec<TxnIdx>, now: Ts },
    /// A session file of the stream so far, only `keep`'s requests when given.
    Session { log: Arc<SessionLog>, store: Box<SessionStore>, keep: Option<HashSet<TxnKey>> },
}

/// The file an export writes, removed when this is dropped before [`Written::keep`]: the export
/// failed, was stopped, or panicked, and leaves no half-written file.
struct Written<'a>(Option<&'a Path>);

impl Written<'_> {
    fn keep(mut self) {
        self.0 = None;
    }
}

impl Drop for Written<'_> {
    fn drop(&mut self) {
        if let Some(p) = self.0 {
            let _ = std::fs::remove_file(p);
        }
    }
}

impl ExportJob {
    /// Writes the file. Returns what the footer says (`wrote 12 requests`), or why it could not be
    /// written. A file that is there already is not overwritten.
    pub fn run(self) -> Result<String, String> {
        let stop = || self.cancel.load(Ordering::Relaxed);
        let path = self.path.as_path();
        let new_file = || std::fs::File::create_new(path).map(std::io::BufWriter::new);
        let written = Written(Some(path));
        let result = match self.what {
            Export::Body { raw, headers } => {
                let d = decode_body(raw.bytes(), headers.as_ref(), 256 << 20);
                if stop() {
                    Err(std::io::Error::from(std::io::ErrorKind::Interrupted))
                } else {
                    new_file()
                        .and_then(|mut out| out.write_all(&d.bytes).and_then(|_| out.flush()))
                        .map(|_| format!("saved {} bytes", d.bytes.len()))
                }
            }
            Export::Har { store, txns, now } => new_file()
                .and_then(|mut out| write_har(&store, &txns, now, &mut out, &stop).and_then(|_| out.flush()))
                .map(|_| format!("wrote {} requests", txns.len())),
            Export::Session { log, store, keep } => {
                if path.exists() {
                    Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists))
                } else {
                    log.export_until(&store, path, keep.as_ref(), &stop)
                        .map(|n| format!("saved a session of {n} requests"))
                }
            }
        };
        match result {
            Ok(what) => {
                written.keep();
                Ok(what)
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                written.keep();
                Err(format!("{} exists; nothing written", path.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => Err(format!("{} stopped", path.display())),
            Err(e) => Err(format!("cannot write {}: {e}", path.display())),
        }
    }
}

/// A file name from the last URL segment, safe on every platform.
fn safe_name(s: &str) -> String {
    let s: String =
        s.chars().map(|c| if c.is_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' }).collect();
    let s = s.trim_matches('_').to_string();
    if s.is_empty() { "body".into() } else { s.chars().take(60).collect() }
}

/// How much of a body is read, and then decoded, to tell what it is.
const START: usize = 64 << 10;

/// An extension for a body: from Content-Type, else from its first bytes, read only then.
fn extension(content_type: Option<&str>, start: impl FnOnce() -> Vec<u8>) -> &'static str {
    let ct = content_type.unwrap_or("").to_ascii_lowercase();
    let by_type = [
        ("json", "json"),
        ("html", "html"),
        ("xml", "xml"),
        ("png", "png"),
        ("jpeg", "jpg"),
        ("gif", "gif"),
        ("webp", "webp"),
        ("protobuf", "pb"),
        ("grpc", "grpc"),
        ("javascript", "js"),
        ("css", "css"),
        ("pdf", "pdf"),
        ("x-www-form-urlencoded", "txt"),
        ("octet-stream", "bin"),
        ("text/", "txt"),
    ];
    if let Some((_, ext)) = by_type.iter().find(|(k, _)| ct.contains(k)) {
        return ext;
    }
    let start = start();
    // text may be cut in the middle of a character
    let text = match std::str::from_utf8(&start) {
        Ok(s) => Some(s),
        Err(e) if e.error_len().is_none() => std::str::from_utf8(&start[..e.valid_up_to()]).ok(),
        Err(_) => None,
    };
    match start.as_slice() {
        [0x89, b'P', b'N', b'G', ..] => "png",
        [0xff, 0xd8, 0xff, ..] => "jpg",
        [b'G', b'I', b'F', ..] => "gif",
        [b'%', b'P', b'D', b'F', ..] => "pdf",
        [b'{', ..] | [b'[', ..] => "json",
        _ if text.is_some_and(|s| !s.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))) => "txt",
        _ => "bin",
    }
}

/// `name`, or `name-2`, `name-3`… so nothing is overwritten.
fn unused_path(dir: &Path, stem: &str, ext: &str) -> PathBuf {
    let first = dir.join(format!("{stem}.{ext}"));
    if !first.exists() {
        return first;
    }
    (2..).map(|n| dir.join(format!("{stem}-{n}.{ext}"))).find(|p| !p.exists()).expect("some name is free")
}

/// A path as it is typed: a `~` at its start is the home folder, as in a shell.
fn typed_path(s: &str, home: Option<&Path>) -> PathBuf {
    let s = s.trim();
    let below = s.strip_prefix('~').filter(|rest| rest.is_empty() || rest.starts_with(std::path::is_separator));
    match (below, home) {
        (Some(rest), Some(home)) => home.join(rest.trim_start_matches(std::path::is_separator)),
        _ => PathBuf::from(s),
    }
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).filter(|h| !h.is_empty()).map(PathBuf::from)
}

fn timestamp_name() -> String {
    let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
    let iso = traffic_police_core::fmt::iso8601(ms);
    // 2026-09-30T14:32:05.123+05:30 → 2026-09-30-1432
    format!("traffic-police-{}-{}{}", &iso[..10], &iso[11..13], &iso[14..16])
}

impl App {
    /// The body direction the detail pane is on (the Request tab means the request body).
    fn body_dir_here(&self, txn: TxnIdx) -> BodyDir {
        if self.detail_open && self.detail.tab == Tab::Request { BodyDir::Request } else { self.response_dir(txn) }
    }

    /// The header on the detail cursor's row, when the cursor is on one.
    pub(crate) fn header_at_cursor(&mut self, txn: TxnIdx) -> Option<(String, String)> {
        if !self.detail_open || self.focus == Focus::Preview || !matches!(self.detail.tab, Tab::Request | Tab::Response)
        {
            return None;
        }
        let doc = crate::detail::build_doc(self);
        let text = crate::detail::row_text(self, &doc, self.detail.cursor, txn)?;
        let t = self.view_store().txn(txn);
        let headers = if self.detail.tab == Tab::Request { &t.req_headers } else { &t.resp.as_ref()?.headers };
        headers.iter().find(|(n, v)| text == shown_line(&format!("{n}: {v}"))).cloned()
    }

    /// The JSON path of the detail cursor's body line, when it has one.
    pub(crate) fn path_at_cursor(&mut self, txn: TxnIdx) -> Option<String> {
        if self.detail_open && self.focus == Focus::Preview {
            let (txn, dir) = self.explorer_body()?;
            let i = self.explorer.cursor;
            return self.body_view(txn, dir)?.path_at(i, true);
        }
        if !self.detail_open || !matches!(self.detail.tab, Tab::Request | Tab::Response) {
            return None;
        }
        let doc = crate::detail::build_doc(self);
        let crate::detail::DocRow::Body(i) = doc.row(self.detail.cursor)? else { return None };
        let dir = doc.body_dir?;
        let parsed = self.detail.parsed;
        self.body_view(txn, dir)?.path_at(i, parsed)
    }

    pub fn open_copy_menu(&mut self) {
        let Some(txn) = self.selected else {
            self.flash("select a request to copy from it");
            return;
        };
        let mut items = vec![
            MenuItem { key: 'c', label: "as cURL".into(), action: MenuAction::CopyCurl },
            MenuItem { key: 'u', label: "URL".into(), action: MenuAction::CopyUrl },
            MenuItem { key: 'h', label: "request headers".into(), action: MenuAction::CopyRequestHeaders },
        ];
        let (has_resp, req_body, resp_body) = {
            let t = self.view_store().txn(txn);
            (t.resp.is_some(), t.req_body.id.is_some(), t.resp_body.id.is_some() || t.delivered_body.is_some())
        };
        if has_resp {
            items.push(MenuItem {
                key: 'r',
                label: "response headers".into(),
                action: MenuAction::CopyResponseHeaders,
            });
        }
        if resp_body {
            let dir = self.response_dir(txn);
            items.push(MenuItem {
                key: 'b',
                label: "response body (decoded)".into(),
                action: MenuAction::CopyBody(dir),
            });
        }
        if req_body {
            items.push(MenuItem {
                key: 'q',
                label: "request body".into(),
                action: MenuAction::CopyBody(BodyDir::Request),
            });
        }
        if let Some((name, value)) = self.header_at_cursor(txn) {
            items.push(MenuItem {
                key: 'k',
                label: format!("header {name}"),
                action: MenuAction::CopyHeader(name, value),
            });
        }
        if let Some(path) = self.path_at_cursor(txn) {
            items.push(MenuItem { key: 'v', label: format!("value at {path}"), action: MenuAction::CopyValue(path) });
        }
        self.menu = Some(Menu::new("Copy", items));
        self.overlay = Overlay::Menu;
    }

    pub fn open_export_menu(&mut self) {
        let total = self.view_store().len();
        let listed = self.view_rows().matched();
        let mut items = vec![MenuItem {
            key: 'a',
            label: format!("all {total} requests as HAR"),
            action: MenuAction::ExportHar(Scope::All),
        }];
        if listed != total {
            items.push(MenuItem {
                key: 'l',
                label: format!("the {listed} requests in the list as HAR"),
                action: MenuAction::ExportHar(Scope::Listed),
            });
        }
        if self.selected.is_some() {
            items.push(MenuItem {
                key: 'r',
                label: "this request as HAR".into(),
                action: MenuAction::ExportHar(Scope::Selected),
            });
        }
        if self.session_log.is_some() {
            items.push(MenuItem {
                key: 's',
                label: "the session (.trafficpolice: reopens with timings, threads and stacks)".into(),
                action: MenuAction::ExportSession(Scope::All),
            });
            if listed != total {
                items.push(MenuItem {
                    key: 'S',
                    label: format!("the {listed} requests in the list as a session"),
                    action: MenuAction::ExportSession(Scope::Listed),
                });
            }
        }
        self.menu = Some(Menu::new("Export", items));
        self.overlay = Overlay::Menu;
    }

    pub fn open_save_prompt(&mut self) {
        let Some(txn) = self.selected else {
            self.flash("select a request to save a body");
            return;
        };
        let dir = self.body_dir_here(txn);
        let t = self.view_store().txn(txn);
        let (meta, headers) = match dir {
            BodyDir::Request => (Some(&t.req_body), Some(&t.req_headers)),
            BodyDir::Response => (Some(&t.resp_body), t.resp.as_ref().map(|r| &r.headers)),
            BodyDir::Delivered => (t.delivered_body.as_ref(), t.delivered.as_ref().map(|d| &d.headers)),
        };
        let Some(meta) = meta.filter(|m| m.id.is_some()) else {
            self.flash("this request has no body captured to save");
            return;
        };
        // its start only, where the type does not say: up to 0.5.2 all of it was decoded here, on the
        // UI task, for a name
        let ext = extension(headers.and_then(|h| header(h, "content-type")), || {
            let raw = self.view_store().body_start(meta, START as u64);
            let headers = self.view_store().decoding_headers(t, headers);
            let encodings = headers.as_deref().map(encoding::encodings).unwrap_or_default();
            match encoding::decode_start(&raw, &encodings, START) {
                // not what the header says: saved as captured
                none if none.is_empty() => raw.to_vec(),
                start => start,
            }
        });
        let stem = safe_name(t.url.path.rsplit('/').find(|s| !s.is_empty()).unwrap_or("body"));
        let stem = stem.rsplit_once('.').filter(|(_, e)| *e == ext).map_or(stem.clone(), |(s, _)| s.to_string());
        let path = unused_path(Path::new("."), &stem, ext);
        let what = if dir == BodyDir::Request { "save the request body to" } else { "save the response body to" };
        self.prompt = Some(Prompt {
            label: what,
            input: Input::new(path.display().to_string()),
            action: PromptAction::SaveBody(txn, dir),
        });
        self.overlay = Overlay::Prompt;
    }

    /// Runs the chosen menu entry.
    pub fn run_menu(&mut self, action: MenuAction) {
        self.overlay = Overlay::None;
        self.menu = None;
        if let MenuAction::AddRuleAction(kind) = action {
            return self.form_add_action(kind);
        }
        if self.run_value_action(&action) {
            return;
        }
        match action {
            MenuAction::ExportHar(scope) => {
                let txns = self.scope_txns(scope);
                let path = format!("./{}.har", timestamp_name());
                self.prompt =
                    Some(Prompt { label: "export HAR to", input: Input::new(path), action: PromptAction::Har(txns) });
                self.overlay = Overlay::Prompt;
                return;
            }
            MenuAction::ExportSession(scope) => {
                let keep = (scope != Scope::All).then(|| self.scope_txns(scope));
                let path = format!("./{}.trafficpolice", timestamp_name());
                self.prompt = Some(Prompt {
                    label: "save the session to",
                    input: Input::new(path),
                    action: PromptAction::Session(keep),
                });
                self.overlay = Overlay::Prompt;
                return;
            }
            _ => {}
        }
        let Some(txn) = self.selected else { return };
        let text = match action {
            MenuAction::ExportHar(_)
            | MenuAction::ExportSession(_)
            | MenuAction::CopyText(_)
            | MenuAction::DecodeJwt(_)
            | MenuAction::DecodeBase64(_)
            | MenuAction::DecodeUrl(_)
            | MenuAction::FilterBy(_)
            | MenuAction::AddRuleAction(_) => return,
            MenuAction::CopyUrl => self.view_store().txn(txn).url.raw.clone(),
            MenuAction::CopyRequestHeaders => {
                self.view_store().txn(txn).req_headers.iter().map(|(n, v)| format!("{n}: {v}\n")).collect()
            }
            MenuAction::CopyResponseHeaders => {
                let t = self.view_store().txn(txn);
                t.resp
                    .as_ref()
                    .map(|r| r.headers.iter().map(|(n, v)| format!("{n}: {v}\n")).collect())
                    .unwrap_or_default()
            }
            MenuAction::CopyHeader(_, value) => value,
            MenuAction::CopyBody(dir) => match self.body_text(txn, dir) {
                Ok(s) => s,
                Err(e) => return self.flash(e),
            },
            MenuAction::CopyValue(path) => match self.json_value(txn, &path) {
                Some(v) => v,
                None => return self.flash(format!("no value at {path}")),
            },
            MenuAction::CopyCurl => match self.curl_text(txn) {
                Ok(s) => s,
                Err(e) => return self.flash(e),
            },
        };
        self.copy_text(text);
    }

    /// The transactions an export covers.
    fn scope_txns(&self, scope: Scope) -> Vec<TxnIdx> {
        match scope {
            Scope::All => (0..self.view_store().len() as TxnIdx).collect(),
            Scope::Listed => {
                let mut v: Vec<TxnIdx> = Vec::new();
                for r in self.view_rows().rows() {
                    match r {
                        traffic_police_core::rows::Row::Group { members, expanded: false } => v.extend(members),
                        other => v.push(other.txn()),
                    }
                }
                v.sort_unstable();
                v.dedup();
                v
            }
            Scope::Selected => self.selected.into_iter().collect(),
        }
    }

    pub fn copy_text(&mut self, text: String) {
        let n = text.chars().count();
        match copy(self.clipboard, &text) {
            Ok(how) => self.flash(format!("{how}: {n} characters")),
            Err(e) => self.flash(format!("copy failed: {e}")),
        }
        self.copied = Some(text);
    }

    /// A body as text (decoded); binary bodies are refused.
    fn body_text(&self, txn: TxnIdx, dir: BodyDir) -> Result<String, String> {
        let t = self.view_store().txn(txn);
        let (meta, headers) = match dir {
            BodyDir::Request => (Some(&t.req_body), Some(&t.req_headers)),
            BodyDir::Response => (Some(&t.resp_body), t.resp.as_ref().map(|r| &r.headers)),
            BodyDir::Delivered => (t.delivered_body.as_ref(), t.delivered.as_ref().map(|d| &d.headers)),
        };
        let meta = meta.filter(|m| m.id.is_some()).ok_or("no body captured")?;
        let headers = self.view_store().decoding_headers(t, headers);
        let d = decode_body(self.view_store().body_bytes(meta), headers.as_deref(), 256 << 20);
        String::from_utf8(d.bytes.to_vec()).map_err(|_| "the body is binary; w saves it to a file".to_string())
    }

    /// The JSON value at a path like `$.config.items[2].id`, as JSON text.
    pub(crate) fn json_value(&self, txn: TxnIdx, path: &str) -> Option<String> {
        let request = self.focus != Focus::Preview && self.detail.tab == Tab::Request;
        let dir = if request { BodyDir::Request } else { self.response_dir(txn) };
        let text = self.body_text(txn, dir).ok()?;
        let mut v: serde_json::Value = serde_json::from_str(&text).ok()?;
        let rest = path.strip_prefix('$')?;
        let mut chars = rest.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '.' => {
                    let mut key = String::new();
                    while let Some(&n) = chars.peek() {
                        if n == '.' || n == '[' {
                            break;
                        }
                        key.push(n);
                        chars.next();
                    }
                    v = v.get(&key)?.clone();
                }
                '[' => {
                    let mut inner = String::new();
                    for n in chars.by_ref() {
                        if n == ']' {
                            break;
                        }
                        inner.push(n);
                    }
                    v = match inner.parse::<usize>() {
                        Ok(i) => v.get(i)?.clone(),
                        Err(_) => v.get(serde_json::from_str::<String>(&inner).ok()?.as_str())?.clone(),
                    };
                }
                _ => return None,
            }
        }
        Some(match &v {
            serde_json::Value::String(s) => s.clone(),
            other => serde_json::to_string_pretty(other).ok()?,
        })
    }

    /// The cURL command; a binary request body is saved next to it and referenced with `@`.
    pub(crate) fn curl_text(&mut self, txn: TxnIdx) -> Result<String, String> {
        let t = self.view_store().txn(txn).clone();
        if t.req_body.id.is_none() {
            return Ok(curl(&t, CurlBody::None));
        }
        let raw = self.view_store().body_bytes(&t.req_body);
        if let Ok(s) = std::str::from_utf8(&raw) {
            return Ok(curl(&t, CurlBody::Text(s)));
        }
        let path = unused_path(Path::new("."), &format!("request-body-{}", t.key.txn), "bin");
        std::fs::write(&path, &raw).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("request-body.bin").to_string();
        Ok(curl(&t, CurlBody::File(&name)))
    }

    /// Runs the prompt's action with the path typed: the file is written on a worker, from a
    /// snapshot taken now, and the footer says how it went when it is done.
    pub fn finish_prompt(&mut self) {
        let Some(p) = self.prompt.take() else { return };
        self.overlay = Overlay::None;
        let path = typed_path(p.input.value(), home().as_deref());
        if path.as_os_str().is_empty() {
            return self.flash("no file name given");
        }
        if path.exists() || self.exports.iter().any(|e| e.path == path) {
            self.prompt = Some(p);
            self.overlay = Overlay::Prompt;
            return self.flash(format!("{} exists; choose another name", path.display()));
        }
        let store = self.view_store();
        let (what, size) = match p.action {
            PromptAction::SaveBody(txn, dir) => {
                let t = store.txn(txn);
                let (meta, headers) = match dir {
                    BodyDir::Request => (Some(&t.req_body), Some(&t.req_headers)),
                    BodyDir::Response => (Some(&t.resp_body), t.resp.as_ref().map(|r| &r.headers)),
                    BodyDir::Delivered => (t.delivered_body.as_ref(), t.delivered.as_ref().map(|d| &d.headers)),
                };
                let Some(m) = meta else { return self.flash("nothing to save") };
                let headers = store.decoding_headers(t, headers).map(std::borrow::Cow::into_owned);
                (Export::Body { raw: store.body_pieces(m), headers }, "the body".to_string())
            }
            PromptAction::Har(txns) => {
                let n = txns.len();
                (Export::Har { store: Box::new(store.clone()), txns, now: self.now() }, format!("{n} requests"))
            }
            PromptAction::Session(keep) => {
                let Some(log) = self.session_log.clone() else {
                    return self.flash("this session has no recording to save");
                };
                let keep: Option<HashSet<_>> = keep.map(|v| v.iter().map(|&i| store.txn(i).key).collect());
                let n = keep.as_ref().map_or(store.len(), HashSet::len);
                (Export::Session { log, store: Box::new(store.clone()), keep }, format!("a session of {n} requests"))
            }
        };
        let cancel = Arc::new(AtomicBool::new(false));
        self.exports.push(crate::app::Exporting { path: path.clone(), cancel: cancel.clone() });
        self.export_jobs.push(ExportJob { path: path.clone(), what, cancel });
        self.flash(format!("writing {size} to {} in the background", path.display()));
    }

    /// Files queued by the prompt, for the event loop to write on workers.
    pub fn take_export_jobs(&mut self) -> Vec<ExportJob> {
        std::mem::take(&mut self.export_jobs)
    }

    /// An export ended: the footer says how. When quitting waits for the exports, the last one
    /// to end lets it quit, unless one failed: that is said first, and quitting again quits.
    pub fn finish_export(&mut self, path: &Path, result: Result<String, String>) {
        self.exports.retain(|e| e.path != path);
        let waiting = self.quit_when_written && !self.should_quit;
        match result {
            Ok(what) => self.flash(format!("{what} to {}", path.display())),
            Err(e) if waiting => {
                self.flash(format!("{e} · so not quitting yet"));
                self.quit_when_written = false;
                return;
            }
            Err(e) => self.flash(e),
        }
        if self.quit_when_written && self.exports.is_empty() {
            self.should_quit = true;
        }
    }

    /// What is being written, for the footer: `writing all.har…`.
    pub fn exporting(&self) -> Option<String> {
        let name = |e: &crate::app::Exporting| {
            e.path.file_name().map_or_else(|| e.path.display().to_string(), |n| n.to_string_lossy().into_owned())
        };
        match self.exports.as_slice() {
            [] => None,
            [one] => Some(format!("writing {}…", name(one))),
            more => Some(format!("writing {} files…", more.len())),
        }
    }

    /// Stops the exports still running; their files are removed.
    pub fn stop_exports(&mut self) {
        for e in &self.exports {
            e.cancel.store(true, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_extensions() {
        assert_eq!(safe_name("model v3?.bin"), "model_v3_.bin");
        assert_eq!(safe_name("///"), "body");
        let unread = || -> Vec<u8> { panic!("the type says it: the body is not read") };
        assert_eq!(extension(Some("application/json; charset=utf-8"), unread), "json");
        assert_eq!(extension(Some("application/octet-stream"), unread), "bin");
        let by_start = |start: &[u8]| extension(None, || start.to_vec());
        assert_eq!(by_start(b"\x89PNG\r\n"), "png");
        assert_eq!(by_start(b"plain words\n"), "txt");
        assert_eq!(by_start("caf\u{e9}".as_bytes().split_last().unwrap().1), "txt", "cut in the middle of a character");
        assert_eq!(by_start(b"caf\xe9 au lait"), "bin", "not UTF-8");
        assert_eq!(by_start(b"\x00\x01"), "bin", "control bytes are not text");
    }

    #[test]
    fn a_typed_path_may_start_at_home() {
        let home = Some(Path::new("/home/me"));
        for (typed, path) in [
            ("~/Downloads/a.json", "/home/me/Downloads/a.json"),
            (" ~//a.json ", "/home/me/a.json"),
            ("~", "/home/me"),
            ("~other/a.json", "~other/a.json"),
            ("./~/a.json", "./~/a.json"),
            ("a.json", "a.json"),
        ] {
            assert_eq!(typed_path(typed, home), Path::new(path), "{typed}");
        }
        assert_eq!(typed_path("~/a.json", None), Path::new("~/a.json"));
    }
}
