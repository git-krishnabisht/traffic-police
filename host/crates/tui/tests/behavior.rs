//! Input handling and state transitions: keys, mouse, commands to the backend, freeze, clear,
//! colors under NO_COLOR, and a random-input smoke test.

mod common;

use common::*;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::style::Color;
use tokio::sync::mpsc;
use traffic_police_backends::demo::{DemoConfig, DemoSession};
use traffic_police_core::backend::{BackendCommand, Capabilities};
use traffic_police_core::fmt::{NS_PER_MS, NS_PER_SEC};
use traffic_police_core::rows::Column;
use traffic_police_core::store::SessionStore;
use traffic_police_tui::app::{Focus, Overlay, Target};
use traffic_police_tui::apps::{Ask, Attached, Offered, State};
use traffic_police_tui::picker::{Attach, Picked};
use traffic_police_tui::theme::{Depth, Palette};
use traffic_police_tui::{App, Theme, render_text, ui};

fn key(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
}

fn mouse(kind: MouseEventKind, x: u16, y: u16) -> MouseEvent {
    MouseEvent { kind, column: x, row: y, modifiers: KeyModifiers::NONE }
}

fn click(app: &mut App, x: u16, y: u16) {
    app.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, y));
    app.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), x, y));
}

/// A turn of the wheel at (x, y).
fn wheel(app: &mut App, x: u16, y: u16, down: bool) {
    app.handle_mouse(mouse(if down { MouseEventKind::ScrollDown } else { MouseEventKind::ScrollUp }, x, y));
}

/// A device session draws its first frame before the app has sent anything: an empty store and
/// no clock, so the graph's window is empty. In 0.2.0 that frame took tens of seconds and
/// gigabytes: the smoothing ran over columns a nanosecond wide.
#[test]
fn first_frame_before_the_app_sends_anything() {
    let mut app = App::new(SessionStore::new(), Theme::default());
    app.caps = Capabilities { pause: true, rules: true, live: true };
    let text = render_text(&mut app, MEDIUM.0, MEDIUM.1);
    assert!(text.contains("No requests yet"), "{text}");
    // the graph shows the zoom's first stretch, in the zoom's slices
    let (left, right) = app.graph.drawn.expect("the graph was drawn");
    assert_eq!(left, 0);
    assert!(app.graph.span - right < NS_PER_MS, "{right}");
}

/// An app that trickles data in while pouring it out, as a polling SDK does: 3 KB/s received
/// against 300 KB/s sent. On one shared scale the receiving line is flattened against the
/// baseline (the bottom row); in the mirror layout it climbs its own half.
#[test]
fn the_mirror_layout_keeps_a_trickle_readable_next_to_a_flood() {
    use traffic_police_core::SessionEvent;
    use traffic_police_core::model::SourceInfo;
    let tick = NS_PER_SEC / 2;
    let mut events = vec![SessionEvent::SourceUp(Box::new(SourceInfo {
        id: 1,
        device_label: "Pixel 8 [test]".into(),
        serial: None,
        package: "com.example.poller".into(),
        process: "com.example.poller".into(),
        pid: 4242,
        instance: "test".into(),
        part_of: None,
        mode: "library".into(),
        api: Some(35),
        runtime_version: None,
        capabilities: vec!["traffic".into()],
        hooks: vec![],
        okhttp_version: None,
        clock: Some((tick, 1_700_000_000_000)),
        started: tick,
        ended: None,
    }))];
    // the counters every half second for 20 s: 1.5 KB in and 150 KB out per tick
    for i in 1..=40u64 {
        events.push(SessionEvent::Traffic {
            source: 1,
            at: i * tick,
            since: (i > 1).then_some((i - 1) * tick),
            rx: i * 1536,
            tx: i * 153_600,
        });
    }
    let draw = |layout: traffic_police_tui::graph::GraphLayout| {
        let mut app = App::new(SessionStore::new(), Theme::default());
        app.caps = Capabilities { pause: true, rules: true, live: true };
        app.graph_layout = layout;
        // the curves carry their series' exact color; the solid areas shade their rows
        app.graph_style = traffic_police_tui::graph::GraphStyle::Curves;
        app.ingest(events.clone());
        app.now_override = Some(40 * tick);
        let mut term = Terminal::new(TestBackend::new(MEDIUM.0, MEDIUM.1)).unwrap();
        term.draw(|f| ui::draw(f, &mut app)).unwrap();
        let theme = app.theme.clone();
        let buf = term.backend().buffer().clone();
        // the rows (relative to the plot's top) each series reaches, from the colors of its dots
        let plot_top = 2u16; // header, then the panel's border
        let rows_of = |color: Color| -> Vec<u16> {
            let mut rows: Vec<u16> = (plot_top..plot_top + 20)
                .filter(|&y| (0..MEDIUM.0).any(|x| buf[(x, y)].fg == color && buf[(x, y)].symbol() != " "))
                .map(|y| y - plot_top)
                .collect();
            rows.dedup();
            rows
        };
        (rows_of(theme.recv()), rows_of(theme.send()))
    };
    use traffic_police_tui::graph::GraphLayout;
    let (recv, send) = draw(GraphLayout::Overlay);
    assert_eq!(recv.len(), 1, "on one scale the trickle is one flat row: {recv:?}");
    assert!(send.len() >= 2 && send[0] < recv[0], "the flood rises above it: {send:?} vs {recv:?}");
    let (recv, send) = draw(GraphLayout::Mirror);
    assert!(recv.len() >= 2, "in the mirror the trickle has a shape of its own: {recv:?}");
    assert!(send.len() >= 2, "{send:?}");
    assert!(recv.iter().all(|r| send.iter().all(|s| r < s)), "receiving above, sending below: {recv:?} {send:?}");
}

/// A 150 ms request on a 30 s window of 100 cells is 4 eighths wide. Scrolled across a cell an
/// eighth at a time, the bar keeps its width and its left edge follows within an eighth or two:
/// the old right-anchored set had only ⅛, ½ and full blocks, so the edge stood still and jumped.
#[test]
fn timeline_bars_keep_their_width_and_edge_while_scrolling() {
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use traffic_police_core::phases::Segments;
    let left_blocks = [" ", "▏", "▎", "▍", "▌", "▋", "▊", "▉", "█"];
    let right_blocks = [" ", "▕", "🮇", "🮈", "▐", "🮉", "🮊", "🮋", "█"];
    // (first eighth, last eighth) a cell's glyph covers, from the cell's left edge
    let covered = |sym: &str| -> (u64, u64) {
        if let Some(k) = left_blocks.iter().position(|g| *g == sym) {
            (0, k as u64)
        } else if let Some(k) = right_blocks.iter().position(|g| *g == sym) {
            (8 - k as u64, 8)
        } else {
            panic!("not a block: {sym:?}")
        }
    };
    let theme = Theme::default();
    let cell_ns = 300 * NS_PER_MS;
    let (left, right) = (1_000 * NS_PER_SEC, 1_030 * NS_PER_SEC);
    let mut last_edge = 0;
    for step in 0..24u64 {
        let start = left + 10 * cell_ns + step * cell_ns / 8;
        let seg = Segments {
            start,
            sent: start + 10 * NS_PER_MS,
            first_byte: Some(start + 120 * NS_PER_MS),
            end: start + 150 * NS_PER_MS,
        };
        let area = Rect::new(0, 0, 100, 1);
        let mut buf = Buffer::empty(area);
        ui::draw_bar(&mut buf, area, (left, right), seg, &theme, false);
        let cells: Vec<(u64, (u64, u64))> = (0..100u64)
            .filter(|&x| buf[(x as u16, 0)].symbol() != " ")
            .map(|x| (x, covered(buf[(x as u16, 0)].symbol())))
            .collect();
        let width: u64 = cells.iter().map(|(_, (lo, hi))| hi - lo).sum();
        assert_eq!(width, 4, "step {step}: {cells:?}");
        let edge = cells[0].0 * 8 + cells[0].1.0;
        let truth = 80 + step;
        assert!(edge.abs_diff(truth) <= 2, "step {step}: edge {edge} for {truth}: {cells:?}");
        assert!(edge >= last_edge, "step {step}: the edge went back from {last_edge} to {edge}");
        last_edge = edge;
    }
    // a bar starting 5 eighths into a cell: a 3-eighths block from the right, then one from the left
    let start = left + 10 * cell_ns + 5 * cell_ns / 8;
    let seg = Segments { start, sent: start, first_byte: None, end: start + 150 * NS_PER_MS };
    let area = Rect::new(0, 0, 100, 1);
    let mut buf = Buffer::empty(area);
    ui::draw_bar(&mut buf, area, (left, right), seg, &theme, false);
    assert_eq!((buf[(10, 0)].symbol(), buf[(11, 0)].symbol()), ("🮈", "▏"));
    // with the terminal's background known, the same edge in glyphs every font has: the empty
    // five eighths as a left block in the background color over a cell in the bar's color
    let mut theme = Theme::default();
    theme.set_color("background", (1, 2, 3));
    let mut buf = Buffer::empty(area);
    ui::draw_bar(&mut buf, area, (left, right), seg, &theme, false);
    let cell = &buf[(10, 0)];
    assert_eq!((cell.symbol(), cell.fg), ("▋", Color::Rgb(1, 2, 3)));
    assert_ne!(cell.bg, Color::Reset);
}

#[test]
fn only_colon_q_quits() {
    // `q` and Ctrl+C do not quit (as in Neovim): they say what does
    let mut app = app_at(5.0);
    let text = press(&mut app, MEDIUM, "q");
    assert!(!app.should_quit);
    assert!(text.contains("type :q and press Enter to quit"), "{text}");
    app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert!(!app.should_quit, "Ctrl+C does not quit");
    press(&mut app, MEDIUM, ":q<Enter>");
    assert!(app.should_quit);
    // the footer and the help show it
    let mut app = app_at(5.0);
    let text = press(&mut app, LARGE, "");
    assert!(text.contains(":q quit"), "{text}");
    // with `quit = ["q"]` in [keymap], `q` quits again
    let mut app = app_at(5.0);
    let errors = app.keymap.apply(&[("quit".to_string(), vec!["q".to_string()])]);
    assert!(errors.is_empty(), "{errors:?}");
    press(&mut app, MEDIUM, "q");
    assert!(app.should_quit);
}

/// `[keymap] quit` sets what quits: `q` instead of `:q` (which then says what quits, in the
/// palette and on Enter), both, or Ctrl+C, which then quits from anywhere.
#[test]
fn quit_comes_from_the_keymap() {
    let quit = |keys: &[&str]| {
        let mut app = app_at(5.0);
        let errors = app.keymap.apply(&[("quit".to_string(), keys.iter().map(|k| k.to_string()).collect())]);
        assert!(errors.is_empty(), "{errors:?}");
        app
    };
    // `q` instead of `:q`
    let mut app = quit(&["q"]);
    let text = press(&mut app, MEDIUM, ":q");
    assert!(text.contains("press q to quit"), "the palette says what quits: {text}");
    let text = press(&mut app, MEDIUM, "<Enter>");
    assert!(!app.should_quit, ":q does not quit");
    assert!(text.contains("press q to quit"), "{text}");
    let text = press(&mut app, MEDIUM, "<C-c>");
    assert!(!app.should_quit && text.contains("press q to quit"), "{text}");
    let text = press(&mut app, LARGE, "?");
    assert!(text.contains("q quit") && !text.contains(":q quit"), "{text}");
    press(&mut app, MEDIUM, "<Esc>q");
    assert!(app.should_quit);
    // both
    let mut app = quit(&["q", ":q"]);
    let text = press(&mut app, LARGE, "?");
    assert!(text.contains("q/:q quit"), "{text}");
    press(&mut app, MEDIUM, "<Esc>:q<Enter>");
    assert!(app.should_quit);
    // Ctrl+C, from anywhere: here the filter bar being typed in
    let mut app = quit(&["ctrl+c"]);
    let text = press(&mut app, MEDIUM, "q");
    assert!(!app.should_quit && text.contains("press Ctrl+c to quit"), "{text}");
    press(&mut app, MEDIUM, "/api<C-c>");
    assert!(app.should_quit);
}

#[test]
fn focus_cycles_through_open_panes() {
    let mut app = app_at(5.0);
    assert_eq!(app.focus, Focus::List);
    press(&mut app, MEDIUM, "<Tab>");
    assert_eq!(app.focus, Focus::Graph);
    press(&mut app, MEDIUM, "<Tab>");
    assert_eq!(app.focus, Focus::List);
    press(&mut app, MEDIUM, "<Enter>");
    assert_eq!(app.focus, Focus::Detail);
    press(&mut app, MEDIUM, "<Tab>");
    assert_eq!(app.focus, Focus::Graph);
    press(&mut app, MEDIUM, "<S-Tab>");
    assert_eq!(app.focus, Focus::Detail);
}

#[test]
fn esc_closes_the_detail_then_clears_the_range() {
    let mut app = app_at(40.0);
    press(&mut app, MEDIUM, "vhhhhhv");
    assert!(app.graph.selection.is_some());
    press(&mut app, MEDIUM, "j<Enter>");
    assert!(app.detail_open);
    press(&mut app, MEDIUM, "<Esc>");
    assert!(!app.detail_open);
    assert!(app.graph.selection.is_some());
    press(&mut app, MEDIUM, "<Esc>");
    assert!(app.graph.selection.is_none());
}

#[test]
fn range_selection_filters_rows() {
    let mut app = app_at(40.0);
    render_text(&mut app, MEDIUM.0, MEDIUM.1);
    let all = app.view_rows().len();
    press(&mut app, MEDIUM, "vhhhhhhhhhhv");
    let (a, b) = app.graph.selection.expect("range");
    let rows = app.view_rows().len();
    assert!(rows > 0 && rows < all, "{rows} of {all}");
    let store = app.view_store();
    for r in app.view_rows().rows() {
        let t = store.txn(r.txn());
        assert!(t.start <= b && t.end.unwrap_or(u64::MAX) >= a);
    }
}

#[test]
fn space_pauses_and_resumes_the_device() {
    let mut app = app_at(5.0);
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.commands = Some(tx);
    let markers = app.store.markers().len();
    press(&mut app, MEDIUM, "<Space>");
    assert!(!app.recording);
    assert!(matches!(rx.try_recv(), Ok(BackendCommand::SetRecording(false))));
    press(&mut app, MEDIUM, "<Space>");
    assert!(matches!(rx.try_recv(), Ok(BackendCommand::SetRecording(true))));
    assert_eq!(app.store.markers().len(), markers + 2);
}

#[test]
fn freeze_keeps_the_view_while_capture_continues() {
    let mut app = app_at(5.0);
    let mut session = DemoSession::new(DemoConfig::default(), app.store.source_ids());
    for t in 1..=200 {
        app.ingest(session.advance(t * 25_000_000));
    }
    press(&mut app, MEDIUM, "F");
    let shown = app.view_store().len();
    for t in 201..=600 {
        app.ingest(session.advance(t * 25_000_000));
    }
    assert!(app.store.len() > shown, "capture continued");
    assert_eq!(app.view_store().len(), shown, "view frozen");
    assert!(app.frozen_events().unwrap() > 0);
    press(&mut app, MEDIUM, "F");
    assert_eq!(app.view_store().len(), app.store.len());
}

#[test]
fn clearing_asks_first_and_keeps_the_connection() {
    let mut app = app_at(12.0);
    let n = app.store.len();
    press(&mut app, MEDIUM, "xn");
    assert_eq!(app.store.len(), n);
    press(&mut app, MEDIUM, "xy");
    assert_eq!(app.store.len(), 0);
    assert!(app.store.current_source().is_some(), "the app is still connected");
}

#[test]
fn list_follows_new_rows_until_the_user_moves() {
    let mut app = app_at(5.0);
    let mut session = DemoSession::new(DemoConfig::default(), app.store.source_ids());
    // re-create the same timeline so later advances add new rows
    for t in 1..=200 {
        app.ingest(session.advance(t * 25_000_000));
    }
    render_text(&mut app, MEDIUM.0, MEDIUM.1);
    let last = app.view_rows().len() - 1;
    assert_eq!(app.list_cursor, last);
    press(&mut app, MEDIUM, "kk");
    let picked = app.selected;
    for t in 201..=400 {
        app.ingest(session.advance(t * 25_000_000));
    }
    app.now_override = Some(DemoSession::clock_at(10 * NS_PER_SEC));
    render_text(&mut app, MEDIUM.0, MEDIUM.1);
    assert_eq!(app.selected, picked, "selection stays put");
    press(&mut app, MEDIUM, "L");
    assert_eq!(app.list_cursor, app.view_rows().len() - 1);
}

#[test]
fn clicking_a_header_sorts_and_double_click_opens() {
    let mut app = app_at(12.0);
    render_text(&mut app, MEDIUM.0, MEDIUM.1);
    let h = app.hits.rect_of(Target::ListHeader(Column::Size)).expect("Size header");
    click(&mut app, h.x + 1, h.y);
    assert_eq!(app.rows.sort.column, Column::Size);
    click(&mut app, h.x + 1, h.y);
    assert!(app.rows.sort.descending);
    render_text(&mut app, MEDIUM.0, MEDIUM.1);
    let row = app.list.top + 2;
    let r = app.hits.rect_of(Target::ListRow(row)).expect("the third visible row");
    click(&mut app, r.x + 3, r.y);
    click(&mut app, r.x + 3, r.y);
    assert!(app.detail_open);
    assert_eq!(app.list_cursor, row);
}

#[test]
fn dragging_the_divider_and_the_graph() {
    let mut app = app_at(40.0);
    press(&mut app, MEDIUM, "<Enter>");
    let d = app.hits.rect_of(Target::Divider).expect("divider");
    app.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), d.x, d.y + 2));
    app.handle_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 56, d.y + 2));
    app.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 56, d.y + 2));
    assert_eq!(app.split_pct, 40);
    // the list's right border is at column 55 now, and the detail box starts a blank column later
    let text = render_text(&mut app, MEDIUM.0, MEDIUM.1);
    let row = text.lines().nth(14).unwrap();
    assert_eq!(row.chars().nth(55), Some('│'), "{text}");
    assert_eq!(row.chars().nth(56), Some(' '), "{text}");
    assert_eq!(row.chars().nth(57), Some('│'), "{text}");

    let g = app.hits.rect_of(Target::Graph).expect("graph");
    app.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), g.x + 20, g.y + 2));
    app.handle_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), g.x + 60, g.y + 2));
    app.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), g.x + 60, g.y + 2));
    let (a, b) = app.graph.selection.expect("range");
    assert!(b > a);
}

#[test]
fn wheel_scrolls_the_list() {
    let mut app = app_at(40.0);
    render_text(&mut app, MEDIUM.0, MEDIUM.1);
    let r = app.hits.rect_of(Target::ListRow(app.list.top)).expect("row");
    let before = app.list.top;
    app.handle_mouse(mouse(MouseEventKind::ScrollUp, r.x + 2, r.y));
    assert_eq!(app.list.top, before - 3);
}

#[test]
fn stale_jq_results_are_ignored() {
    let mut app = app_at(12.0);
    let to = goto(&mut app, MEDIUM, path_is("/api/v1/sessions"));
    press(&mut app, MEDIUM, &format!("{to}<Enter>l|.ok"));
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let jobs = app.take_jq_jobs();
    assert_eq!(jobs.len(), 1);
    // the user edits the filter before the result arrives
    press(&mut app, MEDIUM, "|<BS><BS>");
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    let job = jobs.into_iter().next().unwrap();
    app.finish_jq(job, Ok((vec!["true".into()], false)));
    let text = render_text(&mut app, MEDIUM.0, MEDIUM.1);
    assert!(!text.contains("jq filter:"), "{text}");
}

#[test]
fn monochrome_theme_emits_no_colors() {
    let mut app = app_with(40.0, DemoConfig::default(), Theme::new(Palette::Dark, Depth::Mono));
    let mut term = Terminal::new(TestBackend::new(MEDIUM.0, MEDIUM.1)).unwrap();
    for keys in ["", "<Enter>", "<Enter>l", "2", "3", "?"] {
        let mut a = app_with(12.0, DemoConfig::default(), Theme::new(Palette::Light, Depth::Mono));
        press(&mut a, MEDIUM, keys);
        term.draw(|f| ui::draw(f, &mut a)).unwrap();
        for cell in &term.backend().buffer().content {
            assert_eq!((cell.fg, cell.bg), (Color::Reset, Color::Reset), "keys {keys:?}: {cell:?}");
        }
    }
    term.draw(|f| ui::draw(f, &mut app)).unwrap();
}

#[test]
fn tiny_terminals_do_not_panic() {
    for (w, h) in [(1, 1), (2, 1), (20, 5), (99, 29), (100, 30), (400, 120)] {
        let mut app = app_at(12.0);
        render_text(&mut app, w, h);
        press(&mut app, (w, h), "<Enter>l2?<Esc>3");
    }
}

#[test]
fn random_input_does_not_panic() {
    // xorshift, fixed seed: the same sequence every run
    let mut s: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = move || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s
    };
    let keys: Vec<KeyEvent> = "jkhlgG123cCsSvtT+-0LFx?pPo[]|<>Rq"
        .chars()
        .filter(|&c| c != 'q')
        .map(key)
        .chain(
            [
                KeyCode::Enter,
                KeyCode::Esc,
                KeyCode::Tab,
                KeyCode::BackTab,
                KeyCode::Up,
                KeyCode::Down,
                KeyCode::Left,
                KeyCode::Right,
                KeyCode::PageUp,
                KeyCode::PageDown,
                KeyCode::Home,
                KeyCode::End,
                KeyCode::Backspace,
            ]
            .into_iter()
            .map(|k| KeyEvent::new(k, KeyModifiers::NONE)),
        )
        .collect();
    for size in [SMALL, MEDIUM] {
        let mut app = app_at(40.0);
        let mut session = DemoSession::new(DemoConfig::default(), app.store.source_ids());
        let mut t = 0u64;
        render_text(&mut app, size.0, size.1);
        for step in 0..3000 {
            let r = next();
            if r % 5 == 0 {
                let (x, y) = ((next() % u64::from(size.0)) as u16, (next() % u64::from(size.1)) as u16);
                let kind = match next() % 5 {
                    0 => MouseEventKind::Down(MouseButton::Left),
                    1 => MouseEventKind::Up(MouseButton::Left),
                    2 => MouseEventKind::Drag(MouseButton::Left),
                    3 => MouseEventKind::ScrollDown,
                    _ => MouseEventKind::ScrollUp,
                };
                app.handle_mouse(mouse(kind, x, y));
            } else {
                app.handle_key(keys[(r % keys.len() as u64) as usize]);
            }
            app.run_jobs_inline();
            if step % 7 == 0 {
                t += 100_000_000;
                app.ingest(session.advance(t));
            }
            render_text(&mut app, size.0, size.1);
        }
    }
}

#[test]
fn incremental_sort_matches_a_full_sort() {
    use traffic_police_core::rows::Sort;
    use traffic_police_core::store::SessionStore;
    for (column, descending) in
        [(Column::Size, true), (Column::Time, false), (Column::Name, false), (Column::Status, true)]
    {
        let mut app = App::new(SessionStore::new(), Theme::default());
        let mut session = DemoSession::new(DemoConfig::default(), app.store.source_ids());
        app.rows.set_sort(Sort { column, descending });
        for step in 1..=160u64 {
            let t = step * 250_000_000; // 40 s in quarter seconds
            app.ingest(session.advance(t));
            let now = DemoSession::clock_at(t);
            app.now_override = Some(now);
            app.refresh();
            let store = app.view_store();
            let mut expected: Vec<u32> = (0..store.len() as u32).collect();
            let key = |i: u32| {
                let x = store.txn(i);
                let k: (u64, String) = match column {
                    Column::Size => (x.response_size(), String::new()),
                    Column::Time => (x.duration(now), String::new()),
                    Column::Name => (0, x.url.name().to_lowercase()),
                    _ => (
                        x.status().map(u64::from).unwrap_or(if x.failure.is_some() { 1000 } else { 999 }),
                        String::new(),
                    ),
                };
                (k, x.start, x.key.txn)
            };
            expected.sort_by(|&a, &b| if descending { key(b).cmp(&key(a)) } else { key(a).cmp(&key(b)) });
            let got: Vec<u32> = app.view_rows().rows().iter().map(|r| r.txn()).collect();
            assert_eq!(got, expected, "{column:?} at step {step}");
        }
    }
}

#[test]
fn keys_between_frames_see_the_new_order() {
    // sort, then jump to the top, with no frame drawn in between
    let mut app = app_at(40.0);
    render_text(&mut app, MEDIUM.0, MEDIUM.1);
    for c in ['s', 's', 'S', 'g'] {
        app.handle_key(key(c));
    }
    let top = app
        .store
        .txns()
        .iter()
        .enumerate()
        .max_by_key(|(i, t)| (t.response_size(), t.start, std::cmp::Reverse(*i)))
        .unwrap()
        .0;
    assert_eq!(app.selected, Some(top as u32), "the largest response is selected");
}

