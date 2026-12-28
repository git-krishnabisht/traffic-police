//! Drawing: layout and every widget except the detail tabs (ARCHITECTURE.md §5.8).

use std::collections::HashMap;
use std::ops::Range;
use std::time::Instant;

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols::Marker;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Axis, Block, BorderType, Chart, Dataset, GraphType, Paragraph, Widget, Wrap};
use traffic_police_core::backend::ConnectionStatus;
use traffic_police_core::event::MarkerKind;
use traffic_police_core::fmt::{self, NS_PER_MS, NS_PER_SEC, Ts};
use traffic_police_core::model::{Transaction, TxnIdx};
use traffic_police_core::phases::Segments;
use traffic_police_core::rows::{Column, Row, RowModel, Sort};
use traffic_police_core::store::{GraphSource, SessionStore};
use traffic_police_proto::msg::{Rule, RulesAck};

use crate::actions::Action;
use crate::app::{App, Bar, Focus, Overlay, Tab, Target, View};
use crate::caret::Caret;
use crate::cells::{cols, draw_line, pad, right, truncate, truncate_middle, truncate_start};
use crate::graph::{self, GraphLayout, GraphStyle, Grow};
use crate::input;
use crate::theme::Theme;
use crate::{detail, dialog};

pub const MIN_WIDTH: u16 = 100;
pub const MIN_HEIGHT: u16 = 30;
/// Below this width the detail pane covers the list instead of sitting beside it.
pub const SIDE_BY_SIDE_WIDTH: u16 = 140;

pub fn draw(f: &mut Frame, app: &mut App) {
    let area = f.area();
    app.area = area;
    app.hits.clear();
    app.refresh();
    if area.width < MIN_WIDTH || area.height < MIN_HEIGHT {
        too_small(app, area, f.buffer_mut());
        return;
    }
    // header · Network box · Requests (and Detail) boxes · key hints
    let network_h = match app.prefs.graph_height {
        // [ui] graph_height = 0: no graph
        Some(0) => 0,
        Some(h) => h.min(area.height / 2) + 2,
        None => (area.height / 4).clamp(8, 14) + 2,
    };
    let header = Rect { height: 1, ..area };
    let network = Rect { y: area.y + 1, height: network_h, ..area };
    let footer = Rect { y: area.y + area.height - 1, height: 1, ..area };
    // the boxes below the graph start `[ui] gap` rows after it
    let above = if network_h > 0 { network_h + gap_rows(app) } else { 0 };
    let main = Rect { y: network.y + above, height: area.height.saturating_sub(above + 2), ..area };
    let buf = f.buffer_mut();
    draw_header(app, header, buf);
    if network_h > 0 {
        draw_graph(app, network, buf);
    }
    draw_main(app, main, buf);
    // where a field that is typed into (the rule form's) has the terminal's cursor
    let typing = app.cursor_position.take();
    match app.overlay {
        Overlay::None => {}
        Overlay::Filter | Overlay::LogFilter | Overlay::Search | Overlay::Jq | Overlay::Prompt => {
            return draw_input_bar(f, app, footer);
        }
        Overlay::Help => dialog::draw_help(app, area, buf),
        Overlay::Columns { cursor } => dialog::draw_columns(app, area, buf, cursor),
        Overlay::ConfirmClear | Overlay::ConfirmDiscard | Overlay::ConfirmClearLogs | Overlay::ConfirmDetach => {
            dialog::draw_question(app, area, buf)
        }
        Overlay::Apps => crate::apps::draw(app, area, buf),
        Overlay::Menu => dialog::draw_menu(app, area, buf),
        Overlay::Diff => crate::diffview::draw(app, area, buf),
        Overlay::Decoded => crate::values::draw(app, area, buf),
        Overlay::Palette => crate::palette::draw(f, app, area),
    }
    // after the box over the screen: its keys are here, and they depend on what shows of it
    draw_footer(app, footer, f.buffer_mut());
    if let Some((x, y)) = typing
        && app.overlay == Overlay::None
    {
        f.set_cursor_position((x, y));
    }
}

/// Blank rows between boxes one above the other (`[ui] gap`).
fn gap_rows(app: &App) -> u16 {
    app.prefs.gap
}

/// Blank columns between boxes side by side: twice the rows and one more, since a terminal cell
/// is about twice as tall as it is wide, so the space between any two boxes looks the same (with
/// no blank row, the borders of boxes one above the other are a row apart, and a column is half
/// that).
fn gap_cols(app: &App) -> u16 {
    app.prefs.gap * 2 + 1
}

/// A box (`[ui] borders`: rounded unless set), its border highlighted when the panel has focus.
/// Returns where its text goes: inside the border, with a column of air on both sides.
pub(crate) fn panel(buf: &mut Buffer, r: Rect, focused: bool, t: &Theme) -> Rect {
    Block::bordered().border_type(t.borders).border_style(t.border(focused)).render(r, buf);
    Rect { x: r.x + 2, y: r.y + 1, width: r.width.saturating_sub(4), height: r.height.saturating_sub(2) }
}

/// Labels on a panel's border: left-aligned after the corner (`╭─ label ─`), or right-aligned
/// before the other corner. Each label gets a space on both sides; labels that do not fit are
/// dropped. Returns where each label went, for mouse targets.
pub(crate) fn border_labels(buf: &mut Buffer, r: Rect, y: u16, right: bool, labels: Vec<Vec<Span<'_>>>) -> Vec<Rect> {
    let widths: Vec<u16> = labels.iter().map(|l| l.iter().map(|s| cols(&s.content) as u16).sum::<u16>() + 2).collect();
    let room = r.width.saturating_sub(4);
    let mut used = 0u16;
    let mut n = 0;
    for w in &widths {
        if used + w + u16::from(n > 0) > room {
            break;
        }
        used += w + u16::from(n > 0);
        n += 1;
    }
    let mut x = if right { r.x + r.width - 2 - used } else { r.x + 2 };
    let mut out = Vec::with_capacity(n);
    for (i, spans) in labels.into_iter().take(n).enumerate() {
        let w = widths[i];
        let mut padded = vec![Span::raw(" ")];
        padded.extend(spans);
        padded.push(Span::raw(" "));
        text(buf, x, y, w, padded);
        out.push(Rect { x, y, width: w, height: 1 });
        x += w + 1;
    }
    out
}

/// A note at the right end of a border, past the labels on its left: the first of `notes` (from
/// the longest to the shortest) that fits. Returns where it went.
pub(crate) fn border_note(
    buf: &mut Buffer,
    r: Rect,
    y: u16,
    left: &[Rect],
    notes: impl IntoIterator<Item = Vec<Span<'static>>>,
) -> Option<Rect> {
    let from = left.last().map_or(r.x, |l| l.x + l.width);
    let room = Rect { x: from, width: (r.x + r.width).saturating_sub(from), ..r };
    notes
        .into_iter()
        .filter(|n| !n.is_empty())
        .find_map(|n| border_labels(buf, room, y, true, vec![n]).first().copied())
}

/// Where a scrolled box is: the part of its right border beside what shows is drawn heavier.
/// `shown` is that part of the whole, from 0 to 1; nothing is drawn when all of it shows. It is
/// at the bottom only when the end shows.
pub(crate) fn scroll_bar(buf: &mut Buffer, r: Rect, t: &Theme, focused: bool, shown: Range<f64>) {
    let rows = r.height.saturating_sub(2);
    if rows == 0 || r.width == 0 || (shown.start <= 0.0 && shown.end >= 1.0) {
        return;
    }
    let part = (shown.end - shown.start).clamp(0.0, 1.0);
    let size = ((part * f64::from(rows)).round() as u16).clamp(1, rows);
    let room = rows - size;
    let at = match shown.end >= 1.0 {
        true => room,
        false => ((shown.start / (1.0 - part) * f64::from(room)) as u16).min(room),
    };
    let thumb = if matches!(t.borders, BorderType::Double | BorderType::Thick) { "█" } else { "┃" };
    for y in r.y + 1 + at..r.y + 1 + at + size {
        if let Some(c) = buf.cell_mut((r.x + r.width - 1, y)) {
            c.set_symbol(thumb).set_style(t.border(focused));
        }
    }
}

/// One row of a box, from border to border: `r` is where its text goes ([`panel`]).
pub(crate) fn whole_row(r: Rect, y: u16) -> Rect {
    Rect { x: r.x.saturating_sub(1), y, width: r.width + 2, height: 1 }
}

/// The ground of one row of a box ([`whole_row`]).
pub(crate) fn row_ground(buf: &mut Buffer, r: Rect, y: u16, style: Style) {
    fill(buf, whole_row(r, y), style);
}

pub(crate) fn fill(buf: &mut Buffer, r: Rect, style: Style) {
    for y in r.y..r.y + r.height {
        for x in r.x..r.x + r.width {
            if let Some(c) = buf.cell_mut((x, y)) {
                c.set_symbol(" ").set_style(style);
            }
        }
    }
}

pub(crate) fn text(buf: &mut Buffer, x: u16, y: u16, width: u16, spans: Vec<Span<'_>>) {
    draw_line(buf, x, y, width, &Line::from(spans), Style::default());
}

/// Text at the right end of a row, a column before its edge.
fn right_text(buf: &mut Buffer, r: Rect, y: u16, spans: Vec<Span<'_>>) {
    let w: u16 = spans.iter().map(|s| cols(&s.content) as u16).sum();
    let x = (r.x + r.width).saturating_sub(w + 1).max(r.x);
    text(buf, x, y, w, spans);
}

fn too_small(app: &App, area: Rect, buf: &mut Buffer) {
    let msg = format!(
        "traffic-police needs a terminal of at least {MIN_WIDTH}×{MIN_HEIGHT} (this one is {}×{})",
        area.width, area.height
    );
    let w = (cols(&msg) as u16).min(area.width);
    let x = area.x + (area.width - w) / 2;
    let y = area.y + area.height / 2;
    text(buf, x, y, w, vec![Span::styled(msg, app.theme.warn())]);
}

// --- header ------------------------------------------------------------------------------------

/// What a part of an app is called ([`traffic_police_core::model::SourceInfo::part_of`]).
fn part_name(mode: &str) -> &str {
    match mode {
        "flutter" => "Dart",
        "webview" => "WebView",
        other => other,
    }
}

fn draw_header(app: &App, r: Rect, buf: &mut Buffer) {
    let t = &app.theme;
    let store = app.view_store();
    let width = usize::from(r.width);
    let width_of = |v: &[Span]| v.iter().map(|s| cols(&s.content)).sum::<usize>();
    let mut spans = vec![Span::styled(" traffic-police ", t.title().add_modifier(Modifier::REVERSED))];
    if store.current_source().is_some() || app.connection.is_none() {
        spans.push(Span::raw(" "));
    }
    // where the device's name is, which makes room for why the app is not captured
    let mut device = None;
    match store.current_source() {
        Some(s) => {
            device = Some(spans.len()..spans.len() + 2);
            spans.push(Span::styled(s.device_label.clone(), t.text()));
            spans.push(Span::raw("  "));
            spans.push(Span::styled(s.process.clone(), t.title()));
            // (a HAR from another tool has no process, and the one of an app that exited is gone)
            let gone = app.connection.is_some() && s.ended.is_some();
            if !gone && (s.pid != 0 || s.mode != "har") {
                spans.push(Span::styled(format!("  pid {}", s.pid), t.dim()));
            }
            // how it is captured, and what else is read of it (library mode alone says nothing)
            let mut parts: Vec<&str> = store.parts(s).map(|p| part_name(&p.mode)).collect();
            parts.sort_unstable();
            if !gone && (s.mode == "attach" || !parts.is_empty()) {
                parts.insert(0, &s.mode);
                spans.push(Span::styled(format!("  {}", parts.join(" · ")), t.dim()));
            }
            // the apps attached beside this one, whose capture goes on too
            match app.attached.len() {
                0 | 1 => {}
                2 => spans.push(Span::styled("  +1 app", t.accent())),
                n => spans.push(Span::styled(format!("  +{} apps", n - 1), t.accent())),
            }
        }
        None if app.connection.is_none() => spans.push(Span::styled("waiting for the app…", t.dim())),
        None => {}
    }
    spans.push(Span::raw("  "));
    let (state, note) = app.state();
    spans.push(state.span(t));
    if let Some(note) = note {
        // two columns before it, and one at the edge
        let room = |v: &[Span]| width.saturating_sub(width_of(v) + 3);
        if app.replay.is_none()
            && cols(note) > room(&spans)
            && let Some(device) = device
        {
            spans.drain(device);
        }
        let note = truncate(note, room(&spans));
        if note.chars().count() > 1 {
            spans.push(Span::styled(format!("  {note}"), t.dim()));
        }
    }
    if let Some(rules) = &app.rules {
        let n = rules.rules.iter().filter(|r| r.enabled).count();
        let badge = format!("  ✎ {n} rule{} active", if n == 1 { "" } else { "s" });
        if n > 0 && width_of(&spans) + cols(&badge) < width {
            spans.push(Span::styled(badge, t.marker()));
        }
    }
    let used = width_of(&spans);
    text(buf, r.x, r.y, r.width, spans);
    // totals, as far as they fit
    let st = store.stats();
    let mut totals = vec![
        Span::styled(crate::apps::requests(store.len()), t.text()),
        Span::styled(format!(" · {} in", fmt::bytes(st.bytes_in)), t.dim()),
        Span::styled(format!(" · {} out", fmt::bytes(st.bytes_out)), t.dim()),
    ];
    if st.failed > 0 {
        totals.push(Span::styled(format!(" · {} failed", st.failed), t.error()));
    }
    if st.dropped_events > 0 {
        totals.push(Span::styled(format!(" · {} dropped", st.dropped_events), t.warn()));
    }
    while !totals.is_empty() && used + width_of(&totals) + 3 > width {
        totals.pop();
    }
    right_text(buf, r, r.y, totals);
}

