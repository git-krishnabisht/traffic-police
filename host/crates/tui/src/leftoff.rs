//! Where the user left off (ARCHITECTURE.md §5.19). An app's session is kept when traffic-police is
//! closed ([`traffic_police_core::kept`]), and the next one that attaches to the app shows it as it
//! was: its requests and its log, the view, the filters, the open request and the place in it. What
//! was only over that (a dialog, the picker) does not come back, and neither does a frozen screen.

use std::fmt::Debug;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use traffic_police_core::kept::{self, Kept};
use traffic_police_core::model::{TxnIdx, TxnKey};
use traffic_police_core::rows::{Column, Sort};
use traffic_police_core::session::SessionLog;
use traffic_police_core::store::GraphSource;

use crate::app::{App, DetailState, Focus, Tab, View};
use crate::explorer::BodyTab;
use crate::graph::{GraphLayout, GraphStyle};
use crate::wrap::Top;

/// What was found of an app's session from before.
pub enum Back {
    /// The session is kept: what was captured so far (nothing yet, the first time), and what
    /// comes from now on.
    Kept(Box<Kept>),
    /// It is not, and this is why. What comes can still be saved to a file, from this recording.
    Not(String, Option<Arc<SessionLog>>),
}

/// A place in a list or a text: the cursor, the top of the view, and whether the cursor stays
/// there when a WebSocket has new messages.
pub(crate) type Place = (usize, Top, bool);

fn place(p: Place) -> Value {
    json!([p.0, p.1.line, p.1.part, p.2])
}

fn place_of(v: &Value) -> Option<Place> {
    let n = |i: usize| v[i].as_u64().map(|n| n as usize);
    Some((n(0)?, Top { line: n(1)?, part: n(2)? }, v[3].as_bool()?))
}

/// A choice by its name: `connections`, `detail`.
fn word(choice: impl Debug) -> String {
    format!("{choice:?}").to_ascii_lowercase()
}

/// The session's request that `v` names.
fn key_of(v: &Value) -> Option<TxnKey> {
    Some(TxnKey { source: u32::try_from(v[0].as_u64()?).ok()?, txn: v[1].as_u64()? })
}

fn pair(v: &Value) -> Option<(u64, u64)> {
    Some((v[0].as_u64()?, v[1].as_u64()?))
}

/// How long ago, in words.
fn ago(d: Duration) -> String {
    let minutes = d.as_secs() / 60;
    match (minutes, minutes / 60, minutes / (24 * 60)) {
        (0, ..) => "a moment ago".into(),
        (m, 0, _) => format!("{m} min ago"),
        (_, h, 0) => format!("{h} h ago"),
        (.., 1) => "yesterday".into(),
        (.., days) => format!("{days} days ago"),
    }
}

impl App {
    /// The session from before is here: it takes the place of the empty one, and the UI goes back
    /// to how it was left. `began`: how the UI was before that; it stays as it is when keys have
    /// changed it since. The layout, which the apps of a run share, comes back with the `first`.
    pub(crate) fn go_on(&mut self, back: Back, began: &Value, first: bool) {
        let kept = match back {
            Back::Kept(kept) => *kept,
            Back::Not(why, log) => {
                self.session_log = log;
                return self.flash(why);
            }
        };
        let Kept { log, store, left, away, saved, .. } = kept;
        (self.session_log, self.saved) = (Some(log), Some(saved));
        let requests = store.len();
        let new = requests == 0 && store.logs().is_empty();
        let changed = self.left() != *began;
        // (what is searched for, the sort and the like stay where keys set them)
        self.begin_with(store);
        self.live_anchor = None;
        if !changed && left.is_object() {
            self.come_back(&left, first);
        }
        // (at the start the footer may tell of a problem in config.toml)
        if !new && !(first && self.current_message().is_some()) {
            let n = match requests {
                0 => String::new(),
                1 => " · 1 request".into(),
                n => format!(" · {n} requests"),
            };
            self.flash(format!("back where you left off {}{n}", ago(away)));
        }
    }