#[test]
fn enter_on_an_app_frame_asks_for_the_editor() {
    let root = std::env::temp_dir().join(format!("tp-src-test-{}", std::process::id()));
    // SessionRepository.kt lives outside its package directory, as Kotlin allows
    let file = root.join("shop/session/SessionRepository.kt");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "class SessionRepository\n").unwrap();
    let mut app = app_at(12.0);
    let to = goto(&mut app, MEDIUM, path_is("/api/v1/sessions"));
    press(&mut app, MEDIUM, &format!("{to}<Enter>lll<Down><Down><Down><Down><Enter>"));
    assert!(app.editor_request.is_none(), "no source roots configured yet");
    app.source_roots = vec![root.clone()];
    press(&mut app, MEDIUM, "<Enter>");
    let (path, line) = app.editor_request.take().expect("editor request");
    assert_eq!(path, file);
    assert!(line > 0);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn shift_wheel_pans_the_graph_and_returns_to_live() {
    let mut app = app_at(40.0);
    render_text(&mut app, MEDIUM.0, MEDIUM.1);
    let g = app.hits.rect_of(Target::Graph).expect("graph");
    let wheel = |kind| MouseEvent { kind, column: g.x + 5, row: g.y + 1, modifiers: KeyModifiers::SHIFT };
    app.handle_mouse(wheel(MouseEventKind::ScrollUp));
    assert!(!app.is_live(), "moved back in time");
    let (_, right) = app.window();
    assert!(right < app.now());
    app.handle_mouse(mouse(MouseEventKind::ScrollRight, g.x + 5, g.y + 1));
    assert!(app.is_live(), "back at the live edge");
    // the wheel alone still zooms
    let span = app.graph.span;
    app.handle_mouse(mouse(MouseEventKind::ScrollDown, g.x + 5, g.y + 1));
    assert!(app.graph.span > span);
}

#[test]
fn the_filter_applies_as_typed_and_esc_restores_it() {
    let mut app = app_at(40.0);
    render_text(&mut app, MEDIUM.0, MEDIUM.1);
    let all = app.view_rows().matched();
    press(&mut app, MEDIUM, "/method:POST<Enter>");
    let posts = app.view_rows().matched();
    assert!(posts > 0 && posts < all, "{posts} of {all}");
    let store = app.view_store();
    assert!(app.view_rows().rows().iter().all(|r| store.txn(r.txn()).method == "POST"));
    // a broken edit keeps the previous filter; Esc goes back to it
    press(&mut app, MEDIUM, "/ status:9");
    press(&mut app, MEDIUM, "x");
    assert!(app.filter_error.is_some());
    press(&mut app, MEDIUM, "<Esc>");
    assert!(app.filter_error.is_none());
    assert_eq!(app.view_rows().filter.as_ref().map(|f| f.source.as_str()), Some("method:POST"));
    assert_eq!(app.view_rows().matched(), posts);
    // an empty filter clears it
    press(&mut app, MEDIUM, &format!("/{}<Enter>", "<BS>".repeat("method:POST".len())));
    assert_eq!(app.view_rows().matched(), all);
}

#[test]
fn pins_mark_rows_and_filter_with_is_pinned() {
    let mut app = app_at(40.0);
    let to = goto(&mut app, MEDIUM, path_is("/api/v1/sessions"));
    let text = press(&mut app, MEDIUM, &format!("{to}m"));
    let init = app.selected.expect("selected");
    assert!(app.view_store().txn(init).pinned);
    assert!(text.contains("★ sessions"), "{text}");
    press(&mut app, MEDIUM, "/is:pinned<Enter>");
    assert_eq!(app.view_rows().matched(), 1);
    press(&mut app, MEDIUM, "m");
    assert!(!app.view_store().txn(init).pinned);
}

#[test]
fn d_on_two_requests_compares_them() {
    let mut app = app_at(40.0);
    let to = goto(&mut app, MEDIUM, path_is("/api/v1/sessions"));
    let text = press(&mut app, MEDIUM, &format!("{to}d"));
    assert!(text.contains("◆ sessions"), "{text}");
    let to = goto(&mut app, MEDIUM, path_is("/api/v1/notifications"));
    let text = press(&mut app, MEDIUM, &format!("{to}d"));
    assert_eq!(app.overlay, Overlay::Diff);
    assert!(text.contains("A POST http://localhost:8080/api/v1/sessions"), "{text}");
    assert!(text.contains("B GET http://localhost:8080/api/v1/notifications"), "{text}");
    assert!(text.contains("differs in request,"), "{text}");
    assert!(text.contains("- POST http://localhost:8080/api/v1/sessions"), "{text}");
    // sorted headers, then the next change
    let text = press(&mut app, MEDIUM, "sn");
    assert!(text.contains("headers compared as sets"), "{text}");
    assert!(app.diff.as_ref().unwrap().scroll.line > 0);
    let text = press(&mut app, MEDIUM, "<Esc>");
    assert_eq!(app.overlay, Overlay::None);
    assert!(!text.contains("◆"), "the mark is used up: {text}");
    // d twice on one request clears the mark
    press(&mut app, MEDIUM, "dd");
    assert_eq!((app.overlay, app.diff_mark), (Overlay::None, None));
}

#[test]
fn enter_on_a_value_decodes_it_or_filters_by_it() {
    let mut app = app_at(40.0);
    let to = goto(&mut app, MEDIUM, path_is("/api/v1/sessions"));
    press(&mut app, MEDIUM, &format!("{to}<Enter>"));
    let init = app.selected.expect("selected");
    // the Overview shows the bearer token; Enter on its row decodes it
    let doc = traffic_police_tui::detail::build_doc(&mut app);
    let row = doc.tokens.first().expect("a token row").0;
    let text = press(&mut app, MEDIUM, &format!("{}<Enter>", "j".repeat(row)));
    assert_eq!(app.overlay, Overlay::Decoded);
    assert!(text.contains("signature not verified") && text.contains("Claims"), "{text}");
    press(&mut app, MEDIUM, "<Esc>");
    assert_eq!(app.overlay, Overlay::None);

    // Request tab: Enter on the Authorization header opens the value menu
    press(&mut app, MEDIUM, "<Right><Right>g");
    let doc = traffic_police_tui::detail::build_doc(&mut app);
    let row = (0..doc.len())
        .find(|&i| {
            traffic_police_tui::detail::row_text(&mut app, &doc, i, init)
                .is_some_and(|t| t.starts_with("Authorization: "))
        })
        .expect("the Authorization header");
    let text = press(&mut app, MEDIUM, &format!("{}<Enter>", "j".repeat(row)));
    assert_eq!(app.overlay, Overlay::Menu);
    assert!(text.contains("Header Authorization") && text.contains("decode JWT"), "{text}");
    press(&mut app, MEDIUM, "f");
    assert!(app.filter_input.value().starts_with("header:\"authorization=Bearer ey"), "{}", app.filter_input.value());
    let store = app.view_store();
    let rows = app.view_rows().rows();
    assert!(!rows.is_empty());
    assert!(rows.iter().all(|r| store.txn(r.txn()).req_headers.iter().any(|(n, _)| n == "Authorization")));
}

#[test]
fn the_palette_finds_and_runs_commands() {
    let mut app = app_at(40.0);
    let text = press(&mut app, MEDIUM, ":");
    assert_eq!(app.overlay, Overlay::Palette);
    assert!(text.contains("Commands") && text.contains("Connection View") && text.contains("view-logdawg"), "{text}");
    // a setting without a key of its own
    press(&mut app, MEDIUM, "braille<Enter>");
    assert_eq!(app.overlay, Overlay::None);
    assert_eq!(app.graph_style, traffic_police_tui::graph::GraphStyle::Braille);
    // an action runs as its key would: pin the selected request
    let to = goto(&mut app, MEDIUM, path_is("/api/v1/sessions"));
    press(&mut app, MEDIUM, &format!("{to}:pin<Enter>"));
    assert!(app.view_store().txn(app.selected.unwrap()).pinned);
    // a command without a key, found by what people call it
    let shown = app.frames.visible;
    press(&mut app, MEDIUM, ":fps<Enter>");
    assert_ne!(app.frames.visible, shown, "fps finds the frame rate readout");
    // nothing matches: Enter says so; Esc closes without running anything
    press(&mut app, MEDIUM, ":zzzz<Enter>");
    assert_eq!(app.overlay, Overlay::None);
    press(&mut app, MEDIUM, ":pin<Esc>");
    assert!(app.view_store().txn(app.selected.unwrap()).pinned, "Esc ran nothing");
}

#[test]
fn the_body_explorer_moves_folds_and_switches_bodies() {
    use traffic_police_tui::explorer::BodyTab;
    let mut app = app_at(40.0);
    let to = goto(&mut app, MEDIUM, path_is("/api/v1/sessions"));
    press(&mut app, MEDIUM, &format!("{to}<Enter>"));
    // the explorer sits above the tabs: Shift+Tab reaches it
    press(&mut app, MEDIUM, "<S-Tab>");
    assert_eq!(app.focus, Focus::Preview);
    // down to "config": { and fold it with Enter, then unfold it
    let text = press(&mut app, MEDIUM, "jjjj<Enter>");
    assert_eq!(app.explorer.cursor, 4);
    assert!(text.contains("\"config\": {…},  4 keys"), "{text}");
    let text = press(&mut app, MEDIUM, "<Enter>");
    assert!(!text.contains("4 keys"), "{text}");
    // Enter on a single value opens its value menu
    let text = press(&mut app, MEDIUM, "k<Enter>");
    assert_eq!(app.overlay, Overlay::Menu);
    assert!(text.contains("Value at $.userId"), "{text}");
    press(&mut app, MEDIUM, "<Esc>");
    // l goes to the request body and h back, as the tabs below are switched
    let text = press(&mut app, MEDIUM, "l");
    assert_eq!((app.explorer.tab, app.focus), (BodyTab::Request, Focus::Preview));
    assert!(text.contains("\"appVersion\": \"3.8.0\""), "the request's JSON: {text}");
    press(&mut app, MEDIUM, "h");
    assert_eq!(app.explorer.tab, BodyTab::Response);
    // Tab goes on to the tabs below, where h and l switch tabs too
    press(&mut app, MEDIUM, "<Tab>l");
    assert_eq!(app.focus, Focus::Detail);
    assert_eq!(app.detail.tab, traffic_police_tui::app::Tab::Response);
}