// --- graph -------------------------------------------------------------------------------------

/// The columns of the graph's scale, before the plot.
const GUTTER: u16 = 9;
/// The zero line between the halves of the mirror layout (the markers' `┊`, lying down).
const ZERO_LINE: &str = "┄";

fn tick_step(span: u64, width: u16) -> u64 {
    const STEPS: [u64; 17] = [
        100 * NS_PER_MS,
        200 * NS_PER_MS,
        500 * NS_PER_MS,
        NS_PER_SEC,
        2 * NS_PER_SEC,
        5 * NS_PER_SEC,
        10 * NS_PER_SEC,
        15 * NS_PER_SEC,
        30 * NS_PER_SEC,
        60 * NS_PER_SEC,
        120 * NS_PER_SEC,
        300 * NS_PER_SEC,
        600 * NS_PER_SEC,
        900 * NS_PER_SEC,
        1800 * NS_PER_SEC,
        3600 * NS_PER_SEC,
        4 * 3600 * NS_PER_SEC,
    ];
    let min_gap = 16.0;
    STEPS
        .iter()
        .copied()
        .find(|&s| f64::from(width) * s as f64 / span.max(1) as f64 >= min_gap)
        .unwrap_or(*STEPS.last().expect("non-empty"))
}

/// `mm:ss.mmm` since the session started, or the wall-clock time of day (`t` toggles).
fn time_label(app: &App, ts: Ts) -> String {
    let store = app.view_store();
    if app.wall_labels
        && let Some(w) = store.wall_ms(ts)
    {
        return fmt::wall_clock(w);
    }
    fmt::offset(ts.saturating_sub(store.origin()))
}

/// Draw time-axis labels for `[left, right)` across `r` (one row).
fn draw_axis(app: &App, r: Rect, left: Ts, right: Ts, buf: &mut Buffer) {
    let span = right.saturating_sub(left).max(1);
    let tick = tick_step(span, r.width);
    let origin = app.view_store().origin();
    let first = left.saturating_sub(origin).div_ceil(tick) * tick + origin;
    let mut t = first;
    let mut last_end = r.x;
    while t < right {
        let x = r.x + ((t - left) as f64 / span as f64 * f64::from(r.width)) as u16;
        let label = time_label(app, t);
        let w = cols(&label) as u16;
        if x >= last_end && x + w <= r.x + r.width {
            text(buf, x, r.y, w, vec![Span::styled(label, app.theme.dim())]);
            last_end = x + w + 2;
        }
        t += tick;
    }
}

fn draw_graph(app: &mut App, panel_r: Rect, buf: &mut Buffer) {
    let t = app.theme.clone();
    let focused = app.focus == Focus::Graph;
    let r = panel(buf, panel_r, focused, &t);
    let (_, right) = app.graph_window();
    app.hits.add(panel_r, Target::Pane(Focus::Graph));
    let plot =
        Rect { x: r.x + GUTTER, y: r.y, width: r.width.saturating_sub(GUTTER), height: r.height.saturating_sub(1) };
    // without colors the solid areas would be one white mass: curves instead
    let style = if t.mono() && app.graph_style == GraphStyle::Smooth { GraphStyle::Curves } else { app.graph_style };
    // the braille styles resolve two values per cell; the others one per column
    let per_cell = if matches!(style, GraphStyle::Curves | GraphStyle::Braille) { 2 } else { 1 };
    // the solid areas' edges and the curves are smoothed over the window
    let smoothed = matches!(style, GraphStyle::Smooth | GraphStyle::Curves);
    let n = (plot.width as usize * per_cell).max(2);
    // Columns are fixed slices of time and the window ends on one: a window ending anywhere
    // would re-slice the traffic every frame, and the shapes would wobble as they scroll. The
    // slices come from the zoom, not the window: before the app's first event the window is
    // empty (it ends at 0), its slices would be a nanosecond wide, and the smoothing would reach
    // across hundreds of millions of them. A window cut short at 0 shows the zoom's first stretch.
    let bucket_ns = (app.graph.span / n as u64).max(1);
    let right = (right / bucket_ns * bucket_ns).max(bucket_ns * n as u64);
    let left = right - bucket_ns * n as u64;
    app.graph.drawn = Some((left, right));
    // no line before the session started or after "now"
    let origin = app.view_store().origin();
    let now = app.now();
    let shown = |i: usize| {
        let t = left + i as u64 * bucket_ns + bucket_ns / 2;
        t >= origin && t <= now
    };
    let traffic = app.view_store().traffic();
    let (source, rx, tx, lead_in) = if smoothed {
        // smoothing reaches past the window's ends: take the traffic there too, so a shape
        // stays the same while it scrolls through
        let tick = graph::TICK_NS as f64 / bucket_ns as f64;
        let k = graph::smoothing_ticks(app.graph_smoothing);
        let reach = graph::smooth_reach(tick, k, true);
        let from = left.saturating_sub(reach as u64 * bucket_ns);
        let lead = ((left - from) / bucket_ns) as usize;
        let b = traffic.buckets(app.graph_source, from, right + reach as u64 * bucket_ns, lead + n + reach);
        let spiky = b.source == GraphSource::Captured;
        let (rx, tx) = (graph::smooth(&b.rx, tick, k, spiky), graph::smooth(&b.tx, tick, k, spiky));
        // the column before the window too: the line comes in from there as it scrolls
        let lead_in = lead.checked_sub(1).filter(|_| left - bucket_ns / 2 >= origin).map(|i| (rx[i], tx[i]));
        (b.source, rx[lead..lead + n].to_vec(), tx[lead..lead + n].to_vec(), lead_in)
    } else {
        let b = traffic.buckets(app.graph_source, left, right, n);
        (b.source, b.rx, b.tx, None)
    };
    // The layout: receiving above a zero line and sending below it, each half on its own scale
    // (mirror), or both above one baseline on one scale (overlay). The mirror needs a row for
    // the zero line and one for each half.
    let mirror = app.graph_layout == GraphLayout::Mirror && plot.height >= 3;
    let peak = |v: &[f64]| (0..n).filter(|&i| shown(i)).map(|i| v[i]).fold(0.0, f64::max);
    let (rx_peak, tx_peak) = (peak(&rx), peak(&tx));
    // tests draw at a fixed time: no easing
    let fixed_time = app.now_override.is_some();
    let next = |scale: Option<graph::Scale>, max: f64| match scale {
        Some(s) if !fixed_time => s.next(max, Instant::now()),
        _ => graph::Scale::new(max, Instant::now()),
    };
    let scale = next(app.graph.scale, if mirror { rx_peak } else { rx_peak.max(tx_peak) });
    app.graph.scale = Some(scale);
    app.graph.send_scale = mirror.then(|| next(app.graph.send_scale, tx_peak));
    let ymax = scale.shown;
    let tx_ymax = app.graph.send_scale.map_or(ymax, |s| s.shown);
    // the halves of the mirror layout, either side of the zero line's row (the same whole plot
    // for both series in the overlay)
    let zero_row = plot.y + plot.height / 2;
    let (upper, lower) = if mirror {
        (
            Rect { height: zero_row - plot.y, ..plot },
            Rect { y: zero_row + 1, height: plot.y + plot.height - zero_row - 1, ..plot },
        )
    } else {
        (plot, plot)
    };
    let tx_grow = if mirror { Grow::Down } else { Grow::Up };
    // border: title and source on the left, the legend on the right, notes at the bottom
    let title_style =
        if focused { t.accent().add_modifier(Modifier::BOLD) } else { t.title().add_modifier(Modifier::BOLD) };
    let src = if source == app.graph_source {
        app.graph_source.label().to_string()
    } else {
        format!("{} (whole-app data not available)", source.label())
    };
    let mut notes: Vec<Vec<Span>> = Vec::new();
    if !app.is_live() {
        let follows = app.keymap.note(Action::Live, "follows");
        notes.push(vec![Span::styled("⏸ not following live", t.warn()), Span::styled(follows, t.dim())]);
    }
    if let Some(c) = app.graph.cursor.filter(|_| focused) {
        notes.push(vec![Span::styled(format!("cursor {}", time_label(app, c)), t.accent())]);
    }
    if let Some((a, z)) = app.graph.selection {
        let clears = app.keymap.note(Action::Back, "clears it");
        let range = format!("range {}–{}", time_label(app, a), time_label(app, z));
        notes.push(vec![Span::styled(range, t.accent()), Span::styled(clears, t.dim())]);
    }
    let last = |v: &[f64]| {
        let k = (v.len() / 20).max(1);
        v[v.len().saturating_sub(k)..].iter().sum::<f64>() / k as f64
    };
    let (rx_now, tx_now) = if app.is_live() { (last(&rx), last(&tx)) } else { (0.0, 0.0) };
    let legend = vec![
        Span::styled("━ ", Style::default().fg(t.recv()).add_modifier(Modifier::BOLD)),
        Span::styled(format!("Receiving {}", if app.is_live() { fmt::rate(rx_now) } else { "—".into() }), t.text()),
        Span::raw("   "),
        Span::styled("━ ", Style::default().fg(t.send()).add_modifier(Modifier::BOLD)),
        Span::styled(format!("Sending {}", if app.is_live() { fmt::rate(tx_now) } else { "—".into() }), t.text()),
    ];
    // the legend first; the title keeps the rest of the top border
    let legend_at = border_labels(buf, panel_r, panel_r.y, true, vec![legend]);
    let title_room = legend_at.first().map_or(panel_r, |l| Rect { width: l.x.saturating_sub(panel_r.x), ..panel_r });
    let title = vec![Span::styled("Network", title_style), Span::styled(format!(" · {src}"), t.dim())];
    if border_labels(buf, title_room, panel_r.y, false, vec![title]).is_empty() {
        border_labels(buf, title_room, panel_r.y, false, vec![vec![Span::styled("Network", title_style)]]);
    }
    border_labels(buf, panel_r, panel_r.y + panel_r.height - 1, false, notes);
    // selection / in-progress range shading
    let x_of = |ts: Ts| -> u16 {
        let span = right.saturating_sub(left).max(1);
        plot.x + ((ts.clamp(left, right) - left) as f64 / span as f64 * f64::from(plot.width)) as u16
    };
    let shade = app.graph.selection.or(match (app.graph.anchor, app.graph.cursor) {
        (Some(a), Some(c)) => Some((a.min(c), a.max(c))),
        _ => None,
    });
    if let (Some((a, z)), Some(bg)) = (shade, t.graph_selection_bg()) {
        let (x1, x2) = (x_of(a), x_of(z).max(x_of(a) + 1));
        for y in plot.y..plot.y + plot.height {
            for x in x1..x2.min(plot.x + plot.width) {
                if let Some(c) = buf.cell_mut((x, y)) {
                    c.set_bg(bg);
                }
            }
        }
    }
    // the zero line between the halves
    if mirror {
        for x in plot.x..plot.x + plot.width {
            if let Some(c) = buf.cell_mut((x, zero_row)) {
                c.set_symbol(ZERO_LINE).set_style(t.faint());
            }
        }
    }
    // chart
    let points = |v: &[f64]| -> Vec<(f64, f64)> {
        v.iter().enumerate().filter(|&(i, _)| shown(i)).map(|(i, v)| (i as f64 + 0.5, *v)).collect()
    };
    let columns =
        |v: &[f64]| -> Vec<Option<f64>> { v.iter().enumerate().map(|(i, v)| shown(i).then_some(*v)).collect() };
    let send_style = Style::default().fg(t.send()).add_modifier(Modifier::BOLD);
    let recv_style = Style::default().fg(t.recv()).add_modifier(Modifier::BOLD);
    match style {
        GraphStyle::Curves => {
            let (rx_in, tx_in) = lead_in.unzip();
            let lines = |lead_in: Option<f64>, v: &[f64]| -> Vec<Option<f64>> {
                lead_in.map(Some).into_iter().chain(columns(v)).collect()
            };
            let (rx, tx) = (lines(rx_in, &rx), lines(tx_in, &tx));
            if mirror {
                graph::draw_curves(buf, upper, &[(&rx, recv_style)], ymax, Grow::Up);
                graph::draw_curves(buf, lower, &[(&tx, send_style)], tx_ymax, Grow::Down);
            } else {
                graph::draw_curves(buf, plot, &[(&tx, send_style), (&rx, recv_style)], ymax, Grow::Up);
            }
        }
        GraphStyle::Braille => {
            fn dataset(color: Color, data: &[(f64, f64)]) -> Dataset<'_> {
                Dataset::default()
                    .marker(Marker::Braille)
                    .graph_type(GraphType::Line)
                    .style(Style::default().fg(color))
                    .data(data)
            }
            let x_axis = || Axis::default().bounds([0.0, n as f64]);
            let (rx, tx) = (points(&rx), points(&tx));
            if mirror {
                Chart::new(vec![dataset(t.recv(), &rx)])
                    .x_axis(x_axis())
                    .y_axis(Axis::default().bounds([0.0, ymax]))
                    .render(upper, buf);
                // hanging from the zero line: the values negated, on an axis that ends at 0
                let tx: Vec<(f64, f64)> = tx.iter().map(|&(x, v)| (x, -v)).collect();
                Chart::new(vec![dataset(t.send(), &tx)])
                    .x_axis(x_axis())
                    .y_axis(Axis::default().bounds([-tx_ymax, 0.0]))
                    .render(lower, buf);
            } else {
                Chart::new(vec![dataset(t.send(), &tx), dataset(t.recv(), &rx)])
                    .x_axis(x_axis())
                    .y_axis(Axis::default().bounds([0.0, ymax]))
                    .render(plot, buf);
            }
        }
        GraphStyle::Heavy | GraphStyle::Lines => {
            let heavy = style == GraphStyle::Heavy;
            graph::draw_steps(buf, lower, &columns(&tx), tx_ymax, send_style, heavy, tx_grow);
            graph::draw_steps(buf, upper, &columns(&rx), ymax, recv_style, heavy, Grow::Up);
        }
        GraphStyle::Smooth => {
            // dim at the baseline, the series' own color at the far rows
            let shade = |rgb: (u8, u8, u8), rows: u16| {
                let t = &t;
                move |row: u16| {
                    let far = if rows <= 1 { 1.0 } else { f64::from(row) / f64::from(rows - 1) };
                    t.faded(rgb, 0.55 * (1.0 - far))
                }
            };
            let (recv_fill, send_fill) = (shade(t.recv_rgb(), upper.height), shade(t.send_rgb(), lower.height));
            graph::draw_fill(buf, upper, &columns(&rx), ymax, recv_fill, Grow::Up, t.background());
            if mirror {
                graph::draw_fill(buf, lower, &columns(&tx), tx_ymax, send_fill, Grow::Down, t.background());
            } else {
                graph::draw_steps(buf, lower, &columns(&tx), tx_ymax, send_style, false, tx_grow);
            }
        }
    }
    // markers (attach, detach, pause, ...): through the empty cells and across the zero line
    for m in app.view_store().markers().iter().filter(|m| m.at >= left && m.at < right) {
        let x = x_of(m.at);
        let color = match m.kind {
            MarkerKind::Detach => Some(t.error()),
            MarkerKind::Attach | MarkerKind::Reattach => Some(t.ok()),
            MarkerKind::Pause | MarkerKind::Resume => Some(t.warn()),
            MarkerKind::Note => Some(t.faint()),
        };
        for y in plot.y..plot.y + plot.height {
            if let Some(c) = buf.cell_mut((x, y))
                && (c.symbol() == " " || c.symbol() == ZERO_LINE)
            {
                c.set_symbol("┊").set_style(color.unwrap_or_default());
            }
        }
    }
    if let (Some(c), true) = (app.graph.cursor, focused) {
        let x = x_of(c);
        for y in plot.y..plot.y + plot.height {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_symbol("│").set_style(t.accent());
            }
        }
    }
    // y labels: the top of a scale, halfway up it, and zero. In the mirror each half's top wears
    // its series' color, and the halfway mark needs a free row on each side of it.
    let gutter = |y: u16, s: String, style: Style| {
        let w = cols(&s) as u16;
        let x = r.x + GUTTER.saturating_sub(w + 1);
        (x, y, w, s, style)
    };
    let labels = if mirror {
        let mut labels = vec![gutter(upper.y, fmt::rate(ymax), Style::default().fg(t.recv()))];
        if upper.height >= 4 {
            labels.push(gutter(upper.y + upper.height / 2, fmt::rate(ymax / 2.0), t.faint()));
        }
        labels.push(gutter(zero_row, "0".into(), t.faint()));
        if lower.height >= 4 {
            labels.push(gutter(lower.y + lower.height - 1 - lower.height / 2, fmt::rate(tx_ymax / 2.0), t.faint()));
        }
        labels.push(gutter(lower.y + lower.height - 1, fmt::rate(tx_ymax), Style::default().fg(t.send())));
        labels
    } else {
        vec![
            gutter(plot.y, fmt::rate(ymax), t.faint()),
            gutter(plot.y + plot.height / 2, fmt::rate(ymax / 2.0), t.faint()),
            gutter(plot.y + plot.height.saturating_sub(1), "0".into(), t.faint()),
        ]
    };
    for (x, y, w, s, style) in labels {
        text(buf, x, y, w, vec![Span::styled(s, style)]);
    }
    draw_axis(
        app,
        Rect { x: plot.x, y: r.y + r.height.saturating_sub(1), width: plot.width, height: 1 },
        left,
        right,
        buf,
    );
    app.hits.add(plot, Target::Graph);
}