    /// Writes how the UI is now, the user's marks and the log's new lines, where the session is
    /// kept. The work is for another thread.
    pub(crate) fn save(&self) -> Option<impl FnOnce() + Send + 'static> {
        let saved = self.saved.clone()?;
        let (state, logs) = (kept::state(self.left(), &self.store), self.store.logs().clone());
        Some(move || {
            if let Err(e) = saved.save(state, &logs) {
                tracing::warn!("the session was not saved: {e}");
            }
        })
    }

    /// How the UI is now, for the next time.
    pub(crate) fn left(&self) -> Value {
        let key = |k: TxnKey| json!([k.source, k.txn]);
        let (d, e, g, log) = (&self.detail, &self.explorer, &self.graph, &self.logdawg);
        // (a rule's match is no text that could be typed again)
        let text = self.rows.filter.as_ref().is_none_or(|f| f.is_text());
        json!({
            "view": word(self.view),
            "focus": word(self.focus),
            "filter": if text { self.filter_input.value() } else { "" },
            "sort": self.rows.sort.name(),
            "collapse": self.rows.collapse,
            "selected": self.selected.and_then(|i| self.store.txns().get(i as usize)).map(|t| key(t.key)),
            "follows": [self.follow_list, self.follow_open],
            "top": (!self.follow_list).then_some(self.list.top),
            "open": self.detail_open,
            "tab": d.tab.title(),
            "at": place(self.detail_at.map_or((d.cursor, self.detail_top(), d.held), |(_, at)| at)),
            "right": d.hscroll,
            "parsed": d.parsed,
            "pretty": d.pretty,
            "as_sent": d.as_sent,
            "original": d.original,
            "body": word(e.tab),
            "body_at": place((e.cursor, self.explorer_top(), e.held)),
            "search": self.search.query,
            "diff": self.diff_mark.map(key),
            "span": g.span,
            "window": g.pinned_right,
            "graph_cursor": g.cursor,
            "range": g.selection,
            "log_filter": self.log_filter_input.value(),
            "log_requests": log.requests,
            "log_at": log.place(self.view_store()),
            "looks": self.looks(),
            "configured": self.configured,
        })
    }

    /// What keys change of the layout.
    pub(crate) fn looks(&self) -> Value {
        json!({
            "columns": self.columns.iter().map(|c| c.name()).collect::<Vec<_>>(),
            "divider": self.split_pct,
            "wall": self.wall_labels,
            "graph": self.graph_source.name(),
            "graph_style": self.graph_style.name(),
            "graph_layout": self.graph_layout.name(),
            "body_box": self.prefs.body_box,
        })
    }

    /// The UI as it was left. What is not understood stays as it is: another version wrote it.
    fn come_back(&mut self, left: &Value, looks: bool) {
        if looks {
            self.look_again(left);
        }
        let number = |k: &str| left[k].as_u64();
        let on = |k: &str| left[k].as_bool().unwrap_or(false);
        let text = |k: &str| left[k].as_str();
        if let Some(v) = text("view").and_then(View::parse) {
            self.view = v;
        }
        if let Some(f) = text("filter") {
            self.filter_input = f.into();
            self.apply_filter(f);
        }
        if let Some(s) = text("sort").and_then(Sort::parse) {
            self.rows.set_sort(s);
        }
        self.rows.set_collapse(on("collapse"));
        if let Some(q) = text("search") {
            self.search.query = q.into();
        }
        self.diff_mark = key_of(&left["diff"]).filter(|k| self.store.find(*k).is_some());
        if let Some(span) = number("span").filter(|s| *s > 0) {
            self.graph.span = span;
        }
        (self.graph.pinned_right, self.graph.cursor) = (number("window"), number("graph_cursor"));
        self.graph.selection = pair(&left["range"]);
        if let Some(f) = text("log_filter") {
            self.set_log_filter_text(f);
        }
        self.logdawg.set_requests(on("log_requests"));
        if let Some((at, below)) = pair(&left["log_at"]) {
            self.logdawg.go_on_at(at, below as usize);
        }
        if let Some(b) = text("body").and_then(BodyTab::parse) {
            self.explorer.tab = b;
        }
        self.detail = DetailState {
            tab: text("tab").and_then(Tab::parse).unwrap_or(self.detail.tab),
            hscroll: number("right").map_or(0, |n| n as u16),
            parsed: on("parsed"),
            pretty: on("pretty"),
            as_sent: on("as_sent"),
            original: on("original"),
            ..DetailState::default()
        };
        // the request, among the rows as they were
        self.refresh();
        let found = key_of(&left["selected"]).and_then(|k| self.store.find(k));
        if let Some(txn) = found {
            self.select_again(txn, left);
        }
        let focus = [Focus::Graph, Focus::List, Focus::Preview, Focus::Detail];
        if let Some(f) = focus.into_iter().find(|f| text("focus") == Some(&word(f)))
            && (self.detail_open || matches!(f, Focus::Graph | Focus::List))
        {
            self.focus = f;
        }
    }

    /// The request that was selected, in its place in the list, and open where it was.
    fn select_again(&mut self, txn: TxnIdx, left: &Value) {
        let (right, original) = (self.detail.hscroll, self.detail.original);
        self.select_txn(txn);
        (self.detail.hscroll, self.detail.original) = (right, original);
        self.follow_list = left["follows"][0].as_bool().unwrap_or(false);
        self.follow_open = left["follows"][1].as_bool().unwrap_or(false);
        if let Some(top) = left["top"].as_u64() {
            self.list.top = top as usize;
        }
        self.detail_open = left["open"].as_bool().unwrap_or(false);
        self.detail_at = place_of(&left["at"]).map(|at| (txn, at));
        if let Some((cursor, top, held)) = place_of(&left["body_at"]) {
            self.set_body_tab(self.explorer.tab);
            (self.explorer.cursor, self.explorer.held) = (cursor, held);
            self.set_explorer_top(top);
        }
    }

    /// The layout as keys had changed it, where `config.toml` still says what it said then.
    fn look_again(&mut self, left: &Value) {
        let was = &left["looks"];
        let changed = |k: &str| left["configured"][k] == self.configured[k] && was[k] != self.configured[k];
        let word = |k: &str| was[k].as_str().filter(|_| changed(k));
        let columns: Option<Vec<Column>> = was["columns"].as_array().filter(|_| changed("columns")).and_then(|all| {
            all.iter().map(|c| c.as_str().and_then(Sort::parse).map(|s| s.column)).collect::<Option<_>>()
        });
        let split = was["divider"].as_u64().filter(|n| changed("divider") && (25..=80).contains(n));
        let wall = was["wall"].as_bool().filter(|_| changed("wall"));
        let source = word("graph").and_then(GraphSource::parse);
        let style = word("graph_style").and_then(GraphStyle::parse);
        let layout = word("graph_layout").and_then(GraphLayout::parse);
        let body_box = was["body_box"].as_bool().filter(|_| changed("body_box"));
        self.columns = columns.filter(|c| !c.is_empty()).unwrap_or_else(|| std::mem::take(&mut self.columns));
        self.split_pct = split.map_or(self.split_pct, |n| n as u16);
        self.wall_labels = wall.unwrap_or(self.wall_labels);
        self.graph_source = source.unwrap_or(self.graph_source);
        self.graph_style = style.unwrap_or(self.graph_style);
        self.graph_layout = layout.unwrap_or(self.graph_layout);
        self.prefs.body_box = body_box.unwrap_or(self.prefs.body_box);
    }

    /// The open request's text is drawn: its cursor goes to where it was left, once the body is
    /// there that it was in (a large one is decoded first).
    pub(crate) fn go_to_place(&mut self, txn: TxnIdx, decoding: bool) {
        let Some((of, (cursor, top, held))) = self.detail_at else { return };
        if of == txn && decoding {
            return;
        }
        self.detail_at = None;
        if of == txn {
            (self.detail.cursor, self.detail.held) = (cursor, held);
            self.set_detail_top(top);
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::{mpsc, oneshot};
    use traffic_police_backends::demo::DemoConfig;
    use traffic_police_backends::run_demo;
    use traffic_police_core::kept::Shelf;
    use traffic_police_core::store::SessionStore;

    use super::*;
    use crate::app::Overlay;
    use crate::apps::Watched;
    use crate::picker::Picked;
    use crate::sessions::{Session, Sessions};
    use crate::share::ClipboardMode;
    use crate::theme::Theme;
    use crate::{parse_keys, render_text};

    const SHOP: &str = "com.example.shop";
    const SERIAL: &str = "emulator-5554";

    /// The sessions of one test, in a folder of its own.
    struct Kept(Shelf);

    impl Kept {
        fn new(name: &str) -> Kept {
            let dir = std::env::temp_dir().join(format!("tp-leftoff-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            Kept(Shelf::new(dir))
        }

        /// A session of this app as the program makes it. Its app is the demo, when it `runs`.
        fn session(&self, process: &str, runs: bool, set: impl FnOnce(&mut App)) -> Session {
            let mut app = App::new(SessionStore::new(), Theme::default());
            app.clipboard = ClipboardMode::Off;
            app.target = Some(Watched { serial: Some(SERIAL.into()), process: process.into() });
            set(&mut app);
            let (events, rx) = mpsc::channel(256);
            let (command_tx, commands) = mpsc::unbounded_channel();
            app.commands = Some(command_tx);
            let (tx, back) = oneshot::channel();
            let (shelf, process) = (self.0.clone(), process.to_string());
            tokio::spawn(async move {
                // (the one before may still be written)
                let kept = loop {
                    match shelf.open(&process, Some(SERIAL), SessionStore::new()).unwrap() {
                        Some(kept) => break kept,
                        None => tokio::time::sleep(Duration::from_millis(5)).await,
                    }
                };
                let (ids, log) = (kept.store.source_ids(), kept.log.clone());
                let _ = tx.send(Back::Kept(Box::new(kept)));
                if runs {
                    run_demo(DemoConfig::default(), 100.0, ids, events, commands, Some(log)).await;
                }
            });
            Session { app, events: rx, status: None, again: None, back: Some(back) }
        }

        /// Traffic-police is started on the app, and has read its session.
        async fn start(&self, runs: bool, set: impl FnOnce(&mut App)) -> Sessions {
            let mut all = Sessions::new(self.session(SHOP, runs, set), mpsc::unbounded_channel().0);
            screen(&mut all);
            take(&mut all).await;
            all
        }
    }

    impl Drop for Kept {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.0.dir());
        }
    }

    async fn take(all: &mut Sessions) {
        let (id, came) = tokio::time::timeout(Duration::from_secs(10), all.next()).await.expect("something comes");
        all.take(id, came);
    }

    /// The app runs until it has made this many requests.
    async fn until(all: &mut Sessions, requests: usize) {
        while all.app().store.len() < requests {
            take(all).await;
        }
    }

    /// Traffic-police is closed.
    fn quit(mut all: Sessions) {
        all.stop();
    }

    fn press(all: &mut Sessions, keys: &str) {
        for k in parse_keys(keys).unwrap() {
            all.before_frame();
            all.app().handle_key(k);
            screen(all);
        }
    }

    fn screen(all: &mut Sessions) -> String {
        all.before_frame();
        render_text(all.app(), 150, 44)
    }

    fn said(all: &mut Sessions) -> String {
        all.app().message.as_ref().map(|(m, _)| m.clone()).unwrap_or_default()
    }

    /// The tab of the open request as it is drawn, if one is open. (Around it time goes on.)
    fn pane(all: &mut Sessions) -> String {
        let text = screen(all);
        let column = |l: &str| l.find("╭─ Overview").map(|at| l[..at].chars().count());
        let Some((row, at)) = text.lines().enumerate().find_map(|(i, l)| Some((i, column(l)?))) else {
            return String::new();
        };
        let part = |l: &str| l.chars().skip(at).collect::<String>();
        text.lines().skip(row).map(part).take_while(|l| !l.starts_with('╰')).collect::<Vec<_>>().join("\n")
    }

    /// What the user had in front of them is there again: the filter, the request, its tab and the
    /// place in it, the marks. In each view, and with a range of the graph.
    #[tokio::test]
    async fn it_is_as_it_was_left() {
        for (n, keys) in [
            "/method:GET<CR>gjj<CR>lm",
            "gjjj<CR>llG",
            "s-gjmjd<CR>/content<CR>nn",
            "2",
            "<Tab>hhhvlll<CR>",
            "4gjjjjj",
            "4/level:error<CR>R",
            "-c",
            "<CR>Gb<C-d>",
        ]
        .into_iter()
        .enumerate()
        {
            let kept = Kept::new(&format!("same-{n}"));
            let mut all = kept.start(true, |_| {}).await;
            assert_eq!((said(&mut all).as_str(), all.app().store.len()), ("", 0), "there was nothing before");
            until(&mut all, 12).await;
            press(&mut all, keys);
            let (left, seen) = (all.app().left(), pane(&mut all));
            assert_eq!(all.app().detail_open, seen.contains("Call Stack"), "{keys}: {seen}");
            let app = all.app();
            let running = app.selected.is_some_and(|i| app.store.txn(i).state.is_open());
            let marks = |all: &mut Sessions| all.app().store.pinned().map(|t| t.key).collect::<Vec<_>>();
            let (had, pinned) = (all.app().store.len(), marks(&mut all));
            quit(all);

            let mut all = kept.start(false, |_| {}).await;
            assert_eq!(all.app().left(), left, "{keys}");
            let has = all.app().store.len();
            assert_eq!(said(&mut all), format!("back where you left off a moment ago · {has} requests"));
            assert!(has >= had && marks(&mut all) == pinned, "{keys}: {has} of {had}");
            // and it is still so once it is drawn
            // (a request that was running then has gone on a little since that was drawn)
            if !running {
                assert_eq!(pane(&mut all), seen, "{keys}");
            }
            assert_eq!(all.app().left(), left, "{keys}");
        }
    }

    /// The text of a large body is there once it is decoded, and then the place in it.
    #[tokio::test]
    async fn the_place_in_a_large_body_too() {
        let kept = Kept::new("large");
        let hello = json!({
            "t": "hello", "protocol": 1, "runtime": { "version": "0.6.0", "mode": "attach" }, "instance": "i",
            "app": { "package": SHOP, "process": SHOP, "pid": 7 }, "device": { "api": 36 },
            "clock": { "ts": 5, "wall_ms": 1_790_000_000_000i64 }, "capabilities": [], "clients": {}
        });
        let items: Vec<Value> = (0..12_000).map(|i| json!({ "id": i, "name": format!("item {i}") })).collect();
        let body = serde_json::to_vec(&items).unwrap();
        assert!(body.len() > crate::bodycache::INLINE_LIMIT);
        {
            use traffic_police_core::session::{DeviceRecord, StreamSink};
            use traffic_police_proto::frame::{BodyChunk, BodyDir, Frame};
            let k = kept.0.open(SHOP, Some(SERIAL), SessionStore::new()).unwrap().unwrap();
            let device = DeviceRecord { label: "Phone".into(), serial: Some(SERIAL.into()) };
            k.log.source(0, &device, &serde_json::to_vec(&hello).unwrap(), false, 0);
            let send = |v: Value| k.log.frame(0, &Frame::Json(serde_json::to_vec(&v).unwrap().into()));
            let json = [["content-type", "application/json"]];
            send(
                json!({ "t": "req", "seq": 1, "ts": 10, "txn": 1, "method": "GET", "url": "https://a.example/items" }),
            );
            send(json!({ "t": "resp", "seq": 2, "ts": 20, "txn": 1, "status": 200, "headers": json }));
            let chunk =
                BodyChunk { seq: 3, txn: 1, dir: BodyDir::Response, ts: 25, offset: 0, data: body.clone().into() };
            k.log.frame(0, &Frame::Body(chunk));
            let n = body.len();
            send(json!({ "t": "body_end", "seq": 4, "ts": 30, "txn": 1, "dir": "response", "state": "complete",
                         "total": n, "captured": n }));
            send(json!({ "t": "done", "seq": 5, "ts": 30, "txn": 1 }));
        }
        let mut all = kept.start(false, |app| app.prefs.body_box = false).await;
        press(&mut all, "g<CR>lG<C-u><C-u>kk");
        let (left, seen) = (all.app().left(), pane(&mut all));
        assert!(left["at"][0].as_u64() > Some(3_000) && seen.contains("item "), "{left} {seen}");
        quit(all);

        let mut all = kept.start(false, |app| app.prefs.body_box = false).await;
        // (one frame, which does not wait for the decoding as `screen` does)
        all.before_frame();
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(150, 44)).unwrap();
        term.draw(|f| crate::ui::draw(f, all.app())).unwrap();
        let frame = crate::buffer_text(term.backend().buffer());
        assert!(frame.contains("Headers (1)") && !frame.contains("item "), "{frame}");
        assert_eq!(all.app().left(), left, "closed again before it is there, nothing is lost");
        assert_eq!(pane(&mut all), seen);
        assert_eq!(all.app().left(), left);
    }

    /// A list that was at its newest request goes on with the ones that come.
    #[tokio::test]
    async fn it_goes_on_with_what_comes() {
        let kept = Kept::new("follows");
        let mut all = kept.start(true, |_| {}).await;
        until(&mut all, 5).await;
        screen(&mut all);
        quit(all);
        let mut all = kept.start(true, |_| {}).await;
        let had = all.app().store.len();
        until(&mut all, had + 5).await;
        screen(&mut all);
        let app = all.app();
        assert!(app.follow_list && app.selected == app.rows.rows().last().map(|r| r.txn()));
        assert_eq!(app.store.sources().count(), 2, "both runs of the app");
        assert!(app.store.sources().next().unwrap().ended.is_some());
    }

    /// Keys that were pressed while it was read count, and what was captured is there all the same.
    #[tokio::test]
    async fn keys_pressed_meanwhile_count() {
        let kept = Kept::new("keys");
        let mut all = kept.start(true, |_| {}).await;
        until(&mut all, 5).await;
        press(&mut all, "4");
        quit(all);
        let mut all = Sessions::new(kept.session(SHOP, false, |_| {}), mpsc::unbounded_channel().0);
        press(&mut all, "2");
        take(&mut all).await;
        assert_eq!(all.app().view, View::Threads);
        assert!(all.app().store.len() >= 5);
    }

    /// The layout as keys changed it comes back with the run's first app, unless `config.toml` says
    /// something else since. Apps that are attached later look like the others.
    #[tokio::test]
    async fn the_layout_comes_back_unless_the_settings_changed() {
        let kept = Kept::new("looks");
        let mut all = kept.start(true, |app| app.split_pct = 60).await;
        until(&mut all, 3).await;
        all.app().split_pct = 45;
        all.app().graph_style = GraphStyle::Braille;
        all.app().columns.insert(0, Column::ReqSize);
        press(&mut all, "tTB");
        let looks = all.app().looks();
        quit(all);
        let mut all = kept.start(false, |app| app.split_pct = 60).await;
        assert_eq!(all.app().looks(), looks);
        assert_eq!((all.app().split_pct, all.app().prefs.body_box), (45, false));
        quit(all);
        // changed in the settings meanwhile: they count, for what they changed
        let mut all = kept.start(false, |app| (app.split_pct, app.graph_style) = (70, GraphStyle::Lines)).await;
        assert_eq!((all.app().split_pct, all.app().graph_style), (70, GraphStyle::Lines));
        assert!(all.app().wall_labels && all.app().columns[0] == Column::ReqSize);
        quit(all);

        let mut all = Sessions::new(kept.session("com.example.maps", false, |_| {}), mpsc::unbounded_channel().0);
        take(&mut all).await;
        let picked = |process: &str| Picked {
            serial: SERIAL.into(),
            package: process.into(),
            process: process.into(),
            pid: 4312,
            capturing: true,
        };
        all.picked(picked(SHOP), &mut |p| kept.session(&p.process, false, |_| {}));
        while all.app().store.is_empty() {
            take(&mut all).await;
        }
        assert_eq!((all.app().split_pct, all.app().graph_style), (55, GraphStyle::default()));
        assert!(said(&mut all).starts_with("back where you left off "), "{}", said(&mut all));
    }

    /// Cleared is cleared: neither the requests nor the lines come back.
    #[tokio::test]
    async fn what_was_cleared_stays_away() {
        let kept = Kept::new("clear");
        let mut all = kept.start(true, |_| {}).await;
        until(&mut all, 8).await;
        press(&mut all, "4x");
        assert_eq!(all.app().overlay, Overlay::ConfirmClearLogs);
        let old: Vec<String> = lines(&mut all);
        press(&mut all, "y1xy");
        assert_eq!((said(&mut all).as_str(), all.app().store.len()), ("session cleared", 0));
        let at = all.app().store.latest();
        until(&mut all, 2).await;
        quit(all);
        let mut all = kept.start(false, |_| {}).await;
        assert!(all.app().store.len() >= 2 && all.app().store.txns().iter().all(|t| t.start >= at));
        let new = lines(&mut all);
        assert!(!old.is_empty() && new.iter().all(|l| !old.contains(l)), "{old:?} {new:?}");
    }

    fn lines(all: &mut Sessions) -> Vec<String> {
        let logs = all.app().store.logs();
        logs.iter_from(logs.first_id()).map(|l| format!("{} {}", l.ts, l.message)).collect()
    }

    /// An app that is detached is kept as one that is attached when traffic-police is closed: it is
    /// not asked about, and it goes on when it is attached again.
    #[tokio::test]
    async fn a_detached_app_goes_on_when_it_is_attached_again() {
        let kept = Kept::new("detach");
        let mut all = kept.start(true, |_| {}).await;
        until(&mut all, 5).await;
        press(&mut all, "gj<CR>");
        let left = all.app().left();
        let picked = |process: &str| Picked {
            serial: SERIAL.into(),
            package: process.into(),
            process: process.into(),
            pid: 4312,
            capturing: true,
        };
        let mut start = |p: Picked| kept.session(&p.process, false, |_| {});
        all.picked(picked("com.example.maps"), &mut start);
        press(&mut all, "<C-t>lg<Del>");
        assert_eq!(all.app().ask.take(), Some(crate::apps::Ask::Detach(0)), "nothing is lost, so nothing is asked");
        all.detach(0);
        assert_eq!(said(&mut all), "detached com.example.shop · its session is kept");
        all.picked(picked(SHOP), &mut start);
        while all.app().store.is_empty() {
            take(&mut all).await;
        }
        let now = all.app().left();
        assert_eq!((&now["selected"], &now["open"]), (&left["selected"], &json!(true)));
    }

    /// Another traffic-police has the session: this one says so, and can save what comes to a file.
    #[tokio::test]
    async fn one_that_is_not_kept_says_why() {
        let kept = Kept::new("not");
        let (tx, back) = oneshot::channel();
        let session = Session { back: Some(back), ..kept.session(SHOP, false, |_| {}) };
        let mut all = Sessions::new(session, mpsc::unbounded_channel().0);
        let log = Arc::new(SessionLog::temporary().unwrap());
        assert!(tx.send(Back::Not("not kept when you quit: why".into(), Some(log))).is_ok());
        take(&mut all).await;
        assert_eq!(said(&mut all), "not kept when you quit: why");
        assert!(all.app().session_log.is_some() && !all.any_kept());
        assert_eq!(all.saves().count(), 0);
    }

    /// What another version wrote does no harm.
    #[test]
    fn a_state_of_another_version() {
        for left in [
            json!({}),
            json!({ "view": "maps", "filter": "status:", "sort": 7, "selected": [1], "at": ["x"], "span": 0 }),
            json!({ "selected": [5, 5], "open": true, "focus": "detail", "diff": [9, 9], "looks": { "divider": 2 } }),
        ] {
            let mut app = App::new(SessionStore::new(), Theme::default());
            app.configured = app.looks();
            app.come_back(&left, true);
            assert_eq!((app.selected, app.detail_open, app.focus), (None, false, Focus::List), "{left}");
            assert!(app.graph.span > 0 && app.split_pct == 55 && app.diff_mark.is_none());
            render_text(&mut app, 120, 40);
        }
    }

    #[test]
    fn how_long_ago() {
        let of = |s: u64| ago(Duration::from_secs(s));
        assert_eq!([of(0), of(59), of(60), of(3_599)], ["a moment ago", "a moment ago", "1 min ago", "59 min ago"]);
        assert_eq!([of(3_600), of(86_399)], ["1 h ago", "23 h ago"]);
        assert_eq!([of(86_400), of(3 * 86_400)], ["yesterday", "3 days ago"]);
    }
}