#[test]
fn rules_from_the_project_file_toggle_edit_and_grow() {
    let dir = std::env::temp_dir().join(format!("tp-rules-ui-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let tp = dir.join(".traffic-police");
    std::fs::create_dir_all(&tp).unwrap();
    let path = tp.join("rules.toml");
    std::fs::write(
        &path,
        "version = 1\n\n# the status poll\n[[rule]]\nid = \"slow\"\nname = \"Slow poll\"\n  [rule.match]\n  path = \"/api/v1/*/status\"\n  [[rule.action]]\n  type = \"delay\"\n  ms = 800\n",
    )
    .unwrap();
    let mut app = app_at(40.0);
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.commands = Some(tx);
    let f = traffic_police_core::rules::load(&path);
    app.rules = Some(f.set.clone());
    app.rules_file = Some(f);
    app.rules_dir = Some(tp.clone());
    let text = press(&mut app, MEDIUM, "3");
    assert!(text.contains("[x] slow") && text.contains("Slow poll") && text.contains("delay 800 ms"), "{text}");
    // Space turns it off in the file (the comment stays) and sends the new rules to the app
    press(&mut app, MEDIUM, "<Space>");
    let written = std::fs::read_to_string(&path).unwrap();
    assert!(written.contains("# the status poll\n[[rule]]\nenabled = false\nid = \"slow\""), "{written}");
    assert!(app.recording, "Space in the Rules view does not pause");
    match rx.try_recv() {
        Ok(BackendCommand::SetRules(r)) => assert!(!r.rules[0].enabled),
        other => panic!("expected SetRules, got {other:?}"),
    }
    // Enter opens the rule in the form (Esc leaves it), E the file at the rule
    press(&mut app, MEDIUM, "<Enter>");
    assert_eq!(app.form.as_ref().map(|f| f.draft.id.as_str()), Some("slow"));
    press(&mut app, MEDIUM, "<Esc>E");
    assert!(app.form.is_none());
    assert_eq!(app.editor_request.take(), Some((path.clone(), 4)));
    // r on a request opens a rule that matches it exactly in the form; saved, it is appended
    let to = goto(&mut app, MEDIUM, path_is("/api/v1/sessions"));
    press(&mut app, MEDIUM, &format!("1{to}r"));
    assert_eq!(app.view, traffic_police_tui::app::View::Rules);
    press(&mut app, MEDIUM, "<C-s>");
    assert!(app.form.is_none(), "saved");
    let f = traffic_police_core::rules::load(&path);
    assert!(f.is_valid(), "{:?}", f.problems);
    let new = f.set.rules.last().unwrap();
    assert_eq!((new.id.as_str(), new.enabled), ("sessions", true));
    assert_eq!(new.matcher.path, Some(traffic_police_proto::msg::Pattern::Exact("/api/v1/sessions".into())));
    assert_eq!(new.matcher.methods, ["POST"]);
    assert!(std::fs::read_to_string(&path).unwrap().contains("# the status poll"));
    // a broken file keeps the active rules, and says where it breaks
    let active = app.rules.clone();
    std::fs::write(&path, "[[rule]]\nid = \"x\"\nbogus = true\n").unwrap();
    app.rules_reloaded(traffic_police_core::rules::load(&path));
    assert_eq!(app.rules, active);
    let text = press(&mut app, MEDIUM, "3");
    assert!(text.contains("rules.toml has 1 problem: line 3"), "{text}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn body_filters_fill_in_from_the_background() {
    let mut app = app_at(40.0);
    press(&mut app, MEDIUM, "/body:\"darkMode\"<Enter>");
    // render_keys runs queued jobs inline, as the event loop would run them on workers
    render_text(&mut app, MEDIUM.0, MEDIUM.1);
    let store = app.view_store();
    let paths: Vec<&str> = app.view_rows().rows().iter().map(|r| store.txn(r.txn()).url.path.as_str()).collect();
    assert!(!paths.is_empty());
    assert!(paths.iter().all(|p| *p == "/api/v1/sessions"), "{paths:?}");
}

/// Typing goes on while the searches of what was typed before run: what they found is not taken
/// for the new text (up to 0.5.1 it was, by the needle's place, so the requests that have
/// "darkmode" showed for "darkmodex"), the ones still to run stop, and the new text's wait for
/// typing to pause.
#[test]
fn searches_of_an_earlier_keystroke_do_not_fill_in_the_list() {
    let mut app = app_at(40.0);
    let mut term = Terminal::new(TestBackend::new(MEDIUM.0, MEDIUM.1)).unwrap();
    // drawn as the live loop draws: the searches are not run in line
    let mut draw = |app: &mut App| {
        term.draw(|f| ui::draw(f, app)).unwrap();
    };
    for k in traffic_police_tui::parse_keys("/body:darkmode<Enter>").unwrap() {
        app.handle_key(k);
    }
    draw(&mut app);
    let batches = app.take_search_jobs();
    assert!(!batches.is_empty(), "Enter starts the searches at once");
    let mut found = Vec::new();
    for b in batches.clone() {
        b.run(|r| {
            found.extend(r);
            true
        });
    }
    assert!(found.iter().any(|r| r.hit), "some requests have \"darkmode\"");
    // the results come in after one more key
    app.handle_key(key('/'));
    app.handle_key(key('x'));
    assert!(batches.iter().all(|b| b.ticket.cancelled()), "the searches for \"darkmode\" stop");
    app.finish_searches(&found);
    draw(&mut app);
    assert_eq!(app.view_rows().len(), 0, "no request has \"darkmodex\"");
    let mut late = Vec::new();
    batches[0].clone().run(|r| {
        late.extend(r);
        true
    });
    assert!(late.is_empty(), "a stopped search sends nothing");
    // while typing, the new text's searches wait
    assert!(app.take_search_jobs().is_empty());
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(!app.take_search_jobs().is_empty());
}

#[test]
fn search_in_the_detail_pane_steps_through_matches() {
    let mut app = app_at(40.0);
    let to = goto(&mut app, MEDIUM, path_is("/api/v1/sessions"));
    // Response tab of the session request: its JSON has several `true` values
    press(&mut app, MEDIUM, &format!("{to}<Enter>l/true<Enter>"));
    let n = app.search.matches.len();
    assert!(n >= 2, "{n} matches");
    let first = app.search.current.expect("jumped to a match");
    assert_eq!(app.detail.cursor, app.search.matches[first].row);
    press(&mut app, MEDIUM, "n");
    let second = app.search.current.unwrap();
    assert_eq!(second, (first + 1) % n);
    press(&mut app, MEDIUM, "N");
    assert_eq!(app.search.current, Some(first));
    // Esc while typing restores the previous search
    press(&mut app, MEDIUM, "/zz<Esc>");
    assert_eq!(app.search.query, "true");
}

#[test]
fn copy_as_curl_url_and_a_json_value() {
    let mut app = app_at(40.0);
    let to = goto(&mut app, MEDIUM, path_is("/api/v1/sessions"));
    press(&mut app, MEDIUM, &format!("{to}yc"));
    let curl = app.copied.clone().expect("copied");
    assert!(curl.starts_with("curl"), "{curl}");
    assert!(curl.contains("--data-binary '{"), "the JSON request body goes inline: {curl}");
    assert!(!curl.contains("Content-Length"), "{curl}");
    press(&mut app, MEDIUM, "yu");
    assert!(app.copied.as_deref().unwrap().ends_with("/api/v1/sessions"));
    // the value under the cursor in the response body
    press(&mut app, MEDIUM, "<Enter>l");
    press(&mut app, MEDIUM, "/pollIntervalMs<Enter>");
    press(&mut app, MEDIUM, "yv");
    assert_eq!(app.copied.as_deref(), Some("1500"));
}

#[test]
fn save_a_body_and_export_har() {
    use traffic_police_tui::app::Overlay;
    let dir = std::env::temp_dir().join(format!("tp-share-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut app = app_at(40.0);
    let to = goto(&mut app, MEDIUM, path_is("/api/v1/sessions"));
    press(&mut app, MEDIUM, &format!("{to}w"));
    assert_eq!(app.overlay, Overlay::Prompt);
    let default = app.prompt.as_ref().unwrap().input.value().to_string();
    assert!(default.ends_with("sessions.json"), "{default}");
    let body = dir.join("sessions.json");
    app.prompt.as_mut().unwrap().input = tui_input::Input::new(body.display().to_string());
    app.finish_prompt();
    // written on a worker by the live loop; here in line
    app.run_jobs_inline();
    let saved = std::fs::read_to_string(&body).unwrap();
    assert!(saved.contains("\"sessionId\""), "{saved}");

    // all requests as HAR
    press(&mut app, MEDIUM, "ea");
    let har = dir.join("all.har");
    app.prompt.as_mut().unwrap().input = tui_input::Input::new(har.display().to_string());
    app.finish_prompt();
    app.run_jobs_inline();
    let doc: serde_json::Value = serde_json::from_slice(&std::fs::read(&har).unwrap()).unwrap();
    let entries = doc["log"]["entries"].as_array().unwrap();
    assert_eq!(entries.len(), app.view_store().len());
    let init = entries.iter().find(|e| e["request"]["url"].as_str().unwrap().ends_with("/api/v1/sessions")).unwrap();
    assert_eq!(init["request"]["method"], "POST");
    assert!(init["request"]["postData"]["text"].as_str().unwrap().starts_with('{'));
    assert!(init["_trafficPolice"]["thread"]["name"].is_string());
    assert!(init["timings"]["wait"].as_f64().unwrap() >= 0.0);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A HAR or session file is written in the background: the UI goes on, and the footer says what
/// is being written and then how it went. Quitting waits for it; quitting again stops it, and
/// what it wrote is removed.
#[test]
fn exports_are_written_in_the_background_and_quitting_waits_for_them() {
    let dir = std::env::temp_dir().join(format!("tp-export-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut app = app_at(40.0);
    render_text(&mut app, MEDIUM.0, MEDIUM.1);
    let keys = |app: &mut App, keys: &str| {
        // keys only, as the live loop takes them: jobs run on workers there, not in line
        for k in traffic_police_tui::parse_keys(keys).unwrap() {
            app.handle_key(k);
        }
    };
    let export_to = |app: &mut App, keys_typed: &str, path: &std::path::Path| {
        keys(app, keys_typed);
        app.prompt.as_mut().unwrap().input = tui_input::Input::new(path.display().to_string());
        app.finish_prompt();
    };
    let har = dir.join("all.har");
    export_to(&mut app, "ea", &har);
    assert!(!har.exists(), "not written on the UI task");
    assert!(app.current_message().unwrap_or_default().contains("in the background"), "{:?}", app.current_message());
    assert_eq!(app.exporting().as_deref(), Some("writing all.har…"));
    // the same file again, while it is written: not taken
    export_to(&mut app, "ea", &har);
    assert!(app.current_message().unwrap_or_default().contains("exists"), "{:?}", app.current_message());
    app.prompt = None;
    app.overlay = Overlay::None;
    // :q waits for it
    keys(&mut app, ":q<Enter>");
    assert!(!app.should_quit);
    assert!(app.current_message().unwrap_or_default().starts_with("quitting once "), "{:?}", app.current_message());
    app.run_jobs_inline();
    assert!(app.should_quit, "quits once it is written");
    let doc: serde_json::Value = serde_json::from_slice(&std::fs::read(&har).unwrap()).unwrap();
    assert_eq!(doc["log"]["entries"].as_array().unwrap().len(), app.view_store().len());
    assert!(app.current_message().unwrap_or_default().starts_with("wrote "), "{:?}", app.current_message());

    // quitting twice stops it: no file
    let mut app = app_at(40.0);
    let stopped = dir.join("stopped.har");
    export_to(&mut app, "ea", &stopped);
    keys(&mut app, ":q<Enter>:q<Enter>");
    assert!(app.should_quit);
    app.run_jobs_inline();
    assert!(!stopped.exists(), "a stopped export leaves no file");
    assert!(app.current_message().unwrap_or_default().contains("stopped"), "{:?}", app.current_message());

    // one that fails says why, and when quitting waited for it, it does not quit yet
    let mut app = app_at(40.0);
    export_to(&mut app, "ea", &dir.join("no/such/dir/x.har"));
    keys(&mut app, ":q<Enter>");
    app.run_jobs_inline();
    let said = app.current_message().unwrap_or_default().to_string();
    assert!(said.starts_with("cannot write") && said.ends_with("so not quitting yet"), "{said:?}");
    assert!(!app.should_quit);
    assert_eq!(app.exporting(), None);
    keys(&mut app, ":q<Enter>");
    assert!(app.should_quit, "quitting again quits");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn going_to_the_bottom_follows_new_requests_with_a_request_open() {
    let mut app = app_at(5.0);
    let mut session = DemoSession::new(DemoConfig::default(), app.store.source_ids());
    for t in 1..=200 {
        app.ingest(session.advance(t * 25_000_000));
    }
    render_text(&mut app, MEDIUM.0, MEDIUM.1);
    // open a request above the newest: it stays while new ones arrive
    press(&mut app, MEDIUM, "kk<Enter>");
    let picked = app.selected;
    for t in 201..=300 {
        app.ingest(session.advance(t * 25_000_000));
    }
    app.now_override = Some(DemoSession::clock_at(7_500_000_000));
    render_text(&mut app, MEDIUM.0, MEDIUM.1);
    assert_eq!(app.selected, picked, "an open request stays put");
    // back to the list, to the bottom: the open request follows the newest from then on
    press(&mut app, MEDIUM, "<Tab><Tab>");
    assert_eq!(app.focus, Focus::List);
    press(&mut app, MEDIUM, "G");
    for t in 301..=400 {
        app.ingest(session.advance(t * 25_000_000));
    }
    app.now_override = Some(DemoSession::clock_at(10 * NS_PER_SEC));
    render_text(&mut app, MEDIUM.0, MEDIUM.1);
    let last = app.view_rows().len() - 1;
    assert_eq!(app.list_cursor, last, "the cursor followed the new requests");
    assert_eq!(app.selected, Some(app.view_rows().rows()[last].txn()));
    assert!(app.detail_open);
    // moving away stops it
    press(&mut app, MEDIUM, "k");
    let picked = app.selected;
    for t in 401..=480 {
        app.ingest(session.advance(t * 25_000_000));
    }
    app.now_override = Some(DemoSession::clock_at(12 * NS_PER_SEC));
    render_text(&mut app, MEDIUM.0, MEDIUM.1);
    assert_eq!(app.selected, picked);
    // Ctrl+G goes to the bottom too
    press(&mut app, MEDIUM, "<C-g>");
    assert_eq!(app.list_cursor, app.view_rows().len() - 1);
}

#[test]
fn half_page_jumps_move_the_view_and_the_cursor() {
    let mut app = app_at(40.0);
    render_text(&mut app, MEDIUM.0, MEDIUM.1);
    press(&mut app, MEDIUM, "g");
    let half = app.list.view / 2;
    press(&mut app, MEDIUM, "<C-d>");
    assert_eq!((app.list_cursor, app.list.top), (half, half), "like Neovim's Ctrl+D");
    press(&mut app, MEDIUM, "<C-u>");
    assert_eq!((app.list_cursor, app.list.top), (0, 0));
    press(&mut app, MEDIUM, "<C-d><C-p>");
    assert_eq!(app.list_cursor, 0, "Ctrl+P goes up too");
    // [ui] scroll sets the jump
    app.prefs.scroll = 3;
    press(&mut app, MEDIUM, "<C-d>");
    assert_eq!(app.list_cursor, 3);

    // the body box: the session response is 18 lines
    app.prefs.scroll = 0;
    let to = goto(&mut app, MEDIUM, path_is("/api/v1/sessions"));
    press(&mut app, MEDIUM, &format!("{to}<Enter><S-Tab>"));
    assert_eq!(app.focus, Focus::Preview);
    let half = app.explorer.height / 2;
    press(&mut app, MEDIUM, "<C-d>");
    assert_eq!(app.explorer.cursor, half);
    press(&mut app, MEDIUM, "<C-u>");
    assert_eq!(app.explorer.cursor, 0);

    // the detail tabs
    press(&mut app, MEDIUM, "<Tab>");
    assert_eq!(app.focus, Focus::Detail);
    let half = app.detail_height / 2;
    press(&mut app, MEDIUM, "<C-d>");
    assert_eq!(app.detail.cursor, half);
}

#[test]
fn the_body_box_shows_the_request_body_on_its_second_tab() {
    use traffic_police_tui::explorer::BodyTab;
    let mut app = app_at(40.0);
    let to = goto(&mut app, MEDIUM, path_is("/api/v1/sessions"));
    let text = press(&mut app, MEDIUM, &format!("{to}<Enter>"));
    assert!(text.contains("Response body") && text.contains("Request body"), "{text}");
    assert_eq!(app.explorer.tab, BodyTab::Response);
    // the session request posts {"appVersion":"3.8.0","platform":"android"}
    let text = press(&mut app, MEDIUM, "b");
    assert_eq!(app.explorer.tab, BodyTab::Request);
    assert!(text.contains("\"appVersion\": \"3.8.0\""), "{text}");
    // the tab stays when another request is opened
    press(&mut app, MEDIUM, "<Esc>j<Enter>");
    assert_eq!(app.explorer.tab, BodyTab::Request);
    // a click on the other tab
    render_text(&mut app, MEDIUM.0, MEDIUM.1);
    let r = app.hits.rect_of(Target::ExplorerTab(BodyTab::Response)).expect("the Response body tab");
    click(&mut app, r.x + 1, r.y);
    assert_eq!(app.explorer.tab, BodyTab::Response);
    assert_eq!(app.focus, Focus::Preview);
}

/// The Overview looks for JWTs in bodies that decode to at most 256 KiB. Up to 0.5.1 only the
/// captured size was checked, so a small gzip that decodes to more was copied and scanned whole,
/// every frame.
#[test]
fn the_overview_looks_for_tokens_in_small_decoded_bodies_only() {
    use traffic_police_backends::demo::content::gzip;
    use traffic_police_core::SessionEvent;
    use traffic_police_core::event::{RequestStarted, ResponseStarted};
    use traffic_police_core::model::TxnKey;
    use traffic_police_proto::BodyDir;
    use traffic_police_tui::detail;
    let mut app = app_at(5.0);
    let source = app.store.current_source().unwrap().id;
    let at = app.store.latest();
    let jwt = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiJ1XzEifQ.c2ln";
    let mut request = |txn: u64, body: bytes::Bytes, gzipped: bool| {
        let key = TxnKey { source, txn };
        let mut headers = vec![("content-type".to_string(), "application/json".to_string())];
        if gzipped {
            headers.push(("content-encoding".into(), "gzip".into()));
        }
        let len = body.len() as u64;
        app.ingest(vec![
            SessionEvent::Request(Box::new(RequestStarted {
                key,
                at,
                call: None,
                hop: 0,
                method: "GET".into(),
                url: format!("https://api.example.app/token/{txn}"),
                headers: Vec::new(),
                client: None,
                thread: None,
                stack: Vec::new(),
                stack_truncated: false,
                body: None,
                marks: Vec::new(),
                conn: None,
            })),
            SessionEvent::Response(Box::new(ResponseStarted {
                key,
                at,
                status: 200,
                message: "OK".into(),
                protocol: None,
                headers,
                conn: None,
            })),
            SessionEvent::Body { key, dir: BodyDir::Response, at, offset: 0, bytes: body },
            SessionEvent::BodyEnd {
                key,
                dir: BodyDir::Response,
                at,
                total: len,
                captured: len,
                state: "complete".into(),
                decoded: false,
            },
            SessionEvent::Completed { key, at },
        ]);
        app.store.find(key).unwrap()
    };
    let small = request(900_001, format!("{{\"token\":\"{jwt}\"}}").into(), false);
    let padded = format!("{{\"token\":\"{jwt}\",\"pad\":\"{}\"}}", "a".repeat(300 << 10));
    let big = request(900_002, gzip(padded.as_bytes()), true);
    assert!(app.store.txn(big).resp_body.captured < 4 << 10, "small as captured");
    for (txn, found) in [(small, 1), (big, 0), (small, 1)] {
        app.select_txn(txn);
        assert_eq!(detail::build_doc(&mut app).tokens.len(), found, "request {txn}");
    }
}

#[test]
fn long_rows_wrap_and_enter_still_acts_on_the_whole_row() {
    use traffic_police_tui::detail;
    let mut app = app_at(40.0);
    let to = goto(&mut app, MEDIUM, path_is("/api/v1/sessions"));
    let text = press(&mut app, MEDIUM, &format!("{to}<Enter>"));
    let txn = app.selected.unwrap();
    let doc = detail::build_doc(&mut app);
    let (row, _) = doc.tokens.first().cloned().expect("a token row");
    // the token row is wider than the pane at this size: it goes on under its value
    let width = app.detail_width;
    assert!(detail::row_height(&mut app, &doc, row, txn, width) > 1);
    let y = text.lines().position(|l| l.contains("Token             JWT")).expect("the token row");
    let next = text.lines().nth(y + 1).unwrap();
    assert!(next.contains(&format!("│ │{}", " ".repeat(19))), "under the value: {next:?}");
    // Enter on it decodes the token
    let text = press(&mut app, MEDIUM, &format!("{}<Enter>", "j".repeat(row)));
    assert_eq!(app.overlay, Overlay::Decoded, "{text}");
    press(&mut app, MEDIUM, "<Esc>");
    // [ui] wrap = false: one row each again, cut at the edge
    app.prefs.wrap = false;
    assert_eq!(detail::row_height(&mut app, &doc, row, txn, width), 1);
}

#[test]
fn body_lines_wrap_in_the_body_box_and_the_tabs() {
    use traffic_police_core::model::BodyDir;
    use traffic_police_tui::detail;
    let mut app = app_at(40.0);
    let to = goto(&mut app, MEDIUM, path_is("/oauth/token"));
    let text = press(&mut app, MEDIUM, &format!("{to}<Enter>"));
    let txn = app.selected.unwrap();
    let body = app.body_view(txn, BodyDir::Response).unwrap().decoded.bytes.clone();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let token = json["access_token"].as_str().unwrap().to_string();
    // the request's side of the screen, its rows run together without borders and indents: a
    // wrapped line is whole there, a cut one is not
    let top = text.lines().find(|l| l.starts_with("╭─ Requests")).expect("the boxes");
    let x = top.chars().enumerate().filter(|(_, c)| *c == '╭').nth(1).expect("the request's boxes").0;
    let joined = |text: &str| -> String {
        let rows = text.lines().map(|l| l.chars().skip(x).collect::<String>());
        rows.map(|r| r.trim_matches(['│', '┃', ' ']).to_string()).collect()
    };
    // the body box shows the whole token, on the rows under its key
    assert_eq!(joined(&text).matches(&token).count(), 1, "{text}");
    // the Response tab's body too, once the cursor is on it
    press(&mut app, MEDIUM, "l");
    let doc = detail::build_doc(&mut app);
    let row = (0..doc.len())
        .find(|&i| detail::row_text(&mut app, &doc, i, txn).is_some_and(|t| t.contains(&token)))
        .expect("the token's line");
    let width = app.detail_width;
    assert!(detail::row_height(&mut app, &doc, row, txn, width) > 2);
    let text = press(&mut app, MEDIUM, &"j".repeat(row));
    assert_eq!(joined(&text).matches(&token).count(), 2, "{text}");
    // not wrapping: cut at the edge in both
    app.prefs.wrap = false;
    let text = render_text(&mut app, MEDIUM.0, MEDIUM.1);
    assert_eq!(joined(&text).matches(&token).count(), 0, "{text}");
}

#[test]
fn search_finds_text_across_the_break_of_a_wrapped_row() {
    let mut app = app_at(40.0);
    let to = goto(&mut app, MEDIUM, path_is("/api/v1/sessions"));
    let text = press(&mut app, MEDIUM, &format!("{to}<Enter>"));
    // the token row's first two rows on screen, from where the row starts
    let lines: Vec<Vec<char>> = text.lines().map(|l| l.chars().collect()).collect();
    let y = lines.iter().position(|l| l.iter().collect::<String>().contains("Token             JWT")).unwrap();
    let x = (0..lines[y].len()).find(|&x| lines[y][x..].starts_with(&['T', 'o', 'k', 'e', 'n'])).unwrap();
    let part = |l: &[char]| l[x..].iter().collect::<String>().trim_end_matches('│').trim_end().to_string();
    let (one, two) = (part(&lines[y]), part(&lines[y + 1]));
    // the last word of the first and the first of the second are together only in the row
    let (a, b) = (one.split_whitespace().last().unwrap(), two.split_whitespace().next().unwrap());
    press(&mut app, MEDIUM, &format!("/{a} {b}<Enter>"));
    let row = app.detail.cursor;
    assert!(app.search.matches.iter().any(|m| m.row == row), "{:?}", app.search.matches);
    // both rows are painted as the current match, also with the body scrolled sideways
    app.detail.hscroll = 4;
    let mut term = Terminal::new(TestBackend::new(MEDIUM.0, MEDIUM.1)).unwrap();
    term.draw(|f| ui::draw(f, &mut app)).unwrap();
    let buf = term.backend().buffer();
    let hit = app.theme.search_hit(true).bg.unwrap();
    let painted = |y: usize, from: usize, n: usize| (from..from + n).all(|c| buf[((x + c) as u16, y as u16)].bg == hit);
    let a_at = one.chars().count() - a.chars().count();
    let b_at = two.chars().count() - two.trim_start().chars().count();
    assert!(painted(y, a_at, a.chars().count()), "{a:?} in {one:?}");
    assert!(painted(y + 1, b_at, b.chars().count()), "{b:?} in {two:?}");
}

#[test]
fn hidden_boxes_take_no_room_and_no_focus() {
    let mut app = app_at(12.0);
    app.prefs.graph_height = Some(0);
    app.prefs.body_box = false;
    app.prefs.hints = false;
    let text = press(&mut app, MEDIUM, "<Enter>");
    assert!(!text.contains("Network"), "no graph: {text}");
    assert!(!text.contains("Request body"), "no body box: {text}");
    assert!(!text.contains("? help"), "no key hints: {text}");
    press(&mut app, MEDIUM, "<Tab>");
    assert_eq!(app.focus, Focus::List, "Tab skips the hidden graph and body box");
    press(&mut app, MEDIUM, "<Tab>");
    assert_eq!(app.focus, Focus::Detail);
}

/// `B` hides the body box, and the tabs take its room; `B` again brings it back (`[ui] body_box
/// = false` starts without it).
#[test]
fn shift_b_hides_the_body_box_and_shows_it_again() {
    let tabs_at = |text: &str| text.lines().position(|l| l.contains("╭─ Overview")).expect("the tabs");
    let mut app = app_at(12.0);
    let text = press(&mut app, MEDIUM, "<Enter>");
    assert!(text.contains("Response body") && text.contains("Request body"), "on by default: {text}");
    let with_box = tabs_at(&text);
    // from the body box: B hides it, and the focus goes to the tabs, now at the pane's top
    press(&mut app, MEDIUM, "<S-Tab>");
    assert_eq!(app.focus, Focus::Preview);
    let text = press(&mut app, MEDIUM, "B");
    assert!(!text.contains("Response body") && !text.contains("Request body"), "{text}");
    assert_eq!(app.focus, Focus::Detail);
    let top = text.lines().position(|l| l.contains("╭─ Requests")).expect("the list");
    assert_eq!(tabs_at(&text), top, "{text}");
    assert!(text.contains("body box hidden; B shows it"), "{text}");
    // b (the other body) says how to bring the box back, and the focus skips it
    app.message = None;
    let text = press(&mut app, MEDIUM, "b");
    assert!(text.contains("body box hidden; B shows it"), "{text}");
    press(&mut app, MEDIUM, "<S-Tab>");
    assert_eq!(app.focus, Focus::List);
    // B again, also from the list: the box is back where it was
    let text = press(&mut app, MEDIUM, "B");
    assert!(text.contains("Response body") && text.contains("showing the body box"), "{text}");
    assert_eq!(tabs_at(&text), with_box);
    // off from the start, and B still knows its key after [keymap] moves it
    let mut app = app_at(12.0);
    app.prefs.body_box = false;
    let text = press(&mut app, MEDIUM, "<Enter>");
    assert!(!text.contains("Response body"), "{text}");
    assert!(app.keymap.apply(&[("body-box".into(), vec![])]).is_empty());
    app.message = None;
    let text = press(&mut app, MEDIUM, "b");
    assert!(text.contains("body box hidden; :body-box shows it"), "{text}");
}

#[test]
fn boxes_are_the_same_distance_apart_both_ways() {
    for gap in [0usize, 1] {
        let mut app = app_at(12.0);
        app.prefs.gap = gap as u16;
        let text = press(&mut app, MEDIUM, "<Enter>");
        let rows: Vec<Vec<char>> = text.lines().map(|l| l.chars().collect()).collect();
        let s = |y: usize| rows[y].iter().collect::<String>();
        // one above the other: the list and the request's boxes start `gap` rows below the graph's
        let graph_end = (0..rows.len()).find(|&y| rows[y].first() == Some(&'╰')).expect("the graph's box");
        let top = graph_end + 1 + gap;
        assert!(s(top).starts_with("╭─ Requests"), "gap {gap}: {:?}", s(top));
        assert!((graph_end + 1..top).all(|y| s(y).trim().is_empty()), "gap {gap}: {text}");
        // side by side: 2 × gap + 1 blank columns between them, the same space to the eye
        let between = " ".repeat(2 * gap + 1);
        assert!(s(top).contains(&format!("╮{between}╭")), "gap {gap}: {:?}", s(top));
        // the body box over the tabs, `gap` rows apart
        let x = (0..rows[top].len()).filter(|&x| rows[top][x] == '╭').nth(1).expect("the request's boxes");
        let tabs = (top..rows.len()).find(|&y| s(y).contains("╭─ Overview")).expect("the tabs");
        assert_eq!(rows[tabs - 1 - gap][x], '╰', "gap {gap}: {text}");
        let blank = |y: usize| rows[y].get(x..).is_none_or(|r| r.iter().all(|c| *c == ' '));
        assert!((tabs - gap..tabs).all(blank), "gap {gap}: {text}");
    }
}

/// A request opened in a short detail pane: the body box and the tabs share what is there. Up to
/// 0.3.1 the layout panicked (`clamp` with its bounds crossed) when the pane was under 13 rows
/// plus the gap, e.g. 120×30 with `graph_height = 14`, or `gap = 3` at 30 rows.
#[test]
fn a_short_detail_pane_never_breaks_the_layout() {
    for size in [SMALL, (120, 30), MEDIUM] {
        let mut app = app_at(12.0);
        press(&mut app, size, "<Enter>");
        assert!(app.selected.is_some(), "a request is open");
        for graph_height in [None, Some(0), Some(8), Some(14), Some(16), Some(20), Some(26), Some(40)] {
            for gap in 0..=4 {
                for (body_box, body_height) in [(false, 40), (true, 0), (true, 15), (true, 40), (true, 85)] {
                    app.prefs.graph_height = graph_height;
                    app.prefs.gap = gap;
                    (app.prefs.body_box, app.prefs.body_height) = (body_box, body_height);
                    let text = render_text(&mut app, size.0, size.1);
                    let what = format!(
                        "{size:?} graph_height {graph_height:?} gap {gap} body_box {body_box} body_height {body_height}"
                    );
                    assert!(text.contains("Overview"), "{what}: the tabs are drawn\n{text}");
                }
            }
        }
    }
}

/// A menu entry's letter runs it even when the letter also moves or closes: `q` (request body)
/// and `k` (one header) in the copy menu, `j` (decode JWT) in a value menu. Up to 0.3.1 those
/// letters closed the menu or moved its cursor instead.
#[test]
fn menu_letters_win_over_the_keys_that_move() {
    let mut app = app_at(40.0);
    let to = goto(&mut app, MEDIUM, path_is("/api/v1/sessions"));
    press(&mut app, MEDIUM, &format!("{to}<Enter>"));
    let init = app.selected.expect("selected");
    let store = app.view_store();
    let body = String::from_utf8(store.body_bytes(&store.txn(init).req_body).to_vec()).expect("a text request body");
    press(&mut app, MEDIUM, "yq");
    assert_eq!(app.overlay, Overlay::None);
    assert_eq!(app.copied.as_deref(), Some(body.as_str()), "q copies the request body");
    // on the Request tab, the cursor on the Authorization header: k copies it, and its value
    // menu decodes the JWT with j
    press(&mut app, MEDIUM, "<Right><Right>g");
    let doc = traffic_police_tui::detail::build_doc(&mut app);
    let row = (0..doc.len())
        .find(|&i| {
            traffic_police_tui::detail::row_text(&mut app, &doc, i, init)
                .is_some_and(|t| t.starts_with("Authorization: "))
        })
        .expect("the Authorization header");
    press(&mut app, MEDIUM, &format!("{}yk", "j".repeat(row)));
    assert_eq!(app.overlay, Overlay::None);
    assert!(app.copied.as_deref().is_some_and(|c| c.starts_with("Bearer ey")), "{:?}", app.copied);
    press(&mut app, MEDIUM, "<Enter>");
    assert_eq!(app.overlay, Overlay::Menu);
    let text = press(&mut app, MEDIUM, "j");
    assert_eq!(app.overlay, Overlay::Decoded, "j decodes the JWT");
    assert!(text.contains("Claims"), "{text}");
}

/// Remapped keys work inside menus, the column chooser and the palette too.
#[test]
fn remapped_keys_move_in_menus_and_the_palette() {
    let mut app = app_at(40.0);
    let errors = app.keymap.apply(&[
        ("down".into(), vec!["ctrl+j".into()]),
        ("up".into(), vec!["ctrl+k".into()]),
        ("back".into(), vec!["ctrl+x".into()]),
        ("open".into(), vec!["ctrl+o".into()]),
    ]);
    assert!(errors.is_empty(), "{errors:?}");
    let to = goto(&mut app, MEDIUM, path_is("/api/v1/sessions"));
    press(&mut app, MEDIUM, &format!("{to}<Enter>"));
    // the copy menu: the second entry with the new down key, run with the new open key
    press(&mut app, MEDIUM, "y<C-j><C-j><C-k>");
    let menu = app.menu.as_ref().expect("the copy menu");
    assert_eq!(menu.cursor, 1);
    let second = menu.items[1].label.clone();
    press(&mut app, MEDIUM, "<C-o>");
    assert_eq!(app.overlay, Overlay::None, "{second} ran");
    assert!(app.copied.is_some());
    // the new back key closes a menu; the old one no longer does
    press(&mut app, MEDIUM, "y<Esc>");
    assert_eq!(app.overlay, Overlay::Menu, "Esc is not back any more");
    press(&mut app, MEDIUM, "<C-x>");
    assert_eq!(app.overlay, Overlay::None);
    // the columns
    press(&mut app, MEDIUM, "C<C-j><C-j>");
    assert_eq!(app.overlay, Overlay::Columns { cursor: 2 });
    press(&mut app, MEDIUM, "<C-x>");
    // the palette: letters type, the new keys move
    press(&mut app, MEDIUM, ":graph<C-j>");
    let p = app.palette.as_ref().expect("the palette");
    assert_eq!((p.input.value(), p.cursor), ("graph", 1));
    press(&mut app, MEDIUM, "<C-x>");
    assert_eq!(app.overlay, Overlay::None);
}

/// A rules file in a scratch project, read into the app as the watcher would.
fn with_rules(app: &mut App, name: &str, text: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("tp-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let tp = dir.join(".traffic-police");
    std::fs::create_dir_all(&tp).unwrap();
    let path = tp.join("rules.toml");
    std::fs::write(&path, text).unwrap();
    let f = traffic_police_core::rules::load(&path);
    app.rules = Some(f.set.clone());
    app.rules_file = Some(f);
    app.rules_dir = Some(tp);
    (dir, path)
}

/// The form's cursor on a line.
fn form_at(app: &mut App, row: traffic_police_tui::ruleform::Row) {
    let f = app.form.as_mut().expect("the form is open");
    f.cursor = f.rows().iter().position(|r| *r == row).unwrap_or_else(|| panic!("no line {row:?}"));
}

const ONE_RULE: &str = "version = 1\n\n# keep me\n[[rule]]\nid = \"slow\"   # the poll\n\n  [rule.match]\n  path = \"/api/v1/*/status\"\n\n  # not too slow\n  [[rule.action]]\n  type = \"delay\"\n  ms = 800\n";

/// The rules file may be saved by an editor right before a key changes it here: until 0.5.2 that
/// edit was lost (Space, K and J), and a form saved over a removed rule's place replaced the rule
/// that had moved there.
#[test]
fn a_change_here_keeps_an_edit_made_elsewhere() {
    let rule = |id: &str| {
        format!(
            "\n[[rule]]\nid = \"{id}\"\n  [rule.match]\n  path = \"/{id}\"\n  [[rule.action]]\n  type = \"delay\"\n  ms = 800\n"
        )
    };
    let file = |ids: &[&str]| format!("version = 1\n{}", ids.iter().map(|i| rule(i)).collect::<String>());
    let ids = |path: &std::path::Path| -> Vec<(String, bool)> {
        traffic_police_core::rules::load(path).entries.into_iter().map(|e| (e.id, e.enabled)).collect()
    };
    let on = |ids: &[&str]| -> Vec<(String, bool)> { ids.iter().map(|i| (i.to_string(), true)).collect() };
    let mut app = app_at(12.0);
    let (dir, path) = with_rules(&mut app, "edited-elsewhere", &file(&["a", "b", "c"]));
    // an edit adds a rule before the ones on screen; b is turned off, and not what is in its place
    std::fs::write(&path, file(&["new", "a", "b", "c"])).unwrap();
    press(&mut app, MEDIUM, "3j<Space>");
    let mut want = on(&["new", "a", "b", "c"]);
    want[2].1 = false;
    assert_eq!(ids(&path), want);
    // moved past its neighbor, wherever that is now
    std::fs::write(&path, file(&["new", "a", "c", "b"])).unwrap();
    app.rules_reloaded(traffic_police_core::rules::load(&path));
    std::fs::write(&path, file(&["a", "new", "c", "b"])).unwrap();
    app.rules_cursor = 2;
    press(&mut app, MEDIUM, "K");
    assert_eq!(ids(&path), on(&["c", "a", "new", "b"]), "above a, which was above it on screen");
    assert_eq!(app.rules_cursor, 0, "the cursor went along");
    // the rule in the form is removed meanwhile: what is in its place now is another one
    press(&mut app, MEDIUM, "<Enter>");
    assert_eq!(app.form.as_ref().map(|f| f.draft.id.as_str()), Some("c"));
    std::fs::write(&path, file(&["a", "new", "b"])).unwrap();
    let text = press(&mut app, LARGE, "<C-s>");
    assert!(app.form.is_some() && text.contains("the rule is no longer in rules.toml"), "{text}");
    assert_eq!(ids(&path), on(&["a", "new", "b"]));
    // renamed meanwhile, it is the one in its place
    std::fs::write(&path, file(&["renamed", "a", "new", "b"])).unwrap();
    press(&mut app, LARGE, "<C-s>");
    assert!(app.form.is_none());
    assert_eq!(ids(&path), on(&["c", "a", "new", "b"]));
    // a file that does not read is not written over
    std::fs::write(&path, b"version = 1\n# caf\xe9\n").unwrap();
    let text = press(&mut app, LARGE, "<Space>");
    assert!(text.contains("nothing was written"), "{text}");
    assert_eq!(std::fs::read(&path).unwrap(), b"version = 1\n# caf\xe9\n");
    std::fs::remove_dir_all(dir).unwrap();
}

/// Every action type is made and set in the form; the file keeps its comments, and the saved rule
/// reads back into the same form (ARCHITECTURE.md §5.11.1's "done when").
#[test]
fn the_rule_form_makes_every_action_and_keeps_the_file() {
    use traffic_police_core::ruleform::ActionDraft;
    use traffic_police_proto::msg::RuleAction as A;
    use traffic_police_tui::ruleform::{Key as K, Row};
    let mut app = app_at(40.0);
    let (dir, path) = with_rules(&mut app, "form-actions", ONE_RULE);
    press(&mut app, MEDIUM, "3<Enter>");
    assert!(app.form.is_some());
    form_at(&mut app, Row::ActionField(0, K::Ms));
    press(&mut app, MEDIUM, "<Enter><C-u>1500<Enter>");
    for letter in ['f', 's', 'h', 'b', 'r'] {
        form_at(&mut app, Row::AddAction);
        press(&mut app, MEDIUM, &format!("<Enter>{letter}"));
    }
    form_at(&mut app, Row::ActionField(1, K::Exception));
    press(&mut app, MEDIUM, "l");
    form_at(&mut app, Row::ActionField(1, K::Message));
    press(&mut app, MEDIUM, "<Enter>gone<Enter>");
    form_at(&mut app, Row::ActionField(2, K::Code));
    press(&mut app, MEDIUM, "<Enter><C-u>418<Enter>");
    form_at(&mut app, Row::ActionField(3, K::Name));
    press(&mut app, MEDIUM, "<Enter>X-Test<Enter>");
    form_at(&mut app, Row::ActionField(3, K::Value));
    press(&mut app, MEDIUM, "<Enter>yes<Enter>");
    form_at(&mut app, Row::ActionField(4, K::Body));
    press(&mut app, MEDIUM, "<Enter>{\"ok\":true}<Enter>");
    form_at(&mut app, Row::ActionField(5, K::Find));
    press(&mut app, MEDIUM, "<Enter>pend(ing)?<Enter>");
    form_at(&mut app, Row::ActionField(5, K::With));
    press(&mut app, MEDIUM, "<Enter>done<Enter>");
    form_at(&mut app, Row::ActionField(5, K::Regex));
    press(&mut app, MEDIUM, "<Space>");
    let form = app.form.clone().unwrap();
    assert!(form.problems.is_empty(), "{:?}", form.problems);
    let text = press(&mut app, MEDIUM, "<C-s>");
    assert!(app.form.is_none(), "saved and closed: {text}");
    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(saved.contains("# keep me\n[[rule]]\nid = \"slow\"   # the poll"), "{saved}");
    assert!(saved.contains("  # not too slow\n  [[rule.action]]\n  type = \"delay\"\n  ms = 1500"), "{saved}");
    let f = traffic_police_core::rules::load(&path);
    assert!(f.is_valid(), "{:?}\n{saved}", f.problems);
    assert_eq!(
        f.set.rules[0].actions,
        vec![
            A::Delay { ms: 1500 },
            A::Fail { exception: "io".into(), message: Some("gone".into()) },
            A::Status { code: 418, reason: None },
            A::Header { op: "set".into(), name: "X-Test".into(), value: Some("yes".into()) },
            A::Body { text: Some("{\"ok\":true}".into()), base64: None, content_type: Some("application/json".into()) },
            A::Replace { find: "pend(ing)?".into(), with: "done".into(), regex: true },
        ]
    );
    assert_eq!(app.rules.as_ref().unwrap().rules[0].actions.len(), 6, "the saved rules are active");
    // read back into the same form
    press(&mut app, MEDIUM, "<Enter>");
    let back = app.form.as_ref().unwrap();
    let kinds = |d: &traffic_police_core::ruleform::RuleDraft| {
        d.actions.iter().map(|a| a.action.clone()).collect::<Vec<ActionDraft>>()
    };
    assert_eq!(kinds(&back.draft), kinds(&form.draft));
    assert_eq!(back.draft.path, form.draft.path);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A problem shows at its field and keeps the rule from being saved; Esc with changes asks first.
#[test]
fn the_rule_form_checks_as_you_type_and_asks_before_leaving() {
    use traffic_police_tui::ruleform::{Key as K, Row};
    let mut app = app_at(40.0);
    let (dir, path) = with_rules(&mut app, "form-checks", ONE_RULE);
    press(&mut app, MEDIUM, "3<Enter>a");
    // the menu's s: a status action; then a code no status has
    press(&mut app, MEDIUM, "s");
    form_at(&mut app, Row::ActionField(1, K::Code));
    let text = press(&mut app, MEDIUM, "<Enter><C-u>999");
    assert!(text.contains("✗ status code 999: use 100 to 599"), "{text}");
    press(&mut app, MEDIUM, "<Enter><C-s>");
    assert!(app.form.is_some(), "not saved with a problem");
    assert!(app.current_message().unwrap_or_default().contains("problem"), "{:?}", app.current_message());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), ONE_RULE);
    // the port must be a port
    form_at(&mut app, Row::Port);
    let text = press(&mut app, MEDIUM, "<Enter>99999<Enter>");
    assert!(text.contains("✗ port 99999: use 1 to 65535"), "{text}");
    // Esc asks; n stays, y leaves the file as it was
    press(&mut app, MEDIUM, "<Esc>");
    assert_eq!(app.overlay, Overlay::ConfirmDiscard);
    press(&mut app, MEDIUM, "n");
    assert!(app.form.is_some());
    press(&mut app, MEDIUM, "<Esc>y");
    assert!(app.form.is_none());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), ONE_RULE);
    std::fs::remove_dir_all(dir).unwrap();
}

/// K and J move a rule in the file (rules apply in file order), comments with it.
#[test]
fn rules_move_up_and_down_in_the_file() {
    let mut app = app_at(40.0);
    let two = format!(
        "{ONE_RULE}\n# second\n[[rule]]\nid = \"stub\"\n  [[rule.action]]\n  type = \"status\"\n  code = 503\n"
    );
    let (dir, path) = with_rules(&mut app, "rules-move", &two);
    press(&mut app, MEDIUM, "3jK");
    let ids = |app: &App| app.rules_file.as_ref().unwrap().entries.iter().map(|e| e.id.clone()).collect::<Vec<_>>();
    assert_eq!(ids(&app), ["stub", "slow"]);
    assert_eq!(app.rules_cursor, 0, "the cursor stays on the moved rule");
    let moved = std::fs::read_to_string(&path).unwrap();
    assert!(moved.find("# second").unwrap() < moved.find("# keep me").unwrap(), "{moved}");
    press(&mut app, MEDIUM, "J");
    assert_eq!(ids(&app), ["slow", "stub"]);
    std::fs::remove_dir_all(dir).unwrap();
}

/// The form tries its match on what was captured, and lists those requests.
#[test]
fn the_rule_form_lists_what_its_match_selects() {
    let mut app = app_at(40.0);
    let (dir, _) = with_rules(&mut app, "form-matches", ONE_RULE);
    let to = goto(&mut app, MEDIUM, path_is("/api/v1/sessions"));
    let text = press(&mut app, MEDIUM, &format!("{to}r"));
    let (n, of) = app.form.as_ref().unwrap().matches.clone().expect("the match runs here");
    assert!(n >= 1 && n < of, "{n} of {of}");
    assert!(text.contains(&format!("the match selects {n} of the {of} captured requests")), "{text}");
    press(&mut app, MEDIUM, "G<Enter>");
    assert_eq!(app.view, traffic_police_tui::app::View::Connections);
    let store = app.view_store();
    let rows = app.view_rows().rows();
    assert_eq!(rows.len(), n);
    assert!(rows.iter().all(|r| store.txn(r.txn()).url.path == "/api/v1/sessions"));
    // 3 goes back to the form, as it was
    press(&mut app, MEDIUM, "3");
    assert!(app.form.is_some());
    std::fs::remove_dir_all(dir).unwrap();
}

/// A WebSocket: its row says `ws`, the Overview counts what went each way, the Response tab lists
/// every message after the handshake's headers, and Enter on one opens its payload.
#[test]
fn a_websocket_lists_its_messages_and_enter_opens_one() {
    use traffic_police_tui::app::Tab;
    let mut app = app_at(60.0);
    let to = goto(&mut app, MEDIUM, path_is("/ws/orders"));
    let text = press(&mut app, MEDIUM, &format!("{to}<Enter>"));
    let txn = app.selected.expect("selected");
    {
        let t = app.view_store().txn(txn);
        assert_eq!(t.type_label(), "ws");
        assert_eq!(t.status(), Some(101));
        assert_eq!(t.ws.len(), 8, "{:?}", t.ws);
    }
    assert!(text.contains("closed · 2 sent (60 B)") && text.contains("6 received (374 B)"), "{text}");
    assert!(!text.contains("Response size"), "{text}");

    // at the newest message; the handshake is above them
    let text = press(&mut app, MEDIUM, "<Right>");
    assert_eq!(app.detail.tab, Tab::Response);
    assert!(text.contains("1000 bye") && text.contains(" 8/8 "), "{text}");
    let text = press(&mut app, MEDIUM, "g");
    assert!(text.contains("101 Switching Protocols"), "{text}");
    assert!(text.contains("Messages (8 · 2 sent, 6 received"), "{text}");
    let doc = traffic_police_tui::detail::build_doc(&mut app);
    let lines: Vec<String> =
        (0..doc.len()).filter_map(|i| traffic_police_tui::detail::row_text(&mut app, &doc, i, txn)).collect();
    let has = |dir: &str, what: &[&str]| lines.iter().any(|l| l.starts_with(dir) && what.iter().all(|w| l.contains(w)));
    assert!(has("↑ +", &["text", "{\"type\":\"subscribe\""]), "{lines:#?}");
    assert!(has("↓ +", &["text", "\"state\":\"delivered\""]), "{lines:#?}");
    assert!(has("↑ +", &["close", "1000 left the orders screen"]), "{lines:#?}");
    assert!(has("↓ +", &["close", "1000 bye"]), "{lines:#?}");
    // the rows after the headers are the messages
    assert!(doc.messages && doc.body_len == 8);
    let row = doc.head.len();
    assert!(matches!(doc.row(row), Some(traffic_police_tui::detail::DocRow::Message(0))));

    // Enter on the first message (the subscription the app sent) opens its payload
    let text = press(&mut app, MEDIUM, &format!("g{}<Enter>", "j".repeat(row)));
    assert_eq!(app.overlay, Overlay::Decoded, "{text}");
    assert!(text.contains("message 1 · sent text"), "{text}");
    assert!(text.contains("\"channel\":\"orders\""), "{text}");
    press(&mut app, MEDIUM, "<Esc>");
    assert_eq!(app.overlay, Overlay::None);
}

/// gRPC: the Status column shows the call's status name, the Overview its code and message, the
/// Response tab the trailers after the body, and `grpc:` filters by status.
#[test]
fn a_grpc_error_shows_its_status_and_trailers() {
    use traffic_police_tui::app::Tab;
    let mut app = app_at(52.0);
    let to = goto(&mut app, MEDIUM, |t| t.grpc.as_ref().is_some_and(|g| g.code == 5));
    let text = press(&mut app, MEDIUM, &format!("{to}<Enter>"));
    let txn = app.selected.expect("selected");
    assert_eq!(app.view_store().txn(txn).status_text(), "NOT_FOUND");
    assert!(text.contains("NOT_FOUND"), "{text}");
    assert!(text.contains("gRPC status") && text.contains("NOT_FOUND (5): sku sku_9999"), "{text}");

    press(&mut app, MEDIUM, "<Right>");
    assert_eq!(app.detail.tab, Tab::Response);
    let doc = traffic_police_tui::detail::build_doc(&mut app);
    let lines: Vec<String> =
        (0..doc.len()).filter_map(|i| traffic_police_tui::detail::row_text(&mut app, &doc, i, txn)).collect();
    let at = |s: &str| lines.iter().position(|l| l == s).unwrap_or_else(|| panic!("{s:?} in {lines:#?}"));
    assert!(at("Trailers (2)") < at("grpc-status: 5"), "{lines:#?}");
    assert!(lines.iter().any(|l| l == "grpc-message: sku sku_9999 is not in warehouse blr-1"), "{lines:#?}");

    // the request: one gRPC message, decoded as protobuf
    press(&mut app, MEDIUM, "<Right>");
    let doc = traffic_police_tui::detail::build_doc(&mut app);
    let all: String = (0..doc.len())
        .filter_map(|i| traffic_police_tui::detail::row_text(&mut app, &doc, i, txn))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(all.contains("sku_9999") && all.contains("blr-1"), "{all}");

    // the filter
    press(&mut app, MEDIUM, "<Esc>/grpc:not_found<Enter>");
    let store = app.view_store();
    let rows = app.view_rows().rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(store.txn(rows[0].txn()).grpc.as_ref().unwrap().name, "NOT_FOUND");
}

/// Neovim's quit commands after `:` quit too (`q` alone still does): the palette puts Quit first
/// for them, so Enter quits; another entry can still be chosen, and Esc goes back.
#[test]
fn colon_q_quits_like_neovim() {
    for keys in [":q<Enter>", ":q!<Enter>", ":qa<Enter>", ":wq<Enter>", ":x<Enter>", ":quit<Enter>"] {
        let mut app = app_at(5.0);
        press(&mut app, MEDIUM, keys);
        assert!(app.should_quit, "{keys} quits");
    }
    let mut app = app_at(5.0);
    let text = press(&mut app, MEDIUM, ":q");
    assert_eq!(app.overlay, Overlay::Palette);
    let first = text.lines().find(|l| l.contains("Quit")).expect("Quit is listed");
    assert!(first.contains(":q"), "{first}");
    press(&mut app, MEDIUM, "<Down><Enter>");
    assert!(!app.should_quit, "another entry was chosen");
    let mut app = app_at(5.0);
    press(&mut app, MEDIUM, ":q<Esc>");
    assert!(!app.should_quit);
    assert_eq!(app.overlay, Overlay::None);
    // the help says so
    let text = press(&mut app, MEDIUM, "?");
    assert!(text.contains(":q quit"), "{text}");
}

/// Logdawg (4): the app's lines by default, a filter typed (and one that does not parse), a line
/// opened and copied, following, the focus, and `x` clearing the log alone.
#[test]
fn logdawg_lists_the_apps_log_filters_opens_copies_and_clears() {
    use traffic_police_core::logdawg::Level;
    use traffic_police_tui::app::View;
    let mut app = app_at(40.0);
    // the lines alone (the requests among them have a test of their own)
    app.logdawg.set_requests(false);
    let text = press(&mut app, MEDIUM, "4");
    assert_eq!(app.view, View::Logdawg);
    assert!(text.contains("╭─ Log ") && text.contains("OkHttp"), "{text}");
    let logs = app.view_store().logs();
    let (all, mine) = (logs.len(), app.logdawg.len());
    assert!(mine > 0 && mine < all, "{mine} of {all}");
    let line = |app: &App, i: usize| app.view_store().logs().get(app.logdawg.id(i).unwrap()).unwrap().uid;
    assert!((0..mine).all(|i| line(&app, i) == Some(10_234)), "package:mine is the app's uid");
    assert!(app.logdawg.follow && app.logdawg.cursor == mine - 1, "following, on the newest line");
    // a filter: every process's warnings and up
    press(&mut app, MEDIUM, "/<C-u>level:w<Enter>");
    assert_eq!(app.overlay, Overlay::None);
    let logs = app.view_store().logs();
    assert!(!app.logdawg.is_empty());
    assert!((0..app.logdawg.len()).all(|i| logs.get(app.logdawg.id(i).unwrap()).unwrap().level >= Level::Warn));
    // one that does not parse is marked, and Esc puts back the one before
    press(&mut app, MEDIUM, "/<C-u>level:loud");
    assert!(app.log_filter_error.as_ref().is_some_and(|e| e.message.contains("not a level")));
    press(&mut app, MEDIUM, "<Esc>");
    assert_eq!((app.log_filter_input.value(), app.log_filter_error.is_none()), ("level:w", true));
    // up a line: no longer following; Enter opens it, y copies it as logcat prints it
    press(&mut app, MEDIUM, "k");
    assert!(!app.logdawg.follow);
    let id = app.logdawg.id(app.logdawg.cursor).unwrap();
    let (tag, message) = {
        let l = app.view_store().logs().get(id).unwrap();
        (l.tag.to_string(), l.message.to_string())
    };
    let text = press(&mut app, MEDIUM, "<Enter>");
    assert_eq!(app.overlay, Overlay::Decoded);
    assert!(text.contains(&tag), "{text}");
    press(&mut app, MEDIUM, "<Esc>y");
    let copied = app.copied.clone().unwrap();
    assert!(copied.contains(&format!(" {tag}: {}", message.lines().next().unwrap())), "{copied}");
    press(&mut app, MEDIUM, "G");
    assert!(app.logdawg.follow, "G follows again");
    // Tab: the graph and the log (the request's boxes wait)
    press(&mut app, MEDIUM, "<Tab>");
    assert_eq!(app.focus, Focus::Graph);
    press(&mut app, MEDIUM, "<Tab>");
    assert_eq!(app.focus, Focus::List);
    // x clears the log alone
    let requests = app.view_store().len();
    press(&mut app, MEDIUM, "xy");
    assert_eq!((app.view_store().logs().len(), app.logdawg.len()), (0, 0));
    assert_eq!(app.view_store().len(), requests, "the requests stay");
    let text = press(&mut app, MEDIUM, "1");
    assert!(text.contains("╭─ Requests "), "{text}");
}

/// New lines move the cursor along only while it is on the newest; a frozen view keeps them
/// waiting; a click puts the cursor on a line and the wheel scrolls.
#[test]
fn logdawg_follows_new_lines_freezes_and_takes_the_mouse() {
    use traffic_police_core::SessionEvent;
    use traffic_police_core::logdawg::{Level, LogLine};
    let mut app = app_at(12.0);
    press(&mut app, MEDIUM, "4");
    let line = |ts, msg: &str| LogLine {
        ts,
        wall_ms: 0,
        pid: 4312,
        tid: 4312,
        uid: Some(10_234),
        level: Level::Info,
        buffer: 0,
        tag: "Test".into(),
        message: msg.into(),
    };
    let message_at =
        |app: &App, i: usize| app.view_store().logs().get(app.logdawg.id(i).unwrap()).unwrap().message.to_string();
    let ts = app.now();
    app.ingest(vec![SessionEvent::Logs(vec![line(ts, "one")])]);
    press(&mut app, MEDIUM, "");
    assert_eq!(message_at(&app, app.logdawg.cursor), "one", "the cursor came along");
    // up a line: a new one does not move it
    press(&mut app, MEDIUM, "k");
    let at = app.logdawg.cursor;
    app.ingest(vec![SessionEvent::Logs(vec![line(ts + 1, "two")])]);
    press(&mut app, MEDIUM, "");
    assert_eq!(app.logdawg.cursor, at);
    // frozen: new lines wait until it thaws
    press(&mut app, MEDIUM, "F");
    let shown = app.logdawg.len();
    app.ingest(vec![SessionEvent::Logs(vec![line(ts + 2, "three")])]);
    press(&mut app, MEDIUM, "");
    assert_eq!(app.logdawg.len(), shown, "frozen");
    press(&mut app, MEDIUM, "F");
    assert_eq!(app.logdawg.len(), shown + 1, "thawed");
    // a click on a line, and the wheel
    press(&mut app, MEDIUM, "");
    let r = app.hits.rect_of(Target::LogLine(app.logdawg.len() - 3)).expect("a line on screen");
    click(&mut app, r.x + 3, r.y);
    assert_eq!((app.logdawg.cursor, app.logdawg.follow), (app.logdawg.len() - 3, false));
    let top = app.logdawg.top;
    app.handle_mouse(mouse(MouseEventKind::ScrollUp, r.x + 3, r.y));
    assert!(app.logdawg.top < top, "the wheel moved the view up");
}

/// `4` puts the focus on the log, also from a request's tabs, its body box or the graph, so the
/// keys move the log and not a box that is not shown.
#[test]
fn four_focuses_the_log_from_any_box() {
    use traffic_police_tui::app::View;
    for (keys, from) in [("<Enter>", Focus::Detail), ("<Enter><S-Tab>", Focus::Preview), ("<Enter><Tab>", Focus::Graph)]
    {
        let mut app = app_at(40.0);
        press(&mut app, MEDIUM, keys);
        assert_eq!(app.focus, from, "{keys}");
        let text = press(&mut app, MEDIUM, "4");
        assert_eq!((app.view, app.focus), (View::Logdawg, Focus::List), "{keys}");
        assert!(text.contains("/ filter   G follow"), "{keys}: the log's keys in the footer\n{text}");
        press(&mut app, MEDIUM, "k");
        assert!(!app.logdawg.follow, "{keys}: k moved the log's cursor");
    }
}

/// `Space` in view 4 pauses the log, not the network capture: the border says so, no new lines
/// are taken (the demo has no reader to stop), and `Space` goes on. With a reader, the reader is
/// told, and lines it read before the pause still count.
#[test]
fn space_pauses_the_log_and_goes_on() {
    use traffic_police_core::SessionEvent;
    use traffic_police_core::logdawg::{Level, LogLine};
    let mut app = app_at(12.0);
    press(&mut app, MEDIUM, "4");
    let ts = app.now();
    let line = |msg: &str| LogLine {
        ts,
        wall_ms: 0,
        pid: 4312,
        tid: 4312,
        uid: Some(10_234),
        level: Level::Info,
        buffer: 0,
        tag: "Test".into(),
        message: msg.into(),
    };
    let text = press(&mut app, MEDIUM, " ");
    assert!(app.log_paused && app.recording, "the log paused, the network capture not");
    assert!(text.contains("⏸ paused") && text.contains("go on"), "{text}");
    let before = app.view_store().logs().len();
    app.ingest(vec![SessionEvent::Logs(vec![line("while paused")])]);
    assert_eq!(app.view_store().logs().len(), before, "not taken while paused");
    let text = press(&mut app, MEDIUM, " ");
    assert!(!app.log_paused && !text.contains("⏸ paused"), "{text}");
    app.ingest(vec![SessionEvent::Logs(vec![line("after")])]);
    assert_eq!(app.view_store().logs().len(), before + 1);
    // a reader is told, and what it read before the pause still comes in
    let (pause, paused) = tokio::sync::watch::channel(false);
    app.log_pause = Some(pause);
    press(&mut app, MEDIUM, " ");
    assert!(*paused.borrow());
    app.ingest(vec![SessionEvent::Logs(vec![line("read before the pause")])]);
    assert_eq!(app.view_store().logs().len(), before + 2);
    press(&mut app, MEDIUM, " ");
    assert!(!*paused.borrow());
    // in the requests' view Space still pauses the network capture
    press(&mut app, MEDIUM, "1 ");
    assert!(!app.recording && !app.log_paused);
}

/// `A`: another app, attached beside this one. The demo says why not; a session on a device asks
/// for the picker, which the event loop runs.
#[test]
fn another_app_is_asked_for() {
    let mut app = app_at(12.0);
    let text = press(&mut app, MEDIUM, "A");
    assert!(app.ask.is_none() && text.contains("not in the demo"), "{text}");
    app.others = Some(Attach::Agent);
    press(&mut app, MEDIUM, "A");
    assert_eq!(app.ask, Some(Ask::Pick));
}

/// Two keys, one after the other: the footer says how they go on; a key that does nothing after
/// the first one says so and does nothing else; Esc and the mouse take the first one back.
#[test]
fn the_first_of_two_keys_waits_for_the_second() {
    let mut app = app_at(12.0);
    app.prefs.hints = false;
    let footer = |text: &str| text.lines().last().unwrap().to_string();
    let text = press(&mut app, LARGE, "<C-t>");
    assert_eq!(app.begun.map(|k| k.to_string()), Some("Ctrl+t".into()));
    let line = footer(&text);
    assert!(line.contains("Ctrl+t then") && line.contains("l attached apps") && line.contains("Esc cancel"), "{line}");
    assert_eq!(app.overlay, Overlay::None);
    // x alone clears the session (it asks first)
    let text = press(&mut app, LARGE, "x");
    assert_eq!((app.overlay, app.begun), (Overlay::None, None));
    assert!(text.contains("Ctrl+t x does nothing"), "{text}");
    app.message = None;
    let text = press(&mut app, LARGE, "<C-t><Esc>");
    assert!(app.begun.is_none() && !text.contains("does nothing"), "{text}");
    // held a little too long it comes twice, and the mouse may move meanwhile
    press(&mut app, LARGE, "<C-t><C-t>");
    app.handle_mouse(mouse(MouseEventKind::Moved, 40, 20));
    assert!(app.begun.is_some());
    wheel(&mut app, 40, 20, true);
    assert_eq!(app.begun, None);
    // l goes on, also with Ctrl still held; the same keys close the list
    for keys in ["<C-t>l", "<C-t><C-l>"] {
        press(&mut app, LARGE, keys);
        assert_eq!(app.overlay, Overlay::Apps, "{keys}");
        press(&mut app, LARGE, keys);
        assert_eq!(app.overlay, Overlay::None, "{keys}");
    }
    // where a text is typed, the keys are the text's
    press(&mut app, LARGE, "/<C-t>");
    assert_eq!((app.overlay, app.begun), (Overlay::Filter, None));
}

/// An app attached beside the demo's.
fn beside(id: u64, process: &str, state: State, requests: usize, new: usize) -> Attached {
    Attached {
        id,
        serial: Some("emulator-5554".into()),
        device: "Pixel 8 [emulator-5554]".into(),
        process: process.into(),
        pid: (state == State::Live).then_some(5100),
        state,
        requests,
        new,
        writes: false,
        kept: false,
    }
}

/// An app that can be attached: it runs capture, or it does not yet.
fn offered(process: &str, pid: u32, capturing: bool) -> Offered {
    let package = process.split(':').next().unwrap().to_string();
    let app = Picked { serial: "emulator-5554".into(), package, process: process.into(), pid, capturing };
    Offered { app, device: "Pixel 8 [emulator-5554]".into(), frozen: false }
}

/// The demo's app as one of three that are attached, with the list open.
fn with_apps() -> App {
    let mut app = app_at(12.0);
    app.others = Some(Attach::Agent);
    app.session = 1;
    app.attached = vec![
        beside(0, "com.example.maps", State::Live, 128, 3),
        app_line(&app),
        beside(4, "com.example.pay", State::Waiting, 0, 0),
    ];
    press(&mut app, LARGE, "<C-t>l");
    app.apps_offered(Ok(vec![
        offered("com.example.maps", 5100, true),
        offered("com.example.chat", 6200, true),
        offered("com.example.news", 6300, false),
    ]));
    app
}

fn app_line(app: &App) -> Attached {
    let source = app.store.current_source().unwrap();
    Attached { serial: source.serial.clone(), ..beside(1, &source.process, State::Live, app.store.len(), 0) }
}

/// The list of the attached apps: the cursor starts on the one on the screen, and Enter, a number
/// or a click goes to another; one that is not attached is, whether it runs capture or not.
#[test]
fn the_list_goes_to_an_attached_app() {
    let mut app = with_apps();
    let text = press(&mut app, LARGE, "");
    assert!(text.contains("com.example.maps") && text.contains("128 requests · 3 new"), "{text}");
    let line = |name: &str| text.lines().find(|l| l.contains(name)).unwrap_or_default();
    assert!(text.contains("Ready to attach"), "{text}");
    assert!(line("com.example.chat").contains("● capture running"), "{text}");
    assert!(line("com.example.news").contains("○ no capture yet"), "{text}");
    assert_eq!(text.matches("com.example.maps").count(), 1, "an attached app is not offered again: {text}");
    assert_eq!(app.apps.as_ref().unwrap().cursor, 1, "on the app on the screen");
    // Enter on it closes the list
    press(&mut app, LARGE, "<CR>");
    assert_eq!((app.overlay, app.ask.take()), (Overlay::None, None));
    let to = |keys: &str| {
        let mut app = with_apps();
        press(&mut app, LARGE, keys);
        assert_eq!(app.overlay, Overlay::None, "{keys}");
        app.ask.take()
    };
    assert_eq!(to("k<CR>"), Some(Ask::Show(0)));
    assert_eq!(to("j<CR>"), Some(Ask::Show(4)));
    assert_eq!(to("3"), Some(Ask::Show(4)));
    assert_eq!(to("jj<CR>"), Some(Ask::Attach(offered("com.example.chat", 6200, true).app)));
    assert_eq!(to("5"), Some(Ask::Attach(offered("com.example.news", 6300, false).app)));
    assert_eq!(to("jjjj<CR>"), Some(Ask::Show(0)), "round to the first");
    assert_eq!(to("A"), Some(Ask::Pick));
    assert_eq!(to("<Esc>"), None);
    // a click on its line
    let mut app = with_apps();
    let text = press(&mut app, LARGE, "");
    let y = text.lines().position(|l| l.contains("com.example.pay")).unwrap();
    let x = text.lines().nth(y).unwrap().find("com.example.pay").unwrap();
    let x = text.lines().nth(y).unwrap()[..x].chars().count();
    click(&mut app, x as u16, y as u16);
    assert_eq!(app.ask.take(), Some(Ask::Show(4)));
}

/// The devices are looked at again and again while the list is open: the cursor stays on its app
/// as others come and go, and when that app starts again in another process. The footer says what
/// Enter does with it, and the box why there is nothing to attach.
#[test]
fn the_list_follows_what_can_be_attached() {
    let footer = |text: &str| text.lines().last().unwrap().to_string();
    let mut app = with_apps();
    let text = press(&mut app, LARGE, "");
    assert!(footer(&text).contains("Enter go to it") && footer(&text).contains("Del detach"), "{text}");
    let text = press(&mut app, LARGE, "jj");
    assert!(footer(&text).contains("Enter attach it") && !footer(&text).contains("detach"), "{text}");
    app.apps_offered(Ok(vec![offered("com.example.bank", 7000, true), offered("com.example.chat", 6200, true)]));
    app.apps_offered(Ok(vec![offered("com.example.bank", 7000, true), offered("com.example.chat", 8100, false)]));
    press(&mut app, LARGE, "<CR>");
    assert_eq!(app.ask.take(), Some(Ask::Attach(offered("com.example.chat", 8100, false).app)));
    // it is attached now, and no longer offered
    app.attached.push(beside(9, "com.example.chat", State::Waiting, 0, 0));
    press(&mut app, LARGE, "<C-t>l");
    app.apps_offered(Ok(vec![offered("com.example.chat", 8100, false)]));
    let text = press(&mut app, LARGE, "G");
    assert_eq!(text.matches("com.example.chat").count(), 1, "{text}");
    assert_eq!(app.apps.as_ref().unwrap().cursor, 3, "on the last app: {text}");
    assert!(text.contains("No other debuggable app is running: open one to attach it"), "{text}");
    // what else there is to say
    app.apps_offered(Err("No device is online".into()));
    let text = press(&mut app, LARGE, "");
    assert!(text.contains("No device is online") && !text.contains("No other"), "{text}");
    for (attach, says) in [
        (Attach::Flutter, "No other Flutter app is running: open one to attach it"),
        (Attach::Not("no agent".into()), "No other app runs capture now"),
    ] {
        app.others = Some(attach);
        app.apps_offered(Ok(Vec::new()));
        let text = press(&mut app, LARGE, "");
        assert!(text.contains(says), "{text}");
    }
}

/// Detaching: asked first when requests go with it; not the only app, nor one that a file is
/// being written from.
#[test]
fn an_app_is_detached_from_the_list() {
    let mut app = with_apps();
    let text = press(&mut app, LARGE, "k<Del>");
    assert_eq!(app.overlay, Overlay::ConfirmDetach);
    assert!(text.contains("Detach com.example.maps") && text.contains("Discard its 128 requests?"), "{text}");
    press(&mut app, LARGE, "n");
    assert_eq!((app.overlay, app.ask.take()), (Overlay::Apps, None), "the list stays");
    press(&mut app, LARGE, "<Del>y");
    assert_eq!((app.overlay, app.ask.take()), (Overlay::Apps, Some(Ask::Detach(0))));
    // nothing would be lost: not asked
    press(&mut app, LARGE, "jj<Del>");
    assert_eq!((app.overlay, app.ask.take()), (Overlay::Apps, Some(Ask::Detach(4))));
    // one that is not attached
    let text = press(&mut app, LARGE, "j<Del>");
    assert!(app.ask.is_none() && text.contains("this app is not attached"), "{text}");
    app.attached[0].writes = true;
    let text = press(&mut app, LARGE, "gg<Del>");
    assert!(app.ask.is_none() && text.contains("a file is being written"), "{text}");
    let mut app = app_at(12.0);
    app.others = Some(Attach::Agent);
    let text = press(&mut app, LARGE, "<C-t>l<Del>");
    assert!(app.ask.is_none() && text.contains("the only attached app stays"), "{text}");
}

/// In the rule form the two keys open the list too, unless a value is being typed; the form is
/// there when the app comes back.
#[test]
fn the_list_opens_over_the_rule_form() {
    let mut app = app_at(12.0);
    let (dir, _) = with_rules(&mut app, "form-apps", ONE_RULE);
    press(&mut app, LARGE, "3<Enter><Enter>");
    assert!(app.form.as_ref().is_some_and(|f| f.editing.is_some()), "a value is typed");
    press(&mut app, LARGE, "<C-t>");
    assert_eq!(app.begun, None, "the value takes the key");
    press(&mut app, LARGE, "<Esc><C-t>l");
    assert_eq!(app.overlay, Overlay::Apps);
    press(&mut app, LARGE, "<Esc>");
    assert!(app.overlay == Overlay::None && app.form.is_some());
    let _ = std::fs::remove_dir_all(dir);
}

/// The log of an app that is installed once more: `package:mine` is its new uid's lines.
#[test]
fn the_logs_lines_are_the_apps_uid() {
    use traffic_police_core::SessionEvent;
    use traffic_police_core::logdawg::{Level, LogInfo, LogLine};
    let mut app = app_at(12.0);
    press(&mut app, MEDIUM, "4");
    assert!(app.logdawg.lines() > 0, "the shop's lines");
    let info = LogInfo { package: Some("com.example.other".into()), uid: Some(10_301), ..LogInfo::default() };
    app.ingest(vec![SessionEvent::LogInfo(Box::new(info))]);
    press(&mut app, MEDIUM, "");
    assert_eq!(app.logdawg.lines(), 0, "the shop's lines are not the app's any more");
    let ts = app.now();
    let line = LogLine {
        ts,
        wall_ms: 0,
        pid: 5100,
        tid: 5100,
        uid: Some(10_301),
        level: Level::Info,
        buffer: 0,
        tag: "Other".into(),
        message: "hello from the other app".into(),
    };
    app.ingest(vec![SessionEvent::Logs(vec![line])]);
    let text = press(&mut app, MEDIUM, "");
    assert_eq!(app.logdawg.lines(), 1);
    assert!(text.contains("hello from the other app"), "{text}");
}

/// The Logs tab: the app's log lines while the request ran, the ones of its thread (the kernel
/// id the capture sent, as a device's runtime does) marked; a request still running counts up
/// to now; a session without a log says so.
#[test]
fn the_logs_tab_lists_the_apps_lines_while_the_request_ran() {
    use traffic_police_tui::app::Tab;
    let mut app = app_at(12.0);
    let to = goto(&mut app, LARGE, |t| t.url.path == "/api/v1/sessions");
    let text = press(&mut app, LARGE, &format!("{to}<Enter>llll"));
    assert_eq!(app.detail.tab, Tab::Logs);
    assert!(text.contains("of com.example.shop's log while the request ran"), "{text}");
    let t = app.view_store().txns().iter().find(|t| t.url.path == "/api/v1/sessions").unwrap();
    let tid = t.thread.as_ref().and_then(|th| th.tid).expect("the thread's kernel id");
    assert!(text.contains(&format!("(tid {tid}): 1 of them")), "{text}");
    let own = text.lines().find(|l| l.contains("--> POST")).expect("its own line");
    assert!(own.contains("▶ ") && own.contains(&tid.to_string()), "{own}");
    let reply = text.lines().find(|l| l.contains("<-- 200")).expect("the response's line, on OkHttp's thread");
    assert!(!reply.contains("▶ "), "{reply}");
    // h goes back through the tabs, from the first to the last
    press(&mut app, LARGE, "hhhhh");
    assert_eq!(app.detail.tab, Tab::Logs, "five tabs around");
    // a session without a log
    let mut app = app_at(12.0);
    app.store.set_logs(traffic_police_core::logdawg::LogStore::new());
    let to = goto(&mut app, LARGE, |t| t.url.path == "/api/v1/sessions");
    let text = press(&mut app, LARGE, &format!("{to}<Enter>llll"));
    assert!(text.contains("No log: Logdawg reads the device's log"), "{text}");
}

/// Requests among the lines (view 4): a row at each request's start, in time order with the
/// lines; `y` copies one as cURL, Enter opens it in the Connection View, `R` hides them.
#[test]
fn requests_show_among_the_lines_and_open_in_the_connection_view() {
    use traffic_police_tui::app::View;
    use traffic_police_tui::logdawg::Row;
    let mut app = app_at(12.0);
    let text = press(&mut app, LARGE, "4");
    assert!(text.contains("⇄ request"), "{text}");
    let rows: Vec<Row> = (0..app.logdawg.len()).filter_map(|i| app.logdawg.row(i)).collect();
    let store = app.view_store();
    let requests = rows.iter().filter(|r| matches!(r, Row::Request(_))).count();
    assert_eq!(requests, store.len(), "every request");
    assert_eq!(rows.len() - requests, app.logdawg.lines());
    let time = |r: &Row| match r {
        Row::Line(id) => store.logs().get(*id).unwrap().ts,
        Row::Request(i) => store.txn(*i).start,
    };
    assert!(rows.windows(2).all(|w| time(&w[0]) <= time(&w[1])), "in time order");
    let at = rows
        .iter()
        .position(|r| matches!(r, Row::Request(i) if store.txn(*i).url.path == "/api/v1/sessions"))
        .expect("the sessions request");
    press(&mut app, LARGE, &format!("g{}y", "j".repeat(at)));
    let copied = app.copied.clone().unwrap_or_default();
    assert!(copied.starts_with("curl") && copied.contains("/api/v1/sessions"), "{copied}");
    press(&mut app, LARGE, "<Enter>");
    assert_eq!(app.view, View::Connections);
    let open = app.selected.map(|i| app.view_store().txn(i).url.path.clone());
    assert_eq!((app.detail_open, open.as_deref()), (true, Some("/api/v1/sessions")));
    // R: the lines alone
    press(&mut app, LARGE, "4R");
    assert!(!app.logdawg.requests && app.logdawg.len() == app.logdawg.lines());
    press(&mut app, LARGE, "R");
    assert_eq!(app.logdawg.len(), app.logdawg.lines() + app.view_store().len());
}

/// The graph's range (`v`) holds in view 4 too: the lines in it and the requests overlapping it;
/// Esc clears it and everything comes back.
#[test]
fn the_graphs_range_filters_the_log() {
    use traffic_police_tui::logdawg::Row;
    let mut app = app_at(30.0);
    press(&mut app, LARGE, "4");
    let (lines, rows) = (app.logdawg.lines(), app.logdawg.len());
    // a range of a few seconds back from the live edge, as the keys select it
    let text = press(&mut app, LARGE, "v<Left><Left><Left><Left><Left><Left><Left><Left>v");
    let (a, b) = app.graph.selection.expect("a range");
    assert!(text.contains("in the range"), "{text}");
    assert!(app.logdawg.lines() > 0 && app.logdawg.lines() < lines, "{} of {lines}", app.logdawg.lines());
    let store = app.view_store();
    for i in 0..app.logdawg.len() {
        match app.logdawg.row(i).unwrap() {
            Row::Line(id) => {
                let ts = store.logs().get(id).unwrap().ts;
                assert!(ts >= a && ts <= b, "a line at {ts} outside {a}..{b}");
            }
            Row::Request(t) => {
                let t = store.txn(t);
                assert!(t.start <= b && t.end.unwrap_or(t.start) >= a, "a request outside the range");
            }
        }
    }
    press(&mut app, LARGE, "<Esc><Esc>");
    assert!(app.graph.selection.is_none());
    assert!(app.logdawg.lines() >= lines && app.logdawg.len() >= rows, "everything back");
}

/// A process's name comes a moment after its first line (the reader asks the device for it).
/// Until 0.5.2 the lines from before it stayed out of a list filtered by it, and in one that
/// leaves it out.
#[test]
fn lines_from_before_their_process_had_a_name_are_listed_too() {
    use std::collections::HashSet;
    use traffic_police_core::SessionEvent;
    use traffic_police_core::logdawg::filter::LogFilter;
    use traffic_police_core::logdawg::{Level, LogInfo, LogLine, LogStore};
    use traffic_police_tui::logdawg::{LogdawgView, Row};
    const PIDS: [u32; 4] = [5100, 5101, 5102, 5103];
    let rows = |v: &LogdawgView| -> Vec<Row> { (0..v.len()).filter_map(|i| v.row(i)).collect() };
    for (filter, requests) in [("process:sync", true), ("-process:sync", true), ("sync", false)] {
        // a log of its own among the demo's requests
        let mut app = app_at(12.0);
        app.store.set_logs(LogStore::new());
        app.logdawg.set_requests(requests);
        app.apply_log_filter(filter);
        press(&mut app, LARGE, "4");
        let (start, now) = (app.store.txn(0).start, app.now());
        let step = (now - start) / 400;
        let mut lines = (0..400u64).map(|i| {
            let pid = PIDS[(i * 7 % 11 % 4) as usize];
            LogLine {
                ts: start + i * step + 1,
                wall_ms: 0,
                pid,
                tid: pid,
                uid: None,
                level: Level::Info,
                buffer: 0,
                tag: "Test".into(),
                message: format!("line {i}"),
            }
        });
        // the processes get their names one after another, the last two at once
        let names: [&[(u32, &str)]; 4] = [
            &[],
            &[(PIDS[1], "com.example.shop:sync")],
            &[(PIDS[0], "com.example.shop")],
            &[(PIDS[3], "com.example.other:sync"), (PIDS[2], "system_server")],
        ];
        for (round, names) in names.iter().enumerate() {
            app.ingest(vec![SessionEvent::Logs(lines.by_ref().take(90).collect())]);
            press(&mut app, LARGE, "");
            // up from the newest row, once there are some
            let up = round > 0 && !app.logdawg.is_empty();
            let keys = if up && app.logdawg.follow { "<PgUp>kkk" } else { "" };
            press(&mut app, LARGE, keys);
            assert_eq!(app.logdawg.follow, !up, "{filter}, round {round}");
            let (cursor, before) = (app.logdawg.row(app.logdawg.cursor), rows(&app.logdawg));
            let processes: Vec<(u32, String)> = names.iter().map(|(p, n)| (*p, n.to_string())).collect();
            app.ingest(vec![SessionEvent::LogInfo(Box::new(LogInfo { processes, ..LogInfo::default() }))]);
            press(&mut app, LARGE, "");
            let mut fresh = LogdawgView::default();
            fresh.set_filter(LogFilter::parse(filter).unwrap());
            fresh.set_requests(requests);
            fresh.sync(app.view_store(), &HashSet::new(), app.now(), None);
            assert_eq!(rows(&app.logdawg), rows(&fresh), "{filter}: as a list made now, round {round}");
            assert_eq!(app.logdawg.lines(), fresh.lines());
            if round == 0 {
                continue;
            }
            let changed = before != rows(&app.logdawg);
            assert_eq!(changed, !(filter.ends_with("sync") && round == 2), "{filter}, round {round}");
            let after = app.logdawg.row(app.logdawg.cursor);
            match cursor {
                None => assert_eq!(app.logdawg.cursor, app.logdawg.len() - 1, "{filter}: it follows"),
                Some(row) if rows(&app.logdawg).contains(&row) => assert_eq!(after, cursor, "the cursor's row stays"),
                _ => assert!(filter.starts_with('-'), "{filter}: only a list without the process loses rows"),
            }
        }
    }
}

// --- found in the review of 2026-12 (0.5.2) --------------------------------------------------

fn paste(app: &mut App, text: &str) {
    app.handle_event(crossterm::event::Event::Paste(text.into()));
}

/// A finished GET answered with `headers` and `body`.
fn add_response(app: &mut App, txn: u64, headers: &[(&str, &str)], body: &[u8]) -> traffic_police_core::model::TxnIdx {
    use traffic_police_core::SessionEvent as E;
    use traffic_police_core::event::{RequestStarted, ResponseStarted};
    use traffic_police_core::model::{BodyDir, TxnKey};
    let key = TxnKey { source: app.store.current_source().expect("demo source").id, txn };
    let at = app.store.latest() + NS_PER_MS;
    let len = body.len() as u64;
    app.ingest(vec![
        E::Request(Box::new(RequestStarted {
            key,
            at,
            call: None,
            hop: 0,
            method: "GET".into(),
            url: format!("https://api.example.com/added/{txn}"),
            headers: Vec::new(),
            client: None,
            thread: None,
            stack: Vec::new(),
            stack_truncated: false,
            body: None,
            marks: Vec::new(),
            conn: None,
        })),
        E::Response(Box::new(ResponseStarted {
            key,
            at: at + NS_PER_MS,
            status: 200,
            message: "OK".into(),
            protocol: None,
            headers: headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            conn: None,
        })),
        E::Body { key, dir: BodyDir::Response, at: at + 2 * NS_PER_MS, offset: 0, bytes: body.to_vec().into() },
        E::BodyEnd {
            key,
            dir: BodyDir::Response,
            at: at + 3 * NS_PER_MS,
            total: len,
            captured: len,
            state: "complete".into(),
            decoded: false,
        },
        E::Completed { key, at: at + 3 * NS_PER_MS },
    ]);
    app.now_override = Some(app.store.latest());
    app.store.find(key).expect("added")
}

/// The frame as cells.
fn cells(app: &mut App, size: (u16, u16)) -> ratatui::buffer::Buffer {
    let mut term = Terminal::new(TestBackend::new(size.0, size.1)).unwrap();
    term.draw(|f| ui::draw(f, app)).unwrap();
    app.run_jobs_inline();
    term.draw(|f| ui::draw(f, app)).unwrap();
    term.backend().buffer().clone()
}

/// What an app downloads never reaches the terminal as it is: an escape sequence in a body or a
/// header would act there (OSC 52 sets the clipboard), and a tab moves the cursor past the
/// cells the frame thinks it is on, so everything after it lands in the wrong place.
#[test]
fn control_characters_from_the_network_never_reach_a_cell() {
    let mut app = app_at(12.0);
    let body = "a\tb\u{1b}]52;c;ZXZpbA==\u{7}c\u{9b}2Jd\u{7f}e\r\n\tindented\n";
    let txn = add_response(
        &mut app,
        900_001,
        &[("content-type", "text/plain"), ("x-evil", "v\u{1b}[31mred\tx")],
        body.as_bytes(),
    );
    app.select_txn(txn);
    for keys in ["<Enter>l", "p", "h", "ll", "l"] {
        press(&mut app, MEDIUM, keys);
        let buf = cells(&mut app, MEDIUM);
        for c in &buf.content {
            assert!(!c.symbol().chars().any(char::is_control), "{keys}: {:?} in a cell", c.symbol());
        }
    }
    let text = press(&mut app, MEDIUM, "hhhl");
    assert!(text.contains("a    b\u{fffd}]52;c;ZXZpbA==\u{fffd}c\u{fffd}2Jd\u{fffd}e"), "{text}");
    assert!(text.lines().any(|l| l.contains("    indented")), "{text}");
}

/// Marks that take no column of their own (accents, vowel signs, joiners) are drawn with the
/// character they belong to, so the text after them stays where the layout has it.
#[test]
fn combining_marks_share_a_cell_with_their_character() {
    let mut app = app_at(12.0);
    let txn =
        add_response(&mut app, 900_002, &[("content-type", "text/plain")], "e\u{301}tude|\nनमस्ते|\nplain|".as_bytes());
    app.select_txn(txn);
    press(&mut app, MEDIUM, "<Enter>");
    let buf = cells(&mut app, MEDIUM);
    let row = |start: &str| {
        (0..MEDIUM.1)
            .find_map(|y| {
                let line: Vec<&str> = (0..MEDIUM.0).map(|x| buf[(x, y)].symbol()).collect();
                line.iter()
                    .position(|s| *s == start)
                    .map(|x| line[x..].iter().map(|s| s.to_string()).collect::<Vec<_>>())
            })
            .unwrap_or_else(|| panic!("no cell {start:?}"))
    };
    let accent = row("e\u{301}");
    assert_eq!(accent[..6], ["e\u{301}", "t", "u", "d", "e", "|"].map(String::from));
}

#[test]
fn a_paste_goes_into_the_field_being_typed_in() {
    use traffic_police_tui::ruleform::Row;
    let mut app = app_at(40.0);
    press(&mut app, MEDIUM, "4/<C-u>");
    paste(&mut app, "tag:OkHttp\n");
    assert_eq!(app.log_filter_input.value(), "tag:OkHttp");
    let shown = app.logdawg.len();
    render_text(&mut app, MEDIUM.0, MEDIUM.1);
    assert_ne!(app.logdawg.len(), shown, "it filters at once, as typed text does");

    let mut app = app_at(40.0);
    let (dir, _) = with_rules(&mut app, "form-paste", ONE_RULE);
    press(&mut app, MEDIUM, "3<Enter>");
    form_at(&mut app, Row::Host);
    press(&mut app, MEDIUM, "<Enter>");
    paste(&mut app, "api.example.com\n");
    assert_eq!(app.form.as_ref().unwrap().draft.host.text, "api.example.com");
    // not typing: nothing is written
    press(&mut app, MEDIUM, "<Enter>");
    paste(&mut app, "x");
    assert_eq!(app.form.as_ref().unwrap().draft.host.text, "api.example.com");
    std::fs::remove_dir_all(dir).unwrap();
}

/// A click on another line of the form ends the typing: the next key must not write the first
/// field's text into the clicked one.
#[test]
fn clicking_another_field_of_the_form_ends_the_typing() {
    use traffic_police_tui::ruleform::Row;
    let mut app = app_at(40.0);
    let (dir, _) = with_rules(&mut app, "form-click", ONE_RULE);
    press(&mut app, MEDIUM, "3<Enter>");
    form_at(&mut app, Row::Name);
    press(&mut app, MEDIUM, "<Enter>Slow poll");
    let id = app.form.as_ref().unwrap().rows().iter().position(|r| *r == Row::Id).unwrap();
    let r = app.hits.rect_of(Target::FormRow(id)).expect("the id's line");
    click(&mut app, r.x + 3, r.y);
    press(&mut app, MEDIUM, "x");
    let draft = &app.form.as_ref().unwrap().draft;
    assert_eq!((draft.id.as_str(), draft.name.as_str()), ("slow", "Slow poll"));
    std::fs::remove_dir_all(dir).unwrap();
}

/// The typing cursor sits after the text typed, also on the lines that start with how they match.
#[test]
fn the_forms_cursor_is_where_the_text_ends() {
    use traffic_police_tui::ruleform::Row;
    let mut app = app_at(40.0);
    let (dir, _) = with_rules(&mut app, "form-cursor", ONE_RULE);
    press(&mut app, MEDIUM, "3<Enter>");
    for row in [Row::Id, Row::Host, Row::Path] {
        form_at(&mut app, row);
        press(&mut app, MEDIUM, "<Enter><C-u>abcZ");
        let mut term = Terminal::new(TestBackend::new(MEDIUM.0, MEDIUM.1)).unwrap();
        term.draw(|f| ui::draw(f, &mut app)).unwrap();
        let at = term.get_cursor_position().unwrap();
        assert_eq!(term.backend().buffer()[(at.x - 1, at.y)].symbol(), "Z", "{row:?}");
        press(&mut app, MEDIUM, "<Esc>");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// Removing a form line leaves the cursor on a line that can be chosen.
#[test]
fn removing_a_form_line_leaves_the_cursor_on_one() {
    use traffic_police_tui::ruleform::{Key as K, Row};
    let mut app = app_at(40.0);
    let (dir, _) = with_rules(&mut app, "form-remove", ONE_RULE);
    press(&mut app, MEDIUM, "3<Enter>");
    form_at(&mut app, Row::ActionField(0, K::Ms));
    press(&mut app, MEDIUM, "<BS>");
    let f = app.form.as_ref().unwrap();
    let row = f.rows()[f.cursor];
    assert!(!matches!(row, Row::Blank | Row::Section(_)), "{row:?}");
    form_at(&mut app, Row::AddQuery);
    press(&mut app, MEDIUM, "<Enter>id<Enter>j<BS>");
    let f = app.form.as_ref().unwrap();
    let row = f.rows()[f.cursor];
    assert!(!matches!(row, Row::Blank | Row::Section(_)), "{row:?}");
    std::fs::remove_dir_all(dir).unwrap();
}

/// Every view's key works with the form open, as 1 and 2 do (4 did nothing).
#[test]
fn four_shows_the_log_from_the_rule_form() {
    let mut app = app_at(40.0);
    let (dir, _) = with_rules(&mut app, "form-four", ONE_RULE);
    press(&mut app, MEDIUM, "3<Enter>4");
    assert_eq!(app.view, traffic_police_tui::app::View::Logdawg);
    press(&mut app, MEDIUM, "3");
    assert!(app.form.is_some(), "the form is as it was");
    std::fs::remove_dir_all(dir).unwrap();
}

/// Groups open and close in a frozen view too, with every key and the mouse.
#[test]
fn groups_open_and_close_while_frozen() {
    let mut app = app_at(40.0);
    press(&mut app, MEDIUM, "cF");
    let open = |app: &App| {
        app.view_rows()
            .rows()
            .iter()
            .filter(|r| matches!(r, traffic_police_core::rows::Row::Group { expanded: true, .. }))
            .count()
    };
    let at = app
        .view_rows()
        .rows()
        .iter()
        .position(|r| matches!(r, traffic_police_core::rows::Row::Group { .. }))
        .expect("a group of repeated calls");
    press(&mut app, MEDIUM, &format!("g{}l", "j".repeat(at)));
    assert_eq!((open(&app), app.list_cursor), (1, at), "it opens under the cursor");
    press(&mut app, MEDIUM, "h");
    assert_eq!((open(&app), app.list_cursor), (0, at), "← closes it");
    // also from one of its requests
    press(&mut app, MEDIUM, "ljj");
    assert_eq!((open(&app), app.list_cursor), (1, at + 2));
    press(&mut app, MEDIUM, "h");
    assert_eq!((open(&app), app.list_cursor), (0, at));
    let r = app.hits.rect_of(Target::ListRow(at)).expect("the group's row");
    click(&mut app, r.x + 3, r.y);
    click(&mut app, r.x + 3, r.y);
    render_text(&mut app, MEDIUM.0, MEDIUM.1);
    assert_eq!(open(&app), 1, "a double click opens it");
}

/// The wheel moves the list, and it stays there: the cursor's row comes along at the edge, as in
/// the detail pane and the log. (The next frame moved the view back to the cursor.)
#[test]
fn the_wheel_keeps_the_list_where_it_put_it() {
    let mut app = app_at(40.0);
    render_text(&mut app, MEDIUM.0, MEDIUM.1);
    let (before, r) = (app.list.top, app.hits.rect_of(Target::ListRow(app.list.top)).expect("row"));
    for k in 1..=4 {
        app.handle_mouse(mouse(MouseEventKind::ScrollUp, r.x + 2, r.y));
        render_text(&mut app, MEDIUM.0, MEDIUM.1);
        assert_eq!(app.list.top, before - 3 * k, "after {k} turns of the wheel");
    }
    let seen = app.list.top..app.list.top + app.list.view;
    assert!(seen.contains(&app.list_cursor), "the cursor stays on the box: {} in {seen:?}", app.list_cursor);
    // with a request open, scrolling the list does not change which one is
    let mut app = app_at(40.0);
    press(&mut app, MEDIUM, "<Enter>");
    let (open, r) = (app.selected, app.hits.rect_of(Target::ListRow(app.list.top)).expect("row"));
    let before = app.list.top;
    for _ in 0..10 {
        app.handle_mouse(mouse(MouseEventKind::ScrollUp, r.x + 2, r.y));
        render_text(&mut app, MEDIUM.0, MEDIUM.1);
    }
    assert_eq!(app.selected, open, "the open request stays open");
    assert!(app.list.top < before.saturating_sub(20), "{} from {before}", app.list.top);
}

/// The wheel over the other views does not move the request list behind them.
#[test]
fn the_wheel_over_other_views_leaves_the_list_alone() {
    let mut app = app_at(40.0);
    render_text(&mut app, MEDIUM.0, MEDIUM.1);
    let before = app.list.top;
    for view in ["2", "3"] {
        press(&mut app, MEDIUM, view);
        let r = app.hits.rect_of(Target::Pane(Focus::List)).expect("the box");
        app.handle_mouse(mouse(MouseEventKind::ScrollUp, r.x + 5, r.y + 5));
        assert_eq!(app.list.top, before, "view {view}");
    }
    press(&mut app, MEDIUM, "1");
    assert_eq!(app.list_cursor, app.view_rows().len() - 1, "the list still follows");
}

/// A question over the form takes the mouse, as the other dialogs do.
#[test]
fn the_question_before_leaving_the_form_takes_the_mouse() {
    use traffic_police_tui::app::View;
    let mut app = app_at(40.0);
    let (dir, _) = with_rules(&mut app, "form-question", ONE_RULE);
    press(&mut app, MEDIUM, "3<Enter>j<Enter>x<Enter>");
    let tab = app.hits.rect_of(Target::ViewTab(View::Connections)).expect("the view's tab");
    press(&mut app, MEDIUM, "<Esc>");
    assert_eq!(app.overlay, Overlay::ConfirmDiscard);
    click(&mut app, tab.x + 1, tab.y);
    assert_eq!(app.view, View::Rules, "the click did not go through the question");
    assert!(app.overlay == Overlay::None && app.form.is_some(), "a click outside the question is a no");
    std::fs::remove_dir_all(dir).unwrap();
}

/// More rules than rows: the list scrolls with its cursor.
#[test]
fn a_long_list_of_rules_scrolls_to_its_cursor() {
    let mut app = app_at(12.0);
    let mut text = String::from("version = 1\n");
    for i in 0..60 {
        text.push_str(&format!("\n[[rule]]\nid = \"rule-{i:02}\"\n  [[rule.action]]\n  type = \"delay\"\n  ms = 5\n"));
    }
    let (dir, _) = with_rules(&mut app, "many-rules", &text);
    let shown = press(&mut app, MEDIUM, "3G");
    assert!(shown.contains("] rule-59"), "{shown}");
    let shown = press(&mut app, MEDIUM, "g");
    assert!(shown.contains("] rule-00") && !shown.contains("] rule-59"), "{shown}");
    let shown = press(&mut app, MEDIUM, "<PgDn>");
    assert!(app.rules_cursor > 5, "PgDn moves a page here too: {}\n{shown}", app.rules_cursor);
    std::fs::remove_dir_all(dir).unwrap();
}

/// An empty list says why it is empty.
#[test]
fn an_empty_list_says_what_hides_the_requests() {
    let mut app = app_at(12.0);
    let text = press(&mut app, MEDIUM, "/zzzz<Enter>");
    assert!(!text.contains("No requests yet"), "{text}");
    assert!(text.contains("None of the 26 requests passes the filter"), "{text}");
}

/// An empty log says why, as an empty request list does: what hides its lines (the filter, the
/// selected time or both) and the keys that change that; or what its reader is doing.
#[test]
fn an_empty_log_says_why() {
    use traffic_police_core::SessionEvent;
    use traffic_police_core::logdawg::LogInfo;
    let mut app = app_at(12.0);
    app.logdawg.set_requests(false);
    let text = press(&mut app, MEDIUM, "4/<C-u>tag:zzzz<Enter>");
    let n = app.view_store().logs().len();
    assert!(text.contains(&format!("None of the {n} lines passes the filter. / changes it.")), "{text}");
    // a time without a line, with the filter and without one
    app.graph.selection = Some((app.now() + 1_000_000_000, app.now() + 2_000_000_000));
    let text = press(&mut app, MEDIUM, "");
    let both = "lines in the selected time passes the filter. / changes the filter, Esc clears the range.";
    assert!(text.contains(&format!("None of the {n} {both}")), "{text}");
    let text = press(&mut app, MEDIUM, "/<C-u><Enter>");
    let time = "lines is from the selected time. Esc clears the range.";
    assert!(text.contains(&format!("None of the {n} {time}")), "{text}");
    let text = press(&mut app, MEDIUM, "<Esc>");
    assert!(app.logdawg.lines() == n && !text.contains("None of the"), "{text}");
    // no line at all: what the reader says, and what goes on when the log is paused
    press(&mut app, MEDIUM, "xy");
    let status = Some("the log stopped (closed); trying again".to_string());
    app.ingest(vec![SessionEvent::LogInfo(Box::new(LogInfo { status, ..LogInfo::default() }))]);
    let text = press(&mut app, MEDIUM, "");
    assert!(text.contains("the log stopped (closed); trying again… "), "{text}");
    let (pause, _paused) = tokio::sync::watch::channel(false);
    app.log_pause = Some(pause);
    let keys = [("pause".to_string(), vec!["ctrl+b".to_string()])];
    assert_eq!(app.keymap.apply(&keys), Vec::<String>::new());
    let text = press(&mut app, MEDIUM, "<C-b>");
    assert!(text.contains("The log is paused. Ctrl+b goes on."), "{text}");
}

/// A key bound to nothing (`find = []`) is not named, and leaves no hole in the text.
#[test]
fn a_key_bound_to_nothing_is_not_named() {
    let unbind = |app: &mut App| {
        let names = ["find", "back", "zoom-out", "live", "new-rule", "edit-file", "open", "left", "right"];
        let none: Vec<(String, Vec<String>)> = names.map(|n| (n.to_string(), Vec::new())).into();
        assert_eq!(app.keymap.apply(&none), Vec::<String>::new());
    };
    // the text of the row that has `part`, between the box's borders
    let row = |text: &str, part: &str| {
        let line = text.lines().find(|l| l.contains(part)).unwrap_or_else(|| panic!("no {part:?} in\n{text}"));
        line.trim_matches(|c: char| c == '│' || c.is_whitespace()).to_string()
    };
    let mut app = app_at(12.0);
    press(&mut app, MEDIUM, "/zzzz<Enter>");
    unbind(&mut app);
    let text = press(&mut app, MEDIUM, "");
    assert_eq!(row(&text, "None of the"), "None of the 26 requests passes the filter.");
    app.graph.selection = Some((0, 1));
    let text = press(&mut app, MEDIUM, "");
    assert_eq!(row(&text, "None of the"), "None of the 26 requests in the selected time passes the filter.");
    // the Thread View, out of the requests' time
    let mut app = app_at(12.0);
    app.graph.pinned_right = Some(app.view_store().origin());
    unbind(&mut app);
    let text = press(&mut app, MEDIUM, "2");
    assert_eq!(row(&text, "No requests in"), "No requests in the time shown.");
    // the Rules view of a project without rules
    let (dir, _) = with_rules(&mut app, "no-keys", "");
    std::fs::remove_file(dir.join(".traffic-police/rules.toml")).unwrap();
    app.rules_file = None;
    let text = press(&mut app, MEDIUM, "3");
    assert_eq!(row(&text, "No rules yet"), "No rules yet.");
    std::fs::remove_dir_all(dir).unwrap();
}

/// Clearing the session drops what was captured, not how the list is set up; and the graph goes
/// back to live, since what it was looking at is gone.
#[test]
fn clearing_keeps_the_filter_the_sort_and_the_columns() {
    let mut app = app_at(12.0);
    press(&mut app, MEDIUM, "/status:200<Enter>sc");
    let (sort, collapse) = (app.rows.sort, app.rows.collapse);
    app.handle_key(key('0'));
    app.graph.pinned_right = Some(app.now() - NS_PER_SEC);
    press(&mut app, MEDIUM, "xy");
    assert_eq!((app.rows.sort, app.rows.collapse), (sort, collapse));
    assert_eq!(app.filter_input.value(), "status:200");
    assert!(app.graph.pinned_right.is_none(), "live again");
    let mut session = DemoSession::new(DemoConfig::default(), app.store.source_ids());
    for t in 1..=480 {
        app.ingest(session.advance(t * 25_000_000));
    }
    let text = render_text(&mut app, MEDIUM.0, MEDIUM.1);
    let store = app.view_store();
    assert!(app.view_rows().len() > 3);
    for r in app.view_rows().rows() {
        assert_eq!(store.txn(r.txn()).status(), Some(200), "the filter still holds\n{text}");
    }
}

/// `/` then Esc puts back what the rule form's match listed (it is no text a filter can be read
/// from).
#[test]
fn esc_in_the_filter_puts_the_rule_forms_match_back() {
    let mut app = app_at(40.0);
    let (dir, _) = with_rules(&mut app, "form-filter-esc", ONE_RULE);
    let to = goto(&mut app, MEDIUM, path_is("/api/v1/sessions"));
    press(&mut app, MEDIUM, &format!("{to}rG<Enter>"));
    let n = app.view_rows().len();
    assert!(n >= 1);
    press(&mut app, MEDIUM, "/<Esc>");
    assert_eq!(app.view_rows().len(), n);
    press(&mut app, MEDIUM, "/status:404<Esc>");
    assert_eq!(app.view_rows().len(), n);
    std::fs::remove_dir_all(dir).unwrap();
}

/// `n` and `N` step through the search's matches from the body box too: a request is open.
#[test]
fn n_steps_through_matches_from_the_body_box() {
    let mut app = app_at(12.0);
    let to = goto(&mut app, MEDIUM, path_is("/api/v1/sessions"));
    press(&mut app, MEDIUM, &format!("{to}<Enter>l/ok<Enter><S-Tab>"));
    assert_eq!(app.focus, Focus::Preview);
    press(&mut app, MEDIUM, "n");
    let said = app.current_message().unwrap_or_default().to_string();
    assert!(!said.contains("open a request"), "{said}");
}

/// A decoded value as wide as 65,531 columns and more still gets a box as wide as the screen has
/// room for.
#[test]
fn a_very_wide_decoded_line_gets_a_wide_box() {
    use traffic_police_core::decode::StyledLine;
    let mut app = app_at(12.0);
    for n in [65_531usize, 65_540] {
        app.open_decoded("wide".into(), vec![StyledLine::plain("x".repeat(n))]);
        let text = render_text(&mut app, MEDIUM.0, MEDIUM.1);
        let widest = text.lines().filter(|l| l.contains("xxxx")).map(|l| l.matches('x').count()).max().unwrap_or(0);
        assert!(widest > 100, "{n}: {widest}\n{text}");
        press(&mut app, MEDIUM, "<Esc>");
    }
}

/// `[ui] follow = false` holds for the log as for the list, whatever key goes to the end.
#[test]
fn the_log_follows_only_when_the_setting_says_so() {
    let mut app = app_at(40.0);
    app.prefs.follow = false;
    press(&mut app, MEDIUM, "4gG");
    assert!(!app.logdawg.follow);
    press(&mut app, MEDIUM, "g");
    for _ in 0..app.logdawg.len() {
        press(&mut app, MEDIUM, "<C-d>");
        assert!(!app.logdawg.follow);
    }
    assert_eq!(app.logdawg.cursor, app.logdawg.len() - 1);
}

// --- the boxes over the screen, the form and the wheel (2026-12) ------------------------------

/// The keys a text names are the ones `[keymap]` sets.
#[test]
fn texts_name_the_keys_as_the_keymap_sets_them() {
    let mut app = app_at(40.0);
    let keys = [
        ("freeze", "ctrl+f"),
        ("live", "z"),
        ("parsed", "ctrl+p"),
        ("open", "ctrl+o"),
        ("find", "ctrl+s"),
        ("find-next", "ctrl+n"),
        ("pause", "ctrl+b"),
    ];
    let keys: Vec<(String, Vec<String>)> = keys.map(|(a, k)| (a.to_string(), vec![k.to_string()])).into();
    assert_eq!(app.keymap.apply(&keys), Vec::<String>::new());
    let text = press(&mut app, MEDIUM, "<C-f>");
    assert!(text.contains("in the background · Ctrl+f unfreezes") && text.contains("not following live · z follows"));
    // following live again unfreezes too (it said so, and stayed frozen)
    let text = press(&mut app, MEDIUM, "z");
    assert!(!app.is_frozen() && app.is_live() && text.contains("following live"), "{text}");
    // Enter does nothing now, and Ctrl+O opens what it did; so does a double click
    let to = goto(&mut app, MEDIUM, path_is("/api/v1/sessions"));
    press(&mut app, MEDIUM, &format!("{to}<Enter>"));
    assert!(!app.detail_open);
    let text = press(&mut app, MEDIUM, "<C-o>");
    assert!(app.detail_open && text.contains("Ctrl+o decodes"), "{text}");
    let doc = traffic_police_tui::detail::build_doc(&mut app);
    let row = doc.tokens.first().expect("a token row").0;
    let r = app.hits.rect_of(Target::DetailLine(row)).expect("the token's row");
    click(&mut app, r.x + 25, r.y);
    click(&mut app, r.x + 25, r.y);
    assert_eq!(app.overlay, Overlay::Decoded, "a double click decodes it");
    press(&mut app, MEDIUM, "<Esc>");
    let text = press(&mut app, LARGE, "l");
    assert!(text.contains("parsed · Ctrl+p source"), "{text}");
    // the search
    press(&mut app, LARGE, "<C-n>");
    assert_eq!(app.current_message(), Some("nothing is searched for · Ctrl+s searches this tab"));
    press(&mut app, LARGE, "<C-s>true<Enter>");
    let said = app.current_message().unwrap_or_default().to_string();
    assert!(said.ends_with(" · Ctrl+n next · N previous"), "{said}");
    // the call stack's folded frames, and what the Rules view says without a project
    let text = press(&mut app, LARGE, "ll");
    assert!(text.contains("Ctrl+o expands") && !text.contains("Enter expands"), "{text}");
    app.rules_dir = None;
    app.edit_rules();
    assert!(app.current_message().unwrap_or_default().ends_with("here · r on a request creates one with a rule"));
    // the log's pause
    press(&mut app, LARGE, "4<C-b>");
    let said = app.current_message().unwrap_or_default().to_string();
    assert!(app.log_paused && said.ends_with(" · Ctrl+b goes on"), "{said}");
}

/// The rule form with the mouse: a click on a line goes there, one on the line it is on types or
/// ticks, and a click on a method ticks that one.
#[test]
fn the_rule_form_with_the_mouse() {
    use traffic_police_tui::ruleform::Row;
    let mut app = app_at(40.0);
    let (dir, _) = with_rules(&mut app, "form-mouse", ONE_RULE);
    press(&mut app, MEDIUM, "3<Enter>");
    let row_of = |app: &App, row: Row| {
        let i = app.form.as_ref().unwrap().rows().iter().position(|r| *r == row).unwrap();
        (i, app.hits.rect_of(Target::FormRow(i)).expect("on screen"))
    };
    let (i, r) = row_of(&app, Row::Name);
    click(&mut app, r.x + 5, r.y);
    let form = app.form.as_ref().unwrap();
    assert!(form.cursor == i && form.editing.is_none(), "the first click goes there");
    click(&mut app, r.x + 5, r.y);
    assert!(app.form.as_ref().unwrap().editing.is_some(), "the second types");
    let text = render_text(&mut app, MEDIUM.0, MEDIUM.1);
    assert!(text.contains(" Enter keep   Tab next line   Esc cancel"), "{text}");
    click(&mut app, r.x + 5, r.y);
    assert!(app.form.as_ref().unwrap().editing.is_some(), "a click where it types leaves it so");
    // the methods: POST is the second
    let post = app.hits.rect_of(Target::FormMethod(1)).expect("POST");
    click(&mut app, post.x + 1, post.y);
    let form = app.form.as_ref().unwrap();
    assert!(form.editing.is_none() && form.draft.methods == ["POST"], "{:?}", form.draft.methods);
    click(&mut app, post.x + 5, post.y);
    assert!(app.form.as_ref().unwrap().draft.methods.is_empty());
    // an on/off line, double-clicked from another line: once
    let (_, r) = row_of(&app, Row::Enabled);
    click(&mut app, r.x + 20, r.y);
    click(&mut app, r.x + 20, r.y);
    assert!(!app.form.as_ref().unwrap().draft.enabled);
    let text = render_text(&mut app, MEDIUM.0, MEDIUM.1);
    assert!(text.contains("on              [ ] no") && text.contains("─ changed · the match selects "), "{text}");
    std::fs::remove_dir_all(dir).unwrap();
}

/// A menu with the mouse: a click runs an entry, one outside closes it, the wheel moves the
/// choice, and nothing behind the box takes any of it.
#[test]
fn boxes_over_the_screen_take_the_mouse() {
    let mut app = app_at(40.0);
    let to = goto(&mut app, MEDIUM, path_is("/api/v1/sessions"));
    press(&mut app, MEDIUM, &format!("{to}y"));
    assert_eq!(app.overlay, Overlay::Menu);
    let (cursor, top) = (app.list_cursor, app.list.top);
    let r = app.hits.rect_of(Target::Choice(1)).expect("the second entry");
    wheel(&mut app, r.x, r.y, true);
    assert_eq!(app.menu.as_ref().unwrap().cursor, 1);
    wheel(&mut app, r.x, r.y, false);
    assert_eq!((app.menu.as_ref().unwrap().cursor, app.list_cursor, app.list.top), (0, cursor, top));
    click(&mut app, r.x + 2, r.y);
    assert_eq!(app.overlay, Overlay::None);
    let copied = app.copied.take();
    assert!(copied.as_deref().is_some_and(|u| u.ends_with("/api/v1/sessions")), "the URL: {copied:?}");
    // outside: closed, and the click does nothing else
    press(&mut app, MEDIUM, "y");
    click(&mut app, 3, 20);
    assert_eq!((app.overlay, app.list_cursor), (Overlay::None, cursor));
    // the columns: a click ticks
    press(&mut app, MEDIUM, "C");
    let before = app.columns.len();
    let r = app.hits.rect_of(Target::Choice(0)).expect("the first column");
    click(&mut app, r.x + 2, r.y);
    assert_ne!(app.columns.len(), before);
    assert_eq!(app.overlay, Overlay::Columns { cursor: 0 });
}

/// The help scrolls where it does not fit (with many keys in `[keymap]`), by keys and wheel, and
/// closes by any other key.
#[test]
fn a_long_help_scrolls() {
    let mut app = app_at(12.0);
    let text = press(&mut app, SMALL, "?");
    assert!(!app.help.scrolls() && !text.contains("scroll  "), "the usual keys fit: {text}");
    press(&mut app, SMALL, "<Esc>");
    // six keys of its own for each of these, 66 in all
    let actions =
        ["pin", "sort", "copy", "save", "export", "diff", "jq", "original", "body-box", "body-tab", "columns"];
    let mut keys: Vec<(String, Vec<String>)> = Vec::new();
    for (i, a) in actions.iter().enumerate() {
        let with = ["ctrl+alt+shift+", "ctrl+alt+", "ctrl+shift+", "alt+shift+", "ctrl+", "alt+"];
        keys.push((a.to_string(), with.map(|m| format!("{m}f{}", i + 1)).into()));
    }
    assert_eq!(app.keymap.apply(&keys), Vec::<String>::new());
    let text = press(&mut app, SMALL, "?");
    assert!(app.help.scrolls() && text.contains("↑↓ scroll   Esc close"), "{text}");
    assert!(text.contains(" Move ") && !text.contains("the border between boxes"), "{text}");
    let text = press(&mut app, SMALL, "G");
    assert!(app.help.shown().end >= 1.0 && text.contains("the border between boxes"), "{text}");
    press(&mut app, SMALL, "g");
    assert_eq!(app.help.top, 0);
    wheel(&mut app, 50, 15, true);
    assert_eq!(app.help.top, 3);
    press(&mut app, SMALL, "x");
    assert_eq!(app.overlay, Overlay::None, "and `x` did not ask to clear");
}

/// What is behind a box fades: every color on the screen is closer to the ground, but for the
/// box and the footer.
#[test]
fn the_screen_behind_a_box_fades() {
    let frame = |app: &mut App| {
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(MEDIUM.0, MEDIUM.1)).unwrap();
        term.draw(|f| traffic_police_tui::ui::draw(f, app)).unwrap();
        term.backend().buffer().clone()
    };
    let mut app = app_at(12.0);
    let plain = frame(&mut app);
    press(&mut app, MEDIUM, "x");
    let faded = frame(&mut app);
    let light = |c: ratatui::style::Color| match c {
        ratatui::style::Color::Rgb(r, g, b) => Some(u32::from(r) + u32::from(g) + u32::from(b)),
        _ => None,
    };
    let r = app.hits.rect_of(Target::Dialog).expect("the box");
    let mut dimmed = 0;
    for y in 0..MEDIUM.1 - 1 {
        for x in 0..MEDIUM.0 {
            let inside = r.contains(ratatui::layout::Position::new(x, y));
            if let (false, Some(a), Some(b)) = (inside, light(plain[(x, y)].fg), light(faded[(x, y)].fg)) {
                assert!(b < a, "({x}, {y}): {a} to {b}");
                dimmed += 1;
            }
        }
    }
    assert!(dimmed > 1000, "{dimmed}");
}

/// With repeats collapsed, a request of a closed group opens as itself from the Thread View and
/// from the log. (It opened the group's newest one: another request than the one chosen.)
#[test]
fn a_request_of_a_closed_group_opens_as_itself() {
    use traffic_police_core::rows::Row;
    use traffic_police_tui::logdawg::Row as LogRow;
    let mut app = app_at(40.0);
    press(&mut app, LARGE, "c2");
    let (first, newest) = app
        .view_rows()
        .rows()
        .iter()
        .find_map(|r| match r {
            Row::Group { members, .. } if app.bars.iter().any(|b| b.txn == members[0]) => {
                Some((members[0], *members.last().unwrap()))
            }
            _ => None,
        })
        .expect("a group in the time shown");
    let bar = app.bars.iter().position(|b| b.txn == first).unwrap();
    let r = app.hits.rect_of(Target::ThreadBar(bar)).expect("its bar");
    click(&mut app, r.x, r.y);
    click(&mut app, r.x, r.y);
    render_text(&mut app, LARGE.0, LARGE.1);
    assert_eq!((app.detail_open, app.selected), (true, Some(first)), "not {newest}, the newest one");
    // the group's row stands for it in the list, which does not go on to the newest request
    press(&mut app, LARGE, "<Esc>1");
    let row = &app.view_rows().rows()[app.list_cursor];
    assert!(matches!(row, Row::Group { members, .. } if members.contains(&first)));
    assert_eq!(app.selected, Some(first));

    press(&mut app, LARGE, "4");
    let at = (0..app.logdawg.len()).position(|i| app.logdawg.row(i) == Some(LogRow::Request(first))).expect("its row");
    press(&mut app, LARGE, &format!("g{}<Enter>", "j".repeat(at)));
    assert_eq!((app.detail_open, app.selected), (true, Some(first)));
}

/// The filter is the requests', so it holds in the Thread View too: its bars, its counts, the
/// title and the note on the border. (Every request showed, under the title "Requests 1".)
#[test]
fn the_filter_holds_in_the_thread_view() {
    let mut app = app_at(40.0);
    let all = {
        render_text(&mut app, MEDIUM.0, MEDIUM.1);
        press(&mut app, MEDIUM, "2");
        app.bars.len()
    };
    let text = press(&mut app, MEDIUM, "/notifications<Enter>");
    let store = app.view_store();
    let n = store.txns().iter().filter(|t| t.url.path.ends_with("notifications")).count();
    assert!(!app.bars.is_empty() && app.bars.len() < all, "{} of {all}", app.bars.len());
    assert!(app.bars.iter().all(|b| store.txn(b.txn).url.path.ends_with("notifications")));
    assert!(text.contains(&format!("Requests {n} ─")), "{text}");
    assert!(text.contains("filter notifications") && text.contains(&format!("{n} of {}", store.len())), "{text}");
    // a thread's count is of the requests that pass
    let lane = app.bars[0].lane;
    let thread = &store.lanes()[lane];
    let passing = thread.txns.iter().filter(|&&i| store.txn(i).url.path.ends_with("notifications")).count();
    assert!(text.contains(&format!("{} {passing} ", thread.thread.name)), "{text}");
    // none passes: the same words as in the list
    let text = press(&mut app, MEDIUM, "/<C-u>nowhere<Enter>");
    assert!(app.bars.is_empty() && text.contains("requests passes the filter. / changes it."), "{text}");
    // from the log, a request the filter hides stays closed, and the footer says why
    press(&mut app, MEDIUM, "4");
    let is_request = |i: usize| matches!(app.logdawg.row(i), Some(traffic_police_tui::logdawg::Row::Request(_)));
    let at = (0..app.logdawg.len()).position(is_request).expect("a request among the lines");
    let text = press(&mut app, MEDIUM, &format!("g{}<Enter>", "j".repeat(at)));
    assert!(!app.detail_open && text.contains("the list's filter hides this request · / changes it"), "{text}");
    // repeats collapsed are still that many requests
    let text = press(&mut app, MEDIUM, "2/<C-u><Enter>");
    assert!(text.contains(&format!("Requests {} ─", app.view_store().len())), "{text}");
    let text = press(&mut app, MEDIUM, "1c");
    assert!(app.view_rows().len() < app.view_store().len());
    assert!(text.contains(&format!("Requests {} ─", app.view_store().len())), "{text}");
}

/// ↑ and ↓ in the Thread View go to the next lane's request nearest in time, and the page keys
/// as many rows on as the box has. (Every one of them went to the lane's first request shown, at
/// the other end of the box as often as not.)
#[test]
fn the_thread_view_moves_between_lanes_in_time() {
    let mut app = app_at(40.0);
    press(&mut app, MEDIUM, "2G");
    let at = |app: &App| {
        let b = app.bars[app.bar_cursor];
        assert_eq!(app.selected, Some(b.txn));
        let t = app.view_store().txn(b.txn);
        (b.lane, t.start, t.end.unwrap_or(app.now()))
    };
    let gap = |a: (usize, u64, u64), b: (usize, u64, u64)| b.1.saturating_sub(a.2) + a.1.saturating_sub(b.2);
    let lanes: std::collections::BTreeSet<usize> = app.bars.iter().map(|b| b.lane).collect();
    assert!(lanes.len() > 3, "{lanes:?}");
    // from the last bar of the last lane up to the first lane
    let mut here = at(&app);
    for lane in lanes.iter().rev().skip(1) {
        press(&mut app, MEDIUM, "k");
        let up = at(&app);
        assert_eq!(up.0, *lane);
        let store = app.view_store();
        let nearest = (app.bars.iter().filter(|b| b.lane == *lane))
            .map(|b| store.txn(b.txn))
            .map(|t| gap(here, (0, t.start, t.end.unwrap_or(app.now()))))
            .min();
        assert_eq!(Some(gap(here, up)), nearest, "lane {lane}");
        here = up;
    }
    press(&mut app, MEDIUM, "k");
    assert_eq!(at(&app), here, "the first lane is the last one up");
    // a page down: as far as there are lanes
    press(&mut app, MEDIUM, "<PgDn>");
    assert_eq!(at(&app).0, *lanes.last().unwrap());
    press(&mut app, MEDIUM, "<PgUp>");
    assert_eq!(at(&app).0, *lanes.first().unwrap());
}

/// An image is fitted into the rows of it that show. Until 0.5.2 it was gone as soon as its
/// first row was scrolled out: in a small terminal that is so at the end of the tab.
#[test]
fn an_image_scrolled_part_of_the_way_out_still_shows() {
    let mut app = app_at(12.0);
    let to = goto(&mut app, SMALL, |t| t.url.path.ends_with(".png"));
    press(&mut app, SMALL, &format!("{to}<Enter>l"));
    let pane = app.hits.rect_of(Target::Pane(Focus::Detail)).expect("the detail pane");
    // the rows with half-blocks in them, from the pane's top
    let rows = |app: &mut App| -> Vec<usize> {
        let text = render_text(app, SMALL.0, SMALL.1);
        let part =
            |l: &str| l.chars().skip(pane.x.into()).take(pane.width.into()).filter(|c| matches!(c, '▀' | '▄')).count();
        let lines = text.lines().skip(pane.y.into()).take(pane.height.into());
        lines.enumerate().filter(|(_, l)| part(l) >= 2).map(|(i, _)| i).collect()
    };
    assert!(rows(&mut app).is_empty(), "below the headers");
    let mut seen = Vec::new();
    for _ in 0..12 {
        wheel(&mut app, pane.x + 5, pane.y + 5, true);
        seen.push(rows(&mut app));
    }
    // it comes in from below, and at the end it starts at the box's first row
    let last = seen.last().unwrap();
    assert!(seen.iter().any(|r| r.first().is_some_and(|y| *y > 1)), "{seen:?}");
    assert!(last.first() == Some(&1) && last.len() >= 4, "{seen:?}");
}

/// The matches of a search are of what the tab shows now: found again when its lines change, also
/// when there are as many as before, and the current one only as long as the cursor is on it.
/// (Until 0.5.2 a tab with as many lines as before kept the old one's.)
#[test]
fn a_search_is_of_what_the_tab_shows_now() {
    use traffic_police_proto::BodyDir;
    let mut app = app_at(40.0);
    let to = goto(&mut app, MEDIUM, path_is("/api/v1/sessions"));
    let text = press(&mut app, MEDIUM, &format!("{to}<Enter>l/e<Enter>n"));
    let n = app.search.matches.len();
    assert!(n >= 2 && text.contains(&format!("search e · 2 of {n} ─")), "{text}");
    // another tab has matches of its own, and none is the current one yet
    let text = press(&mut app, MEDIUM, "l");
    let n = app.search.matches.len();
    assert!(n >= 2 && app.search.current.is_none(), "{:?}\n{text}", app.search.current);
    assert!(text.contains(&format!("search e · {n} matches ─")), "{text}");
    press(&mut app, MEDIUM, "h/<BS>one<Enter>");
    let txn = app.selected.unwrap();
    let mut jq = |answer: &str| {
        let view = app.body_view(txn, BodyDir::Response).unwrap();
        view.set_jq(".x".into(), Ok((vec![answer.to_string()], false)));
        let text = render_text(&mut app, MEDIUM.0, MEDIUM.1);
        (app.search.matches.len(), text)
    };
    let (none, _) = jq("\"two\"");
    let (found, text) = jq("\"one\"");
    assert_eq!(found, none + 1, "a line like the one before it, with the text\n{text}");
    let (found, _) = jq("\"two\"");
    assert_eq!(found, none);
}

/// A search goes on in the messages a socket still gets; the current match stays the one it was.
#[test]
fn a_search_goes_on_in_a_sockets_new_messages() {
    use traffic_police_core::normalize::Normalizer;
    use traffic_police_proto::msg::{self, DeviceMsg};
    let mut app = app_at(60.0);
    let to = goto(&mut app, MEDIUM, path_is("/ws/orders"));
    press(&mut app, MEDIUM, &format!("{to}<Enter>l/state<Enter>"));
    let before = app.search.matches.clone();
    let current = app.search.current.map(|c| before[c]).expect("jumped to a match");
    let txn = app.view_store().txn(app.selected.unwrap()).key;
    let mut normalizer = Normalizer::new(txn.source);
    for i in 0..3 {
        let text = format!(r#"{{"state":"late {i}"}}"#);
        let ws = msg::Ws {
            seq: 900_000 + i,
            ts: app.store.latest() + NS_PER_MS,
            txn: txn.txn,
            dir: "in".into(),
            op: "text".into(),
            size: text.len() as u64,
            text: Some(text),
            base64: None,
            truncated: false,
            code: None,
            reason: None,
        };
        let mut events = Vec::new();
        normalizer.message(DeviceMsg::Ws(ws), &mut events);
        app.ingest(events);
        render_text(&mut app, MEDIUM.0, MEDIUM.1);
    }
    assert_eq!(app.search.matches.len(), before.len() + 3);
    assert_eq!(app.search.matches[..before.len()], before);
    assert_eq!(app.search.current.map(|c| app.search.matches[c]), Some(current));
    // the title over the messages counts them, and it is searched again
    let text = press(&mut app, MEDIUM, "/<BS><BS><BS><BS><BS>messages (11<Enter>");
    assert_eq!(app.search.matches.len(), 1, "{text}");
    assert!(text.contains("match 1 of 1"), "{text}");
}

/// Without wrapping, a search scrolls the pane sideways to a match past its edge, however narrow
/// the pane is. (Until 0.5.2 it took the pane for half of the screen.)
#[test]
fn a_search_scrolls_a_narrow_pane_sideways() {
    let mut app = app_at(40.0);
    app.prefs.wrap = false;
    app.split_pct = 75;
    let to = goto(&mut app, MEDIUM, path_is("/api/v1/sessions"));
    press(&mut app, MEDIUM, &format!("{to}<Enter>"));
    assert!(app.detail_width < 40, "{}", app.detail_width);
    // the Overview's URL starts 18 columns in: its end is past the edge
    let text = press(&mut app, MEDIUM, "/v1/sessions<Enter>");
    let (m, hs) = (app.search.matches[app.search.current.unwrap()], usize::from(app.detail.hscroll));
    assert!(m.start >= hs && m.end <= hs + app.detail_width, "{m:?} at {hs}\n{text}");
}

/// A click anywhere in a box gives it the focus: on a view's tab and a column's title too.
#[test]
fn a_click_gives_its_box_the_focus() {
    use traffic_police_tui::app::View;
    let mut app = app_at(40.0);
    press(&mut app, LARGE, "<Enter>");
    assert_eq!(app.focus, Focus::Detail);
    let r = app.hits.rect_of(Target::ViewTab(View::Threads)).expect("the Thread tab");
    click(&mut app, r.x + 1, r.y);
    assert_eq!((app.view, app.focus), (View::Threads, Focus::List));
    press(&mut app, LARGE, "1<Tab><Tab>");
    assert_eq!(app.focus, Focus::Detail);
    let r = app.hits.rect_of(Target::ListHeader(Column::Size)).expect("the Size title");
    click(&mut app, r.x + 1, r.y);
    assert_eq!((app.rows.sort.column, app.focus), (Column::Size, Focus::List));
}

/// A filter left where it does not parse says so again when it is opened again (the one before it
/// is the active one meanwhile).
#[test]
fn a_filter_that_does_not_parse_says_so_when_opened_again() {
    let mut app = app_at(40.0);
    press(&mut app, MEDIUM, "/method:POST status:9x<Enter>");
    assert_eq!(app.view_rows().filter.as_ref().map(|f| f.source.as_str()), Some("method:POST status:9"));
    let text = press(&mut app, MEDIUM, "/");
    assert_eq!(app.filter_input.value(), "method:POST status:9x");
    assert!(app.filter_error.is_some(), "{text}");
    press(&mut app, MEDIUM, "<Esc>4/ level:nope<Enter>");
    press(&mut app, MEDIUM, "/");
    assert!(app.log_filter_error.is_some(), "{}", app.log_filter_input.value());
}

/// Zooming keeps what is looked at where it is: the graph's cursor, or what the mouse points at
/// in a window that does not follow live. (Until 0.5.2 a cursor out of sight moved the window to
/// itself, one in a window that follows live went out of it, and zooming out went past "now".)
#[test]
fn zooming_keeps_in_view_what_is_looked_at() {
    let mut app = app_at(40.0);
    render_text(&mut app, MEDIUM.0, MEDIUM.1);
    let g = app.hits.rect_of(Target::Graph).expect("graph");
    let now = app.now();
    let secs = |ts: u64| ts as f64 / NS_PER_SEC as f64;
    // following live, without a cursor: it goes on so
    press(&mut app, MEDIUM, "+-");
    assert!(app.is_live());
    // a spike clicked 20 s ago stays on the screen when it is zoomed into
    let x = g.x + g.width / 3;
    click(&mut app, x, g.y + 1);
    let spike = app.graph.cursor.expect("the click's time");
    assert!((15.0..25.0).contains(&secs(now - spike)), "{}", secs(now - spike));
    press(&mut app, MEDIUM, "+");
    let (left, right) = app.window();
    assert!(left < spike && spike < right, "{} in {}..{}", secs(spike), secs(left), secs(right));
    // and zooming out again reaches the live edge, not past it
    press(&mut app, MEDIUM, "---");
    assert!(app.is_live() && app.window().1 == now);

    // back in time, the cursor out of sight: the window stays where it is
    app.graph.span = 10 * NS_PER_SEC;
    app.graph.cursor = Some(now - NS_PER_SEC);
    app.graph.pinned_right = Some(now - 15 * NS_PER_SEC);
    press(&mut app, MEDIUM, "+");
    assert_eq!(app.window(), (now - 20 * NS_PER_SEC, now - 15 * NS_PER_SEC));
    // the mouse: what it points at stays under it
    let at = app.graph_time_at(x).unwrap();
    for down in [true, true, false, false, false] {
        wheel(&mut app, x, g.y + 1, down);
        render_text(&mut app, MEDIUM.0, MEDIUM.1);
        let (left, right) = app.window();
        let column = (right - left) / u64::from(g.width);
        let off = app.graph_time_at(x).unwrap().abs_diff(at);
        assert!(off <= 3 * column, "{} off, a column is {}", secs(off), secs(column));
    }
}

/// The header names what is read beside the capture, for as long as it is.
#[test]
fn the_header_names_the_sides_that_are_read() {
    use traffic_police_core::SessionEvent;
    let mut app = app_with_sides();
    let header = |app: &mut App| press(app, MEDIUM, "").lines().next().unwrap().to_string();
    assert!(header(&mut app).contains("  pid 4242  attach · Dart · WebView  ● LIVE"), "{}", header(&mut app));
    let end = |app: &mut App, mode: &str| {
        let source = app.store.sources().find(|s| s.mode == mode).unwrap().id;
        app.ingest(vec![SessionEvent::SourceDown { source, at: 9 * NS_PER_SEC, reason: "the app exited".into() }]);
    };
    end(&mut app, "webview");
    assert!(header(&mut app).contains("  attach · Dart  ● LIVE"), "{}", header(&mut app));
    end(&mut app, "flutter");
    assert!(header(&mut app).contains("  attach  ● LIVE"), "{}", header(&mut app));
}

/// The body box says why a body is not there, as the detail pane does. (Until 0.5.3 one that was
/// not captured was "no response body".)
#[test]
fn the_body_box_says_why_a_body_is_not_there() {
    let mut app = empty_app();
    let mut messages = answered(1, 0, "https://api.example.com/none", "okhttp", serde_json::Value::Null);
    (messages[2]["state"], messages[2]["bytes"]) = ("none".into(), 0.into());
    let off = answered(2, 100, "https://api.example.com/off", "okhttp", serde_json::Value::Null);
    let mut failed = answered(3, 200, "https://api.example.com/failed", "webview", serde_json::Value::Null);
    failed.truncate(1);
    failed.push(serde_json::json!({ "t": "fail", "ts": 2 * NS_PER_SEC, "txn": 3, "phase": null,
        "error": { "class": "net::ERR_CONNECTION_REFUSED" } }));
    messages.extend(off.into_iter().chain(failed));
    feed(&mut app, "library", None, messages);
    for (path, want) in [
        ("/none", "no response body"),
        ("/off", "response body not captured (capture disabled), 5.0 KB passed through"),
        ("/failed", "no response · net::ERR_CONNECTION_REFUSED  "),
    ] {
        let to = goto(&mut app, LARGE, path_is(path));
        let text = press(&mut app, LARGE, &format!("{to}<Enter>"));
        assert!(text.contains(want), "{path}: {text}");
        press(&mut app, LARGE, "<Esc>");
    }
}

/// A WebSocket's messages are in the body box, the newest in view as the log's newest line is:
/// while the cursor is on it. (Until 0.5.3 the box of an open one was "waiting for the body…".)
#[test]
fn the_body_box_lists_a_websockets_messages_and_follows_new_ones() {
    use traffic_police_tui::explorer::BodyTab;
    let message = |i: u64| {
        serde_json::json!({ "t": "ws", "ts": NS_PER_SEC + (100 + i) * NS_PER_MS, "txn": 1, "op": "text",
            "dir": if i.is_multiple_of(2) { "out" } else { "in" }, "size": 11, "text": format!("message {i:03}") })
    };
    let open = |follow: bool| {
        let mut app = empty_app();
        app.prefs.follow = follow;
        let source = feed(&mut app, "library", None, socket(1, "https://live.example.com/ws", "okhttp", 101));
        let text = press(&mut app, LARGE, "<Enter>");
        assert!(text.contains(" Messages ") && text.contains(" Request body "), "{text}");
        assert!(text.contains("no messages yet") && !text.contains("waiting for the body"), "{text}");
        feed_more(&mut app, source, (1..=40).map(message).collect());
        (app, source)
    };
    // what the box shows: the detail pane has the Overview below it
    let shows = |app: &mut App, i: u64| press(app, LARGE, "").contains(&format!("message {i:03}"));

    let (mut app, source) = open(true);
    let text = press(&mut app, LARGE, "");
    assert!(text.contains("20 sent, 20 received · 40/40"), "{text}");
    assert!(text.contains("message 040") && !text.contains("message 001"), "{text}");
    feed_more(&mut app, source, vec![message(41)]);
    assert!(shows(&mut app, 41), "the newest is followed");
    // off the newest, the cursor and the view stay
    let text = press(&mut app, LARGE, "<S-Tab>k");
    assert_eq!(app.focus, Focus::Preview);
    assert!(text.contains("G follow   Enter open"), "{text}");
    feed_more(&mut app, source, (42..=60).map(message).collect());
    assert!(shows(&mut app, 40) && !shows(&mut app, 60), "held on message 40");
    assert_eq!(app.explorer.cursor, 39);
    // Enter opens it, G goes to the newest and follows again
    let text = press(&mut app, LARGE, "<Enter>");
    assert_eq!(app.overlay, Overlay::Decoded, "{text}");
    assert!(text.contains("message 40 · sent text · 11 B"), "{text}");
    press(&mut app, LARGE, "<Esc>G");
    feed_more(&mut app, source, vec![message(61)]);
    assert!(shows(&mut app, 61), "G follows");
    // a click stays on its message, also on the newest; the wheel goes on at the end
    let r = app.hits.rect_of(Target::ExplorerLine(60)).expect("the newest on screen");
    click(&mut app, r.x + 3, r.y);
    feed_more(&mut app, source, vec![message(62)]);
    assert!(!shows(&mut app, 62) && app.explorer.cursor == 60, "{}", app.explorer.cursor);
    wheel(&mut app, r.x + 3, r.y, true);
    wheel(&mut app, r.x + 3, r.y, true);
    feed_more(&mut app, source, vec![message(63)]);
    assert!(shows(&mut app, 63), "the wheel at the end follows");
    wheel(&mut app, r.x + 3, r.y, false);
    feed_more(&mut app, source, vec![message(64)]);
    assert!(!shows(&mut app, 64), "the wheel up stays");
    // the other tab is the request's body, as for any request
    let text = press(&mut app, LARGE, "l");
    assert_eq!(app.explorer.tab, BodyTab::Request);
    assert!(text.contains("no request body") && !text.contains("message 064"), "{text}");
    let text = press(&mut app, LARGE, "h");
    assert!(text.contains("message 064"), "back on the messages, at the newest\n{text}");

    // `[ui] follow = false`: from the first one on
    let (mut app, source) = open(false);
    assert!(shows(&mut app, 1) && !shows(&mut app, 40));
    press(&mut app, LARGE, "<S-Tab>G");
    feed_more(&mut app, source, (41..=60).map(message).collect());
    assert!(shows(&mut app, 40) && !shows(&mut app, 60));
}

/// A WebSocket's Response tab goes on to new messages by itself, as the list of requests does to new
/// requests. (Until 0.5.3 they came below the ones on the screen, and each `j` or `G` showed those
/// that had come.)
#[test]
fn the_response_tab_goes_on_to_a_websockets_new_messages() {
    use traffic_police_tui::app::Tab;
    let message = |i: u64| {
        serde_json::json!({ "t": "ws", "ts": NS_PER_SEC + (100 + i) * NS_PER_MS, "txn": 1, "op": "text",
            "dir": if i.is_multiple_of(2) { "out" } else { "in" }, "size": 11, "text": format!("message {i:03}") })
    };
    let open = |follow: bool| {
        let mut app = empty_app();
        (app.prefs.follow, app.prefs.body_box) = (follow, false);
        let source = feed(&mut app, "library", None, socket(1, "https://live.example.com/ws", "okhttp", 101));
        let text = press(&mut app, MEDIUM, "<Enter><Right>");
        assert_eq!(app.detail.tab, Tab::Response);
        assert!(text.contains("101 ") && text.contains("no messages yet"), "from its start\n{text}");
        feed_more(&mut app, source, (1..=40).map(message).collect());
        (app, source)
    };
    let shows = |app: &mut App, i: u64| press(app, MEDIUM, "").contains(&format!("message {i:03}"));

    let (mut app, source) = open(true);
    let text = press(&mut app, MEDIUM, "");
    assert!(text.contains("message 040") && !text.contains("message 001") && text.contains(" 40/40 "), "{text}");
    feed_more(&mut app, source, vec![message(41)]);
    assert!(shows(&mut app, 41), "the newest is followed");
    // `j` on the newest goes on, also when others came since it was drawn
    feed_more(&mut app, source, (42..=60).map(message).collect());
    let text = press(&mut app, MEDIUM, "j");
    assert!(text.contains("message 060") && text.contains("G follow   Enter open   p pretty"), "{text}");
    // off the newest, the cursor and the view stay
    press(&mut app, MEDIUM, "k");
    feed_more(&mut app, source, (61..=90).map(message).collect());
    assert!(shows(&mut app, 59) && !shows(&mut app, 90), "held on message 59");
    // Enter opens it, G goes to the newest and follows again
    let text = press(&mut app, MEDIUM, "<Enter>");
    assert!(text.contains("message 59 · received text · 11 B"), "{text}");
    press(&mut app, MEDIUM, "<Esc>G");
    feed_more(&mut app, source, vec![message(91)]);
    assert!(shows(&mut app, 91), "G follows");

    // a click stays on its message, also on the newest; the wheel goes on at the end
    let doc = traffic_police_tui::detail::build_doc(&mut app);
    let r = app.hits.rect_of(Target::DetailLine(doc.len() - 1)).expect("the newest on screen");
    click(&mut app, r.x + 3, r.y);
    feed_more(&mut app, source, (92..=99).map(message).collect());
    assert!(shows(&mut app, 91) && !shows(&mut app, 99), "the click holds");
    for _ in 0..4 {
        wheel(&mut app, r.x + 3, r.y, true);
    }
    feed_more(&mut app, source, vec![message(100)]);
    assert!(shows(&mut app, 100), "the wheel at the end follows");
    wheel(&mut app, r.x + 3, r.y, false);
    feed_more(&mut app, source, vec![message(101)]);
    assert!(!shows(&mut app, 101), "the wheel up stays");
    // so does a search, on what it found
    press(&mut app, MEDIUM, "G/message 080<Enter>");
    feed_more(&mut app, source, vec![message(102)]);
    assert!(shows(&mut app, 80) && !shows(&mut app, 102));
    // back from another tab, it is at the newest again
    let text = press(&mut app, MEDIUM, "<Left><Right>");
    feed_more(&mut app, source, vec![message(103)]);
    assert!(shows(&mut app, 103), "{text}");

    // `[ui] follow = false`: the tab stays at its start
    let (mut app, source) = open(false);
    assert!(shows(&mut app, 1) && !shows(&mut app, 40));
    press(&mut app, MEDIUM, "G");
    feed_more(&mut app, source, (41..=60).map(message).collect());
    assert!(shows(&mut app, 40) && !shows(&mut app, 60));
}

/// `p` shows a WebSocket's messages in pretty format, in the list as in the popup of one: JSON
/// indented, also when Socket.IO's `42/chat,` stands before it.
#[test]
fn a_websockets_messages_show_in_pretty_format() {
    let message = |i: u64, text: String| {
        serde_json::json!({ "t": "ws", "ts": NS_PER_SEC + (100 + i) * NS_PER_MS, "txn": 1, "op": "text",
            "dir": "in", "size": text.len(), "text": text })
    };
    let event = |i: u64| format!(r#"42/chat,["SAY",{{"to":"room {i}","words":["a","b"]}}]"#);
    let mut app = empty_app();
    app.prefs.body_box = false;
    let source = feed(&mut app, "library", None, socket(1, "https://live.example.com/ws", "okhttp", 101));
    feed_more(&mut app, source, vec![message(1, event(1)), message(2, "3".into()), message(3, event(3))]);
    // where a text is on the screen: its row
    let row = |text: &str, what: &str| {
        text.lines().position(|l| l.contains(what)).unwrap_or_else(|| panic!("no {what:?} in\n{text}"))
    };

    // one row each, until `p`
    let text = press(&mut app, LARGE, "<Enter><Right>");
    assert!(text.contains(r#"42/chat,["SAY",{"to":"room 3""#) && !text.contains(r#""to": "room 3""#), "{text}");
    let text = press(&mut app, LARGE, "p");
    assert!(text.contains("messages in pretty format") && text.contains("p one row each"), "{text}");
    let last = row(&text, r#""to": "room 3","#);
    let lines: Vec<&str> = text.lines().skip(last - 4).take(10).collect();
    for (line, what) in
        lines.iter().zip(["  42/chat,", "  [", "    \"SAY\",", "    {", "      \"to\"", "      \"words\": ["])
    {
        assert!(line.contains(what), "{what:?} in {line:?}\n{text}");
    }
    assert!(row(&text, r#""to": "room 1","#) < row(&text, "  3  "), "each below its own row\n{text}");
    // the cursor marks the message's row, not all that is below it
    let marked = |app: &mut App| {
        let ground = app.theme.selected().bg.expect("a color");
        let mut term = Terminal::new(TestBackend::new(LARGE.0, LARGE.1)).unwrap();
        term.draw(|f| traffic_police_tui::ui::draw(f, app)).unwrap();
        let buf = term.backend().buffer();
        (0..LARGE.1).filter(|&y| buf[(LARGE.0 - 6, y)].bg == ground).count()
    };
    assert_eq!(marked(&mut app), 1);

    // a search finds what is in the lines, and Enter opens the message
    let text = press(&mut app, LARGE, "/room 1<Enter>");
    assert!(text.contains("search room 1 · 1 of 1"), "{text}");
    let text = press(&mut app, LARGE, "<Enter>");
    assert!(text.contains("message 1 · received text") && text.contains("p as sent"), "{text}");
    assert!(!text.contains(r#"["SAY",{"to""#), "{text}");
    // `p` there: as it was sent, and so is the next one that is opened
    let text = press(&mut app, LARGE, "p");
    assert!(
        text.contains(r#"42/chat,["SAY",{"to":"room 1","words":["a","b"]}]"#) && text.contains("p pretty"),
        "{text}"
    );
    let text = press(&mut app, LARGE, "<Esc>G<Enter>");
    assert!(text.contains("message 3 ·") && text.contains(r#"42/chat,["SAY",{"to":"room 3","#), "{text}");
    let text = press(&mut app, LARGE, "p");
    assert!(text.contains("p as sent") && !text.contains(r#"["SAY",{"to""#), "{text}");
    // `Y` copies what shows: the lines, or what was sent to the character (a tab is drawn as spaces)
    let sent = "42[\"SAY\",\t{\"n\":1}]\u{1e}";
    feed_more(&mut app, source, vec![message(4, sent.into())]);
    press(&mut app, LARGE, "<Esc>G<Enter>Y");
    assert_eq!(app.copied.as_deref(), Some("42\n[\n  \"SAY\",\n  {\n    \"n\": 1\n  }\n]"));
    press(&mut app, LARGE, "pY");
    assert_eq!(app.copied.as_deref(), Some(sent));
    press(&mut app, LARGE, "p<Esc>k");
    // one without JSON has one form
    let text = press(&mut app, LARGE, "k<Enter>p");
    assert!(text.contains("message 2 ·") && text.contains("nothing to format here"), "{text}");
    assert_eq!(app.overlay, Overlay::Decoded);
    let text = press(&mut app, LARGE, "<Esc>p");
    assert!(text.contains("messages on one row each") && !text.contains(r#""to": "room 3""#), "{text}");
}

/// A block cursor in the text of a socket's messages: from the start in one that is opened, and with
/// `v` in the list. It moves, selects and copies as Neovim's does.
#[test]
fn text_of_a_message_is_selected_with_vims_keys() {
    let message = |i: u64, text: String| {
        serde_json::json!({ "t": "ws", "ts": NS_PER_SEC + (100 + i) * NS_PER_MS, "txn": 1, "op": "text",
            "dir": "in", "size": text.len(), "text": text })
    };
    let event = |i: u64| format!(r#"42/chat,["SAY",{{"to":"room {i}","words":["a","b"],"n":{i}}}]"#);
    let mut app = empty_app();
    app.prefs.body_box = false;
    let source = feed(&mut app, "library", None, socket(1, "https://live.example.com/ws", "okhttp", 101));
    feed_more(&mut app, source, (1..=3).map(|i| message(i, event(i))).collect());
    let copied = |app: &mut App, keys: &str| {
        app.copied = None;
        press(app, LARGE, keys);
        app.copied.take().unwrap_or_else(|| panic!("{keys} copied nothing"))
    };

    // the popup of a message has it from the start
    press(&mut app, LARGE, "<Enter><Right>p");
    let text = press(&mut app, LARGE, "<Enter>");
    assert!(
        text.contains("hjkl move   v select   V select lines   yy copy the line   Y copy all   p as sent"),
        "{text}"
    );
    assert_eq!(copied(&mut app, "jjwyi\""), "SAY");
    assert_eq!(copied(&mut app, "jj0wvi\"y"), "to");
    assert_eq!(
        copied(&mut app, "yi{"),
        "    \"to\": \"room 3\",\n    \"words\": [\n      \"a\",\n      \"b\"\n    ],\n    \"n\": 3"
    );
    let text = press(&mut app, LARGE, "Vjj");
    assert!(text.contains("3 lines selected"), "{text}");
    assert!(text.contains("hjkl move   y copy   o other end"), "{text}");
    let text = press(&mut app, LARGE, "y");
    assert!(text.contains(" characters") && !text.contains("selected"), "{text}");
    assert!(app.copied.take().is_some_and(|c| c.lines().count() == 3));
    // Esc ends a selection, then the popup; what is no key of its own does nothing
    press(&mut app, LARGE, "vlx<Esc>");
    assert_eq!(app.overlay, Overlay::Decoded);
    let text = press(&mut app, LARGE, "y");
    assert!(text.contains("y then   y the line"), "{text}");
    press(&mut app, LARGE, "<Esc>");
    assert_eq!(app.overlay, Overlay::Decoded, "that took the y back");
    press(&mut app, LARGE, "<Esc>");
    assert_eq!(app.overlay, Overlay::None);

    // in the list `h` and `l` are the tabs', until `v` puts it on the message
    let text = press(&mut app, LARGE, "v");
    assert!(text.contains("yy copy the line   Y copy all   p one row each   Enter open   Esc end"), "{text}");
    assert_eq!(copied(&mut app, "yW"), "42/chat,", "where the message's text begins");
    assert_eq!(
        copied(&mut app, "jyi["),
        "  \"SAY\",\n  {\n    \"to\": \"room 3\",\n    \"words\": [\n      \"a\",\n      \"b\"\n    ],\n    \"n\": 3\n  }"
    );
    // as it is in the message: without the list's indent
    assert_eq!(copied(&mut app, "k0Vjjy"), "[\n  \"SAY\",\n  {");
    // up into the message before, over its last lines
    assert_eq!(copied(&mut app, "kkVky"), "  }\n]");
    // new messages do not move the view, nor the cursor
    let before = press(&mut app, LARGE, "");
    let at = before.lines().position(|l| l.contains("room 2")).expect("the second one");
    feed_more(&mut app, source, (4..=90).map(|i| message(i, event(i))).collect());
    let text = press(&mut app, LARGE, "");
    assert!(text.lines().nth(at).is_some_and(|l| l.contains("room 2")) && !text.contains("room 90"), "{text}");
    assert_eq!(copied(&mut app, "yy"), "  }");
    // `Y` has all of the message it is in, `Enter` opens that one
    let all = copied(&mut app, "Y");
    assert!(all.starts_with("42/chat,\n[\n  \"SAY\",") && all.ends_with("  }\n]") && all.contains("room 2"), "{all}");
    press(&mut app, LARGE, "p");
    assert_eq!(copied(&mut app, "Y"), event(2), "as it was sent, on one row");
    assert_eq!(copied(&mut app, "y$"), event(2));
    press(&mut app, LARGE, "p");
    let text = press(&mut app, LARGE, "<Enter>");
    assert!(text.contains("message 2 · received text"), "{text}");
    // Esc: the popup, then the cursor, and `G` follows again
    press(&mut app, LARGE, "<Esc><Esc>");
    let text = press(&mut app, LARGE, "");
    assert!(text.contains("v select text") && text.contains("G follow"), "{text}");
    press(&mut app, LARGE, "G");
    feed_more(&mut app, source, vec![message(91, event(91))]);
    assert!(press(&mut app, LARGE, "").contains("room 91"));
}

/// The same in a body, in the tab and in the box above it: a folded object is copied with what is in
/// it, and a line that is cut, or goes out of the box, whole.
#[test]
fn text_of_a_body_is_selected_with_vims_keys() {
    let copied = |app: &mut App, keys: &str| {
        app.copied = None;
        press(app, LARGE, keys);
        app.copied.take().unwrap_or_else(|| panic!("{keys} copied nothing\n{}", press(app, LARGE, "")))
    };
    for body_box in [false, true] {
        let mut app = app_at(40.0);
        app.prefs.body_box = body_box;
        let to = goto(&mut app, LARGE, path_is("/api/v1/sessions"));
        let text = press(&mut app, LARGE, &format!("{to}<Enter>{}", if body_box { "<S-Tab>" } else { "l" }));
        assert!(text.contains("select text"), "{text}");
        // to the body's first line: the response's head is above it in the tab
        press(&mut app, LARGE, "/features<Enter>v");
        let text = press(&mut app, LARGE, "");
        assert_eq!(copied(&mut app, "yi\""), "features", "the cursor is where the search was\n{text}");
        let whole = copied(&mut app, "f{yi{");
        assert!(whole.lines().count() > 2 && whole.lines().all(|l| l.starts_with("      ")), "{whole}");
        // Enter folds what the cursor is on; one line then, copied with all that is in it
        // (the copying took it to the start of what was copied, as Neovim does)
        let text = press(&mut app, LARGE, "k<Enter>");
        assert!(text.contains("…}"), "{text}");
        let folded = copied(&mut app, "yy");
        assert!(folded.starts_with("    \"features\": {\n") && folded.contains(&whole), "{folded}");
        assert!(!folded.contains('…'), "{folded}");
        // all of the body
        let all = copied(&mut app, "Y");
        let json: serde_json::Value = serde_json::from_str(&all).unwrap_or_else(|e| panic!("{e}: {all}"));
        assert!(json["config"]["features"].is_object(), "{all}");
        // `h` and `l` are the tabs' again after Esc
        let tab = (app.detail.tab, app.explorer.tab);
        press(&mut app, LARGE, "l");
        assert_eq!((app.detail.tab, app.explorer.tab), tab, "the cursor moved");
        press(&mut app, LARGE, "<Esc>l");
        assert_ne!((app.detail.tab, app.explorer.tab), tab, "the tab changed");
    }
}

/// What the list leaves out of a long message (lines past its 200th, the end of a very long one) is
/// copied all the same, wrapped or not.
#[test]
fn a_long_message_is_copied_whole() {
    let message = |i: u64, text: &str| {
        serde_json::json!({ "t": "ws", "ts": NS_PER_SEC + (100 + i) * NS_PER_MS, "txn": 1, "op": "text",
            "dir": "in", "size": text.len(), "text": text })
    };
    let image = "x".repeat(30_000);
    let items = (0..500).map(|i| format!("\"item {i:03}\"")).collect::<Vec<_>>().join(",");
    let long = format!(r#"{{"image":"{image}","items":[{items}]}}"#);
    let plain = format!("plain {}", "y".repeat(5_000));
    for wrap in [true, false] {
        let mut app = empty_app();
        (app.prefs.body_box, app.prefs.wrap) = (false, wrap);
        let source = feed(&mut app, "library", None, socket(1, "https://live.example.com/ws", "okhttp", 101));
        feed_more(&mut app, source, vec![message(1, &plain), message(2, &long), message(3, "last")]);
        let copied = |app: &mut App, keys: &str| {
            app.copied = None;
            press(app, MEDIUM, keys);
            app.copied.take().unwrap_or_else(|| panic!("{keys} copied nothing"))
        };
        // to the end of a line that is cut there: all of it
        press(&mut app, MEDIUM, "<Enter><Right>pkv");
        assert_eq!(copied(&mut app, "jyy"), format!("  \"image\": \"{image}\","), "wrap = {wrap}");
        assert_eq!(copied(&mut app, "^y$"), format!("\"image\": \"{image}\","), "wrap = {wrap}");
        // over the last line, which says that there is more
        let all = copied(&mut app, "kkjVGky");
        assert_eq!(serde_json::from_str::<serde_json::Value>(&all).unwrap()["items"][499], "item 499", "wrap = {wrap}");
        // a row that shows a message's start only, up to its `…` or past it
        let text = press(&mut app, MEDIUM, "<Esc>pgv");
        assert!(text.contains("plain yyyy"), "{text}");
        let row = traffic_police_tui::detail::build_doc(&mut app).len() - 3;
        press(&mut app, MEDIUM, &format!("<Esc>{}v", "j".repeat(row)));
        assert_eq!(copied(&mut app, "y$"), plain, "wrap = {wrap}");
        assert_eq!(copied(&mut app, "yw"), "plain ", "wrap = {wrap}");
    }
}

/// Drawn over a text, the mouse selects it; twice at the same place, the word.
#[test]
fn the_mouse_selects_text() {
    let down = MouseEventKind::Down(MouseButton::Left);
    let (drag, up) = (MouseEventKind::Drag(MouseButton::Left), MouseEventKind::Up(MouseButton::Left));
    // where a text begins on the screen, in the last row that has it
    let find = |text: &str, what: &str| -> (u16, u16) {
        let found = text.lines().enumerate().filter_map(|(y, l)| l.find(what).map(|b| (l[..b].chars().count(), y)));
        let (x, y) = found.last().unwrap_or_else(|| panic!("no {what:?} in\n{text}"));
        (x as u16, y as u16)
    };
    for body_box in [false, true] {
        let mut app = empty_app();
        app.prefs.body_box = body_box;
        let source = feed(&mut app, "library", None, socket(1, "https://live.example.com/ws", "okhttp", 101));
        let say = r#"{"to":"room one","from":"me"}"#;
        let message = |i: u64| {
            serde_json::json!({ "t": "ws", "ts": NS_PER_SEC + (100 + i) * NS_PER_MS, "txn": 1, "op": "text",
                "dir": "in", "size": say.len(), "text": say })
        };
        feed_more(&mut app, source, vec![message(1), message(2)]);
        let open = if body_box { "<Enter>p" } else { "<Enter><Right>p" };
        let text = press(&mut app, LARGE, open);
        // pressed and let go is a click, as before
        let (x, y) = find(&text, "room one");
        click(&mut app, x + 6, y);
        let text = press(&mut app, LARGE, "");
        assert!(!text.contains("Y copy all") && text.contains("select text"), "{text}");
        // drawn from there over the word
        app.handle_mouse(mouse(down, x, y));
        app.handle_mouse(mouse(drag, x + 1, y));
        app.handle_mouse(mouse(drag, x + 3, y));
        app.handle_mouse(mouse(up, x + 3, y));
        let text = press(&mut app, LARGE, "");
        assert!(text.contains("y copy   o other end"), "{text}");
        press(&mut app, LARGE, "y");
        assert_eq!(app.copied.take().as_deref(), Some("room"), "body_box = {body_box}");
        // with the cursor there a click puts it, and a double click takes the word
        let (x, y) = find(&text, "from");
        click(&mut app, x + 1, y);
        click(&mut app, x + 1, y);
        press(&mut app, LARGE, "y");
        assert_eq!(app.copied.take().as_deref(), Some("from"), "body_box = {body_box}");
        // in the popup too, down over two lines; a click outside closes it
        let text = press(&mut app, LARGE, "<Enter>");
        assert_eq!(app.overlay, Overlay::Decoded, "{text}");
        let area = app.decoded.as_ref().expect("the popup").area;
        let (x, y) = (area.x + 2, area.y + 1);
        app.handle_mouse(mouse(down, x, y));
        app.handle_mouse(mouse(drag, x + 5, y + 1));
        app.handle_mouse(mouse(up, x + 5, y + 1));
        press(&mut app, LARGE, "y");
        assert_eq!(app.copied.take().as_deref(), Some("\"to\": \"room one\",\n  \"from\""), "body_box = {body_box}");
        click(&mut app, 2, 3);
        assert_eq!(app.overlay, Overlay::None);
    }
}

/// A long message in pretty format: the list shows its first 200 lines, each cut where it is very
/// long, `j` goes through it, and a new one is still followed.
#[test]
fn a_long_message_in_pretty_format_is_read_with_j() {
    let message = |i: u64, text: String| {
        serde_json::json!({ "t": "ws", "ts": NS_PER_SEC + (100 + i) * NS_PER_MS, "txn": 1, "op": "text",
            "dir": "out", "size": text.len(), "text": text })
    };
    let items = (0..500).map(|i| format!("\"item {i:03}\"")).collect::<Vec<_>>().join(",");
    let long = format!(r#"{{"image":"{}","items":[{items}]}}"#, "x".repeat(100_000));
    for wrap in [true, false] {
        let mut app = empty_app();
        (app.prefs.body_box, app.prefs.wrap) = (false, wrap);
        let source = feed(&mut app, "library", None, socket(1, "https://live.example.com/ws", "okhttp", 101));
        feed_more(&mut app, source, vec![message(1, "first".into()), message(2, long.clone())]);
        // from its start, also when it is the newest
        let text = press(&mut app, MEDIUM, "<Enter><Right>p");
        assert!(text.contains(r#""image": "xxxx"#) && !text.contains("first") && text.contains(" 2/2 "), "{text}");
        assert!(wrap || text.contains(r#""item 003""#), "{text}");
        let text = press(&mut app, MEDIUM, &"j".repeat(60));
        assert!(text.contains(r#""item 0"#) && !text.contains("xxxx") && text.contains(" 2/2 "), "{text}");
        assert!(!text.contains("item 180"), "{text}");
        // still on the newest: the next one shows when it comes
        feed_more(&mut app, source, vec![message(3, r#"{"next":1}"#.into())]);
        let text = press(&mut app, MEDIUM, "");
        assert!(text.contains(r#""next": 1"#) && text.contains(" 3/3 "), "{text}");
        assert!(text.contains("… Enter shows all of it") && text.contains("item 19"), "{text}");
        assert!(!text.contains("item 499"), "{text}");
        // in the popup it is all there
        let text = press(&mut app, MEDIUM, "k<Enter>G");
        assert!(text.contains("message 2 ·") && text.contains("item 499"), "{text}");
    }
}

/// The body box shows its messages in pretty format too, with the same key.
#[test]
fn the_body_box_shows_messages_in_pretty_format_too() {
    let message = |i: u64| {
        let text = format!(r#"42["SAY",{{"to":"room {i}"}}]"#);
        serde_json::json!({ "t": "ws", "ts": NS_PER_SEC + (100 + i) * NS_PER_MS, "txn": 1, "op": "text",
            "dir": "in", "size": text.len(), "text": text })
    };
    let mut app = empty_app();
    let source = feed(&mut app, "library", None, socket(1, "https://live.example.com/ws", "okhttp", 101));
    feed_more(&mut app, source, (1..=5).map(message).collect());
    let text = press(&mut app, LARGE, "<Enter><S-Tab>");
    assert_eq!(app.focus, Focus::Preview);
    assert!(text.contains(r#"42["SAY",{"to":"room 5"}]"#) && text.contains("p pretty"), "{text}");
    let text = press(&mut app, LARGE, "p");
    assert!(text.contains(r#""to": "room 5""#) && text.contains("p one row each"), "{text}");
    // still at the newest, and its next one is followed
    feed_more(&mut app, source, vec![message(6)]);
    let text = press(&mut app, LARGE, "");
    assert!(text.contains(r#""to": "room 6""#), "{text}");
    let text = press(&mut app, LARGE, "p");
    assert!(text.contains(r#"42["SAY",{"to":"room 6"}]"#), "{text}");
}

/// A long message wraps in the box as it does in the Response tab, and every row of it is its own.
#[test]
fn a_long_message_wraps_in_the_body_box() {
    let mut app = empty_app();
    let source = feed(&mut app, "library", None, socket(1, "https://live.example.com/ws", "okhttp", 101));
    let words = |n: usize| (0..n).map(|i| format!("word{i:02}")).collect::<Vec<_>>().join(" ");
    let text = |i: u64, text: String| {
        serde_json::json!({ "t": "ws", "ts": NS_PER_SEC + (100 + i) * NS_PER_MS, "txn": 1, "op": "text",
            "dir": "in", "size": text.len(), "text": text })
    };
    feed_more(&mut app, source, vec![text(1, words(30)), text(2, "the next one".into())]);
    press(&mut app, LARGE, "<Enter>");
    let rows = |app: &App, i: usize| {
        (0..LARGE.1).filter(|&y| (0..LARGE.0).any(|x| app.hits.at(x, y) == Some(Target::ExplorerLine(i)))).count()
    };
    assert!(rows(&app, 0) >= 3 && rows(&app, 1) == 1, "{} and {} rows", rows(&app, 0), rows(&app, 1));
    let shown = press(&mut app, LARGE, "");
    assert!(shown.contains("word00") && shown.contains("word29") && shown.contains("the next one"), "{shown}");
    app.prefs.wrap = false;
    let shown = press(&mut app, LARGE, "");
    assert_eq!((rows(&app, 0), rows(&app, 1)), (1, 1), "{shown}");
    assert!(shown.contains("word00") && !shown.contains("word29"), "{shown}");
}

/// A handshake that the server refused is a response as any other, with its body in both boxes.
/// (Until 0.5.3 the Response tab listed its messages, none, in the body's place.)
#[test]
fn a_refused_websocket_shows_its_body() {
    let mut app = empty_app();
    let mut messages = socket(1, "https://live.example.com/ws", "okhttp", 403);
    messages.push(serde_json::json!({ "t": "done", "ts": 2 * NS_PER_SEC, "txn": 1 }));
    let source = feed(&mut app, "library", None, messages);
    let key = traffic_police_core::model::TxnKey { source, txn: 1 };
    let (at, bytes) = (NS_PER_SEC + 30 * NS_PER_MS, bytes::Bytes::from_static(b"{\"error\":\"no token\"}"));
    let (dir, len) = (traffic_police_proto::BodyDir::Response, bytes.len() as u64);
    app.ingest(vec![
        traffic_police_core::SessionEvent::Body { key, dir, at, offset: 0, bytes },
        traffic_police_core::SessionEvent::BodyEnd {
            key,
            dir,
            at,
            total: len,
            captured: len,
            state: "complete".into(),
            decoded: false,
        },
    ]);
    let text = press(&mut app, LARGE, "<Enter>");
    assert!(text.contains(" Response body ") && !text.contains(" Messages "), "{text}");
    assert!(text.contains("Response size") && !text.contains("the messages are on"), "{text}");
    assert_eq!(text.matches("\"no token\"").count(), 1, "in the box\n{text}");
    let text = press(&mut app, LARGE, "l");
    assert_eq!(text.matches("\"no token\"").count(), 2, "and in the Response tab\n{text}");
    assert!(!text.contains("Messages ("), "{text}");
}

/// Of a WebSocket that the app's Dart code opened only the handshake is known: it says so, and
/// not that nothing was sent.
#[test]
fn a_dart_websocket_says_that_its_messages_are_not_captured() {
    let mut app = empty_app();
    let mut messages = socket(1, "https://live.example.com/ws", "dart:io", 101);
    messages.push(serde_json::json!({ "t": "done", "ts": 2 * NS_PER_SEC, "txn": 1 }));
    feed(&mut app, "flutter", None, messages);
    let says = "messages not captured: Dart tells only of a socket's handshake";
    let text = press(&mut app, LARGE, "<Enter>");
    assert_eq!(text.matches(says).count(), 2, "in the box and the Overview\n{text}");
    assert!(!text.contains("0 sent") && !text.contains("no messages"), "{text}");
    let text = press(&mut app, LARGE, "l");
    assert_eq!(text.matches(says).count(), 2, "in the box and the Response tab\n{text}");
}

/// Where a request of the app's Flutter code or of a web page came from, what became of a body
/// that the page let go, and that no rule changes it.
#[test]
fn requests_of_the_other_sides_say_what_they_are() {
    let mut app = app_with_sides();
    let open = |app: &mut App, path: &'static str, tab: &str| {
        let to = goto(app, LARGE, path_is(path));
        press(app, LARGE, &format!("{to}<Enter>{tab}"))
    };
    let text = open(&mut app, "/v1/items", "");
    assert!(text.contains("isolate main") && text.contains("id 77 · Dart code"), "{text}");
    let text = press(&mut app, LARGE, "<Esc>");
    assert!(!text.contains("id 77"), "{text}");
    let text = open(&mut app, "/session", "");
    assert!(text.contains("page  id 1 · web page"), "{text}");
    assert!(text.contains("the page no longer had this body when it was read"), "{text}");
    press(&mut app, LARGE, "<Esc>");

    let (dir, _) = with_rules(&mut app, "sides", "");
    for (path, whose) in [("/v1/items", "Flutter (Dart) code"), ("/session", "web pages")] {
        let to = goto(&mut app, LARGE, path_is(path));
        press(&mut app, LARGE, &format!("{to}r"));
        let said = app.current_message().map(str::to_string);
        assert_eq!(
            said,
            Some(format!("rules do not reach the app's {whose}, only its Java and Kotlin code")),
            "{path}"
        );
        press(&mut app, LARGE, "<Esc>1");
    }
    let _ = std::fs::remove_dir_all(dir);
}