// --- timeline bars (Connection View and Thread View) ---------------------------------------------

/// Blocks `k` eighths wide from the left of the cell (Block Elements, in every font).
const LEFT_BLOCKS: [&str; 9] = [" ", "▏", "▎", "▍", "▌", "▋", "▊", "▉", "█"];
/// Blocks `k` eighths wide from the right: 1, 4 and 8 are Block Elements, the rest Symbols for
/// Legacy Computing (as the graph's hanging blocks, [`graph::draw_fill`]).
const RIGHT_BLOCKS: [&str; 9] = [" ", "▕", "🮇", "🮈", "▐", "🮉", "🮊", "🮋", "█"];

/// The glyph and colors for a bar covering eighths `lo..hi` of a cell in `color`: a block
/// anchored to the edge it touches, or to the nearer edge when it touches neither, always of
/// the right width. A right-anchored block is a legacy glyph; given the terminal's `background`
/// it is drawn instead as a left block in that color over a cell filled with the bar's.
fn bar_cell(lo: u64, hi: u64, color: Color, background: Option<Color>) -> (&'static str, Color, Option<Color>) {
    let k = (hi - lo).clamp(1, 8) as usize;
    let from_right = |k: usize| match background {
        Some(bg) if k < 8 => (LEFT_BLOCKS[8 - k], bg, Some(color)),
        _ => (RIGHT_BLOCKS[k], color, None),
    };
    if lo == 0 {
        (LEFT_BLOCKS[k], color, None)
    } else if hi == 8 || lo > 8 - hi {
        from_right(k)
    } else {
        (LEFT_BLOCKS[k], color, None)
    }
}

/// A Timeline of `width` cells over a window of time, measured in eighths of a cell.
#[derive(Debug, Clone, Copy)]
struct Scale {
    left: Ts,
    right: Ts,
    span: f64,
    total: u64,
}

impl Scale {
    fn new((left, right): (Ts, Ts), width: u16) -> Scale {
        Scale { left, right, span: right.saturating_sub(left).max(1) as f64, total: u64::from(width) * 8 }
    }

    /// How many eighths `ns` nanoseconds take.
    fn eighths(&self, ns: u64) -> u64 {
        (ns as f64 / self.span * self.total as f64).round() as u64
    }

    /// The eighths a bar from `start` to `end` takes, as [`draw_bar`] draws it: from the first up
    /// to the second; none when the bar is outside the window.
    fn extent(&self, start: Ts, end: Ts) -> Option<(u64, u64)> {
        if self.total == 0 || end < self.left || start >= self.right {
            return None;
        }
        let (s, e) = if start >= self.left {
            let s = self.eighths(start - self.left);
            (s, s + self.eighths(end.min(self.right).saturating_sub(start)))
        } else {
            (0, self.eighths(end.min(self.right).saturating_sub(self.left)))
        };
        Some((s, e.clamp(s + 1, self.total.max(s + 1))))
    }
}

/// Draws one request's bar in the one-row `area`, which shows the time window `(left, right)`:
/// sending, then waiting for the server, then receiving, each in its color, to an eighth of a
/// cell. The selected request's stands out: its wait is as bright as the text, where the others'
/// is grey. Without colors the three are shades.
///
/// The bar's width and its phases' are measured from its start, so they do not flicker by an
/// eighth as the bar scrolls; only a bar cut by the window's left edge measures from the edge.
pub fn draw_bar(buf: &mut Buffer, area: Rect, (left, right): (Ts, Ts), seg: Segments, theme: &Theme, selected: bool) {
    let (x0, y, width) = (area.x, area.y, area.width);
    let scale = Scale::new((left, right), width);
    let Some((s, e)) = scale.extent(seg.start, seg.end) else { return };
    // a time's eighth, counted from where the bar's start was
    let at = |ts: Ts| {
        if seg.start >= left {
            s + scale.eighths(ts.saturating_sub(seg.start))
        } else {
            scale.eighths(ts.saturating_sub(left))
        }
    };
    let a = at(seg.sent).clamp(s, e);
    let b = seg.first_byte.map_or(e, &at).clamp(a, e);
    let wait = if selected { theme.text().fg.unwrap_or_default() } else { theme.wait() };
    let phases = [(s, a, theme.send(), "▒"), (a, b, wait, "░"), (b, e, theme.recv(), "█")];
    let first_cell = (s / 8) as u16;
    let last_cell = (e.saturating_sub(1) / 8) as u16;
    for c in first_cell..=last_cell.min(width - 1) {
        let (lo, hi) = (u64::from(c) * 8, u64::from(c) * 8 + 8);
        // the phases in this cell: which eighths of it, the color, the shade
        let mut parts = [(0, 0, Color::Reset, " "); 3];
        let mut n = 0;
        for &(from, to, color, shade) in &phases {
            if to > lo && from < hi && to > from {
                parts[n] = (from.max(lo) - lo, to.min(hi) - lo, color, shade);
                n += 1;
            }
        }
        let parts = &parts[..n];
        // the widest one; the earlier one when they tie
        let Some(&(_, _, color, shade)) = parts.iter().rev().max_by_key(|p| p.1 - p.0) else { continue };
        let Some(cell) = buf.cell_mut((x0 + c, y)) else { continue };
        if theme.mono() {
            cell.set_symbol(shade);
            continue;
        }
        let (symbol, fg, bg) = match *parts {
            // two phases meeting inside a cell the bar fills: both colors, the boundary exact
            [(0, to, c1, _), (_, 8, c2, _)] => (LEFT_BLOCKS[(to as usize).clamp(1, 8)], c1, Some(c2)),
            _ => {
                // what shows beside the bar in its first and last cells
                let ground = theme.background().map(|bg| if cell.bg == Color::Reset { bg } else { cell.bg });
                bar_cell(parts[0].0, parts[parts.len() - 1].1, color, ground)
            }
        };
        cell.set_symbol(symbol).set_fg(fg);
        if let Some(bg) = bg {
            cell.set_bg(bg);
        }
    }
}

// --- main area ---------------------------------------------------------------------------------

fn draw_main(app: &mut App, r: Rect, buf: &mut Buffer) {
    let side_by_side = r.width >= app.prefs.side_by_side;
    // Logdawg's lines are wide: the log takes the whole width, the request's boxes wait
    if app.detail_shown() {
        if side_by_side {
            let (lw, gap) = ((u32::from(r.width) * u32::from(app.split_pct) / 100) as u16, gap_cols(app));
            let left = Rect { width: lw, ..r };
            let right = Rect { x: r.x + lw + gap, width: r.width.saturating_sub(lw + gap), ..r };
            draw_views(app, left, buf);
            draw_detail_pane(app, right, buf);
            // the two borders where the boxes meet, and the space between them: drag to resize
            app.hits.add(
                Rect { x: r.x + lw.saturating_sub(1), width: gap + 2, y: r.y + 1, height: r.height.saturating_sub(2) },
                Target::Divider,
            );
        } else {
            draw_detail_pane(app, r, buf);
        }
    } else {
        draw_views(app, r, buf);
    }
}

/// The views' box: the view tabs and counts on its border, the view inside.
fn draw_views(app: &mut App, r: Rect, buf: &mut Buffer) {
    let t = app.theme.clone();
    let focused = app.focus == Focus::List;
    let inner = panel(buf, r, focused, &t);
    app.hits.add(r, Target::Pane(Focus::List));
    // what the view lists and how many, then the views as tabs
    let (what, count) = match app.view {
        View::Connections | View::Threads => ("Requests", app.view_rows().matched()),
        View::Rules => ("Rules", app.rule_count()),
        View::Logdawg => ("Log", app.logdawg.lines()),
    };
    let mut labels = vec![vec![Span::styled(what, t.heading(focused)), Span::styled(format!(" {count}"), t.dim())]];
    let views = [
        (View::Connections, "Connection"),
        (View::Threads, "Thread"),
        (View::Rules, "Rules"),
        (View::Logdawg, "Logdawg"),
    ];
    labels.extend(views.map(|(v, name)| vec![Span::styled(name, t.tab(app.view == v, focused))]));
    let at = border_labels(buf, r, r.y, false, labels);
    for (rect, (v, _)) in at.iter().skip(1).zip(views) {
        app.hits.add(*rect, Target::ViewTab(v));
    }
    // on the right, how the view shows what it lists
    let mut notes: Vec<Span> = Vec::new();
    let mut note = |text: String, style: Style| {
        if !notes.is_empty() {
            notes.push(Span::styled(" · ", t.dim()));
        }
        notes.push(Span::styled(text, style));
    };
    match app.view {
        View::Connections => {
            let rows = app.view_rows();
            if rows.sort != Sort::default() {
                let arrow = if rows.sort.descending { "↓" } else { "↑" };
                note(format!("by {} {arrow}", rows.sort.column.title().to_lowercase()), t.dim());
            }
            if rows.collapse {
                note("repeats collapsed".into(), t.dim());
            }
        }
        View::Threads => {}
        View::Rules => {
            if let Some(form) = &app.form {
                let what = if form.is_new() { "new rule" } else { "rule" };
                note(format!("{what} {}", form.draft.id), t.accent());
            }
        }
        View::Logdawg => {
            if let Some(d) = &app.view_store().logs().info().device {
                note(d.clone(), t.dim());
            }
            if app.log_paused {
                note("⏸ paused".into(), t.warn());
            } else if app.logdawg.follow && !app.logdawg.is_empty() {
                note("following".into(), t.dim());
            }
        }
    }
    // without the room for all of it, its last part
    let last = notes.last().cloned().into_iter().collect();
    border_note(buf, r, r.y, &at, [notes, last]);
    // on the bottom border the active filter, and how many pass it; the rule form's state
    let passed = |n: usize, of: usize| format!("{n} of {of}");
    let (filter, passed) = match app.view {
        View::Connections | View::Threads => {
            let rows = app.view_rows();
            let f = rows.filter.as_ref().map(|f| f.source.clone());
            let n = f.is_some().then(|| passed(rows.matched(), app.view_store().len()));
            (f, n)
        }
        View::Logdawg => {
            let range = if app.graph.selection.is_some() { " in the range" } else { "" };
            let n = passed(app.logdawg.lines(), app.view_store().logs().len());
            (app.logdawg.filter.as_ref().map(|f| f.source.clone()), Some(n + range))
        }
        View::Rules => (None, None),
    };
    let bottom = r.y + r.height.saturating_sub(1);
    let notes = match (app.view, &app.form) {
        (View::Rules, Some(form)) => crate::ruleform::notes(form, &t).into(),
        _ => passed.map(|n| vec![Span::styled(n, t.dim())]).into_iter().collect::<Vec<_>>(),
    };
    let at = border_note(buf, r, bottom, &[], notes);
    if let Some(f) = filter {
        let room = at.map_or(r, |c| Rect { width: c.x.saturating_sub(r.x), ..r });
        let f = truncate(&f, usize::from(room.width).saturating_sub(14));
        border_labels(
            buf,
            room,
            bottom,
            false,
            vec![vec![Span::styled("filter ", t.dim()), Span::styled(f, t.accent())]],
        );
    }
    let shown = match app.view {
        View::Connections => draw_connections(app, inner, buf),
        View::Threads => draw_threads(app, inner, buf),
        View::Rules => draw_rules(app, inner, buf),
        View::Logdawg => crate::logdawg::draw(app, inner, buf),
    };
    scroll_bar(buf, r, &t, focused, shown);
}

fn col_width(c: Column) -> u16 {
    match c {
        Column::Size | Column::ReqSize => 9,
        Column::Type => 9,
        Column::Status => 9,
        Column::Time => 9,
        Column::Method => 7,
        Column::Host => 22,
        Column::Path => 26,
        Column::Thread => 28,
        Column::Start => 10,
        Column::Protocol => 9,
        Column::Client => 16,
        Column::Name | Column::Timeline => 0,
    }
}

fn cell_text(app: &App, t: &Transaction, c: Column, now: Ts) -> (String, Style) {
    let th = &app.theme;
    let origin = app.view_store().origin();
    match c {
        Column::Name => (t.url.name(), th.text()),
        Column::Size => {
            if t.resp.is_some() || t.resp_body.total > 0 {
                (fmt::bytes(t.response_size()), th.text())
            } else {
                (String::new(), th.dim())
            }
        }
        Column::Type => (t.type_label(), th.text()),
        Column::Status => (t.status_text(), th.status(t.status_class())),
        Column::Time => (fmt::duration(t.duration(now)), if t.state.is_open() { th.dim() } else { th.text() }),
        Column::Method => (t.method.clone(), th.text()),
        Column::Host => (t.url.host.clone(), th.text()),
        Column::Path => (t.url.path.clone(), th.text()),
        Column::Thread => (t.thread.as_ref().map(|x| x.name.clone()).unwrap_or_default(), th.text()),
        Column::Start => (fmt::offset(t.start.saturating_sub(origin)), th.dim()),
        Column::ReqSize => (if t.req_body.total > 0 { fmt::bytes(t.req_body.total) } else { String::new() }, th.text()),
        Column::Protocol => (t.resp.as_ref().and_then(|r| r.protocol.clone()).unwrap_or_default(), th.dim()),
        Column::Client => (t.client.as_ref().map(|c| c.label()).unwrap_or_default(), th.dim()),
        Column::Timeline => (String::new(), th.text()),
    }
}

fn right_aligned(c: Column) -> bool {
    matches!(c, Column::Size | Column::ReqSize | Column::Time)
}

/// Where each list column goes: `(column, x, width)`, clipped to the pane. The Timeline column is
/// dropped when the pane is too narrow for it; Name keeps at least 12 cells and the rightmost
/// columns are cut first. In a wide pane the Timeline gets what Name has no use for.
fn list_layout(columns: &[Column], r: Rect) -> Vec<(Column, u16, u16)> {
    const MIN_NAME: u16 = 12;
    /// Beside a Timeline: more leaves names so far from their sizes that the eye loses the row.
    const MAX_NAME: u16 = 60;
    const MIN_TIMELINE: u16 = 10;
    let avail = r.width;
    let gaps = |cs: &[Column]| cs.windows(2).map(|w| gap_between(w[0], w[1])).sum::<u16>();
    let fixed = |cs: &[Column]| cs.iter().map(|&c| col_width(c)).sum::<u16>() + gaps(cs);
    let mut cols = columns.to_vec();
    let mut flexible = avail.saturating_sub(fixed(&cols));
    let mut timeline_w = if cols.contains(&Column::Timeline) { flexible * 45 / 100 } else { 0 };
    if cols.contains(&Column::Timeline) && (timeline_w < MIN_TIMELINE || flexible - timeline_w < MIN_NAME) {
        cols.retain(|&c| c != Column::Timeline);
        flexible = avail.saturating_sub(fixed(&cols));
        timeline_w = 0;
    }
    if timeline_w > 0 {
        timeline_w = timeline_w.max(flexible.saturating_sub(MAX_NAME));
    }
    let name_w = (flexible - timeline_w).max(MIN_NAME);
    let end = r.x + avail;
    let mut out: Vec<(Column, u16, u16)> = Vec::with_capacity(cols.len());
    let mut x = r.x;
    for c in cols {
        if let Some(&(prev, _, _)) = out.last() {
            x += gap_between(prev, c);
        }
        if x >= end {
            break;
        }
        let w = match c {
            Column::Name => name_w,
            Column::Timeline => timeline_w,
            other => col_width(other),
        }
        .min(end - x);
        out.push((c, x, w));
        x += w;
    }
    out
}

/// Space between two list columns: more before the timeline's bars and after a right-aligned
/// column, so a column's end does not run into the next one's start (`1.61 s   ▐█`, not
/// `Time Timeline`; `302 B  json`).
fn gap_between(prev: Column, next: Column) -> u16 {
    if next == Column::Timeline {
        3
    } else if right_aligned(prev) {
        2
    } else {
        1
    }
}

/// The members of a row whose bars its Timeline draws, in their order: those in the window, all of
/// them while there are no more than the bar's cells have eighths. Past that, since each bar is
/// drawn over the ones before, what an eighth shows is the last bar over it: those bars are kept,
/// at most one an eighth, and the cells come out as with every bar drawn, a long or open request's
/// bar where the later ones do not reach too. Up to 0.5.1 a group drew every member's bar each
/// frame: one of 50,000 polls took 22 ms a frame.
fn bar_members(store: &SessionStore, members: &[TxnIdx], window: (Ts, Ts), width: u16, now: Ts) -> Vec<TxnIdx> {
    let scale = Scale::new(window, width);
    let eighths = usize::from(width) * 8;
    let in_window = |m: TxnIdx| {
        let t = store.txn(m);
        scale.total > 0 && t.bar_end(now) >= window.0 && t.start < window.1
    };
    // the last ones first, until there are more than eighths
    let mut shown: Vec<TxnIdx> = Vec::new();
    for &m in members.iter().rev() {
        if in_window(m) {
            shown.push(m);
            if shown.len() > eighths {
                break;
            }
        }
    }
    if shown.len() <= eighths {
        shown.reverse();
        return shown;
    }
    // From the last bar back, each eighth goes to the first bar found over it, until every eighth
    // has one; `next` leads past the eighths taken, so each is looked at once.
    let mut top = vec![None; eighths];
    let mut next: Vec<usize> = (0..=eighths).collect();
    let mut open = eighths;
    for (i, &m) in members.iter().enumerate().rev() {
        if open == 0 {
            break;
        }
        let t = store.txn(m);
        let Some((s, e)) = scale.extent(t.start, t.bar_end(now)) else { continue };
        let end = (e as usize).min(eighths);
        let mut k = first_open(&mut next, (s as usize).min(eighths));
        while k < end {
            top[k] = Some(i);
            next[k] = k + 1;
            open -= 1;
            k = first_open(&mut next, k + 1);
        }
    }
    let mut kept: Vec<usize> = top.into_iter().flatten().collect();
    kept.sort_unstable();
    kept.dedup();
    kept.into_iter().map(|i| members[i]).collect()
}

/// The first eighth from `k` on that no bar has taken ([`bar_members`]).
fn first_open(next: &mut [usize], mut k: usize) -> usize {
    while next[k] != k {
        next[k] = next[next[k]];
        k = next[k];
    }
    k
}

/// The Connection View; returns the part of its list that shows, for the scroll bar.
fn draw_connections(app: &mut App, r: Rect, buf: &mut Buffer) -> Range<f64> {
    let t = app.theme.clone();
    let layout = list_layout(&app.columns, r);
    // header
    let sort = app.view_rows().sort;
    for &(c, x, w) in &layout {
        let arrow = match sort.descending {
            _ if sort.column != c || sort == Sort::default() => "",
            true => " ↓",
            false => " ↑",
        };
        let title = truncate(&format!("{}{arrow}", c.title()), w as usize);
        let title = if right_aligned(c) { right(&title, w as usize) } else { title };
        text(buf, x, r.y, w, vec![Span::styled(title, t.dim().add_modifier(Modifier::BOLD))]);
        app.hits.add(Rect { x, y: r.y, width: w, height: 1 }, Target::ListHeader(c));
    }
    let body = Rect { y: r.y + 1, height: r.height.saturating_sub(1), ..r };
    let len = app.view_rows().len();
    let top = app.list.fit(app.list_cursor, len, body.height as usize);
    if len == 0 {
        let area = Rect { y: body.y + 1, height: body.height.saturating_sub(1), ..body };
        Paragraph::new(why_empty(app)).wrap(Wrap { trim: false }).render(area, buf);
        return 0.0..1.0;
    }
    let rows = top..len.min(top + body.height as usize);
    for (y, i) in (body.y..).zip(rows.clone()) {
        app.hits.add(whole_row(r, y), Target::ListRow(i));
    }
    let app = &*app;
    let store = app.view_store();
    let (now, window, focused) = (app.now(), app.list_window(), app.focus == Focus::List);
    for (y, i) in (body.y..).zip(rows) {
        let row = &app.view_rows().rows()[i];
        let selected = i == app.list_cursor;
        let ground = if selected { t.selected_row(focused) } else { Style::default() };
        if selected {
            row_ground(buf, r, y, ground);
        }
        let one = [row.txn()];
        let (members, prefix, count): (&[TxnIdx], &str, String) = match row {
            Row::Txn(_) => (&one, "", String::new()),
            Row::Member(_) => (&one, "  └ ", String::new()),
            Row::Group { members, expanded } => {
                (members, if *expanded { "▾ " } else { "▸ " }, format!(" ×{}", members.len()))
            }
        };
        let tx = store.txn(one[0]);
        for &(c, x, w) in &layout {
            if c == Column::Timeline {
                for m in bar_members(store, members, window, w, now) {
                    draw_bar(buf, Rect::new(x, y, w, 1), window, store.txn(m).segments(now), &t, selected);
                }
                continue;
            }
            let (s, style) = cell_text(app, tx, c, now);
            let mut spans = Vec::new();
            if c == Column::Name {
                let mut marks = prefix.to_string();
                let has = [
                    (tx.pinned, "★ "),
                    (app.diff_mark == Some(tx.key), "◆ "),
                    (tx.rule_modified(), "✎ "),
                    (tx.hop > 0, "↪ "),
                    (tx.lossy || tx.resp_body.gap, "! "),
                ];
                marks.extend(has.iter().filter(|(on, _)| *on).map(|(_, mark)| *mark));
                let name = truncate(&s, (w as usize).saturating_sub(cols(&marks) + cols(&count)));
                spans.push(Span::styled(marks, t.marker().patch(ground)));
                spans.push(Span::styled(name, style.patch(ground)));
                spans.push(Span::styled(count.clone(), t.accent().patch(ground)));
            } else {
                let cut = if c == Column::Thread { truncate_middle } else { truncate };
                let s = cut(&s, w as usize);
                let s = if right_aligned(c) { right(&s, w as usize) } else { s };
                spans.push(Span::styled(s, style.patch(ground)));
            }
            text(buf, x, y, w, spans);
        }
    }
    app.list.shown()
}

/// So many bytes of an app that lists no request are worth a word.
const UNSEEN: u64 = 4 << 10;

/// What the list says when it is empty: the connection's story while there is one (the header may
/// cut it short), then what the requests wait for, or what hides them.
fn why_empty(app: &App) -> Vec<Line<'static>> {
    let t = &app.theme;
    let mut lines = Vec::new();
    match &app.connection {
        Some(ConnectionStatus::Failed(m)) => lines.push(Line::styled(m.clone(), t.error())),
        Some(ConnectionStatus::Waiting(m) | ConnectionStatus::Detached(m)) => {
            lines.push(Line::styled(m.clone(), t.warn()))
        }
        _ => {}
    }
    if !lines.is_empty() {
        lines.push(Line::default());
    }
    let store = app.view_store();
    let n = store.len();
    if n == 0 {
        lines.push(Line::styled("No requests yet. Traffic appears here as the app makes calls.", t.dim()));
        // the graph counts all that the app sends and receives: when that moves and nothing is
        // listed, it is said what it can be (until 0.5.3 the list left one wondering)
        let (rx, tx) = store.traffic().app_total();
        if rx + tx >= UNSEEN {
            let moved = format!("The app received {} and sent {} meanwhile, ", fmt::bytes(rx), fmt::bytes(tx));
            let what = "outside the HTTP clients that can be read: video and audio of a call (WebRTC), Cronet or native code, for example.";
            lines.push(Line::styled(moved + what, t.dim()));
        }
        for d in store.hidden_because() {
            lines.extend([Line::default(), Line::styled(d.message.clone(), t.warn())]);
        }
        return lines;
    }
    let in_time = ("ran in the selected time", "did not run in the selected time");
    lines.push(Line::styled(all_hidden(app, n, "request", app.view_rows().filter.is_some(), in_time), t.dim()));
    lines
}

/// Why none of a list's `n` rows (each a `what`) shows: the filter hides them, the selected time
/// or both, and the keys that change that. `in_time`: what none of them did, and what the only
/// one did not.
pub(crate) fn all_hidden(app: &App, n: usize, what: &str, filtered: bool, in_time: (&str, &str)) -> String {
    let none = |(many, one): (&str, &str)| match n {
        1 => format!("The only {what} {one}."),
        _ => format!("None of the {n} {what}s {many}."),
    };
    let (find, back) = (Action::Find, (Action::Back, "clears the range"));
    let (hidden, ways) = match (filtered, app.graph.selection.is_some()) {
        (true, false) => {
            (none(("passes the filter", "does not pass the filter")), app.keymap.ways(&[(find, "changes it")]))
        }
        (true, true) => (
            none(("in the selected time passes the filter", "does not pass the filter in the selected time")),
            app.keymap.ways(&[(find, "changes the filter"), back]),
        ),
        (false, _) => (none(in_time), app.keymap.ways(&[back])),
    };
    hidden + &ways
}

/// A lane of the Thread View: `rows` rows from `row` on, as many as its requests overlap.
struct Lane {
    index: usize,
    row: usize,
    rows: usize,
    /// Its thread's requests that pass the filter, also those out of the time shown.
    requests: usize,
}

/// The lanes with at least one bar in the window, and the bars in visual order (lane by lane,
/// then by start time), of the requests that pass the filter.
fn layout_lanes(store: &SessionStore, filtered: &RowModel, (left, right): (Ts, Ts), now: Ts) -> (Vec<Lane>, Vec<Bar>) {
    let mut bars: Vec<Bar> = Vec::new();
    let mut lanes: Vec<Lane> = Vec::new();
    let mut row = 0;
    for (index, lane) in store.lanes().iter().enumerate() {
        // greedy packing: a bar goes on the first row that is free at its start
        let mut ends: Vec<Ts> = Vec::new();
        let first = bars.len();
        let mut requests = 0;
        for &ix in lane.txns.iter().filter(|&&ix| filtered.passes(ix)) {
            requests += 1;
            let tx = store.txn(ix);
            let end = tx.end.unwrap_or(now);
            if end < left || tx.start >= right {
                continue;
            }
            let sub = match ends.iter().position(|&e| e <= tx.start) {
                Some(i) => i,
                None => {
                    ends.push(0);
                    ends.len() - 1
                }
            };
            ends[sub] = end;
            bars.push(Bar { lane: index, row: row + sub, txn: ix });
        }
        if bars.len() > first {
            bars[first..].sort_by_key(|b| (store.txn(b.txn).start, b.row));
            lanes.push(Lane { index, row, rows: ends.len(), requests });
            row += ends.len();
        }
    }
    (lanes, bars)
}

/// The Thread View: a lane for each thread, its requests' bars in it. Returns the part of the
/// lanes that shows.
fn draw_threads(app: &mut App, r: Rect, buf: &mut Buffer) -> Range<f64> {
    let t = app.theme.clone();
    let (now, window, focused) = (app.now(), app.list_window(), app.focus == Focus::List);
    // the names take what they need, up to two fifths of the box
    let widest = app.view_store().lanes().iter().map(|l| cols(&l.thread.name)).max().unwrap_or(0) + 6;
    let label_w = (widest as u16).clamp(18, (r.width * 2 / 5).max(18));
    let bars_x = r.x + label_w + 1;
    let bars_w = r.width.saturating_sub(label_w + 1);
    text(buf, r.x, r.y, label_w, vec![Span::styled("Thread", t.dim().add_modifier(Modifier::BOLD))]);
    draw_axis(app, Rect { x: bars_x, width: bars_w, height: 1, ..r }, window.0, window.1, buf);
    let (lanes, bars) = layout_lanes(app.view_store(), app.view_rows(), window, now);
    app.bars = bars;
    // the selected request's bar; out of the time shown, the one nearest to it in its lane
    let at = app.selected.and_then(|sel| {
        app.bars.iter().position(|b| b.txn == sel).or_else(|| {
            let lane = app.view_store().txn(sel).lane? as usize;
            app.bar_near(lanes.iter().min_by_key(|l| l.index.abs_diff(lane))?.index, sel)
        })
    });
    app.bar_cursor = at.unwrap_or(app.bar_cursor).min(app.bars.len().saturating_sub(1));
    let body = Rect { y: r.y + 1, height: r.height.saturating_sub(1), ..r };
    let Some(current) = app.bars.get(app.bar_cursor).copied() else {
        let lines = if app.view_rows().is_empty() {
            why_empty(app)
        } else {
            let ways = [(Action::ZoomOut, "shows more of it"), (Action::Live, "goes back to live")];
            vec![Line::styled(format!("No requests in the time shown.{}", app.keymap.ways(&ways)), t.dim())]
        };
        let area = Rect { y: body.y + 1, height: body.height.saturating_sub(1), ..body };
        Paragraph::new(lines).wrap(Wrap { trim: false }).render(area, buf);
        return 0.0..1.0;
    };
    let height = usize::from(body.height);
    let rows = lanes.last().map_or(0, |l| l.row + l.rows);
    let top = app.lanes.fit(current.row, rows, height);
    let y_of = |row: usize| (row >= top && row < top + height).then(|| body.y + (row - top) as u16);
    let store = app.view_store();
    for lane in &lanes {
        let shown = lane.row.max(top)..(lane.row + lane.rows).min(top + height);
        for (k, row) in shown.enumerate() {
            let Some(y) = y_of(row) else { continue };
            let ground = if row == current.row { t.selected_row(focused) } else { Style::default() };
            if row == current.row {
                row_ground(buf, r, y, ground);
            }
            // the thread's name and how many requests it made, on its first row that shows
            if k == 0 {
                let thread = &store.lanes()[lane.index];
                let count = format!(" {}", lane.requests);
                let room = usize::from(label_w).saturating_sub(cols(&count) + 1);
                let name = truncate_middle(&thread.thread.name, room);
                let style = if current.lane == lane.index { t.heading(focused) } else { t.text() };
                let spans = vec![Span::styled(name, style.patch(ground)), Span::styled(count, t.dim().patch(ground))];
                text(buf, r.x, y, label_w, spans);
            }
            for x in bars_x..bars_x + bars_w {
                if let Some(c) = buf.cell_mut((x, y)) {
                    c.set_symbol("·").set_style(t.faint().patch(ground));
                }
            }
        }
    }
    let scale = Scale::new(window, bars_w);
    let mut hits = Vec::new();
    for (i, b) in app.bars.iter().enumerate() {
        let Some(y) = y_of(b.row) else { continue };
        let seg = store.txn(b.txn).segments(now);
        let Some((from, to)) = scale.extent(seg.start, seg.end) else { continue };
        // what the keys act on, so not a bar that only stands in for it
        let selected = i == app.bar_cursor && app.selected.is_none_or(|sel| sel == b.txn);
        draw_bar(buf, Rect::new(bars_x, y, bars_w, 1), window, seg, &t, selected);
        let (x1, x2) = ((from / 8) as u16, (to.div_ceil(8) as u16).min(bars_w));
        hits.push((Rect { x: bars_x + x1, y, width: x2.saturating_sub(x1).max(1), height: 1 }, i));
    }
    for (rect, i) in hits {
        app.hits.add(rect, Target::ThreadBar(i));
    }
    app.lanes.shown()
}

/// A rule as the Rules view lists it: of the file (valid or not), or one of the demo's own.
struct RuleRow<'a> {
    id: &'a str,
    name: Option<&'a str>,
    enabled: bool,
    rule: Option<&'a Rule>,
    /// What is wrong with it in the file.
    problems: Vec<String>,
    /// What the app said about it.
    refused: Option<&'a str>,
}

fn rule_rows(app: &App) -> Vec<RuleRow<'_>> {
    let active = app.rules.as_ref();
    let ack = rules_ack(app);
    let refused = |id: &str| ack.and_then(|a| a.errors.iter().find(|e| e.rule == id)).map(|e| e.message.as_str());
    let find = |id: &str| active.and_then(|s| s.rules.iter().find(|x| x.id == id));
    let Some(f) = &app.rules_file else {
        return active
            .map_or(&[][..], |s| &s.rules)
            .iter()
            .map(|x| RuleRow {
                id: &x.id,
                name: x.name.as_deref(),
                enabled: x.enabled,
                rule: Some(x),
                problems: Vec::new(),
                refused: refused(&x.id),
            })
            .collect();
    };
    f.entries
        .iter()
        .map(|e| RuleRow {
            id: &e.id,
            name: e.name.as_deref(),
            enabled: e.enabled,
            rule: f.set.rules.iter().find(|x| x.id == e.id).or_else(|| find(&e.id)),
            problems: (f.problems.iter())
                .filter(|p| p.rule.as_deref() == Some(e.id.as_str()))
                .map(|p| p.line.map_or(p.message.clone(), |l| format!("line {l}: {}", p.message)))
                .collect(),
            refused: refused(&e.id),
        })
        .collect()
}

/// What the app said about the rules it has, while they are the ones here.
fn rules_ack(app: &App) -> Option<&RulesAck> {
    let version = app.rules.as_ref()?.version.as_str();
    app.view_store().rules_ack().filter(|a| a.version.as_deref() == Some(version))
}

/// The Rules view's last line: where the rules come from and what runs, or what is wrong there.
fn rules_note(app: &App) -> Line<'static> {
    let t = &app.theme;
    let s = |n: usize| if n == 1 { "" } else { "s" };
    let Some(f) = &app.rules_file else {
        let (text, style) = if app.rules_dir.is_some() {
            let new = (Action::NewRule, "on a request writes one that matches it");
            (format!("No rules yet.{}", app.keymap.ways(&[new, (Action::EditFile, "opens rules.toml")])), t.dim())
        } else if app.rule_count() == 0 {
            let live = "they live in .traffic-police/rules.toml (docs/PROTOCOL.md §8)";
            let new = app.keymap.ways(&[(Action::NewRule, "on a request creates it")]);
            (format!("No rules: {live}.{new}"), t.dim())
        } else {
            ("The demo's built-in rules (a project's come from .traffic-police/rules.toml).".to_string(), t.faint())
        };
        return Line::styled(text, style);
    };
    if !f.is_valid() {
        let first = f.problems.iter().find(|p| p.rule.is_none()).unwrap_or(&f.problems[0]);
        let n = f.problems.len();
        let text = format!("rules.toml has {n} problem{}: {first} · the rules that were active stay active", s(n));
        return Line::styled(text, t.error());
    }
    let on = f.set.rules.iter().filter(|x| x.enabled).count();
    // short: the project's directory name, then the file
    let project = f.path.parent().and_then(|p| p.parent()).and_then(|p| p.file_name());
    let shown = project.map_or_else(
        || f.path.display().to_string(),
        |p| format!("{}/.traffic-police/rules.toml", p.to_string_lossy()),
    );
    let n = f.entries.len();
    let mut text = format!("{shown} · {n} rule{}, {on} on", s(n));
    if let Some(a) = rules_ack(app) {
        text.push_str(&format!(" · the app runs {}", a.active.unwrap_or(0)));
    } else if app.caps.live && !f.set.rules.is_empty() {
        text.push_str(" · not sent to an app yet");
    }
    Line::styled(text, t.faint())
}

/// The Rules view: the rules on the left, the selected one on the right, and where they come
/// from below. Returns the part that shows of what fills the whole box (the form); the list has
/// its scroll bar on the line beside it.
fn draw_rules(app: &mut App, r: Rect, buf: &mut Buffer) -> Range<f64> {
    if app.form.is_some() {
        return crate::ruleform::draw(app, r, buf);
    }
    let t = app.theme.clone();
    let all = 0.0..1.0;
    // the last line, wrapped (`[ui] wrap`) on up to a third of the view
    let wrapping = app.prefs.wrap;
    let note = rules_note(app);
    let note = if wrapping { crate::wrap::wrap_line(&note, usize::from(r.width), 2) } else { vec![note] };
    let n = note.len().min(usize::from((r.height / 3).max(1)));
    let foot_y = r.y + r.height.saturating_sub(n as u16);
    for (y, l) in (foot_y..).zip(note.into_iter().take(n)) {
        text(buf, r.x, y, r.width, l.spans);
    }
    let count = app.rule_count();
    let list = Rect { y: r.y + 1, width: r.width * 55 / 100 - 1, height: foot_y.saturating_sub(r.y + 2), ..r };
    if count == 0 || list.height == 0 {
        return all;
    }
    app.rules_cursor = app.rules_cursor.min(count - 1);
    let top = app.rules_list.fit(app.rules_cursor, count, usize::from(list.height));
    let shown = top..count.min(top + usize::from(list.height));
    for (y, i) in (list.y..).zip(shown.clone()) {
        app.hits.add(whole_row(list, y), Target::RuleRow(i));
    }
    let app = &*app;
    let focused = app.focus == Focus::List;
    // a line between the list and the selected rule, with the list's scroll bar on it
    let line_x = list.x + list.width + 1;
    for y in r.y..list.y + list.height {
        text(buf, line_x, y, 1, vec![Span::styled("│", t.faint())]);
    }
    scroll_bar(buf, Rect { x: line_x, y: r.y, width: 1, height: list.height + 2 }, &t, focused, app.rules_list.shown());
    let rows = rule_rows(app);
    // how many requests each rule changed
    let mut hits: HashMap<&str, usize> = HashMap::new();
    for tx in app.view_store().txns().iter().filter(|x| !x.rules.is_empty()) {
        let mut ids: Vec<&str> = tx.rules.iter().flat_map(|h| &h.rules).map(|x| x.id.as_str()).collect();
        ids.sort_unstable();
        ids.dedup();
        for id in ids {
            *hits.entry(id).or_default() += 1;
        }
    }
    let state = |row: &RuleRow| match (row.problems.is_empty(), row.refused) {
        (false, _) => ("✗ in the file".to_string(), t.error()),
        (true, Some(e)) => (format!("✗ app: {e}"), t.error()),
        (true, None) if row.enabled => ("on".to_string(), t.ok()),
        (true, None) => ("off".to_string(), t.dim()),
    };
    // the ids take what they need, up to half of what the other columns leave; the names the rest
    const ON_W: usize = 4;
    const HITS_W: usize = 6;
    let state_w = rows.iter().map(|x| cols(&state(x).0)).max().unwrap_or(0).clamp(5, 14);
    let flexible = usize::from(list.width).saturating_sub(ON_W + HITS_W + 2 + state_w + 1);
    let id_w = (rows.iter().map(|x| cols(x.id)).max().unwrap_or(0) + 2).clamp(6, (flexible / 2).max(6));
    let name_w = flexible.saturating_sub(id_w);
    let row_text = |on: &str, id: &str, name: &str, hits: &str| {
        let cell = |s: &str, w: usize| pad(&truncate(s, w.saturating_sub(1)), w);
        (pad(on, ON_W), cell(id, id_w), cell(name, name_w), right(hits, HITS_W) + "  ")
    };
    let (on, id, name, n) = row_text("", "Rule", "Name", "Hits");
    let header = Span::styled(format!("{on}{id}{name}{n}State"), t.dim().add_modifier(Modifier::BOLD));
    text(buf, list.x, r.y, list.width, vec![header]);
    for (y, i) in (list.y..).zip(shown) {
        let row = &rows[i];
        let selected = i == app.rules_cursor;
        let ground = if selected { t.selected_row(focused) } else { Style::default() };
        if selected {
            row_ground(buf, list, y, ground);
        }
        let base = if row.enabled { t.text() } else { t.dim() }.patch(ground);
        let hits = hits.get(row.id).copied().unwrap_or(0);
        let hits_style = if hits > 0 { t.marker() } else { t.dim() };
        let (on, id, name, n) = row_text(tick(row.enabled), row.id, row.name.unwrap_or(""), &hits.to_string());
        let (state, state_style) = state(row);
        let spans = vec![
            Span::styled(on, base),
            Span::styled(id, base.add_modifier(Modifier::BOLD)),
            Span::styled(name, base),
            Span::styled(n, hits_style.patch(ground)),
            Span::styled(truncate(&state, state_w), state_style.patch(ground)),
        ];
        text(buf, list.x, y, list.width, spans);
    }
    let height = foot_y.saturating_sub(r.y + 1);
    let side = Rect { x: line_x + 2, y: r.y, width: (r.x + r.width).saturating_sub(line_x + 2), height };
    draw_rule(app, &rows[app.rules_cursor], side, buf);
    all
}

/// A box to tick.
pub(crate) fn tick(on: bool) -> &'static str {
    if on { "[x]" } else { "[ ]" }
}

/// The selected rule, in full: what it matches and what it does.
fn draw_rule(app: &App, row: &RuleRow, r: Rect, buf: &mut Buffer) {
    use traffic_police_proto::msg::{Pattern, RuleAction as A};
    let t = &app.theme;
    let mut lines: Vec<Line> = Vec::new();
    let mut line = |spans: Vec<Span<'static>>| lines.push(Line::from(spans));
    line(vec![Span::styled(row.name.unwrap_or(row.id).to_string(), t.title())]);
    let state = if row.enabled { ("on", t.ok()) } else { ("off", t.dim()) };
    line(vec![Span::styled(state.0, state.1)]);
    for p in &row.problems {
        line(vec![Span::styled(format!("✗ {p}"), t.error())]);
    }
    if let Some(e) = row.refused {
        line(vec![Span::styled(format!("✗ the app: {e}"), t.error())]);
    }
    if let Some(rule) = row.rule {
        line(vec![]);
        line(vec![Span::styled("Match", t.title())]);
        let m = &rule.matcher;
        let pat = |p: &Option<Pattern>| match p {
            Some(Pattern::Exact(s)) => s.clone(),
            Some(Pattern::Glob(s)) => format!("{s} (glob)"),
            Some(Pattern::Regex(s)) => format!("/{s}/"),
            None => "any".into(),
        };
        line(vec![Span::styled(
            format!("  methods  {}", if m.methods.is_empty() { "any".into() } else { m.methods.join(", ") }),
            t.text(),
        )]);
        if let Some(s) = &m.scheme {
            line(vec![Span::styled(format!("  scheme   {s}"), t.text())]);
        }
        line(vec![Span::styled(format!("  host     {}", pat(&m.host)), t.text())]);
        if let Some(p) = m.port {
            line(vec![Span::styled(format!("  port     {p}"), t.text())]);
        }
        line(vec![Span::styled(format!("  path     {}", pat(&m.path)), t.text())]);
        for q in &m.query {
            line(vec![Span::styled(format!("  query    {} = {}", q.name, pat(&q.value)), t.text())]);
        }
        line(vec![]);
        line(vec![Span::styled("Actions", t.title())]);
        if rule.actions.is_empty() {
            line(vec![Span::styled("  none yet", t.dim())]);
        }
        for a in &rule.actions {
            let s = match a {
                A::Delay { ms } => format!("  delay {ms} ms"),
                A::Fail { exception, .. } => format!("  fail with {exception}"),
                A::Status { code, reason } => format!("  status {code} {}", reason.clone().unwrap_or_default()),
                A::Header { op, name, value } => {
                    format!("  header {op} {name}{}", value.as_ref().map(|v| format!(": {v}")).unwrap_or_default())
                }
                A::Body { content_type, .. } => {
                    format!(
                        "  replace the body{}",
                        content_type.as_ref().map(|c| format!(" ({c})")).unwrap_or_default()
                    )
                }
                A::Replace { find, with, regex } => {
                    let what = if *regex { "regex" } else { "text" };
                    format!("  replace {what}  {find}\n  with          {with}")
                }
                A::Unknown => "  (an action this traffic-police does not know)".into(),
            };
            for part in s.split('\n') {
                line(vec![Span::styled(part.to_string(), t.text())]);
            }
        }
        if rule.cache_rewrites {
            line(vec![Span::styled("  (the app may cache what it changes)", t.faint())]);
        }
    }
    // wrapped to its side (`[ui] wrap`), later rows two columns past their line's indent
    let width = usize::from(r.width).max(1);
    let rows: Vec<Line> = match app.prefs.wrap {
        true => (lines.iter())
            .flat_map(|l| {
                let lead = l.spans.first().map_or(0, |s| s.content.len() - s.content.trim_start_matches(' ').len());
                crate::wrap::wrap_line(l, width, lead + 2)
            })
            .collect(),
        false => lines,
    };
    let cut = rows.len() > usize::from(r.height);
    let shown = usize::from(r.height).saturating_sub(usize::from(cut));
    for (y, l) in (r.y..).zip(rows.iter().take(shown)) {
        draw_line(buf, r.x, y, r.width, l, Style::default());
    }
    if cut {
        let more = match app.keymap.key_label(Action::Activate) {
            key if key.is_empty() => "…".to_string(),
            key => format!("… {key} shows all of it"),
        };
        text(buf, r.x, r.y + shown as u16, r.width, vec![Span::styled(more, t.faint())]);
    }
}

/// The request's side: the body explorer on top (`[ui] body_height` of it), the tabs below;
/// only the tabs while the body box is off (`[ui] body_box`, `B`).
fn draw_detail_pane(app: &mut App, r: Rect, buf: &mut Buffer) {
    // the body box on top (at least 3 rows), `[ui] gap` rows, then the tabs (at least 8 rows);
    // a pane too short for both shows only the tabs
    let gap = gap_rows(app);
    app.body_box_shown = app.prefs.body_box && r.height >= 3 + gap + 8;
    if !app.body_box_shown {
        if app.focus == Focus::Preview {
            app.focus = Focus::Detail;
        }
        return draw_tabs_box(app, r, buf);
    }
    // the body box's share, 5 rows at least where the tabs leave that many (up to 0.3.1 a
    // `clamp` here panicked in a pane under 13 rows plus the gap)
    let share = u32::from(r.height) * u32::from(app.prefs.body_height) / 100;
    let most = r.height - 8 - gap;
    let top_h = (share as u16).clamp(5.min(most), most);
    let top = Rect { height: top_h, ..r };
    let bottom = Rect { y: r.y + top_h + gap, height: r.height.saturating_sub(top_h + gap), ..r };
    crate::explorer::draw(app, top, buf);
    draw_tabs_box(app, bottom, buf);
}

/// The detail tabs' box: Overview, Response, Request, Call Stack, Logs.
fn draw_tabs_box(app: &mut App, r: Rect, buf: &mut Buffer) {
    let t = app.theme.clone();
    let focused = app.focus == Focus::Detail;
    let inner = panel(buf, r, focused, &t);
    app.hits.add(r, Target::Pane(Focus::Detail));
    let labels = Tab::ALL.map(|tab| vec![Span::styled(tab.title(), t.tab(app.detail.tab == tab, focused))]);
    let at = border_labels(buf, r, r.y, false, labels.into());
    for (rect, tab) in at.iter().zip(Tab::ALL) {
        app.hits.add(*rect, Target::DetailTab(tab));
    }
    let detail::Drawn { place, shown } = detail::draw(app, inner, buf);
    scroll_bar(buf, r, &t, focused, shown);
    // bottom border: the search and where in its matches the cursor is; on the right, the JSON
    // path of the cursor line, its end when there is no room for all of it (or which message it is)
    let bottom = r.y + r.height.saturating_sub(1);
    let mut left = Vec::new();
    if !app.search.query.is_empty() {
        let label = vec![
            Span::styled("search ", t.dim()),
            Span::styled(truncate(&app.search.query, 30), t.accent()),
            Span::styled(format!(" · {}", app.search.place()), t.dim()),
        ];
        left = border_labels(buf, r, bottom, false, vec![label]);
    }
    if let Some(place) = place {
        let used: u16 = left.iter().map(|l| l.width + 1).sum();
        let room = usize::from(r.width.saturating_sub(used + 6));
        let shown = if room < 8 { String::new() } else { truncate_start(&place.content, room) };
        border_note(buf, r, bottom, &left, [vec![Span::styled(shown, place.style)]]);
    }
}

// --- status bar and overlays ---------------------------------------------------------------------

/// What the footer suggests for the focused panel: `(actions, label)`; the keys come from the
/// keymap, so remapped keys show as they are.
fn hints(app: &App) -> Vec<(&'static [Action], &'static str)> {
    use Action as A;
    let pause: &'static str = if app.recording { "pause" } else { "resume" };
    let pretty: &'static str = if app.detail.pretty { "one row each" } else { "pretty" };
    match (app.overlay, app.focus, app.view) {
        (Overlay::Columns { .. }, ..) => {
            vec![(&[A::Up, A::Down], "move"), (&[A::Activate], "show/hide"), (&[A::Back], "close")]
        }
        (Overlay::Menu, ..) => vec![(&[A::Up, A::Down], "move"), (&[A::Activate], "choose"), (&[A::Back], "close")],
        (Overlay::Apps, ..) => {
            let offered = app.on_offered();
            let hints: [(bool, &'static [Action], &'static str); 5] = [
                (true, &[A::Up, A::Down], "move"),
                (true, &[A::Activate], if offered { "attach it" } else { "go to it" }),
                (!offered && app.attached.len() > 1, &[A::RemoveItem], "detach"),
                (app.others.is_some(), &[A::SwitchApp], "another app"),
                (true, &[A::Back], "close"),
            ];
            hints.into_iter().filter(|(shows, ..)| *shows).map(|(_, keys, does)| (keys, does)).collect()
        }
        (Overlay::Palette, ..) => {
            vec![(&[A::Up, A::Down], "move"), (&[A::Activate], "run"), (&[A::Back], "close")]
        }
        (Overlay::Diff, ..) => vec![
            (&[A::Up, A::Down], "scroll"),
            (&[A::FindNext, A::FindPrev], "next/previous change"),
            (&[A::Sort], "headers in order/as sets"),
            (&[A::Copy], "copy"),
            (&[A::Back], "close"),
        ],
        (Overlay::Help, ..) if app.help.scrolls() => vec![(&[A::Up, A::Down], "scroll"), (&[A::Back], "close")],
        (Overlay::Help, ..) => vec![(&[A::Back], "close")],
        // a question shows its keys, a line typed here its own, and the cursor in a value its
        (o, ..) if o != Overlay::None => vec![],
        (_, Focus::Graph, _) => vec![
            (&[A::Left, A::Right], "move"),
            (&[A::ZoomIn, A::ZoomOut], "zoom"),
            (&[A::SelectRange], "range"),
            (&[A::GraphSource], "source"),
            (&[A::Live], "live"),
            (&[A::Back], "back"),
            (&[A::Help], "help"),
        ],
        (_, Focus::Preview, _) if app.explorer_lists_messages() => vec![
            (&[A::Up, A::Down], "move"),
            (&[A::Bottom], "follow"),
            (&[A::Activate], "open"),
            (&[A::Parsed], pretty),
            (&[A::SelectRange], "select text"),
            (&[A::HalfPageDown], "half page"),
            (&[A::Find], "search"),
            (&[A::Copy], "copy"),
            (&[A::FocusNext], "tabs"),
            (&[A::BodyBox], "hide"),
            (&[A::Back], "close"),
            (&[A::Help], "help"),
        ],
        (_, Focus::Preview, _) => vec![
            (&[A::Up, A::Down], "move"),
            (&[A::Left, A::Right], "the bodies"),
            (&[A::HalfPageDown], "half page"),
            (&[A::Activate], "fold/decode"),
            (&[A::SelectRange], "select text"),
            (&[A::FoldAll, A::UnfoldAll], "fold/unfold all"),
            (&[A::Copy], "copy"),
            (&[A::FocusNext], "tabs"),
            (&[A::BodyBox], "hide"),
            (&[A::Back], "close"),
            (&[A::Help], "help"),
        ],
        (_, Focus::Detail, _) => {
            let messages = app.detail_lists_messages();
            let body = matches!(app.detail.tab, Tab::Request | Tab::Response) && !messages;
            let searching = !app.search.query.is_empty();
            let hints: [(bool, &'static [Action], &'static str); 17] = [
                (true, &[A::Left, A::Right], "tabs"),
                (true, &[A::Up, A::Down], "move"),
                (messages, &[A::Bottom], "follow"),
                (messages, &[A::Activate], "open"),
                (messages, &[A::Parsed], pretty),
                (messages, &[A::SelectRange], "select text"),
                (body, &[A::Activate], "fold/decode"),
                (app.detail.tab == Tab::CallStack, &[A::Activate], "expand/source"),
                (true, &[A::Find], "search"),
                (searching, &[A::FindNext, A::FindPrev], "next/previous"),
                (true, &[A::Copy], "copy"),
                (body, &[A::Save], "save"),
                (body, &[A::Parsed], "parsed/source"),
                (body, &[A::Jq], "jq"),
                (!messages, &[A::SelectRange], "select text"),
                (true, &[A::Back], "close"),
                (true, &[A::Help], "help"),
            ];
            hints.into_iter().filter(|(shows, ..)| *shows).map(|(_, keys, does)| (keys, does)).collect()
        }
        (_, Focus::List, View::Logdawg) => vec![
            (&[A::Up, A::Down], "move"),
            (&[A::Find], "filter"),
            (&[A::Bottom], "follow"),
            (&[A::Activate], "open"),
            (&[A::Copy], "copy"),
            (&[A::Pause], if app.log_paused { "go on" } else { "pause" }),
            (&[A::Freeze], "freeze"),
            (&[A::Clear], "clear"),
            (&[A::ViewConnections], "requests"),
            (&[A::Help], "help"),
        ],
        (_, Focus::List, View::Threads) => vec![
            (&[A::Up, A::Down], "threads"),
            (&[A::Left, A::Right], "requests"),
            (&[A::Activate], "open"),
            (&[A::Find], "filter"),
            (&[A::Pause], pause),
            (&[A::FocusNext], "next panel"),
            (&[A::Help], "help"),
        ],
        (_, Focus::List, View::Rules) => match &app.form {
            Some(form) => form.hints(),
            None => vec![
                (&[A::Up, A::Down], "select"),
                (&[A::Pause], "on/off"),
                (&[A::Activate], "edit"),
                (&[A::AddItem], "new"),
                (&[A::MoveUp, A::MoveDown], "move"),
                (&[A::EditFile], "$EDITOR"),
                (&[A::FocusNext], "next panel"),
                (&[A::Help], "help"),
            ],
        },
        (_, Focus::List, View::Connections) => {
            let hints: [(bool, &'static [Action], &'static str); 12] = [
                (true, &[A::Activate], "open"),
                (true, &[A::Find], "filter"),
                (true, &[A::Pause], pause),
                (app.attached.len() > 1, &[A::Apps], "apps"),
                (true, &[A::Pin], "pin"),
                (true, &[A::Copy], "copy"),
                (true, &[A::Export], "export"),
                (true, &[A::Collapse], "collapse"),
                (true, &[A::Sort], "sort"),
                (true, &[A::FocusNext], "next panel"),
                (true, &[A::Quit], "quit"),
                (true, &[A::Help], "help"),
            ];
            hints.into_iter().filter(|(shows, ..)| *shows).map(|(_, keys, does)| (keys, does)).collect()
        }
    }
}

/// The block cursor that has the keys: an opened value's, or the one in a box of the open request.
fn text_cursor(app: &App) -> Option<&Caret> {
    match app.overlay {
        Overlay::Decoded => app.decoded.as_ref().map(|d| &d.caret),
        Overlay::None => app.reading(),
        _ => None,
    }
}

/// What the keys do in a text: those of the keymap as it has them, and Neovim's.
fn text_hints(app: &App, caret: &Caret) -> Vec<(String, &'static str)> {
    let key = |a: Action| app.keymap.key_label(a);
    let (back, copy) = (key(Action::Back), key(Action::Copy));
    if let Some((typed, next)) = caret.waits() {
        let mut items = vec![(typed, "then")];
        items.extend(next.into_iter().map(|(keys, what)| (keys.to_string(), what)));
        items.push((back, "cancel"));
        return items;
    }
    if caret.selection.is_some() {
        return vec![
            ("hjkl".into(), "move"),
            (copy, "copy"),
            ("o".into(), "other end"),
            ("iw i\" i{".into(), "a word, in quotes, in brackets"),
            ("v V Ctrl+V".into(), "characters, lines, block"),
            (back, "end it"),
        ];
    }
    let popup = app.overlay == Overlay::Decoded;
    let lists = match app.focus {
        Focus::Preview => app.explorer_lists_messages(),
        _ => app.detail_lists_messages(),
    };
    let form = match app.decoded.as_ref().filter(|_| popup).map(|d| d.other.as_ref()) {
        Some(other) => other.map(|o| if o.pretty { "pretty" } else { "as sent" }),
        None => lists.then_some(if app.detail.pretty { "one row each" } else { "pretty" }),
    };
    let mut items = vec![
        ("hjkl".into(), "move"),
        ("v".into(), "select"),
        ("V".into(), "select lines"),
        (copy.repeat(2), "copy the line"),
        ("Y".into(), "copy all"),
    ];
    items.extend(form.map(|does| (key(Action::Parsed), does)));
    items.extend((!popup).then(|| (key(Action::Activate), if lists { "open" } else { "fold/decode" })));
    items.push((back, if popup { "close" } else { "end" }));
    items
}

fn draw_footer(app: &App, r: Rect, buf: &mut Buffer) {
    let t = &app.theme;
    // right: a message, else notes, and the frame rate when asked for
    let mut right: Vec<Span> = Vec::new();
    if let Some(m) = app.current_message() {
        right.push(Span::styled(truncate(m, (r.width / 2) as usize), t.accent()));
    } else {
        if let Some(n) = app.frozen_events() {
            right.push(Span::styled(format!("❄ frozen · {n} new events waiting"), t.accent()));
            right.push(Span::styled(app.keymap.note(Action::Freeze, "unfreezes"), t.dim()));
        }
        if let Some(d) = app.view_store().diagnostics().iter().rev().find(|d| d.level == "warn" || d.level == "error") {
            if !right.is_empty() {
                right.push(Span::raw("  "));
            }
            right.push(Span::styled(format!("⚠ {}", d.code.replace('_', " ")), t.warn()));
        }
        if let Some(e) = app.exporting() {
            if !right.is_empty() {
                right.push(Span::raw("  "));
            }
            right.push(Span::styled(e, t.accent()));
        }
    }
    if app.frames.visible {
        let (fps, took) = app.frames.summary();
        if !right.is_empty() {
            right.push(Span::raw("  "));
        }
        right.push(Span::styled(format!("{fps} fps · {:.1} ms", took.as_secs_f64() * 1e3), t.faint()));
    }
    let right_w: usize = right.iter().map(|s| cols(&s.content)).sum();
    // left: the key hints; none with `[ui] hints = false` (messages still show)
    // a field of the rule form being typed in ends as the lines typed here do
    let typing = app.form_has_keys() && app.form.as_ref().is_some_and(|f| f.editing.is_some());
    let caret = text_cursor(app).filter(|c| app.prefs.hints || c.waits().is_some());
    let items = match (app.begun, app.prefs.hints, typing && app.overlay == Overlay::None) {
        // the first of two keys: what the next one can be (without `hints` too: it is waited for)
        (Some(first), ..) => {
            let mut items = vec![(first.to_string(), "then")];
            items.extend(app.keymap.after_labels(first));
            items.push((app.keymap.key_label(Action::Back), "cancel"));
            items
        }
        _ if caret.is_some() => caret.map(|c| text_hints(app, c)).unwrap_or_default(),
        (None, false, _) => Vec::new(),
        (None, true, true) => {
            [("Enter", "keep"), ("Tab", "next line"), ("Esc", "cancel")].map(|(k, l)| (k.into(), l)).into()
        }
        (None, true, false) => (hints(app).into_iter())
            .map(|(actions, label)| (actions.iter().map(|&a| app.keymap.key_label(a)).collect(), label))
            .collect(),
    };
    draw_hints(buf, r, t, items, right_w);
    right_text(buf, r, r.y, right);
}

/// Keys and what they do, from the left of the last line: those that fit beside what takes
/// `taken` columns on its right; the last one stays longest.
pub(crate) fn draw_hints(buf: &mut Buffer, r: Rect, t: &Theme, mut items: Vec<(String, &str)>, taken: usize) {
    items.retain(|(keys, _)| !keys.is_empty());
    let width_of = |items: &[(String, &str)]| items.iter().map(|(k, l)| cols(k) + cols(l) + 4).sum::<usize>();
    while items.len() > 1 && 1 + width_of(&items) + taken + 2 > usize::from(r.width) {
        items.remove(items.len() - 2);
    }
    let mut spans: Vec<Span> = vec![Span::raw(" ")];
    for (keys, label) in items {
        spans.push(Span::styled(keys, t.heading(true)));
        spans.push(Span::styled(format!(" {label}   "), t.dim()));
    }
    text(buf, r.x, r.y, r.width, spans);
}

// --- lines typed at the bottom -------------------------------------------------------------------

/// The line being typed over the footer (a filter, the search, jq, a path), if one is: what it is
/// for, its text, and on the right what it does so far and the keys that end it.
fn draw_input_bar(f: &mut Frame, app: &App, r: Rect) {
    let t = &app.theme;
    let ends = |enter: &str| format!("Enter {enter} · Esc cancel");
    let (label, input, error, note) = match app.overlay {
        Overlay::Filter => {
            let (n, of) = (app.view_rows().matched(), app.view_store().len());
            ("filter", &app.filter_input, app.filter_error.as_ref(), format!("{n} of {of} · {}", ends("keep")))
        }
        Overlay::LogFilter => {
            let (n, of) = (app.logdawg.lines(), app.view_store().logs().len());
            let note = format!("{n} of {of} lines · {}", ends("keep"));
            ("log filter", &app.log_filter_input, app.log_filter_error.as_ref(), note)
        }
        Overlay::Search => {
            let n = if app.search.query.is_empty() { "searches this tab".into() } else { app.search.count() };
            ("search", &app.search_input, None, format!("{n} · {}", ends("keep")))
        }
        Overlay::Jq => ("jq", &app.jq_input, None, ends("run")),
        Overlay::Prompt => match &app.prompt {
            Some(p) => (p.label, &p.input, None, ends("save")),
            None => return,
        },
        _ => return,
    };
    let search = &app.search;
    let nothing = search.matches.is_empty() && !search.query.is_empty() && !search.unfinished();
    let no_match = app.overlay == Overlay::Search && nothing;
    let (note, note_style) = match error {
        Some(e) => (e.message.clone(), t.error()),
        None => (note, if no_match { t.warn() } else { t.dim() }),
    };
    let bar = t.selected();
    let buf = f.buffer_mut();
    fill(buf, r, bar);
    let prompt = format!(" {label} ▸ ");
    let prompt_w = cols(&prompt) as u16;
    // the note takes half of the line at most
    let note = truncate(&note, usize::from(r.width / 2));
    let room = r.width.saturating_sub(prompt_w + cols(&note) as u16 + 3);
    let (shown, x) = input::window(input, usize::from(room));
    // the part that does not parse, within what shows
    let at = |b: usize| {
        let whole = (0..=b.min(shown.end)).rev().find(|&i| input.value().is_char_boundary(i));
        whole.unwrap_or(0).max(shown.start)
    };
    let bad = error.map_or(shown.end..shown.end, |e| at(e.span.start)..at(e.span.end));
    let part = |b: std::ops::Range<usize>, style: Style| Span::styled(&input.value()[b], style.patch(bar));
    let spans = vec![
        Span::styled(prompt, t.accent().patch(bar)),
        part(shown.start..bad.start, t.text()),
        part(bad.clone(), t.error().add_modifier(Modifier::UNDERLINED)),
        part(bad.end..shown.end, t.text()),
    ];
    text(buf, r.x, r.y, prompt_w + room, spans);
    right_text(buf, r, r.y, vec![Span::styled(note, note_style.patch(bar))]);
    f.set_cursor_position((r.x + prompt_w + x as u16, r.y));
}

#[cfg(test)]
mod tests {
    use traffic_police_core::SessionEvent;
    use traffic_police_core::event::RequestStarted;
    use traffic_police_core::model::TxnKey;

    use super::*;
    use crate::theme::{Depth, Palette};

    /// A request at `at`, `len` long (open when none).
    fn add(s: &mut SessionStore, txn: u64, at: Ts, len: Option<Ts>) {
        let key = TxnKey { source: 0, txn };
        s.apply(SessionEvent::Request(Box::new(RequestStarted {
            key,
            at,
            call: None,
            hop: 0,
            method: "GET".into(),
            url: "https://api.example.app/poll".into(),
            headers: Vec::new(),
            client: None,
            thread: None,
            stack: Vec::new(),
            stack_truncated: false,
            body: None,
            marks: Vec::new(),
            conn: None,
        })));
        if let Some(len) = len {
            s.apply(SessionEvent::Completed { key, at: at + len });
        }
    }

    /// `count` requests 10 ms long, one every 10 ms from 1 s on.
    fn polls(count: u64) -> SessionStore {
        let mut s = SessionStore::new();
        for txn in 0..count {
            add(&mut s, txn, NS_PER_SEC + txn * 10 * NS_PER_MS, Some(10 * NS_PER_MS));
        }
        s
    }

    /// What a Timeline of `width` cells shows with these members' bars drawn in their order: each
    /// cell's symbol and color. (A cell's background can still show a bar drawn over, from where
    /// two of its phases met; that is not compared.)
    fn drawn(s: &SessionStore, members: &[TxnIdx], window: (Ts, Ts), width: u16, now: Ts) -> Vec<(String, Color)> {
        let area = Rect::new(0, 0, width, 1);
        let mut buf = Buffer::empty(area);
        let theme = Theme::new(Palette::Dark, Depth::TrueColor);
        for &m in members {
            draw_bar(&mut buf, area, window, s.txn(m).segments(now), &theme, false);
        }
        (0..width).map(|x| (buf[(x, 0)].symbol().to_string(), buf[(x, 0)].fg)).collect()
    }

    #[test]
    fn a_group_draws_every_bar_in_the_window_unless_there_are_more_than_eighths() {
        let s = polls(2000);
        let all: Vec<TxnIdx> = (0..2000).collect();
        let now = 30 * NS_PER_SEC;
        // 20 s from 1 s: all 2,000 in it; 10 cells have 80 eighths
        let window = (NS_PER_SEC, 21 * NS_PER_SEC);
        let few = bar_members(&s, &all, window, 10, now);
        assert!(few.len() <= 81 && few.len() >= 79, "{}", few.len());
        assert!(few.windows(2).all(|w| w[0] < w[1]), "in their order");
        assert_eq!(drawn(&s, &few, window, 10, now), drawn(&s, &all, window, 10, now));
        // room for every one of them: all, in order
        assert_eq!(bar_members(&s, &all, window, 250, now), all);
        // the window holds 100 of them: those only
        let part = bar_members(&s, &all, (5 * NS_PER_SEC, 6 * NS_PER_SEC), 250, now);
        assert_eq!(part.first(), Some(&399), "the one that ends where the window starts");
        assert_eq!(part.last(), Some(&499));
    }

    /// A long request among short ones that start after it in the same eighth runs on where they
    /// do not reach, and so does an open request among ones that ended: both are kept. (The first
    /// version of bar_members kept the last bar to start in each eighth, which left out both.)
    #[test]
    fn a_long_or_open_request_in_a_group_keeps_its_bar() {
        // 0 to 10 s in 2 cells, 16 eighths of 0.625 s: 40 short requests in the first half second,
        // among them one from 0.2 s to 9 s
        let mut s = SessionStore::new();
        for txn in 0..41 {
            match txn {
                20 => add(&mut s, txn, 200 * NS_PER_MS, Some(8800 * NS_PER_MS)),
                _ => add(&mut s, txn, txn * 12 * NS_PER_MS, Some(5 * NS_PER_MS)),
            }
        }
        let (window, now) = ((0, 10 * NS_PER_SEC), 10 * NS_PER_SEC);
        let all: Vec<TxnIdx> = (0..41).collect();
        let kept = bar_members(&s, &all, window, 2, now);
        assert!(kept.contains(&20) && kept.len() < all.len(), "{kept:?}");
        let cells = drawn(&s, &kept, window, 2, now);
        assert_eq!(cells, drawn(&s, &all, window, 2, now));
        assert_ne!(cells[1].0, " ", "the long one's bar in the second cell");
        // the same with the long one still open: its bar runs to now
        let mut open = SessionStore::new();
        for txn in 0..41 {
            add(&mut open, txn, txn * 12 * NS_PER_MS, (txn != 20).then_some(5 * NS_PER_MS));
        }
        let kept = bar_members(&open, &all, window, 2, now);
        assert!(kept.contains(&20), "{kept:?}");
        assert_eq!(drawn(&open, &kept, window, 2, now), drawn(&open, &all, window, 2, now));
    }

    /// Bursts of requests with quiet stretches between them, long and open ones among them, in
    /// Timelines of 1 to 12 cells and windows that cut them: the bars kept draw what all of them
    /// do, also where only a long or open request's bar reaches.
    #[test]
    fn the_bars_kept_draw_what_all_of_them_draw() {
        let mut seed = 0x2545_F491_4F6C_DD1D_u64;
        let mut next = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let mut s = SessionStore::new();
        let mut at = 0;
        for txn in 0..600 {
            // 20 requests within 20 ms, then quiet for up to 1.5 s
            at += if txn % 20 == 0 { 200 + next(1300) } else { next(2) } * NS_PER_MS;
            let len = match next(20) {
                0 => None,
                1 | 2 => Some((500 + next(8000)) * NS_PER_MS),
                _ => Some(next(20) * NS_PER_MS),
            };
            add(&mut s, txn, at, len);
        }
        let all: Vec<TxnIdx> = (0..600).collect();
        // a second after the last one started
        let now = at + NS_PER_SEC;
        for width in 1..=12 {
            for window in [(0, 21 * NS_PER_SEC), (3 * NS_PER_SEC, 9 * NS_PER_SEC), (15 * NS_PER_SEC, 40 * NS_PER_SEC)] {
                let kept = bar_members(&s, &all, window, width, now);
                assert!(kept.windows(2).all(|w| w[0] < w[1]), "in their order");
                assert_eq!(
                    drawn(&s, &kept, window, width, now),
                    drawn(&s, &all, window, width, now),
                    "{width} cells, {window:?}"
                );
            }
        }
    }
}
