//! The TUI's layout: panel sections assembled from a snapshot. When the
//! terminal is short, the least sticky sections drop first (system, harness
//! config, events, requests); the header and the footer always survive.
//! Nothing ever scrolls — the frame always fits.

use ratatui::{
    prelude::*,
    widgets::{Block, Borders, Clear, Paragraph, Wrap},
};

use crate::alerts::Severity;
use crate::discovery::Attempt;
use crate::formatters;
use crate::harness::HarnessConfigState;
use crate::histogram;
use crate::logtail::{LogEvent, LogRequest};
use crate::procutil;
use crate::rates::{trend, Trend};
use crate::snapshot::Snapshot;
use crate::status::StatusDoc;
use crate::theme::Palette;

/// Everything the layout needs beyond the snapshot itself.
pub struct UiData<'a> {
    pub snap: &'a Snapshot,
    pub theme: &'a Palette,
    pub color: bool,
    pub interval: f64,
    pub help: bool,
    pub attempts: &'a [Attempt],
    pub history: Vec<SeriesView>,
    pub history_tab: usize,
    pub focus: u8,
    pub view: ViewState,
    /// The open theme picker (`t`), if any. While it is open, `theme`
    /// previews the picker's highlighted theme.
    pub picker: Option<&'a crate::theme::Picker>,
}

/// Transient interactive view state (selection, pause, zoom, ...). `Default`
/// is "live, nothing selected"; each feature appends its fields in its own
/// section so test literals can say `view: ViewState::default()`.
#[derive(Debug, Default, Clone)]
pub struct ViewState {
    // --- panes, request selection (phase 1) ---
    /// The request the requests pane (focus 2) has selected: its id, so
    /// a newly finished request arriving above it never moves the
    /// selection. None when nothing is selected.
    pub request_selected: Option<i64>,
    /// Whether the selected request's detail overlay is open (focus 2).
    pub request_detail: bool,
    /// Timeline rows scrolled past the newest event in the events pane
    /// (focus 3); 0 shows the newest first.
    pub events_scroll: usize,
    // --- pause, history window (phase 5) ---
    /// `space` freezes the display: the rendered snapshot, header and
    /// chart stop changing while polling and recording continue
    /// underneath. The footer marks it.
    pub paused: bool,
    /// The HISTORY chart's zoom window — `+`/`=` zooms in, `-`/`_`
    /// out through [HistoryWindow].
    pub window: HistoryWindow,

    // --- phase 2: chart overlay ---
    /// `o` cycles an overlay series on the history chart: None off,
    /// else the chart series whose markers ride over the bars (GPU,
    /// MEM, DECODE, RAM in that order).
    pub overlay: Option<usize>,
}

/// The HISTORY chart's zoom window: the newest `secs()` of samples the
/// chart shows, downsampled to its columns. The default is the window
/// the chart always showed — two minutes — and `+`/`-` step through the
/// rest, clamped at both ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HistoryWindow {
    /// The window the chart always showed: two minutes of samples.
    #[default]
    TwoMin,
    TenMin,
    OneHour,
    SixHour,
}

impl HistoryWindow {
    /// The window's length in seconds of samples.
    pub fn secs(self) -> u64 {
        match self {
            HistoryWindow::TwoMin => 120,
            HistoryWindow::TenMin => 600,
            HistoryWindow::OneHour => 3_600,
            HistoryWindow::SixHour => 21_600,
        }
    }

    /// The head line's label for the window: `2m`, `10m`, `1h`, `6h`.
    pub fn label(self) -> &'static str {
        match self {
            HistoryWindow::TwoMin => "2m",
            HistoryWindow::TenMin => "10m",
            HistoryWindow::OneHour => "1h",
            HistoryWindow::SixHour => "6h",
        }
    }

    /// One step toward more history; clamped at the widest window.
    pub fn zoom_out(self) -> Self {
        match self {
            HistoryWindow::TwoMin => HistoryWindow::TenMin,
            HistoryWindow::TenMin => HistoryWindow::OneHour,
            HistoryWindow::OneHour => HistoryWindow::SixHour,
            HistoryWindow::SixHour => HistoryWindow::SixHour,
        }
    }

    /// One step toward less history; clamped at the narrowest window.
    pub fn zoom_in(self) -> Self {
        match self {
            HistoryWindow::TwoMin => HistoryWindow::TwoMin,
            HistoryWindow::TenMin => HistoryWindow::TwoMin,
            HistoryWindow::OneHour => HistoryWindow::TenMin,
            HistoryWindow::SixHour => HistoryWindow::OneHour,
        }
    }
}

/// One sparkline series in the HISTORY panel.
#[derive(Clone, Copy)]
pub enum SeriesKind {
    /// Tokens per second.
    Speed,
    /// A 0...1 load fraction — gauge-colored (green→yellow→red).
    Load,
    /// A 0...1 hit rate — higher is better, so never colored as load.
    Hit,
    /// A latency in ms — lower is better; colored by window position.
    Time,
    /// A count (queue depth) — colored by window position.
    Count,
}

/// Clone: pausing captures the chart series as they were — a one-time
/// copy the frozen display renders from.
#[derive(Clone)]
pub struct SeriesView {
    pub label: &'static str,
    pub kind: SeriesKind,
    pub values: Vec<Option<f64>>,
}

/// The series the HISTORY strip tabs through, in order.
pub const HISTORY_SERIES: usize = 13;

/// The tab labels in [HISTORY_SERIES] order — the single source the
/// chart's tabs and mouse hit-testing both read, so a click on a drawn
/// tab selects exactly that series.
pub const HISTORY_LABELS: [&str; HISTORY_SERIES] = [
    "DECODE", "PREFILL", "GPU", "CPU", "RAM", "CACHE", "TTFT", "ITL", "QUEUE", "MEM", "REQ/s",
    "SSD W", "KV",
];

impl UiData<'_> {
    fn style(&self, fg: Color, bold: bool) -> Style {
        let mut s = Style::default().fg(fg);
        if bold {
            s = s.add_modifier(Modifier::BOLD);
        }
        if self.color {
            s
        } else {
            Style::default()
        }
    }

    /// Color for a 0...1 fraction: green when low, yellow in the middle,
    /// red when high — the gauge convention btop and splashmenubar use.
    fn level_color(&self, fraction: f64) -> Color {
        if fraction < 0.6 {
            self.theme.gauge_low
        } else if fraction < 0.85 {
            self.theme.gauge_mid
        } else {
            self.theme.gauge_high
        }
    }

    /// The color for one history sample, shared by the big chart and the
    /// stacked live gauges.
    fn series_color(&self, kind: SeriesKind, value: f64, rel: f64) -> Color {
        match kind {
            SeriesKind::Speed => speed_color(self.theme, value),
            SeriesKind::Hit => {
                if value >= 0.9 {
                    self.theme.gauge_low
                } else if value >= 0.5 {
                    self.theme.gauge_mid
                } else {
                    self.theme.gauge_high
                }
            }
            // Latency and queue depth: higher is worse, so color by
            // position in the window, not by an absolute band.
            SeriesKind::Time | SeriesKind::Count => self.level_color(rel),
            SeriesKind::Load => self.level_color(value),
        }
    }
}

/// Renders one frame.
pub fn render(frame: &mut Frame, data: &UiData) {
    let _ = render_capture(frame, data);
}

/// Like [render], but returns the HISTORY head line's rect whenever the
/// tab strip is on screen. Mouse clicks are hit-tested against exactly
/// these coordinates — the ones the chart was actually drawn with — so
/// the hit logic carries no hardcoded screen positions and works at
/// every dashboard and fallback size. None when no tabs are visible
/// (help, not-found, a focus pane, or a terminal too small to draw).
pub fn render_capture(frame: &mut Frame, data: &UiData) -> Option<Rect> {
    let rect = render_screen(frame, data);
    paint_theme_ground(frame.buffer_mut(), data);
    rect
}

/// Lays the theme's background and default text color under everything
/// drawn: any cell still on the terminal's default colors takes them.
/// Done as a pass over the finished buffer so no widget (a `Clear`ed
/// popup, a freshly built chart cell) can punch a hole in it. A theme
/// without `bg`/`fg`, or `--no-color`, leaves the terminal's colors.
fn paint_theme_ground(buf: &mut ratatui::buffer::Buffer, data: &UiData) {
    if !data.color {
        return;
    }
    let (bg, fg) = (data.theme.bg, data.theme.fg);
    if bg.is_none() && fg.is_none() {
        return;
    }
    for cell in buf.content.iter_mut() {
        if let Some(bg) = bg {
            if cell.bg == Color::Reset {
                cell.bg = bg;
            }
        }
        if let Some(fg) = fg {
            if cell.fg == Color::Reset {
                cell.fg = fg;
            }
        }
    }
}

fn render_screen(frame: &mut Frame, data: &UiData) -> Option<Rect> {
    let area = frame.area();
    if area.width < 20 || area.height < 4 {
        return None; // too small to draw anything meaningful
    }
    if data.help {
        // Help owns the screen; the picker never draws over it.
        render_help(frame, data, area);
        return None;
    }
    let rect = if data.snap.port.is_none() {
        render_not_found(frame, data, area);
        None
    } else {
        let rect = render_main(frame, data, area);
        // render_history draws no tabs when the history is empty (its
        // area is always tall enough in these modes), so the
        // dashboard/fallback rect would otherwise be a phantom click
        // target.
        if data.history.is_empty() {
            None
        } else {
            rect
        }
    };
    // The theme picker rides over whatever is underneath: the
    // dashboard stays visible while the highlighted theme previews.
    if data.picker.is_some() {
        render_picker(frame, data, area);
    }
    rect
}

// MARK: - Main frame

fn render_main(frame: &mut Frame, data: &UiData, area: Rect) -> Option<Rect> {
    // Focus mode (1/2/3/4/5): one pane at a time; header and footer stay.
    if data.focus != 0 {
        render_header(frame, data, Rect { height: 2, ..area });
        let band = Rect {
            y: area.y + 2,
            height: area.height.saturating_sub(3),
            ..area
        };
        match data.focus {
            1 => render_server(frame, data, band),
            2 => {
                render_requests(frame, data, band);
                // The detail overlay rides the requests pane: Enter
                // toggles it, Esc closes it again.
                if data.view.request_detail {
                    if let Some(id) = data.view.request_selected {
                        render_request_detail(frame, data, band, id);
                    }
                }
            }
            3 => render_events(frame, data, band),
            4 => render_storage(frame, data, band),
            5 => render_host(frame, data, band),
            6 => render_latency(frame, data, band),
            _ => {}
        }
        render_footer(
            frame,
            data,
            Rect {
                y: area.y + area.height - 1,
                height: 1,
                ..area
            },
        );
        return None;
    }
    // The dashboard: live gauges stacked upper left, the big history chart
    // to their right, and the text metrics in a grid across the bottom.
    // Below this width/height the single-column fallback keeps things
    // readable instead of squeezing the grid.
    if area.width >= 104 && area.height >= 26 {
        return render_dashboard(frame, data, area);
    }

    // Section heights. Widgets clip to their area anyway; these only drive
    // the keep/drop decision.
    let server_h = if data.snap.status.is_some() {
        // Columns only; the cache line is its own section now.
        9 + usize::from(area.width < 104)
    } else if data.snap.fetch_error.is_some() {
        2
    } else {
        0
    };
    let requests_h = 1
        + 6
        + if !data.snap.log_finished.is_empty() {
            5
        } else {
            1
        }
        + 1;
    let system_h = 2;
    let history_h = 4;
    // The cache line is its own section now, after the live graph and
    // the history chart.
    let cache_h = data
        .snap
        .status
        .as_ref()
        .map(|doc| cache_rows(data, doc).len())
        .unwrap_or(0);
    // The SERVER section: the server's own counters the TUI did not show
    // before (ANE, SSD reads, loop health, weights) plus TODAY, plus
    // splash's engine-state rows while the server reports them — 1.8.1's
    // GPU share and strict thinking, 1.8.2's transport state.
    let server_x_h = data
        .snap
        .status
        .as_ref()
        .map(|doc| {
            6 + usize::from(gpu_share_value(doc).is_some())
                + usize::from(strict_thinking_value(doc).is_some())
                + usize::from(engine_value(doc).is_some())
        })
        .unwrap_or(0);

    struct Section {
        sticky: i64,
        display: u8,
        height: usize,
        /// Height kept when the full height does not fit: panels that
        /// degrade to a summary row instead of vanishing.
        fallback: usize,
        /// Set when the panel was kept at its fallback height.
        degraded: bool,
    }
    let mut sections = vec![
        Section {
            sticky: 85,
            display: 0,
            height: server_h,
            fallback: 0,
            degraded: false,
        },
        Section {
            sticky: 84,
            display: 1,
            height: system_h,
            fallback: 0,
            degraded: false,
        },
        Section {
            sticky: 83,
            display: 2,
            height: history_h,
            fallback: 0,
            degraded: false,
        },
        Section {
            sticky: 70,
            display: 3,
            height: cache_h,
            fallback: 0,
            degraded: false,
        },
        Section {
            sticky: 80,
            display: 4,
            height: requests_h,
            fallback: 2,
            degraded: false,
        },
        // The SERVER section degrades to its two-line compact summary —
        // the loop's tick and today's counts — rather than vanishing:
        // the server's vital signs stay on short terminals too.
        Section {
            sticky: 62,
            display: 5,
            height: server_x_h,
            fallback: 2,
            degraded: false,
        },
    ];
    sections.retain(|s| s.height > 0);

    // Keep pass: highest sticky first, each kept if it fits the remaining
    // budget at full height — or, for panels that degrade, at fallback.
    let mut budget = area.height.saturating_sub(3) as i64; // header 2 + footer 1
    let mut kept_sticky: Vec<i64> = Vec::new();
    let mut order: Vec<&mut Section> = sections.iter_mut().collect();
    order.sort_by_key(|s| std::cmp::Reverse(s.sticky));
    for s in order {
        if (s.height as i64) <= budget {
            budget -= s.height as i64;
            kept_sticky.push(s.sticky);
        } else if (s.fallback as i64) <= budget {
            budget -= s.fallback as i64;
            kept_sticky.push(s.sticky);
            s.height = s.fallback;
            s.degraded = true;
        }
    }
    sections.retain(|s| kept_sticky.contains(&s.sticky));
    sections.sort_by_key(|s| s.display);
    // The chart absorbs whatever budget the kept sections leave, so tall
    // terminals grow the graph instead of leaving a blank band above the
    // footer.
    let leftover = budget.max(0) as usize;
    if let Some(h) = sections.iter_mut().find(|s| s.display == 2) {
        h.height += leftover;
    }

    let mut constraints: Vec<Constraint> = vec![Constraint::Length(2)];
    for s in &sections {
        constraints.push(Constraint::Length(s.height as u16));
    }
    constraints.push(Constraint::Min(0)); // slack
    constraints.push(Constraint::Length(1)); // footer
    let layout = Layout::vertical(constraints).split(area);

    render_header(frame, data, layout[0]);
    let mut history_head = None;
    for (idx, s) in sections.iter().enumerate() {
        let section_area = layout[idx + 1];
        match s.display {
            0 => render_server(frame, data, section_area),
            1 => render_system(frame, data, section_area),
            2 => {
                render_history(frame, data, section_area);
                history_head = Some(Rect {
                    height: 1,
                    ..section_area
                });
            }
            3 => render_cache(frame, data, section_area),
            4 => render_requests(frame, data, section_area),
            5 => {
                if s.degraded {
                    render_server_compact(frame, data, section_area);
                } else {
                    render_server_extra(frame, data, section_area);
                }
            }
            _ => {}
        }
    }
    render_footer(frame, data, layout[layout.len() - 1]);
    history_head
}

// MARK: - Dashboard layout

/// The six live gauges stacked in the dashboard's upper-left corner.
const LIVE_SERIES: [&str; 6] = ["DECODE", "PREFILL", "GPU", "CPU", "RAM", "CACHE"];

/// The live gauges scale against the newest 120 samples — the short
/// window they always peaked against — not the chart's zoom window,
/// which can span six hours and would flatten today's bar.
const LIVE_PEAK_SAMPLES: usize = 120;

/// The dashboard at normal terminal sizes: live gauges stacked upper
/// left, the selected history chart filling the upper right, and the
/// textual metrics in a grid across the bottom.
fn render_dashboard(frame: &mut Frame, data: &UiData, area: Rect) -> Option<Rect> {
    let content = Rect {
        y: area.y + 2,
        height: area.height.saturating_sub(3),
        ..area
    };
    let avail = content.height as usize;
    // Grow the charts with the terminal, but never take the nine lines
    // the bottom grid needs for its first row.
    let top_h = ((avail * 45) / 100)
        .clamp(12, 18)
        .min(avail.saturating_sub(9))
        .max(1) as u16;
    let top_area = Rect {
        height: top_h,
        ..content
    };
    let bottom_area = Rect {
        y: content.y + top_h,
        height: content.height.saturating_sub(top_h),
        ..content
    };
    let left_w = live_gauge_width(area.width);
    let cols = Layout::horizontal([
        Constraint::Length(left_w),
        Constraint::Length(2),
        Constraint::Min(0),
    ])
    .split(top_area);

    render_header(frame, data, Rect { height: 2, ..area });
    render_live_charts(frame, data, cols[0]);
    render_history(frame, data, cols[2]);
    render_metrics_grid(frame, data, bottom_area);
    render_footer(
        frame,
        data,
        Rect {
            y: area.y + area.height - 1,
            height: 1,
            ..area
        },
    );
    // The HISTORY head line's rect — the tab strip's hit region.
    Some(Rect {
        height: 1,
        ..cols[2]
    })
}

fn render_live_charts(frame: &mut Frame, data: &UiData, area: Rect) {
    if area.height == 0 {
        return;
    }
    // Never below one row: a gauge squeezed out of space still shows its
    // label, so a cramped column degrades visibly instead of going blank.
    let base = (area.height / LIVE_SERIES.len() as u16).max(1);
    let mut y = area.y;
    for (i, label) in LIVE_SERIES.iter().enumerate() {
        let remaining = area.y + area.height - y;
        if remaining == 0 {
            break;
        }
        let h = if i + 1 == LIVE_SERIES.len() {
            remaining
        } else {
            base.min(remaining)
        };
        if h == 0 {
            break;
        }
        render_live_chart(
            frame,
            data,
            Rect {
                y,
                height: h,
                ..area
            },
            label,
        );
        y += h;
    }
}

/// One live gauge: a label/current-value row with a horizontal bar for the
/// current reading underneath. The labels match the first six history
/// series, so Tab still controls the history chart beside them.
fn render_live_chart(frame: &mut Frame, data: &UiData, area: Rect, label: &str) {
    let Some(series) = data.history.iter().find(|s| s.label == label) else {
        return;
    };
    let p = data.theme;
    let cur = series.values.last().copied().flatten();
    // One color grammar with the chart: series_color owns the bands, the
    // head row only picks the text. Time and count stay neutral here.
    let (text, color) = match (series.kind, cur) {
        (SeriesKind::Time, Some(v)) => (format!("{v:.1} ms"), p.label),
        (SeriesKind::Count, Some(v)) => (formatters::int(Some(v)), p.label),
        (_, Some(v)) => (
            match series.kind {
                SeriesKind::Speed => format!("{} tok/s", formatters::int(Some(v))),
                _ => formatters::percent(Some(v)),
            },
            data.series_color(series.kind, v, 0.0),
        ),
        _ => ("—".to_string(), p.muted),
    };
    let head = Line::from(vec![
        Span::styled(format!("{label:<8}"), data.style(p.label, true)),
        Span::styled(text, data.style(color, false)),
    ]);
    frame.render_widget(Paragraph::new(head), Rect { height: 1, ..area });
    if area.height < 2 {
        return;
    }

    // The row under the label is a gauge for the current value: 0...100%
    // for loads and hit rates, and relative to the window peak for the
    // speed series so a 98 tok/s decode still reads against a 450 tok/s
    // burst.
    let peak = series
        .values
        .iter()
        .rev()
        .take(LIVE_PEAK_SAMPLES)
        .filter_map(|v| *v)
        .fold(0.0f64, f64::max);
    let fraction = match (series.kind, cur) {
        (SeriesKind::Load | SeriesKind::Hit, Some(v)) => Some(v.clamp(0.0, 1.0)),
        (_, Some(v)) => Some(if peak > 0.0 {
            (v / peak).clamp(0.0, 1.0)
        } else {
            0.0
        }),
        _ => None,
    };
    let gauge_color = match (cur, fraction) {
        (Some(v), Some(f)) => data.series_color(series.kind, v, f),
        _ => p.muted,
    };
    let width = area.width as usize;
    let filled = fraction
        .map(|f| (f * width as f64).round() as usize)
        .unwrap_or(0)
        .min(width);
    let mut spans: Vec<Span> = Vec::new();
    if filled > 0 {
        spans.push(Span::styled(
            "█".repeat(filled),
            data.style(gauge_color, false),
        ));
    }
    if width > filled {
        spans.push(Span::styled(
            "░".repeat(width - filled),
            data.style(p.muted, false),
        ));
    }
    frame.render_widget(
        Paragraph::new(Line::from(spans)),
        Rect {
            y: area.y + 1,
            height: 1,
            ..area
        },
    );
}

/// The bottom half of the dashboard: the resources column (METAL MEMORY,
/// with the compact SERVER summary beneath it when narrow) beside
/// throughput and scheduler, cache and a full-width requests column
/// below. METAL MEMORY sits in the first column so the resource gauges
/// above stack straight onto it; throughput follows directly under the
/// history chart.
fn render_metrics_grid(frame: &mut Frame, data: &UiData, area: Rect) {
    if area.height == 0 {
        return;
    }
    let row1_h = area.height.min(9);
    let row1 = Rect {
        height: row1_h,
        ..area
    };
    if area.width >= 140 {
        // Wide: the resources column rides beside the gauges above it,
        // server keeps the fourth slot — wide enough for the today row —
        // and the whole second row goes to cache and a full-width
        // requests column.
        let cols = Layout::horizontal([
            Constraint::Percentage(24),
            Constraint::Length(2),
            Constraint::Percentage(25),
            Constraint::Length(2),
            Constraint::Percentage(20),
            Constraint::Length(2),
            Constraint::Percentage(28),
        ])
        .split(row1);
        render_memory(frame, data, cols[0]);
        render_throughput(frame, data, cols[2]);
        render_scheduler(frame, data, cols[4]);
        render_server_extra(frame, data, cols[6]);

        if area.height > row1_h {
            let row2 = Rect {
                y: area.y + row1_h,
                height: area.height - row1_h,
                ..area
            };
            let cols = Layout::horizontal([
                Constraint::Length(32),
                Constraint::Length(2),
                Constraint::Min(0),
            ])
            .split(row2);
            render_cache(frame, data, cols[0]);
            render_requests(frame, data, cols[2]);
        }
        return;
    }

    let cols = Layout::horizontal([
        Constraint::Percentage(30),
        Constraint::Length(2),
        Constraint::Percentage(40),
        Constraint::Length(2),
        Constraint::Percentage(30),
    ])
    .split(row1);
    // The first column is the resources stack: METAL MEMORY over the
    // compact SERVER summary, directly beneath the resource gauges. The
    // full SERVER section needs the wide layout. The summary grows a
    // third line — the memory stack one row less — only when splash's
    // engine state has something to show.
    let server_h = 2 + usize::from(
        data.snap
            .status
            .as_ref()
            .and_then(server_state_line)
            .is_some(),
    );
    let first = Layout::vertical([
        Constraint::Length(row1_h.saturating_sub(server_h as u16)),
        Constraint::Length(server_h as u16),
    ])
    .split(cols[0]);
    render_memory(frame, data, first[0]);
    render_server_compact(frame, data, first[1]);
    render_throughput(frame, data, cols[2]);
    render_scheduler(frame, data, cols[4]);

    if area.height > row1_h {
        let row2 = Rect {
            y: area.y + row1_h,
            height: area.height - row1_h,
            ..area
        };
        // Cache takes a content-fit width; requests owns the rest of the
        // row, exactly as in the wide layout.
        let cols = Layout::horizontal([
            Constraint::Length(32),
            Constraint::Length(2),
            Constraint::Min(0),
        ])
        .split(row2);
        render_cache(frame, data, cols[0]);
        render_requests(frame, data, cols[2]);
    }
}

/// A two-line SERVER summary for the narrower dashboard, where the full
/// section does not fit beside a full-width requests panel — three lines
/// when splash's engine state has something to say, the extra line
/// clipping away where the area holds only two.
fn render_server_compact(frame: &mut Frame, data: &UiData, area: Rect) {
    let p = data.theme;
    let mut lines = vec![Line::from(Span::styled(
        "SERVER",
        data.style(p.label, true),
    ))];
    if let Some(doc) = &data.snap.status {
        let tick = doc
            .loop_max_tick_ms()
            .map(|t| format!("tick {:.1} s", t / 1000.0))
            .unwrap_or_else(|| "tick —".to_string());
        let today = format!(
            "today {} req",
            formatters::int(Some(data.snap.today_done as f64))
        );
        lines.push(Line::from(vec![
            Span::styled(tick, data.style(p.label, false)),
            Span::styled(" · ", data.style(p.muted, false)),
            Span::styled(today, data.style(p.label, false)),
        ]));
    }
    if let Some(state) = data.snap.status.as_ref().and_then(server_state_line) {
        lines.push(Line::from(Span::styled(state, data.style(p.label, false))));
    }
    frame.render_widget(Paragraph::new(lines), area);
}

fn render_throughput(frame: &mut Frame, data: &UiData, area: Rect) {
    let Some(doc) = &data.snap.status else {
        return;
    };
    let lines: Vec<Line> = throughput_lines(data, doc, area.width as usize)
        .into_iter()
        .map(Line::from)
        .collect();
    frame.render_widget(Paragraph::new(lines), area);
}

fn render_scheduler(frame: &mut Frame, data: &UiData, area: Rect) {
    let Some(doc) = &data.snap.status else {
        return;
    };
    let lines: Vec<Line> = scheduler_lines(data, doc, area.height as usize, area.width as usize)
        .into_iter()
        .map(Line::from)
        .collect();
    frame.render_widget(Paragraph::new(lines), area);
}

/// Width of the live gauge column (and so of every bar gauge) at a
/// terminal `total` columns wide.
fn live_gauge_width(total: u16) -> u16 {
    if total >= 128 {
        32
    } else {
        28
    }
}

fn render_memory(frame: &mut Frame, data: &UiData, area: Rect) {
    let Some(doc) = &data.snap.status else {
        return;
    };
    let lines: Vec<Line> = memory_lines(
        data,
        doc,
        area.width as usize,
        area.height as usize,
        live_gauge_width(frame.area().width) as usize,
    )
    .into_iter()
    .map(Line::from)
    .collect();
    frame.render_widget(Paragraph::new(lines), area);
}

/// Truncate to `w` columns with a trailing ellipsis, instead of letting
/// the terminal hard-clip a cell mid-word.
fn ellipsize(s: &str, w: usize) -> String {
    let n = s.chars().count();
    if n <= w {
        return s.to_string();
    }
    if w <= 1 {
        return "…".to_string();
    }
    let mut out: String = s.chars().take(w - 1).collect();
    out.push('…');
    out
}

// MARK: - Header

fn render_header(frame: &mut Frame, data: &UiData, area: Rect) {
    let p = data.theme;
    let w = area.width as usize;
    let mut line1 = Line::default();
    line1.push_span(Span::styled("splash-btop ", data.style(p.accent, true)));
    if let Some(port) = data.snap.port {
        line1.push_span(Span::styled(
            format!("· splash @ 127.0.0.1:{port}"),
            data.style(p.label, false),
        ));
        if let Some(pid) = data.snap.server_pid {
            if w >= 96 {
                line1.push_span(Span::styled(
                    format!(" · pid {pid}"),
                    data.style(p.muted, false),
                ));
            }
        }
        if let Some(doc) = &data.snap.status {
            if w >= 80 {
                line1.push_span(Span::styled(
                    format!(" · up {}", formatters::duration(doc.uptime_seconds())),
                    data.style(p.muted, false),
                ));
            }
        }
    } else {
        line1.push_span(Span::styled("· no server", data.style(p.crit, true)));
    }
    let used: usize = line1.iter().map(|s| s.width()).sum();
    // Active alerts take the right-hand slot the theme name otherwise
    // holds: an operator needs the warning more than the theme label.
    let (right, right_style) = match alert_badge(data, w.saturating_sub(used + 2)) {
        Some((text, color)) => (text, data.style(color, true)),
        None => (p.name.to_string(), data.style(p.muted, false)),
    };
    let right_width: usize = right.chars().count();
    if w >= 72 && w > used + right_width + 1 {
        line1.push_span(Span::raw(" ".repeat(w - used - right_width)));
        line1.push_span(Span::styled(right, right_style));
    }

    let mut line2 = Line::default();
    if let Some(doc) = &data.snap.status {
        // Line 2 leads with the server's health and warnings — ready,
        // thermal, pressure, weights — then the separator, the model
        // cell, and the model's diagnostics (context, modalities). The
        // operational signals (ready, pressure) and the separator never
        // drop; under width pressure the model cell and its diagnostics
        // truncate first — they are the secondary reading. The old fixed
        // reserves (56/34 cols) were smaller than the measured tail
        // (74-100 cols), so pressure and weights hard-clipped at every
        // width the dashboard uses; the ranked segments below keep as
        // many as fit instead.
        const MIN_MODEL: usize = 8;
        const SEP: &str = "    ";
        struct Seg {
            text: String,
            color: Color,
            bold: bool,
            /// 0 never drops; higher ranks drop first under pressure.
            rank: usize,
        }
        let mut segs: Vec<Seg> = Vec::new();
        let ready = doc.ready() == Some(true);
        segs.push(Seg {
            text: if ready { "ready" } else { "not ready" }.to_string(),
            color: if ready { p.ok } else { p.crit },
            bold: true,
            rank: 0,
        });
        if let Some(thermal) = doc.thermal_state() {
            let color = match thermal {
                "nominal" => p.ok,
                "fair" | "serious" => p.warn,
                _ => p.crit,
            };
            segs.push(Seg {
                text: format!(" · thermal {thermal}"),
                color,
                bold: false,
                rank: 1,
            });
        }
        if let Some(pressure) = doc.memory_pressure() {
            segs.push(Seg {
                text: format!(" · pressure {pressure}"),
                color: if pressure == "normal" {
                    p.muted
                } else {
                    p.warn
                },
                bold: false,
                rank: 0,
            });
        }
        if doc.weights_released() == Some(true) {
            segs.push(Seg {
                text: " · weights released (idle)".to_string(),
                color: p.warn,
                bold: false,
                rank: 2,
            });
        } else if doc.weights_restoring() == Some(true) {
            segs.push(Seg {
                text: " · restoring weights".to_string(),
                color: p.warn,
                bold: false,
                rank: 2,
            });
        }
        segs.push(Seg {
            text: SEP.to_string(),
            color: p.muted,
            bold: false,
            rank: 0,
        });
        if let Some(ctx) = doc.maximum_context_tokens() {
            segs.push(Seg {
                text: format!("ctx {}", formatters::tokens(Some(ctx as f64))),
                color: p.muted,
                bold: false,
                rank: 4,
            });
        }
        let modalities = doc.input_modalities();
        if !modalities.is_empty() {
            segs.push(Seg {
                text: format!(" · {}", modalities.join("+")),
                color: p.muted,
                bold: false,
                rank: 3,
            });
        } else if doc.vision() == Some(true) {
            segs.push(Seg {
                text: " · vision".to_string(),
                color: p.muted,
                bold: false,
                rank: 3,
            });
        }

        let width_of = |s: &Seg| s.text.chars().count();
        let base: usize = segs.iter().filter(|s| s.rank == 0).map(&width_of).sum();
        // Greedy keep, lowest rank (most important) first; skip what
        // does not fit.
        let mut kept: Vec<usize> = Vec::new();
        let mut used = base;
        for rank in 1..=4 {
            for (i, s) in segs.iter().enumerate() {
                if s.rank == rank && used + width_of(s) <= w {
                    used += width_of(s);
                    kept.push(i);
                }
            }
        }
        // Guarantee the minimum model cell by dropping the least
        // important kept segments (highest ranks kept last).
        while w.saturating_sub(used + 2) < MIN_MODEL && !kept.is_empty() {
            let i = kept.pop().unwrap();
            used -= width_of(&segs[i]);
        }
        let model_w = w.saturating_sub(used + 2).max(MIN_MODEL);
        let model_cell = Span::styled(
            format!(
                " {} ",
                ellipsize(doc.served_model().unwrap_or("?"), model_w)
            ),
            data.style(p.accent, true),
        );
        // Health segments first; the model cell rides in right after the
        // separator, so it truncates before the health signals do.
        let mut model_placed = false;
        for (i, s) in segs.iter().enumerate() {
            let show = s.rank == 0 || kept.contains(&i);
            if show {
                line2.push_span(Span::styled(s.text.clone(), data.style(s.color, s.bold)));
            }
            if !model_placed && show && s.text == SEP {
                line2.push_span(model_cell.clone());
                model_placed = true;
            }
        }
    } else if let Some(err) = &data.snap.fetch_error {
        line2.push_span(Span::styled(
            format!("status unavailable: {err}"),
            data.style(p.warn, false),
        ));
    }
    frame.render_widget(Paragraph::new(vec![line1, line2]), area);
}

/// The header's alert badge: `▲ ` then the active alerts' messages,
/// critical first (the engine sorts them), ellipsized to `max` columns,
/// in the worst severity's color. None when nothing is active or the
/// room is too small to say anything useful.
fn alert_badge(data: &UiData, max: usize) -> Option<(String, Color)> {
    const MIN_BADGE: usize = 12;
    let worst = data.snap.alerts.first()?.severity;
    if max < MIN_BADGE {
        return None;
    }
    let text = data
        .snap
        .alerts
        .iter()
        .map(|a| a.message.as_str())
        .collect::<Vec<_>>()
        .join(" · ");
    let color = match worst {
        Severity::Crit => data.theme.crit,
        Severity::Warn => data.theme.warn,
    };
    Some((ellipsize(&format!("▲ {text}"), max), color))
}

/// Decode/prefill health color: 50+ tok/s low band, 20+ mid band, under
/// 20 high band — an absolute reading, not window-relative.
fn speed_color(p: &Palette, v: f64) -> Color {
    if v >= 50.0 {
        p.gauge_low
    } else if v >= 20.0 {
        p.gauge_mid
    } else {
        p.gauge_high
    }
}

// MARK: - Server block (throughput / scheduler / memory, cache & disk)

fn render_server(frame: &mut Frame, data: &UiData, area: Rect) {
    let Some(doc) = &data.snap.status else {
        if let Some(err) = &data.snap.fetch_error {
            let line = Line::from(Span::styled(
                format!("  status unavailable: {err}"),
                data.style(data.theme.warn, false),
            ));
            frame.render_widget(Paragraph::new(line), area);
        }
        return;
    };
    let w = area.width as usize;
    let mut columns: usize = if w >= 104 { 3 } else { 2 };
    let mut col_width = ((w.saturating_sub(8)) / columns).max(20);

    let throughput = throughput_lines(data, doc, col_width.saturating_sub(2));
    // The column grid only holds while no row's earlier column outgrows
    // col_width: a long value would push the next column off its start.
    // Widen the column when the widened grid still fits; otherwise drop
    // to two columns, where the compact scheduler line takes over.
    let widest = throughput
        .iter()
        .map(|s| s.iter().map(|sp| sp.width()).sum::<usize>())
        .max()
        .unwrap_or(0);
    if columns == 3 && widest + 2 > col_width {
        if 2 * (widest + 2) + col_width + 8 <= w {
            col_width = widest + 2;
        } else {
            columns = 2;
            col_width = ((w.saturating_sub(8)) / 2).max(20);
        }
    }
    let scheduler = scheduler_lines(data, doc, area.height as usize, col_width);

    let mut chosen: Vec<&Vec<Vec<Span>>> = vec![&throughput];
    if columns == 3 {
        chosen.push(&scheduler);
    }
    // A row wider than col_width eats the inter-column padding and
    // smashes into the next column: keep the width at least the widest
    // row of the non-last columns plus a two-space gap.
    let widest = chosen
        .iter()
        .flat_map(|c| c.iter())
        .map(|s| s.iter().map(|sp| sp.width()).sum::<usize>())
        .max()
        .unwrap_or(0);
    let col_width = col_width.max(widest + 2);

    let memory = memory_lines(
        data,
        doc,
        col_width,
        area.height as usize,
        live_gauge_width(frame.area().width) as usize,
    );
    chosen.push(&memory);

    let mut lines = grid_rows(&chosen, col_width);
    if columns == 2 {
        if let Some(line) = compact_scheduler_line(data, doc) {
            lines.push(line);
        }
    }
    // A free row under the grid: the agents tally, which the events pane
    // spells out in full. With no row to spare it is skipped — the grid
    // height never grows for it.
    if lines.len() < area.height as usize {
        if let Some(line) = agents_summary_line(data) {
            lines.push(line);
        }
    }
    frame.render_widget(Paragraph::new(lines), area);
}

/// The column grid's rows: every column padded to `col_width` so the next
/// column's keys share one start; a column shorter than the tallest simply
/// ends its rows. Shared by the server block and the storage pane.
fn grid_rows<'a>(chosen: &[&Vec<Vec<Span<'a>>>], col_width: usize) -> Vec<Line<'a>> {
    let rows = chosen.iter().map(|c| c.len()).max().unwrap_or(0);
    let mut lines: Vec<Line> = Vec::with_capacity(rows);
    for row in 0..rows {
        let mut spans: Vec<Span> = Vec::new();
        for (idx, col) in chosen.iter().enumerate() {
            if let Some(col_spans) = col.get(row) {
                spans.extend_from_slice(col_spans);
            }
            if idx < chosen.len() - 1 {
                let text_len: usize = col
                    .get(row)
                    .map(|s| s.iter().map(|sp| sp.width()).sum())
                    .unwrap_or(0);
                spans.push(Span::raw(" ".repeat(col_width.saturating_sub(text_len))));
            }
        }
        lines.push(Line::from(spans));
    }
    lines
}

/// The one-row agents tally for the SERVER grid: how many harness configs
/// point at this server versus another URL. None when neither count has
/// anything to say — the row would be noise.
fn agents_summary_line(data: &UiData) -> Option<Line<'static>> {
    let connected = data
        .snap
        .harness_states
        .iter()
        .filter(|(_, _, s)| matches!(s, HarnessConfigState::Connected))
        .count();
    let elsewhere = data
        .snap
        .harness_states
        .iter()
        .filter(|(_, _, s)| matches!(s, HarnessConfigState::Elsewhere(_)))
        .count();
    if connected == 0 && elsewhere == 0 {
        return None;
    }
    let mut parts = Vec::new();
    if connected > 0 {
        parts.push(format!("{connected} connected"));
    }
    if elsewhere > 0 {
        parts.push(format!("{elsewhere} elsewhere"));
    }
    Some(Line::from(Span::styled(
        format!("agents {}", parts.join(" · ")),
        data.style(data.theme.muted, false),
    )))
}

/// The cache & disk line, its own section now that the live graph and
/// the history chart sit between the server columns and the cache.
fn render_cache(frame: &mut Frame, data: &UiData, area: Rect) {
    let Some(doc) = &data.snap.status else {
        return;
    };
    let rows = cache_rows(data, doc);
    if rows.len() > 1 {
        let lines: Vec<Line> = rows.into_iter().map(Line::from).collect();
        frame.render_widget(Paragraph::new(lines), area);
    }
}

/// One-line scheduler summary for widths too narrow for the column.
fn compact_scheduler_line(data: &UiData, doc: &StatusDoc) -> Option<Line<'static>> {
    let p = data.theme;
    let q = doc.queued()?;
    let mut parts = vec![
        format!("q{q}"),
        format!("pre{}", doc.prefilling()?),
        format!("dec{}", doc.decoding()?),
    ];
    if let Some(w) = doc.waiting_resources() {
        parts.push(format!("wait{w}"));
    }
    if let Some(a) = doc.admission_waiting() {
        let oldest = doc
            .admission_oldest_wait_ms()
            .map(|ms| format!(" ({})", formatters::ms(Some(ms))))
            .unwrap_or_default();
        parts.push(format!("adm{a}{oldest}"));
    }
    let mut spans = vec![Span::styled("sched  ", data.style(p.label, true))];
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw(" · "));
        }
        spans.push(Span::raw(part.clone()));
    }
    Some(Line::from(spans))
}

fn kv_spans<'a>(data: &UiData, key: &str, value: &str, value_style: Style) -> Vec<Span<'a>> {
    vec![
        Span::styled(format!("{key:<12}"), data.style(data.theme.muted, false)),
        Span::styled(value.to_string(), value_style),
    ]
}

/// The windowed values of one history series, by label — empty when
/// the series is not in the chart (no history, a capture without it).
fn series_values<'a>(data: &'a UiData, label: &str) -> &'a [Option<f64>] {
    data.history
        .iter()
        .find(|s| s.label == label)
        .map(|s| s.values.as_slice())
        .unwrap_or(&[])
}

/// The trend arrow for one history series: ↑ warn when rising — worse
/// for the latency figures — ↓ ok when falling, nothing when flat or
/// the data is too thin to call.
fn trend_spans(data: &UiData, label: &str) -> Vec<Span<'static>> {
    let p = data.theme;
    match trend(series_values(data, label)) {
        Some(Trend::Up) => vec![Span::styled("↑", data.style(p.warn, false))],
        Some(Trend::Down) => vec![Span::styled("↓", data.style(p.ok, false))],
        _ => Vec::new(),
    }
}

/// One percentile row — `p50 v  p95 v` — with the trend arrow behind
/// the p50 figure when the series' trend reads a direction and the row
/// still fits `room` columns, so an arrow never widens the grid: the
/// room is the column's width less the two-space gap the next column
/// needs.
fn latency_kv<'a>(
    data: &UiData,
    key: &str,
    p50: Option<f64>,
    p95: Option<f64>,
    series: &str,
    room: usize,
) -> Vec<Span<'a>> {
    let p = data.theme;
    let p95_s = format!("  p95 {}", formatters::ms(p95));
    let mut spans = vec![
        Span::styled(format!("{key:<12}"), data.style(p.muted, false)),
        Span::styled(
            format!("p50 {}", formatters::ms(p50)),
            data.style(p.label, false),
        ),
    ];
    // The arrow rides only when the whole row — arrow included — still
    // fits the room, so a marked row never outgrows the column.
    let row_w: usize = spans.iter().map(|s| s.width()).sum::<usize>() + p95_s.chars().count();
    if room > row_w {
        spans.extend(trend_spans(data, series));
    }
    spans.push(Span::styled(p95_s, data.style(p.label, false)));
    spans
}

fn throughput_lines<'a>(data: &UiData, doc: &StatusDoc, room: usize) -> Vec<Vec<Span<'a>>> {
    let p = data.theme;
    let mut out: Vec<Vec<Span>> = Vec::new();
    out.push(vec![Span::styled("THROUGHPUT", data.style(p.label, true))]);

    out.push(kv_spans(
        data,
        "prefill",
        &format!("{} tok/s", formatters::int(doc.prefill_tps())),
        data.style(p.ok, false),
    ));
    out.push(kv_spans(
        data,
        "decode",
        &format!("{} tok/s", formatters::int(doc.decode_tps())),
        data.style(p.accent, true),
    ));

    if let Some(now) = crate::rates::live_decode_tps(doc, &data.snap.rates) {
        let batch = doc
            .current_decode_width()
            .map(|w| format!(" (b{w})"))
            .unwrap_or_default();
        out.push(kv_spans(
            data,
            "now",
            &format!("{} tok/s{batch}", formatters::int(Some(now))),
            data.style(p.ok, false),
        ));
    }
    out.push(latency_kv(
        data,
        "ttft",
        doc.ttft_p50_ms(),
        doc.ttft_p95_ms(),
        "TTFT",
        room,
    ));
    out.push(latency_kv(
        data,
        "itl",
        doc.itl_p50_ms(),
        doc.itl_p95_ms(),
        "ITL",
        room,
    ));
    let mut gap = format!(
        "p50 {}  p95 {}",
        formatters::ms(doc.decode_gap_p50_ms()),
        formatters::ms(doc.decode_gap_p95_ms())
    );
    // splash 1.9.0: the bound the scheduler sizes prompt steps by
    // (`--decode-gap`), where the row has room for it.
    if let Some(target) = doc.decode_gap_target_ms() {
        let with_target = format!("{gap}  bound {}", formatters::ms(Some(target)));
        if 12 + with_target.chars().count() <= room {
            gap = with_target;
        }
    }
    out.push(kv_spans(
        data,
        "gap",
        &gap,
        data.style(p.label, false),
    ));
    if let Some(acc) = doc.draft_acceptance() {
        out.push(kv_spans(
            data,
            "draft",
            &format!("accept {}", formatters::pct(Some(acc * 100.0), 1)),
            data.style(p.label, false),
        ));
    }
    if let Some(total) = doc.decode_output_tokens() {
        out.push(kv_spans(
            data,
            "total",
            &format!("{} tok", formatters::int(Some(total))),
            data.style(p.label, false),
        ));
    }
    out
}

fn scheduler_lines<'a>(
    data: &UiData,
    doc: &StatusDoc,
    max_rows: usize,
    width: usize,
) -> Vec<Vec<Span<'a>>> {
    let p = data.theme;
    let mut out = vec![vec![Span::styled("SCHEDULER", data.style(p.label, true))]];
    out.push(kv_spans(
        data,
        "queued",
        &formatters::int(doc.queued().map(|v| v as f64)),
        data.style(p.label, false),
    ));
    out.push(kv_spans(
        data,
        "prefill",
        &formatters::int(doc.prefilling().map(|v| v as f64)),
        data.style(p.label, false),
    ));
    out.push(kv_spans(
        data,
        "decode",
        &formatters::int(doc.decoding().map(|v| v as f64)),
        data.style(p.label, false),
    ));
    let active = match (doc.prefilling(), doc.decoding()) {
        (Some(n), _) if n > 0 => format!("prefilling {n}"),
        (_, Some(n)) if n > 0 => format!("decoding {n}"),
        _ => "idle".to_string(),
    };
    out.push(kv_spans(
        data,
        "active",
        &active,
        data.style(p.label, false),
    ));
    out.push(kv_spans(
        data,
        "waiting",
        &formatters::int(doc.waiting_resources().map(|v| v as f64)),
        data.style(p.label, false),
    ));
    // The admission explanation: why the backlog waits — memory versus
    // slots, the oldest wait, and the stall/held/suspended flags that say
    // it is not simply busy. The row exists only with a backlog; absent,
    // it pushes no other row out.
    let suspended = doc.admission_suspended().unwrap_or(0);
    let held = doc.admission_held_behind_refusal().unwrap_or(0);
    let stalled = doc.admission_stalled_wait_ms().unwrap_or(0.0);
    if doc.admission_waiting().unwrap_or(0) > 0 || suspended > 0 || held > 0 {
        let mut parts: Vec<String> = Vec::new();
        if let Some(v) = doc.admission_waiting_memory() {
            parts.push(format!("mem {v}"));
        }
        if let Some(v) = doc.admission_waiting_concurrency() {
            parts.push(format!("slots {v}"));
        }
        if let Some(v) = doc.admission_oldest_wait_ms() {
            parts.push(format!("oldest {}", formatters::ms(Some(v))));
        }
        if stalled > 0.0 {
            parts.push(format!("stalled {}", formatters::ms(Some(stalled))));
        }
        if held > 0 {
            parts.push(format!("held {held}"));
        }
        if suspended > 0 {
            parts.push(format!("suspended {suspended}"));
        }
        let value = if parts.is_empty() {
            // Only the count is known: show it rather than an empty row.
            formatters::int(doc.admission_waiting().map(|v| v as f64))
        } else {
            parts.join(" · ")
        };
        out.push(kv_spans(
            data,
            "admission",
            &value,
            data.style(p.warn, false),
        ));
    }
    if let (Some(active), Some(capacity)) = (doc.http_active(), doc.http_capacity()) {
        out.push(kv_spans(
            data,
            "http",
            &format!("{active}/{capacity}"),
            data.style(p.label, false),
        ));
    }
    let mut conn_idx = None;
    if let (Some(active), Some(capacity)) = (doc.connections_active(), doc.connections_capacity()) {
        conn_idx = Some(out.len());
        out.push(kv_spans(
            data,
            "conn",
            &format!("{active}/{capacity}"),
            data.style(p.label, false),
        ));
    }
    // splash 1.9.0 runs up to 64 lanes (`--max-concurrent-requests`), and
    // its memory may hold fewer of them than that: the limit row then
    // reads "memory runs of lanes", and the `fits` row below says how many
    // at typical contexts. Older servers report no lane count and the
    // row stays as it was.
    let lanes = doc.maximum_batch_width().filter(|n| *n > 0);
    let typical = doc.typical_requests();
    if let Some(limit) = doc.concurrent_request_limit() {
        let value = match lanes {
            Some(lanes) if lanes != limit => format!("concurrent {limit} of {lanes}"),
            _ => format!("concurrent {limit}"),
        };
        if out.len() + 1 > max_rows {
            // Over budget — a backlog adds the admission row (10 total).
            // Fold the static limit into the conn row instead of letting
            // the last row clip silently; without a conn row, drop it.
            // The fold is ellipsized to the column — a hard clip would
            // cut it mid-token exactly when a backlog fills the panel.
            if let Some(idx) = conn_idx {
                let fold = format!(" · limit {value}");
                // The conn row's spans already carry the 12-column key.
                let used = out[idx].iter().map(|s| s.width()).sum::<usize>();
                let avail = width.saturating_sub(used);
                if avail >= 4 {
                    out[idx].push(Span::styled(
                        ellipsize(&fold, avail),
                        data.style(p.muted, false),
                    ));
                }
            }
        } else {
            out.push(kv_spans(
                data,
                "limit",
                &value,
                data.style(p.label, false),
            ));
        }
    }
    if let Some(value) = fits_value(lanes, &typical) {
        if out.len() < max_rows {
            let avail = width.saturating_sub(12);
            out.push(kv_spans(
                data,
                "fits",
                &ellipsize(&value, avail.max(1)),
                data.style(p.warn, false),
            ));
        }
    }
    if out.len() > max_rows {
        out.truncate(max_rows);
    }
    out
}

/// The scheduler panel's `fits` value (splash 1.9.0): how many requests
/// this Mac's memory runs at once at each typical context, like
/// `12×4K 6×16K 3×32K`. Only while memory runs fewer than the server's
/// lanes at some context — when every lane fits everywhere there is
/// nothing to say.
fn fits_value(lanes: Option<i64>, typical: &[(i64, i64)]) -> Option<String> {
    let lanes = lanes?;
    if !typical.iter().any(|(_, requests)| *requests < lanes) {
        return None;
    }
    Some(
        typical
            .iter()
            .map(|(context, requests)| format!("{requests}×{}", formatters::context_k(*context)))
            .collect::<Vec<_>>()
            .join(" "),
    )
}

fn memory_lines<'a>(
    data: &UiData,
    doc: &StatusDoc,
    width: usize,
    max_rows: usize,
    gauge_w: usize,
) -> Vec<Vec<Span<'a>>> {
    let p = data.theme;
    let mut out: Vec<Vec<Span>> = Vec::new();
    out.push(vec![Span::styled(
        "METAL MEMORY",
        data.style(p.label, true),
    )]);
    if let (Some(charged), Some(limit)) = (doc.charged_bytes(), doc.memory_limit_bytes()) {
        if limit > 0.0 {
            let fraction = charged / limit;
            out.push(kv_spans(
                data,
                "charged",
                &format!(
                    "{}/{}",
                    formatters::bytes(Some(charged)),
                    formatters::bytes(Some(limit))
                ),
                data.style(data.level_color(fraction), false),
            ));
            // Flush left and as long as the live gauges above it (capped
            // by the column), not tucked under the value column.
            out.push(vec![Span::styled(
                formatters::bar(Some(fraction), width.min(gauge_w).max(8)),
                data.style(data.level_color(fraction), false),
            )]);
        }
    }
    if let Some(allocated) = doc.allocated_bytes() {
        out.push(kv_spans(
            data,
            "alloc",
            &formatters::bytes(Some(allocated)),
            data.style(p.label, false),
        ));
    }
    if let Some(peak) = doc.peak_memory_bytes() {
        out.push(kv_spans(
            data,
            "peak",
            &formatters::bytes(Some(peak)),
            data.style(p.label, false),
        ));
    }
    if let Some(pages) = doc.kv_pages_allocated() {
        let active = doc
            .kv_pages_active()
            .map(|v| format!(" ({} active)", formatters::int(Some(v as f64))))
            .unwrap_or_default();
        out.push(kv_spans(
            data,
            "kv",
            &format!("{} pg{active}", formatters::int(Some(pages as f64))),
            data.style(p.label, false),
        ));
    }
    if let Some(entries) = doc.state_entries() {
        out.push(kv_spans(
            data,
            "state",
            &format!("{} entries", formatters::int(Some(entries as f64))),
            data.style(p.label, false),
        ));
    }
    // The governor's uncharged slack, colored like the charged gauge it
    // complements: green while memory is plentiful, red at the ceiling.
    if let Some(headroom) = doc.headroom_bytes() {
        if headroom > 0.0 {
            let color = match (doc.charged_bytes(), doc.memory_limit_bytes()) {
                (Some(charged), Some(limit)) if limit > 0.0 => data.level_color(charged / limit),
                _ => p.muted,
            };
            out.push(kv_spans(
                data,
                "headroom",
                &formatters::bytes(Some(headroom)),
                data.style(color, false),
            ));
        }
    }
    if let Some(denied) = doc.denied_reservations() {
        if denied > 0 {
            out.push(kv_spans(
                data,
                "denied",
                &format!("reservations {}", formatters::int(Some(denied as f64))),
                data.style(p.warn, false),
            ));
        }
    }
    // Rows are in value order; over the column budget, drop from the end
    // (the lifetime denied counter first) instead of clipping.
    if out.len() > max_rows {
        out.truncate(max_rows);
    }
    out
}

/// The CACHE section as a key/value column like THROUGHPUT, METAL MEMORY
/// and SERVER: one metric per row, so no width ever clobbers it.
fn cache_rows<'a>(data: &UiData, doc: &StatusDoc) -> Vec<Vec<Span<'a>>> {
    let p = data.theme;
    let mut out = vec![vec![Span::styled("CACHE", data.style(p.label, true))]];
    if doc.disk_writes_gated() {
        // The gate rides in the title: the disk row's own suffix would
        // overflow the narrow cache column and clip to " (w".
        out[0].push(Span::styled("  ! writes gated", data.style(p.crit, true)));
    }
    // Both hit rates wear the same band grammar as the CACHE gauge and
    // the history chart — series_color's hit bands — instead of fixed
    // colors that say nothing about the reading.
    if let Some(block) = doc.cache_block_hit_rate() {
        out.push(kv_spans(
            data,
            "prefix",
            &formatters::pct(Some(block * 100.0), 1),
            data.style(data.series_color(SeriesKind::Hit, block, 0.0), false),
        ));
    }
    if let Some(token) = doc.cache_token_hit_rate() {
        out.push(kv_spans(
            data,
            "tokens",
            &formatters::pct(Some(token * 100.0), 1),
            data.style(data.series_color(SeriesKind::Hit, token, 0.0), false),
        ));
    }
    if let (Some(reused), Some(prompt)) = (doc.cache_reused_tokens(), doc.cache_prompt_tokens()) {
        out.push(kv_spans(
            data,
            "reused",
            &format!(
                "{}/{}",
                formatters::tokens(Some(reused)),
                formatters::tokens(Some(prompt))
            ),
            data.style(p.muted, false),
        ));
    }
    if let (Some(used), Some(limit)) = (doc.disk_used_bytes(), doc.disk_limit_bytes()) {
        if limit > 0.0 {
            let row = kv_spans(
                data,
                "disk",
                &format!(
                    "{}/{}",
                    formatters::bytes(Some(used)),
                    formatters::bytes(Some(limit))
                ),
                data.style(
                    if doc.disk_writes_gated() {
                        p.crit
                    } else {
                        p.muted
                    },
                    false,
                ),
            );
            out.push(row);
        }
    }
    if let Some(free) = doc.disk_volume_available_bytes() {
        out.push(kv_spans(
            data,
            "vol",
            &format!("{} free", formatters::bytes(Some(free))),
            data.style(p.muted, false),
        ));
    }
    out
}

// MARK: - Server

/// The SERVER panel's GPU-time-share value, when splash 1.8.1's engine
/// reports a share below the unthrottled default of 100 — a row for the
/// default is noise. This is the server's own share of GPU time (Energy
/// Mode), not the host's GPU utilization the gauges show; the
/// milliseconds paused to pay owed pauses ride as a suffix when any.
fn gpu_share_value(doc: &StatusDoc) -> Option<String> {
    let percent = doc.gpu_share_percent()?;
    if percent >= 100 {
        return None;
    }
    let mut value = format!("{percent}%");
    if let Some(paused) = doc.gpu_share_paused_ms() {
        if paused > 0.0 {
            value.push_str(&format!(" · {} paused", formatters::ms(Some(paused))));
        }
    }
    Some(value)
}

/// The SERVER panel's strict-thinking value when the mode is not the
/// default off, with the requests counter the server has kept since
/// start.
fn strict_thinking_value(doc: &StatusDoc) -> Option<String> {
    let mode = doc.strict_thinking_mode()?;
    if mode == "off" {
        return None;
    }
    let mut value = mode.to_string();
    if let Some(requests) = doc.strict_thinking_requests() {
        value.push_str(&format!(
            " · {} req",
            formatters::int(Some(requests as f64))
        ));
    }
    Some(value)
}

/// The SERVER panel's engine-process value (splash 1.8.2's `transport`
/// block), shown only while it has something to say: a recovery under way
/// or a stopped engine, a stale engine snapshot, and the restarts since
/// the server started.
fn engine_value(doc: &StatusDoc) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if doc.transport_stopped().unwrap_or(false) {
        parts.push("stopped".to_string());
    } else if doc.transport_recovering().unwrap_or(false) {
        parts.push("recovering".to_string());
    }
    if doc.transport_status_stale().unwrap_or(false) {
        parts.push("stale".to_string());
    }
    if let Some(n) = doc.transport_restarts().filter(|n| *n > 0) {
        parts.push(format!("{} restart{}", n, if n == 1 { "" } else { "s" }));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" · "))
    }
}

/// The compact SERVER summary's engine-state line: the engine process
/// state, the GPU share and the strict mode, each only away from its
/// default, in one row the narrow column can carry. The requests counter
/// stays in the wide panel, for want of column width.
fn server_state_line(doc: &StatusDoc) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if let Some(value) = engine_value(doc) {
        parts.push(format!("engine {value}"));
    }
    if let Some(value) = gpu_share_value(doc) {
        parts.push(format!("gpu {value}"));
    }
    if let Some(mode) = doc.strict_thinking_mode().filter(|m| *m != "off") {
        parts.push(format!("strict {mode}"));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" · "))
    }
}

/// The SERVER section: splashmenubar's server-side counters that /status
/// carries and this TUI did not show — ANE placement, SSD weight reads,
/// event-loop health, weights state — plus TODAY, the day's counts against
/// a persisted baseline of the lifetime counters.
fn render_server_extra(frame: &mut Frame, data: &UiData, area: Rect) {
    let p = data.theme;
    let title = Line::from(vec![Span::styled("SERVER", data.style(p.label, true))]);
    if area.height < 2 {
        frame.render_widget(Paragraph::new(title), area);
        return;
    }
    let Some(doc) = &data.snap.status else {
        frame.render_widget(Paragraph::new(title), area);
        return;
    };
    let ane = match doc.ane_ffn_state() {
        Some(state) => {
            let share = doc
                .ane_ffn_share()
                .map(|s| formatters::percent(Some(s)))
                .unwrap_or_else(|| "—".to_string());
            format!("{state} · {share}")
        }
        None => "—".to_string(),
    };
    let health = match (doc.status_age_ms(), doc.loop_max_tick_ms()) {
        (Some(age), Some(tick)) => format!(
            "age {} · tick {:.1} s",
            formatters::ms(Some(age)),
            tick / 1000.0
        ),
        _ => "—".to_string(),
    };
    let weights = format!(
        "{} · {} restores",
        if doc.weights_released().unwrap_or(false) {
            "released"
        } else {
            "held"
        },
        doc.weights_restores().unwrap_or(0)
    );
    let today = format!(
        "req {} · out {} tok",
        formatters::int(Some(data.snap.today_done as f64)),
        formatters::int(Some(data.snap.today_output as f64))
    );
    let mut lines = vec![title];
    // Health first — the loop's age and tick are the server's vital
    // signs; weights state and today's counts follow; the engine row
    // (splash 1.8.2's transport state) and 1.8.1's GPU share and strict
    // thinking ride while they differ from the default; the diagnostics
    // (ANE placement, SSD weight reads) trail.
    lines.push(Line::from(kv_spans(
        data,
        "health",
        &health,
        data.style(p.label, false),
    )));
    lines.push(Line::from(kv_spans(
        data,
        "weights",
        &weights,
        data.style(p.label, false),
    )));
    lines.push(Line::from(kv_spans(
        data,
        "today",
        &today,
        data.style(p.label, false),
    )));
    if let Some(value) = engine_value(doc) {
        lines.push(Line::from(kv_spans(
            data,
            "engine",
            &value,
            data.style(p.label, false),
        )));
    }
    if let Some(value) = gpu_share_value(doc) {
        lines.push(Line::from(kv_spans(
            data,
            "gpu share",
            &value,
            data.style(p.label, false),
        )));
    }
    if let Some(value) = strict_thinking_value(doc) {
        lines.push(Line::from(kv_spans(
            data,
            "strict",
            &value,
            data.style(p.label, false),
        )));
    }
    lines.push(Line::from(kv_spans(
        data,
        "ane",
        &ane,
        data.style(p.label, false),
    )));
    lines.push(Line::from(kv_spans(
        data,
        "ssd reads",
        &formatters::bytes(doc.weights_read_bytes()),
        data.style(p.label, false),
    )));
    frame.render_widget(Paragraph::new(lines), area);
}

/// Shorten a path under $HOME to `~/…`.
fn shorten_home(path: &str) -> String {
    if let Some(home) = procutil::home() {
        let home = home.to_string_lossy().into_owned();
        if path == home {
            return "~".to_string();
        }
        if let Some(rest) = path.strip_prefix(&format!("{home}/")) {
            return format!("~/{rest}");
        }
    }
    path.to_string()
}

// MARK: - Requests

/// The selected request's detail overlay (focus 2, Enter): every field
/// the server and the log carry for one request, merged — the /status
/// fields for a live request, the Done line's numbers for a finished
/// one. A centered block, like the help overlay.
fn render_request_detail(frame: &mut Frame, data: &UiData, area: Rect, id: i64) {
    let p = data.theme;
    let active = data
        .snap
        .status
        .as_ref()
        .and_then(|d| d.active_requests().into_iter().find(|r| r.id == id));
    let logged = data
        .snap
        .log_finished
        .iter()
        .chain(data.snap.log_open.iter())
        .find(|r| r.request_id == Some(id));

    let mut lines: Vec<Line> = Vec::new();
    if let Some(r) = &active {
        lines.push(Line::from(kv_spans(
            data,
            "phase",
            &r.phase,
            data.style(p.accent, true),
        )));
        lines.push(Line::from(kv_spans(
            data,
            "priority",
            &r.priority,
            data.style(p.label, false),
        )));
        lines.push(Line::from(kv_spans(
            data,
            "kv",
            &r.kv_mode,
            data.style(p.label, false),
        )));
        if r.prompt_tokens > 0 {
            let frac = (r.prompt_processed as f64 / r.prompt_tokens as f64).clamp(0.0, 1.0);
            lines.push(Line::from(kv_spans(
                data,
                "prompt",
                &format!(
                    "{}/{}",
                    formatters::tokens(Some(r.prompt_processed as f64)),
                    formatters::tokens(Some(r.prompt_tokens as f64)),
                ),
                data.style(data.level_color(frac), false),
            )));
            lines.push(Line::from(kv_spans(
                data,
                "",
                &formatters::bar(Some(frac), 24),
                data.style(data.level_color(frac), false),
            )));
        }
        let generated = if r.max_new_tokens > 0 {
            format!(
                "{}/{}",
                formatters::tokens(Some(r.generated_tokens as f64)),
                formatters::tokens(Some(r.max_new_tokens as f64)),
            )
        } else {
            formatters::tokens(Some(r.generated_tokens as f64))
        };
        lines.push(Line::from(kv_spans(
            data,
            "generated",
            &generated,
            data.style(p.label, false),
        )));
        lines.push(Line::from(kv_spans(
            data,
            "age",
            &formatters::ms(Some(r.age_ms)),
            data.style(p.muted, false),
        )));
    }
    if let Some(r) = logged {
        if let Some(clock) = &r.clock {
            lines.push(Line::from(kv_spans(
                data,
                "clock",
                clock,
                data.style(p.muted, false),
            )));
        }
        if let Some(v) = r.input {
            lines.push(Line::from(kv_spans(
                data,
                "input",
                &formatters::tokens(Some(v as f64)),
                data.style(p.label, false),
            )));
        }
        if let Some(v) = r.cached {
            lines.push(Line::from(kv_spans(
                data,
                "cached",
                &formatters::tokens(Some(v as f64)),
                data.style(p.muted, false),
            )));
        }
        if let Some(v) = r.deduplicated {
            lines.push(Line::from(kv_spans(
                data,
                "dedup",
                &formatters::tokens(Some(v as f64)),
                data.style(p.muted, false),
            )));
        }
        if let Some(v) = r.output {
            lines.push(Line::from(kv_spans(
                data,
                "output",
                &formatters::tokens(Some(v as f64)),
                data.style(p.label, false),
            )));
        }
        if let Some(v) = r.ttft_seconds {
            lines.push(Line::from(kv_spans(
                data,
                "TTFT",
                &formatters::seconds(Some(v)),
                data.style(p.label, false),
            )));
        }
        if let Some(v) = r.tokens_per_second {
            lines.push(Line::from(kv_spans(
                data,
                "tok/s",
                &formatters::fixed(Some(v), 1),
                data.style(p.accent, false),
            )));
        }
        if let Some(v) = r.tokens_per_cycle {
            lines.push(Line::from(kv_spans(
                data,
                "tok/cyc",
                &formatters::fixed(Some(v), 1),
                data.style(p.muted, false),
            )));
        }
        if r.retried {
            lines.push(Line::from(kv_spans(
                data,
                "retried",
                "yes",
                data.style(p.warn, false),
            )));
        }
    }
    if active.is_none() && logged.is_none() {
        lines.push(Line::from(Span::styled(
            "no longer reported by the server or the log",
            data.style(p.muted, false),
        )));
    }

    frame.render_widget(Clear, area);
    let width = area.width.clamp(1, 52);
    let height = (lines.len() as u16 + 2).min(area.height);
    let block_area = Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(data.style(p.border, false))
        .title(format!(" request #{id} "));
    let inner = block.inner(block_area);
    frame.render_widget(block, block_area);
    frame.render_widget(Paragraph::new(lines), inner);
}

fn render_requests(frame: &mut Frame, data: &UiData, area: Rect) {
    let p = data.theme;
    if area.width == 0 {
        return;
    }
    let active = data
        .snap
        .status
        .as_ref()
        .map(|d| d.active_requests())
        .unwrap_or_default();
    let mut title = vec![Span::styled("REQUESTS", data.style(p.label, true))];
    title.push(Span::styled(
        if active.is_empty() {
            "  idle".to_string()
        } else {
            format!("  {} active", active.len())
        },
        data.style(
            if active.is_empty() { p.muted } else { p.ok },
            !active.is_empty(),
        ),
    ));
    let title_line = Line::from(title);

    if area.height <= 3 {
        // Summary mode: oldest age and the request ledger — the two
        // numbers an operator checks first when the rows won't fit.
        // Ellipsized to one row so it cannot wrap out of the area.
        let mut summary = String::new();
        let oldest = active.iter().map(|r| r.age_ms).fold(0.0f64, f64::max);
        if !active.is_empty() {
            summary.push_str(&format!(" · oldest {}", formatters::ms(Some(oldest))));
        }
        if let Some(doc) = &data.snap.status {
            summary.push_str(&format!(
                " · {} sub / {} done · {} timed out",
                formatters::int(doc.requests_submitted().map(|v| v as f64)),
                formatters::int(doc.requests_completed().map(|v| v as f64)),
                formatters::int(doc.requests_timed_out().map(|v| v as f64)),
            ));
        }
        let summary = ellipsize(&summary, area.width.saturating_sub(2) as usize);
        frame.render_widget(
            Paragraph::new(vec![
                title_line,
                Line::from(Span::styled(summary, data.style(p.muted, false))),
            ]),
            area,
        );
        return;
    }

    // Splash Menu Bar's ETA: remaining prompt tokens over the live
    // prefill rate — the batch's, or, on splash 1.9.2, the
    // counter-derived one — falling back to the server's prefill rate.
    let prefill_rate = data.snap.status.as_ref().and_then(|d| {
        crate::rates::live_prefill_tps(d, &data.snap.rates)
            .or(d.prefill_tps())
            .filter(|v| *v > 0.0)
    });

    let col = area.width as usize;
    // The selected request's id highlights its row in the focused pane;
    // an id, so rows arriving above the selection never move the mark.
    let selected = if data.focus == 2 {
        data.view.request_selected
    } else {
        None
    };
    // A retry the log saw for an open request: /status does not carry it,
    // the log does.
    let retried_open: Vec<i64> = data
        .snap
        .log_open
        .iter()
        .filter(|r| r.retried)
        .filter_map(|r| r.request_id)
        .collect();

    let mut active_lines: Vec<Line> = Vec::new();
    for r in active.iter().take(6) {
        // Prefill progress first: while a request prefills its generated
        // count is zero and useless; processed/total prompt tokens are
        // the signal that matters. A non-normal priority rides along.
        let progress = if r.phase == "prefill" && r.prompt_tokens > 0 {
            format!(
                " · pre {}/{}",
                formatters::tokens(Some(r.prompt_processed as f64)),
                formatters::tokens(Some(r.prompt_tokens as f64)),
            )
        } else if r.max_new_tokens > 0 {
            format!(
                " · gen {}/{}",
                formatters::tokens(Some(r.generated_tokens as f64)),
                formatters::tokens(Some(r.max_new_tokens as f64)),
            )
        } else {
            format!(
                " · gen {}",
                formatters::tokens(Some(r.generated_tokens as f64))
            )
        };
        let priority = if r.priority == "normal" {
            String::new()
        } else {
            format!(" · {}", r.priority)
        };
        let eta = match (r.phase.as_str(), prefill_rate) {
            ("prefill", Some(rate)) if r.prompt_tokens > 0 => {
                let remaining = (r.prompt_tokens - r.prompt_processed) as f64;
                if remaining > 0.0 {
                    format!(" · eta {}", formatters::duration(remaining / rate))
                } else {
                    String::new()
                }
            }
            _ => String::new(),
        };
        let gen = format!("{progress}{priority}");
        // Context fill: the prompt plus what the request has generated
        // against the model's context window — how close it is to the
        // ceiling that ends it.
        let ctx = data
            .snap
            .status
            .as_ref()
            .and_then(|d| d.maximum_context_tokens())
            .filter(|max| *max > 0)
            .map(|max| {
                let frac =
                    ((r.prompt_tokens + r.generated_tokens) as f64 / max as f64).clamp(0.0, 1.0);
                (frac, format!(" · ctx {}", formatters::percent(Some(frac))))
            });
        let retried = retried_open.contains(&r.id);
        let mut spans = vec![
            // Padded, not space-suffixed: wide ids stay aligned with the
            // phase column that follows.
            Span::styled(
                format!("{:<9}", format!("#{}", r.id)),
                data.style(p.accent, false),
            ),
            Span::styled(
                format!("{:<9}", r.phase),
                data.style(if r.phase == "decode" { p.ok } else { p.warn }, false),
            ),
            Span::raw(format!(
                "in {}",
                formatters::tokens(Some(r.prompt_tokens as f64))
            )),
            Span::styled(gen, data.style(p.muted, false)),
        ];
        if let Some((frac, text)) = &ctx {
            spans.push(Span::styled(
                text.clone(),
                data.style(data.level_color(*frac), false),
            ));
        }
        if retried {
            // The log saw a retry for this request: it is not on its
            // first attempt, which changes what a slow row means.
            spans.push(Span::styled(" · retry", data.style(p.warn, false)));
        }
        spans.push(Span::styled(
            // The prefill ETA stands out in the theme's accent: it is the
            // one number worth watching while a request loads.
            eta,
            data.style(p.accent, true),
        ));
        spans.push(Span::styled(
            format!(" · age {}", formatters::ms(Some(r.age_ms))),
            data.style(p.muted, false),
        ));
        spans.push(Span::styled(
            format!(" · {}", r.kv_mode),
            data.style(p.muted, false),
        ));
        let mut line = Line::from(spans);
        ellipsize_line(&mut line, col);
        if selected == Some(r.id) {
            mark_selected(&mut line);
        }
        active_lines.push(line);
    }

    let mut finished_lines: Vec<Line> = Vec::new();
    if !data.snap.log_finished.is_empty() {
        let mut head = vec![Span::styled("  finished", data.style(p.muted, false))];
        if let Some(path) = &data.snap.log_path {
            head.push(Span::styled(
                format!(" (from {})", shorten_home(&path.display().to_string())),
                data.style(p.muted, false),
            ));
        }
        finished_lines.push(Line::from(head));
        let shown: Vec<&LogRequest> = data.snap.log_finished.iter().take(4).collect();
        // The outlier line: a TTFT over three times the visible rows'
        // median (and over ten seconds) is a stall, not a slow day.
        let mut ttfts: Vec<f64> = shown.iter().filter_map(|r| r.ttft_seconds).collect();
        ttfts.sort_by(f64::total_cmp);
        let limit = ttfts
            .get(ttfts.len() / 2)
            .map(|median| (*median * 3.0).max(10.0));
        // The columns the shown rows share, sized to this pane: computed
        // once, so every row's cells start at one place and columns no
        // row fills stay out of the row entirely.
        let plan = RequestPlan::fit(&shown, col);
        for r in shown {
            let mut line = log_request_line(data, r, &plan, limit);
            ellipsize_line(&mut line, col);
            if selected == r.request_id {
                mark_selected(&mut line);
            }
            finished_lines.push(line);
        }
    } else if data.snap.log_path.is_none() {
        finished_lines.push(Line::from(Span::styled(
            "  finished: — (no server log; a hand-started server logs to its terminal)",
            data.style(p.muted, false),
        )));
    }

    let counters_line = data.snap.status.as_ref().map(|doc| {
        Line::from(vec![
            Span::styled("  counters", data.style(p.muted, false)),
            Span::styled(
                format!(
                    "  {} submitted · {} done · {} cancelled · {} failed · {} timed out",
                    formatters::int(doc.requests_submitted().map(|v| v as f64)),
                    formatters::int(doc.requests_completed().map(|v| v as f64)),
                    formatters::int(doc.requests_cancelled().map(|v| v as f64)),
                    formatters::int(doc.requests_failed().map(|v| v as f64)),
                    formatters::int(doc.requests_timed_out().map(|v| v as f64)),
                ),
                data.style(p.muted, false),
            ),
        ])
    });

    // Wrap-aware budget: Paragraph+Wrap turns a line wider than the
    // column into two or three physical rows, so budgeting logical lines
    // silently clipped the tail — the counters ledger and the last active
    // rows vanished under load, exactly when they are read. Estimate
    // physical rows per line (with slack for word-boundary wrapping),
    // fill in priority order — title, then active, counters, finished —
    // and show what was dropped instead of clipping it invisibly.
    let est = |l: &Line| -> usize {
        let width: usize = l.iter().map(|s| s.width()).sum();
        if width <= col {
            1
        } else {
            width.div_ceil(col) + 1
        }
    };
    let mut budget = area.height as i64;
    let mut out = vec![title_line];
    budget -= est(&out[0]) as i64;
    let mut dropped = 0usize;
    let mut candidates = active_lines;
    if let Some(c) = counters_line {
        candidates.push(c);
    }
    candidates.extend(finished_lines);
    for line in candidates {
        let h = est(&line) as i64;
        if h <= budget {
            budget -= h;
            out.push(line);
        } else {
            dropped += 1;
        }
    }
    if dropped > 0 && budget >= 1 {
        out.push(Line::from(Span::styled(
            format!("  … {dropped} more"),
            data.style(p.muted, false),
        )));
    }
    frame.render_widget(Paragraph::new(out).wrap(Wrap { trim: true }), area);
}

/// The finished row's id and state columns, always kept whatever the
/// pane width: the id padded to nine, the done/retry state to seven.
const REQ_ID_W: usize = 9;
const REQ_STATE_W: usize = 7;

/// One optional cell of a finished-request row, in display order. The
/// drop order when the pane is too narrow runs from the least important
/// end: cyc, then dedup, then cached%, then in — the essentials (out,
/// TTFT, tok/s, took) and the id/state columns survive every width.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReqCol {
    In,
    Cached,
    Dedup,
    Out,
    Ttft,
    TokS,
    Cyc,
    Took,
}

impl ReqCol {
    const ALL: [ReqCol; 8] = [
        ReqCol::In,
        ReqCol::Cached,
        ReqCol::Dedup,
        ReqCol::Out,
        ReqCol::Ttft,
        ReqCol::TokS,
        ReqCol::Cyc,
        ReqCol::Took,
    ];

    /// The widest a cell of this column ever runs: the longest text a
    /// Done line can carry, so one pathological value cannot blow the
    /// row out.
    fn cap(self) -> usize {
        match self {
            ReqCol::In => 9,
            ReqCol::Cached => 12,
            ReqCol::Dedup => 12,
            ReqCol::Out => 10,
            ReqCol::Ttft => 12,
            ReqCol::TokS => 13,
            ReqCol::Cyc => 10,
            ReqCol::Took => 12,
        }
    }

    /// The cell's text for one row: None when the row carries no value
    /// for the field. `tok_w` right-aligns the tok/s numbers so their
    /// unit suffixes line up down the column.
    fn cell(self, r: &LogRequest, tok_w: usize) -> Option<String> {
        match self {
            ReqCol::In => r
                .input
                .map(|v| format!("in {}", formatters::tokens(Some(v as f64)))),
            ReqCol::Cached => match (r.input.filter(|v| *v > 0), r.cached) {
                (Some(input), Some(cached)) => {
                    let frac = (cached as f64 / input as f64).clamp(0.0, 1.0);
                    Some(format!(
                        "cached {}%",
                        formatters::pct(Some(frac * 100.0), 0)
                    ))
                }
                _ => None,
            },
            ReqCol::Dedup => r
                .deduplicated
                .map(|v| format!("dedup {}", formatters::tokens(Some(v as f64)))),
            ReqCol::Out => r
                .output
                .map(|v| format!("out {}", formatters::tokens(Some(v as f64)))),
            ReqCol::Ttft => r
                .ttft_seconds
                .map(|v| format!("TTFT {}", formatters::seconds(Some(v)))),
            ReqCol::TokS => r
                .tokens_per_second
                .map(|v| format!("{:>w$} tok/s", formatters::int(Some(v)), w = tok_w.max(1))),
            ReqCol::Cyc => r.tokens_per_cycle.map(|v| format!("{v:.1} cyc")),
            ReqCol::Took => r
                .estimated_seconds()
                .map(|s| format!("took {}", formatters::duration(s))),
        }
    }
}

/// The column plan one render's finished rows share: the optional
/// columns at least one shown row fills, each at the width the widest
/// shown value needs (capped, plus its trailing separator space), and
/// the number width the tok/s cells align against. Computed once per
/// render, so every row's cells start at one place — and a column no
/// shown row fills is not drawn at all, leaving no blank gap for fields
/// this server's log simply does not carry.
struct RequestPlan {
    cols: Vec<(ReqCol, usize)>,
    tok_w: usize,
}

impl RequestPlan {
    /// The plan for the rows actually shown in a pane `width` columns
    /// wide. When the rows still do not fit, columns drop from the least
    /// important end — cyc, then dedup, then cached%, then in — before
    /// anything is ever clipped; the caller ellipsizes only what is left.
    fn fit(rows: &[&LogRequest], width: usize) -> RequestPlan {
        let tok_w = rows
            .iter()
            .filter_map(|r| r.tokens_per_second)
            .map(|t| formatters::int(Some(t)).chars().count())
            .max()
            .unwrap_or(0);
        let mut cols: Vec<(ReqCol, usize)> = Vec::new();
        for col in ReqCol::ALL {
            let longest = rows
                .iter()
                .filter_map(|r| col.cell(r, tok_w))
                .map(|t| t.chars().count())
                .max();
            let Some(longest) = longest else { continue };
            cols.push((col, longest.min(col.cap()) + 1));
        }
        let mut total = REQ_ID_W + REQ_STATE_W;
        for (_, w) in &cols {
            total += w;
        }
        for drop in [ReqCol::Cyc, ReqCol::Dedup, ReqCol::Cached, ReqCol::In] {
            if total <= width {
                break;
            }
            if let Some(pos) = cols.iter().position(|(c, _)| *c == drop) {
                total -= cols[pos].1;
                cols.remove(pos);
            }
        }
        RequestPlan { cols, tok_w }
    }
}

/// One finished request as a row of the plan's columns: a cell per
/// column the shown rows share, blank at full width when this row lacks
/// the field — so every column starts at one place on every row.
/// `ttft_limit` flags a stall: a TTFT past it wears warn where the rest
/// stay muted.
fn log_request_line<'a>(
    data: &UiData,
    r: &LogRequest,
    plan: &RequestPlan,
    ttft_limit: Option<f64>,
) -> Line<'a> {
    let p = data.theme;
    let id = r
        .request_id
        .map(|id| format!("#{id}"))
        .unwrap_or_else(|| "#—".to_string());
    let mut spans = vec![
        Span::styled(
            format!("{id:<w$}", w = REQ_ID_W),
            data.style(p.muted, false),
        ),
        Span::styled(
            format!(
                "{:<w$}",
                if r.retried { "retry " } else { "done  " },
                w = REQ_STATE_W
            ),
            data.style(if r.retried { p.warn } else { p.ok }, false),
        ),
    ];
    for (col, w) in &plan.cols {
        let text = col.cell(r, plan.tok_w).unwrap_or_default();
        let style = match col {
            ReqCol::In => data.style(p.label, false),
            ReqCol::Ttft => {
                let color = match (r.ttft_seconds, ttft_limit) {
                    (Some(t), Some(limit)) if t > limit => p.warn,
                    _ => p.muted,
                };
                data.style(color, false)
            }
            ReqCol::TokS => data.style(p.accent, false),
            ReqCol::Cached | ReqCol::Dedup | ReqCol::Out | ReqCol::Cyc | ReqCol::Took => {
                data.style(p.muted, false)
            }
        };
        // A value past the column's cap is cut with an ellipsis; the plan
        // keeps every other cell's text within its width.
        let text = if text.chars().count() + 1 > *w {
            let cut: String = text.chars().take(w.saturating_sub(2)).collect();
            format!("{cut}…")
        } else {
            text
        };
        spans.push(Span::styled(format!("{text:<w$}"), style));
    }
    Line::from(spans)
}

/// One line cut to `w` columns with a trailing ellipsis: a request row
/// stays a single row at narrow widths instead of wrapping into two.
fn ellipsize_line(line: &mut Line<'_>, w: usize) {
    let total: usize = line.iter().map(|s| s.width()).sum();
    if total <= w {
        return;
    }
    let mut kept: Vec<Span> = Vec::new();
    let mut used = 0usize;
    for span in std::mem::take(&mut line.spans) {
        let width = span.width();
        if used + width <= w.saturating_sub(1) {
            used += width;
            kept.push(span);
        } else {
            let room = w.saturating_sub(1).saturating_sub(used);
            let style = span.style;
            if room > 0 {
                kept.push(Span::styled(
                    span.content.chars().take(room).collect::<String>(),
                    style,
                ));
            }
            kept.push(Span::styled("…".to_string(), style));
            break;
        }
    }
    line.spans = kept;
}

/// The selected row: reversed on top of its own styling, so the eye lands
/// on it without a second color meaning.
fn mark_selected(line: &mut Line<'_>) {
    for span in &mut line.spans {
        span.style = span.style.add_modifier(Modifier::REVERSED | Modifier::BOLD);
    }
}

// MARK: - Events & agents (focus 3)

/// The events pane: the server log's notable lines as a timeline, newest
/// first, `j`/`k` scrolling it when the pane is focused — and under it
/// the AGENTS block: every harness configuration this TUI checks, which
/// is collected every tick and otherwise never drawn.
fn render_events(frame: &mut Frame, data: &UiData, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let p = data.theme;
    let w = area.width as usize;
    let events = &data.snap.log_events;
    let agents = &data.snap.harness_states;

    // The AGENTS block below the timeline.
    let mut agent_lines: Vec<Line> = Vec::new();
    if !agents.is_empty() {
        agent_lines.push(Line::from(Span::styled(
            "AGENTS",
            data.style(p.label, true),
        )));
        for (id, name, state) in agents {
            let label = if name.is_empty() {
                id.as_str()
            } else {
                name.as_str()
            };
            let url_room = w.saturating_sub(16);
            let (text, style) = match state {
                HarnessConfigState::Connected => ("connected".to_string(), data.style(p.ok, false)),
                HarnessConfigState::Elsewhere(url) => (
                    format!("→ {}", ellipsize(url, url_room)),
                    data.style(p.warn, false),
                ),
                HarnessConfigState::NotConfigured => {
                    ("not configured".to_string(), data.style(p.muted, false))
                }
                HarnessConfigState::Unreadable(why) => (
                    format!("unreadable: {}", ellipsize(why, url_room)),
                    data.style(p.warn, false),
                ),
            };
            agent_lines.push(Line::from(vec![
                Span::styled(format!("  {label:<12}"), data.style(p.label, false)),
                Span::styled(text, style),
            ]));
        }
    }
    // Both areas stay inside the pane: the agents block may not fit on a
    // short terminal, and a rect past the frame would not draw at all.
    let agents_h = (agent_lines.len() as u16).min(area.height);
    let events_area = Rect {
        height: area.height.saturating_sub(agents_h),
        ..area
    };
    let agents_area = Rect {
        y: area.y + events_area.height,
        height: agents_h,
        ..area
    };

    // The timeline itself.
    let mut title = vec![
        Span::styled("EVENTS", data.style(p.label, true)),
        Span::styled(format!("  {}", events.len()), data.style(p.muted, false)),
    ];
    let scroll = data.view.events_scroll.min(events.len());
    if scroll > 0 {
        title.push(Span::styled(
            format!("  ↑ {scroll} newer"),
            data.style(p.muted, false),
        ));
    }
    let mut lines = vec![Line::from(title)];
    let body = events_area.height.saturating_sub(1) as usize;
    if events.is_empty() {
        lines.push(Line::from(Span::styled(
            if data.snap.log_path.is_none() {
                "  no server log; events appear when splash writes one"
            } else {
                "  no events yet"
            },
            data.style(p.muted, false),
        )));
    } else {
        // One row reserved for the "older" indicator when the timeline
        // continues below the fold.
        let mut visible = body;
        if events.len().saturating_sub(scroll) > visible && visible > 0 {
            visible -= 1;
        }
        for ev in events.iter().skip(scroll).take(visible) {
            lines.push(event_line(data, ev, w));
        }
        let older = events.len().saturating_sub(scroll + visible);
        if older > 0 {
            lines.push(Line::from(Span::styled(
                format!("  ↓ {older} older"),
                data.style(p.muted, false),
            )));
        }
    }
    if events_area.height > 0 && events_area.width > 0 {
        frame.render_widget(Paragraph::new(lines), events_area);
    }
    if agents_area.height > 0 && agents_area.width > 0 {
        frame.render_widget(Paragraph::new(agent_lines), agents_area);
    }
}

/// One timeline row: the clock, then the event's text wearing its kind's
/// color — a thermal change by how it moved, Ready green, weight loads
/// and loading neutral.
fn event_line<'a>(data: &UiData, ev: &LogEvent, w: usize) -> Line<'a> {
    let p = data.theme;
    let color = match ev.kind.as_str() {
        "ready" => p.ok,
        "weights" | "loading" => p.label,
        "thermal" => {
            let lower = ev.text.to_lowercase();
            // The state the line ends on: "thermal nominal → fair" ends
            // on "fair" — a worsening reads warn, a serious one crit.
            let tail = ev
                .text
                .rsplit('→')
                .next()
                .unwrap_or("")
                .trim()
                .to_lowercase();
            if lower.contains("critical")
                || lower.contains("serious")
                || tail.contains("critical")
                || tail.contains("serious")
            {
                p.crit
            } else if tail.contains("fair") || (ev.text.contains('→') && !tail.contains("nominal"))
            {
                p.warn
            } else {
                p.ok
            }
        }
        _ => p.muted,
    };
    Line::from(vec![
        Span::styled(
            format!("{:<8}  ", ev.clock.as_deref().unwrap_or("—")),
            data.style(p.muted, false),
        ),
        Span::styled(
            ellipsize(&ev.text, w.saturating_sub(10)),
            data.style(color, false),
        ),
    ])
}

// MARK: - Storage & KV (focus 4)

/// The KV column: pages by state, their bytes, and the recurrent state.
fn storage_kv_lines<'a>(data: &UiData, doc: &StatusDoc) -> Vec<Vec<Span<'a>>> {
    let p = data.theme;
    let mut out = vec![vec![Span::styled("KV", data.style(p.label, true))]];
    let dash = || "—".to_string();
    let page = |v: Option<i64>| {
        v.map(|n| formatters::int(Some(n as f64)))
            .unwrap_or_else(dash)
    };
    if doc
        .kv_pages_active()
        .or(doc.kv_pages_cache())
        .or(doc.kv_pages_free())
        .is_some()
    {
        out.push(kv_spans(
            data,
            "pages",
            &format!(
                "act {} · cache {} · free {}",
                page(doc.kv_pages_active()),
                page(doc.kv_pages_cache()),
                page(doc.kv_pages_free()),
            ),
            data.style(p.label, false),
        ));
    }
    if let Some(pages) = doc.kv_pages_allocated() {
        let bytes = doc
            .kv_allocated_bytes()
            .map(|b| format!(" · {}", formatters::bytes(Some(b))))
            .unwrap_or_default();
        out.push(kv_spans(
            data,
            "alloc",
            &format!("{} pg{bytes}", formatters::int(Some(pages as f64))),
            data.style(p.label, false),
        ));
    }
    if let Some(v) = doc.kv_active_bytes() {
        out.push(kv_spans(
            data,
            "active",
            &formatters::bytes(Some(v)),
            data.style(p.accent, false),
        ));
    }
    if let Some(v) = doc.kv_reclaimable_bytes() {
        out.push(kv_spans(
            data,
            "reclaim",
            &formatters::bytes(Some(v)),
            data.style(p.muted, false),
        ));
    }
    if let Some(bytes) = doc.state_bytes() {
        let entries = doc
            .state_entries()
            .map(|n| format!(" · {} entries", formatters::int(Some(n as f64))))
            .unwrap_or_default();
        out.push(kv_spans(
            data,
            "state",
            &format!("{}{entries}", formatters::bytes(Some(bytes))),
            data.style(p.label, false),
        ));
    }
    out
}

/// The SPILL column: what left KV for the SSD, the quota it lives under,
/// and what bringing a page back costs.
fn storage_spill_lines<'a>(data: &UiData, doc: &StatusDoc) -> Vec<Vec<Span<'a>>> {
    let p = data.theme;
    let mut out = vec![vec![Span::styled("SPILL", data.style(p.label, true))]];
    if let Some(pages) = doc.kv_spill_pages_spilled() {
        let bytes = doc
            .kv_spill_spilled_bytes()
            .map(|b| format!(" · {}", formatters::bytes(Some(b))))
            .unwrap_or_default();
        out.push(kv_spans(
            data,
            "spilled",
            &format!("{} pg{bytes}", formatters::int(Some(pages as f64))),
            data.style(p.label, false),
        ));
    }
    if let (Some(committed), Some(limit)) = (
        doc.kv_spill_quota_committed_bytes(),
        doc.kv_spill_quota_active_limit_bytes(),
    ) {
        out.push(kv_spans(
            data,
            "quota",
            &format!(
                "{}/{}",
                formatters::bytes(Some(committed)),
                formatters::bytes(Some(limit))
            ),
            data.style(p.muted, false),
        ));
    }
    if let Some(p95) = doc.kv_spill_restore_p95_ms() {
        out.push(kv_spans(
            data,
            "restore",
            &format!("p95 {}", formatters::ms(Some(p95))),
            data.style(p.label, false),
        ));
    }
    out
}

/// The SSD column: the day's and hour's writes against the write budget,
/// the gate and its cost, checksum damage — and the cache and encode
/// counters /status carries. `width` sizes the budget gauge.
fn storage_ssd_lines<'a>(data: &UiData, doc: &StatusDoc, width: usize) -> Vec<Vec<Span<'a>>> {
    let p = data.theme;
    let mut out = vec![vec![Span::styled("SSD", data.style(p.label, true))]];
    if let Some(v) = doc.disk_written_last_hour_bytes() {
        out.push(kv_spans(
            data,
            "writes/h",
            &formatters::bytes(Some(v)),
            data.style(p.label, false),
        ));
    }
    if let Some(v) = doc.disk_written_last_day_bytes() {
        out.push(kv_spans(
            data,
            "writes/d",
            &formatters::bytes(Some(v)),
            data.style(p.label, false),
        ));
    }
    // The write budget: the day's writes against it as a gauge; "none"
    // while the server runs without one.
    match doc.disk_write_budget_bytes().filter(|b| *b > 0.0) {
        Some(budget) => {
            if let Some(written) = doc.disk_written_last_day_bytes() {
                let frac = (written / budget).clamp(0.0, 1.0);
                let bar_w = width.saturating_sub(14).clamp(8, 48);
                out.push(kv_spans(
                    data,
                    "budget",
                    &formatters::bar(Some(frac), bar_w),
                    data.style(data.level_color(frac), false),
                ));
            }
        }
        None => out.push(kv_spans(data, "budget", "none", data.style(p.muted, false))),
    }
    if doc.disk_writes_gated() {
        out.push(kv_spans(data, "gated", "yes", data.style(p.crit, true)));
    }
    if let Some(deferred) = doc.disk_writes_deferred_ms() {
        if deferred > 0.0 {
            out.push(kv_spans(
                data,
                "deferred",
                &formatters::ms(Some(deferred)),
                data.style(p.warn, false),
            ));
        }
    }
    if let Some(failures) = doc.disk_checksum_failures() {
        if failures > 0 {
            out.push(kv_spans(
                data,
                "checksum",
                &format!("{} failures", formatters::int(Some(failures as f64))),
                data.style(p.crit, true),
            ));
        }
    }
    if let Some(entries) = doc.image_cache_entries() {
        let size = doc
            .image_cache_bytes()
            .map(|b| formatters::bytes(Some(b)))
            .unwrap_or_else(|| "—".to_string());
        let budget = doc
            .image_cache_budget_bytes()
            .filter(|b| *b > 0.0)
            .map(|b| format!("/{}", formatters::bytes(Some(b))))
            .unwrap_or_default();
        out.push(kv_spans(
            data,
            "image",
            &format!("{} · {size}{budget}", formatters::int(Some(entries as f64))),
            data.style(p.label, false),
        ));
    }
    if let Some(v) = doc.image_encodes() {
        out.push(kv_spans(
            data,
            "encodes",
            &formatters::int(Some(v as f64)),
            data.style(p.label, false),
        ));
    }
    if let Some(entries) = doc.grammar_cache_entries() {
        let hits = doc
            .grammar_cache_hits()
            .map(|v| formatters::int(Some(v as f64)))
            .unwrap_or_else(|| "—".to_string());
        let misses = doc
            .grammar_cache_misses()
            .map(|v| formatters::int(Some(v as f64)))
            .unwrap_or_else(|| "—".to_string());
        out.push(kv_spans(
            data,
            "grammar",
            &format!(
                "{} · {hits}/{misses}",
                formatters::int(Some(entries as f64))
            ),
            data.style(p.label, false),
        ));
    }
    if let Some(v) = doc.draft_context_resets() {
        out.push(kv_spans(
            data,
            "draft",
            &format!("{} resets", formatters::int(Some(v as f64))),
            data.style(p.label, false),
        ));
    }
    out
}

/// The storage & KV pane: KV pages and bytes, the spill counters, the
/// SSD write budget with its gate and damage, and the cache/encode
/// counters. Three columns on a wide terminal like the server grid, one
/// column when narrow.
fn render_storage(frame: &mut Frame, data: &UiData, area: Rect) {
    let Some(doc) = &data.snap.status else {
        return;
    };
    let w = area.width as usize;
    if w >= 104 {
        let col_width = ((w.saturating_sub(8)) / 3).max(24);
        let kv = storage_kv_lines(data, doc);
        let spill = storage_spill_lines(data, doc);
        let ssd = storage_ssd_lines(data, doc, col_width);
        let chosen = vec![&kv, &spill, &ssd];
        // The grid holds while no row outgrows the column: widen when the
        // widened grid still fits, else stack the sections.
        let widest = chosen
            .iter()
            .flat_map(|c| c.iter())
            .map(|s| s.iter().map(|sp| sp.width()).sum::<usize>())
            .max()
            .unwrap_or(0);
        let col_width = col_width.max(widest + 2);
        if 3 * col_width + 8 <= w {
            frame.render_widget(Paragraph::new(grid_rows(&chosen, col_width)), area);
            return;
        }
    }
    let mut lines: Vec<Line> = Vec::new();
    for section in [
        storage_kv_lines(data, doc),
        storage_spill_lines(data, doc),
        storage_ssd_lines(data, doc, w),
    ] {
        lines.extend(section.into_iter().map(Line::from));
    }
    frame.render_widget(Paragraph::new(lines), area);
}

// MARK: - Host pane

/// The Host pane (focus 5): the machine's own numbers — per-core CPU
/// with the load average, RAM and swap gauges with the GPU — and the
/// server's process tree, because splash's engine child carries the
/// real memory and CPU. Every block is optional: a missing reading or a
/// server that is down just hides its block.
fn render_host(frame: &mut Frame, data: &UiData, area: Rect) {
    let mut lines: Vec<Line> = host_cpu_lines(data, area.width as usize);
    lines.extend(host_memory_lines(data));
    lines.extend(host_process_lines(data, area.width as usize));
    frame.render_widget(Paragraph::new(lines), area);
}

/// CPU: the header, the load average, and one bar per core in a grid —
/// two columns once the pane is wide enough for both to keep real bars.
fn host_cpu_lines<'a>(data: &UiData, w: usize) -> Vec<Line<'a>> {
    let p = data.theme;
    let mut lines = vec![Line::from(Span::styled("CPU", data.style(p.label, true)))];
    if let Some((one, five, fifteen)) = data.snap.usage.load_avg {
        lines.push(Line::from(kv_spans(
            data,
            "load",
            &format!("{one:.2} {five:.2} {fifteen:.2}"),
            data.style(p.label, false),
        )));
    }
    let cores = &data.snap.usage.per_core_cpu;
    if cores.is_empty() {
        return lines;
    }
    let cols = if w >= 96 { 2 } else { 1 };
    // Bar length: what a column has left after the label and the
    // percentage, bounded so bars stay readable at every width.
    let bar_w = (w / cols).saturating_sub(12).clamp(6, 28);
    let core_rows = |start: usize, fracs: &[f64]| -> Vec<Vec<Span<'static>>> {
        fracs
            .iter()
            .enumerate()
            .map(|(i, f)| {
                let i = start + i;
                vec![
                    Span::styled(format!("c{i:<2} "), data.style(p.muted, false)),
                    Span::styled(
                        formatters::bar(Some(*f), bar_w),
                        data.style(data.level_color(*f), false),
                    ),
                    Span::styled(
                        format!(" {:>4}", formatters::percent(Some(*f))),
                        data.style(p.label, false),
                    ),
                ]
            })
            .collect()
    };
    if cols == 2 && cores.len() > 2 {
        // grid_rows pads each column so the right one shares one start.
        let mid = cores.len().div_ceil(2);
        let left = core_rows(0, &cores[..mid]);
        let right = core_rows(mid, &cores[mid..]);
        lines.extend(grid_rows(&[&left, &right], bar_w + 11));
    } else {
        lines.extend(core_rows(0, cores).into_iter().map(Line::from));
    }
    lines
}

/// One MEMORY line: the key, the value text when there is one, then the
/// bar and the percent in the load color the rest of the TUI uses.
fn host_gauge<'a>(data: &UiData, key: &str, text: &str, frac: f64) -> Line<'a> {
    let p = data.theme;
    let mut spans = kv_spans(data, key, text, data.style(p.label, false));
    if !text.is_empty() {
        spans.push(Span::raw("  "));
    }
    spans.push(Span::styled(
        formatters::bar(Some(frac), 12),
        data.style(data.level_color(frac), false),
    ));
    spans.push(Span::styled(
        format!(" {}", formatters::percent(Some(frac))),
        data.style(data.level_color(frac), false),
    ));
    Line::from(spans)
}

/// MEMORY: RAM and swap gauges — swap only while the machine has swap
/// configured — and the GPU fraction.
fn host_memory_lines<'a>(data: &UiData) -> Vec<Line<'a>> {
    let p = data.theme;
    let mut lines = vec![Line::from(Span::styled(
        "MEMORY",
        data.style(p.label, true),
    ))];
    if let Some(frac) = data.snap.usage.ram() {
        let text = match (data.snap.usage.memory_used, data.snap.usage.memory_total) {
            (Some(used), Some(total)) => format!(
                "{}/{}",
                formatters::bytes(Some(used as f64)),
                formatters::bytes(Some(total as f64))
            ),
            _ => String::new(),
        };
        lines.push(host_gauge(data, "ram", &text, frac));
    }
    // Swap with nothing configured reads as absent, not as 0%.
    if let (Some(used), Some(total)) = (data.snap.usage.swap_used, data.snap.usage.swap_total) {
        if total > 0 {
            lines.push(host_gauge(
                data,
                "swap",
                &format!(
                    "{}/{}",
                    formatters::bytes(Some(used as f64)),
                    formatters::bytes(Some(total as f64))
                ),
                (used as f64 / total as f64).clamp(0.0, 1.0),
            ));
        }
    }
    if let Some(gpu) = data.snap.usage.gpu {
        lines.push(host_gauge(data, "gpu", "", gpu));
    }
    lines
}

/// SPLASH PROCESSES: the server tree's biggest processes — name, pid,
/// RSS, CPU% — and the tree's total. Hidden entirely while the server
/// is down: there is nothing to show.
fn host_process_lines<'a>(data: &UiData, w: usize) -> Vec<Line<'a>> {
    let p = data.theme;
    let Some(proc) = &data.snap.process else {
        return Vec::new();
    };
    let mut lines = vec![Line::from(Span::styled(
        "SPLASH PROCESSES",
        data.style(p.label, true),
    ))];
    // The name takes what is left; pid, RSS and CPU% are fixed columns.
    let name_w = w.saturating_sub(28).max(6);
    for e in &proc.processes {
        lines.push(Line::from(vec![
            Span::styled(
                format!("{:<name_w$}", ellipsize(&e.name, name_w)),
                data.style(p.label, false),
            ),
            Span::styled(format!("{:>7}", e.pid), data.style(p.muted, false)),
            Span::styled(
                format!("{:>9}", formatters::bytes(Some(e.rss_bytes as f64))),
                data.style(p.label, false),
            ),
            Span::styled(
                format!("{:>7}", formatters::pct(Some(e.cpu * 100.0), 1)),
                data.style(p.muted, false),
            ),
        ]));
    }
    // The total covers the whole tree, not just the four shown.
    lines.push(Line::from(vec![
        Span::styled(format!("{:<name_w$}", "total"), data.style(p.label, true)),
        Span::raw(" ".repeat(7)),
        Span::styled(
            format!("{:>9}", formatters::bytes(Some(proc.rss_bytes as f64))),
            data.style(p.label, true),
        ),
        Span::styled(
            format!("{:>7}", formatters::pct(Some(proc.cpu * 100.0), 1)),
            data.style(p.label, true),
        ),
    ]));
    lines
}

// MARK: - Latency pane

/// The eight glyphs of the occupancy bar, one per eighth of the
/// fullest bucket.
const OCCUPANCY_GLYPHS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

/// A latency in seconds, human: milliseconds below a second, seconds
/// above, infinity as a glyph — the buckets span a millisecond to half
/// an hour, and one decimal of the native unit reads at every scale.
fn latency_secs(v: Option<f64>) -> String {
    match v {
        None => "—".to_string(),
        Some(v) if v.is_infinite() => "∞".to_string(),
        Some(v) if v < 1.0 => {
            let ms = v * 1000.0;
            if ms < 10.0 {
                format!("{ms:.1}ms")
            } else {
                format!("{ms:.0}ms")
            }
        }
        Some(v) if v < 60.0 => format!("{v:.1}s"),
        Some(v) => format!("{v:.0}s"),
    }
}

/// One histogram row: the name, the window's figures, and the
/// occupancy bar — one glyph per bucket, as many as the room left
/// holds. The columns drop from the least important end as the pane
/// narrows: the bar and the count first, then the mean, then p99.
fn latency_row_spans(data: &UiData, row: &histogram::LatencyRow, w: usize) -> Vec<Span<'static>> {
    let p = data.theme;
    let mut spans = vec![Span::styled(
        format!("  {:<17}", row.name),
        data.style(p.label, false),
    )];
    let mut used = 2 + 17;
    let stat = |spans: &mut Vec<Span<'static>>, used: &mut usize, s: String| {
        spans.push(Span::styled(format!("  {s}"), data.style(p.accent, false)));
        *used += 2 + s.chars().count();
    };
    if w >= 68 {
        stat(
            &mut spans,
            &mut used,
            format!("n {}", formatters::int(Some(row.count as f64))),
        );
    }
    if w >= 88 {
        stat(
            &mut spans,
            &mut used,
            format!("mean {}", latency_secs(row.mean)),
        );
    }
    stat(
        &mut spans,
        &mut used,
        format!("p50 {}", latency_secs(row.p50)),
    );
    stat(
        &mut spans,
        &mut used,
        format!("p95 {}", latency_secs(row.p95)),
    );
    if w >= 48 {
        stat(
            &mut spans,
            &mut used,
            format!("p99 {}", latency_secs(row.p99)),
        );
    }
    let room = w.saturating_sub(used);
    if w >= 68 && room >= 1 && row.count > 0 {
        let bar: String = row
            .occupancy
            .iter()
            .take(room)
            .map(|o| {
                let level = (o.clamp(0.0, 1.0) * 7.0).round() as usize;
                OCCUPANCY_GLYPHS[level.min(7)]
            })
            .collect();
        spans.push(Span::styled(format!("  {bar}"), data.style(p.muted, false)));
    }
    spans
}

/// One rate as "1.2/s"; an em-dash until the counter has two
/// observations to difference.
fn rate_s(v: Option<f64>) -> String {
    v.map(|v| format!("{v:.1}/s"))
        .unwrap_or_else(|| "—".to_string())
}

/// One byte rate as "12.3MB/s"; an em-dash when absent.
fn mbs_s(v: Option<f64>) -> String {
    v.map(|v| format!("{v:.1}MB/s"))
        .unwrap_or_else(|| "—".to_string())
}

/// The RATES block: the per-second counter rates — four per row while
/// the pane is wide, two while it is mid, one below that.
fn rates_lines(data: &UiData, w: usize) -> Vec<Line<'static>> {
    let p = data.theme;
    let r = &data.snap.rates;
    let items: [(&str, String); 8] = [
        ("req", rate_s(r.requests_per_second)),
        ("err", rate_s(r.error_rate)),
        ("out", rate_s(r.output_tps)),
        ("in", rate_s(r.prompt_tps)),
        ("ssdW", mbs_s(r.ssd_write_mbs)),
        ("ssdR", mbs_s(r.ssd_read_mbs)),
        ("wts", mbs_s(r.weights_read_mbs)),
        ("cache", rate_s(r.cache_reuse_tps)),
    ];
    let per_row = if w >= 76 {
        4
    } else if w >= 48 {
        2
    } else {
        1
    };
    let mut lines = vec![Line::from(Span::styled("RATES", data.style(p.label, true)))];
    for chunk in items.chunks(per_row) {
        let mut spans = vec![Span::raw("  ")];
        for (i, (key, value)) in chunk.iter().enumerate() {
            if i > 0 {
                spans.push(Span::raw("  "));
            }
            spans.push(Span::styled(format!("{key} "), data.style(p.muted, false)));
            spans.push(Span::styled(value.clone(), data.style(p.label, false)));
        }
        lines.push(Line::from(spans));
    }
    lines
}

/// The LATENCY pane (focus 6): one row per histogram /status carries —
/// the request-side stages first, then any other the server reports —
/// with the windowed figures (count, mean and percentiles over the
/// last ~60 s of traffic, the lifetime while the window has no delta
/// yet) and a per-bucket occupancy bar; the RATES block carries the
/// per-second counter rates. Columns drop from the least important end
/// as the pane narrows; a short pane drops the bottom rows first, so
/// the rates survive over the extra histograms.
fn render_latency(frame: &mut Frame, data: &UiData, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let p = data.theme;
    let w = area.width as usize;
    let rows = &data.snap.latency;
    let mut lines: Vec<Line> = vec![Line::from(Span::styled(
        "LATENCY",
        data.style(p.label, true),
    ))];
    let split = rows.len().min(histogram::PRIMARY.len());
    for row in &rows[..split] {
        lines.push(Line::from(latency_row_spans(data, row, w)));
    }
    lines.extend(rates_lines(data, w));
    for row in &rows[split..] {
        lines.push(Line::from(latency_row_spans(data, row, w)));
    }
    lines.truncate(area.height as usize);
    frame.render_widget(Paragraph::new(lines), area);
}

// MARK: - System & footer

/// The current values as a 2-row × 3-col table: one cell per metric —
/// label, value, short gauge. Speed cells show the live batch speed
/// while the phase runs; load cells are 0...100% fractions.
fn render_system(frame: &mut Frame, data: &UiData, area: Rect) {
    let p = data.theme;
    if area.height < 1 {
        return;
    }
    // Speed gauges scale against the recent window peak, so the bar
    // reads "how close to the peak reached in the last two minutes".
    let peak = |label: &str| -> f64 {
        data.history
            .iter()
            .find(|s| s.label == label)
            .map(|s| s.values.iter().filter_map(|v| *v).fold(0.0f64, f64::max))
            .unwrap_or(0.0)
    };
    // Columns pair by kind: throughput over throughput, hardware over
    // hardware, memory over memory — the history tab order read down
    // the columns.
    const CELLS: [&str; 6] = ["DECODE", "GPU", "RAM", "PREFILL", "CPU", "CACHE"];
    let mut lines: Vec<Line> = Vec::new();
    for row in 0..2.min(area.height as usize) {
        let mut spans: Vec<Span> = Vec::new();
        for col in 0..3 {
            if col > 0 {
                spans.push(Span::raw("  "));
            }
            let Some(s) = data
                .history
                .iter()
                .find(|s| s.label == CELLS[row * 3 + col])
            else {
                continue;
            };
            let cur = s.values.last().copied().flatten();
            let (text, frac) = match (s.kind, cur) {
                (SeriesKind::Speed, Some(v)) => {
                    let pk = peak(s.label);
                    (
                        format!("{}/s", formatters::int(Some(v))),
                        if pk > 0.0 { Some(v / pk) } else { None },
                    )
                }
                (SeriesKind::Load, Some(v)) => (formatters::percent(Some(v)), Some(v)),
                (SeriesKind::Hit, Some(v)) => (formatters::percent(Some(v)), Some(v)),
                (_, _) => ("—".to_string(), None),
            };
            // One color grammar with the gauges, the chart and the CACHE
            // rows: series_color owns the bands.
            let color = match (s.kind, cur) {
                (_, Some(v)) => data.series_color(s.kind, v, frac.unwrap_or(0.0)),
                (_, None) => p.muted,
            };
            spans.push(Span::styled(
                format!("{:<7}{:>8} {}", s.label, text, formatters::bar(frac, 6)),
                data.style(color, false),
            ));
        }
        lines.push(Line::from(spans));
    }
    frame.render_widget(Paragraph::new(lines), area);
}

/// The HISTORY head line's text pieces: "HISTORY" then one piece per
/// series — ` [label]` when selected, ` {label}` otherwise. The
/// renderer styles these pieces and [history_tab_hit] measures their
/// widths, so a click lands on exactly the tab that was drawn. Labels
/// are ASCII, so a piece's char count is its rendered width.
pub fn history_head_texts(labels: &[&str], sel: usize) -> Vec<String> {
    let mut texts = vec!["HISTORY".to_string()];
    for (i, label) in labels.iter().enumerate() {
        texts.push(if i == sel {
            format!(" [{label}]")
        } else {
            format!(" {label}")
        });
    }
    texts
}

/// Which history tab (if any) a terminal click lands on. `head` is the
/// head line's rect as rendered (from [render_capture]); `col`/`row`
/// the clicked cell. Tab x-ranges come from the same [history_head_texts]
/// the renderer lays out — never hardcoded screen positions — so the
/// hit-test is correct at every dashboard and fallback size. Clicks off
/// the tabs (the HISTORY word, the chart body, anywhere else) return
/// None.
pub fn history_tab_hit(
    head: Rect,
    col: u16,
    row: u16,
    labels: &[&str],
    sel: usize,
) -> Option<usize> {
    if head.width == 0 || row != head.y || col < head.x {
        return None;
    }
    let rel = (col - head.x) as usize;
    if rel >= head.width as usize {
        return None;
    }
    let texts = history_head_texts(labels, sel);
    // texts[0] is the HISTORY word; texts[1 + i] is tab i.
    let mut x = texts[0].chars().count();
    for (i, text) in texts.iter().skip(1).enumerate() {
        let w = text.chars().count();
        if rel >= x && rel < x + w {
            return Some(i);
        }
        x += w;
    }
    None
}

/// The zoom window's length in samples at the refresh interval — what
/// `History::values_tail` is asked for, and the time axis the chart maps
/// onto its columns.
fn window_span(data: &UiData) -> usize {
    (data.view.window.secs() as f64 / data.interval.max(0.001)).ceil() as usize
}

/// Map one window's samples onto the chart's columns. `span` is the
/// window's length in samples: the time axis always covers the whole
/// span, newest at the right edge, so the chart fills its width whether
/// the window holds more samples than columns (bucketed: Speed/Time/Count
/// keep the bucket MAX so spikes stay visible, Load/Hit the bucket MEAN)
/// or fewer (each sample stretches across several columns). Samples
/// that were never buffered — a window longer than the ring's data —
/// are an empty left part, and a bucket of only None is a gap.
fn downsample(
    values: &[Option<f64>],
    cols: usize,
    kind: SeriesKind,
    span: usize,
) -> Vec<Option<f64>> {
    let n = values.len();
    if n == 0 || cols == 0 {
        return vec![None; cols];
    }
    let span = span.max(n);
    // Window index of the oldest buffered sample.
    let offset = span - n;
    (0..cols)
        .map(|i| {
            // Column i owns window indices [lo, hi) — at least one, so a
            // short window stretches instead of leaving holes.
            let lo = i * span / cols;
            let hi = (((i + 1) * span) / cols).max(lo + 1);
            let lo = lo.max(offset);
            if hi <= lo {
                return None;
            }
            let bucket = &values[lo - offset..hi - offset];
            match kind {
                SeriesKind::Speed | SeriesKind::Time | SeriesKind::Count => {
                    bucket.iter().filter_map(|v| *v).reduce(f64::max)
                }
                SeriesKind::Load | SeriesKind::Hit => {
                    let mut sum = 0.0f64;
                    let mut count = 0usize;
                    for v in bucket.iter().flatten() {
                        sum += *v;
                        count += 1;
                    }
                    if count > 0 {
                        Some(sum / count as f64)
                    } else {
                        None
                    }
                }
            }
        })
        .collect()
}

/// The HISTORY panel: the selected metric as a real-time bar chart —
/// chunky thermometer-colored columns, newest sample on the right —
/// with a tab strip on top; Tab / Shift-Tab — or a click on a tab —
/// selects the series, `+`/`-` zooms the window. The head line labels
/// the chart itself: the selected metric (bracketed tab), now/peak/avg
/// over the shown window with units, the zoom window's length, and the
/// scale the bars draw against — so the bars never read color alone.
fn render_history(frame: &mut Frame, data: &UiData, area: Rect) {
    let p = data.theme;
    if area.height < 2 || data.history.is_empty() {
        return;
    }
    let sel = data.history_tab.min(data.history.len() - 1);
    let series = &data.history[sel];

    // The chart's own window and scale are computed before the head so
    // the head can label them: which metric, over how long a window,
    // against what range.
    let bar_h = (area.height - 1) as usize;
    let cols = area.width as usize;
    // The selected window downsampled to the chart's columns — one
    // bucket per column. The right edge is "now"; a window with fewer
    // samples than columns right-aligns, its empty left part "not
    // sampled yet".
    let values = downsample(&series.values, cols, series.kind, window_span(data));
    let scale = match series.kind {
        SeriesKind::Load | SeriesKind::Hit => Some((0.0, 1.0)),
        // Speed autoscales to the window's own range: a steady decode
        // with a few percent of jitter would otherwise round to a
        // solid block against a zero-based max.
        SeriesKind::Speed | SeriesKind::Time | SeriesKind::Count => {
            let mut lo = f64::INFINITY;
            let mut hi = f64::NEG_INFINITY;
            for v in values.iter().filter_map(|v| *v) {
                lo = lo.min(v);
                hi = hi.max(v);
            }
            if hi == f64::NEG_INFINITY {
                None
            } else {
                Some((lo, hi))
            }
        }
    };

    // The head's text pieces come from the same helper the mouse
    // hit-test measures, so a click lands on exactly the drawn tab.
    let labels: Vec<&str> = data.history.iter().map(|s| s.label).collect();
    let texts = history_head_texts(&labels, sel);
    let mut head: Vec<Span> = Vec::with_capacity(texts.len());
    for (i, text) in texts.iter().enumerate() {
        let style = if i == 0 {
            data.style(p.label, true)
        } else if i - 1 == sel {
            data.style(p.accent, true)
        } else {
            data.style(p.muted, false)
        };
        head.push(Span::styled(text.clone(), style));
    }
    // The overlay names itself on the head as "+SERIES" — appended
    // after every tab piece, so the hit-test's tab offsets never
    // shift and the strip's click region stays exact.
    if let Some(ov) = data.view.overlay.and_then(|i| data.history.get(i)) {
        head.push(Span::styled(
            format!(" +{}", ov.label),
            data.style(p.accent, false),
        ));
    }
    // The head names the selected zoom window — the chart shows exactly
    // this much history, bucketed down to the columns.
    let win = data.view.window.label();
    // now stays the latest buffered sample — the rightmost bar.
    if let Some(v) = series.values.last().copied().flatten() {
        let now = match series.kind {
            SeriesKind::Speed => format!("{} tok/s", formatters::int(Some(v))),
            SeriesKind::Time => format!("{:.1} ms", v),
            SeriesKind::Count => formatters::int(Some(v)),
            _ => formatters::percent(Some(v)),
        };
        // peak/avg describe the shown window too — the very buckets the
        // bars draw, so the head never reports what the chart hides.
        let pk = values.iter().filter_map(|v| *v).fold(0.0f64, f64::max);
        let peak = match series.kind {
            SeriesKind::Speed => format!(" · peak {}/s", formatters::int(Some(pk))),
            SeriesKind::Time => format!(" · peak {:.1} ms", pk),
            SeriesKind::Count => format!(" · peak {}", formatters::int(Some(pk))),
            _ => String::new(),
        };
        let count = values.iter().filter(|v| v.is_some()).count();
        let avg = if count > 0 {
            values.iter().filter_map(|v| *v).sum::<f64>() / count as f64
        } else {
            0.0
        };
        let avg_s = match series.kind {
            SeriesKind::Speed => format!(" · avg {:.1}", avg),
            SeriesKind::Time => format!(" · avg {:.1} ms", avg),
            SeriesKind::Count => format!(" · avg {:.0}", avg),
            _ => format!(" · avg {}", formatters::percent(Some(avg))),
        };
        // The scale the bars actually draw against: autoscaled series
        // say so; the fixed 0...100% loads and hit rates name their
        // range instead of leaving the color bands to speak alone.
        let scale_s = match (series.kind, scale) {
            (SeriesKind::Speed, Some((lo, hi))) => format!(
                " · auto {}–{}/s",
                formatters::int(Some(lo)),
                formatters::int(Some(hi))
            ),
            (SeriesKind::Time, Some((lo, hi))) => {
                format!(" · auto {:.0}–{:.0} ms", lo, hi)
            }
            (SeriesKind::Count, Some((lo, hi))) => format!(
                " · auto {}–{}",
                formatters::int(Some(lo)),
                formatters::int(Some(hi))
            ),
            (SeriesKind::Load | SeriesKind::Hit, Some(_)) => " · 0–100%".to_string(),
            _ => String::new(),
        };
        // The stats tail is dropped piece by piece below when the head
        // line would overflow the column — the tab strip and the
        // selected tab always stay visible. Drop order (last kept
        // first): avg, peak, scale, window; now is the last stat to go.
        let mut tail: Vec<String> = vec![
            format!("  · now {now}"),
            format!(" · {win}"),
            scale_s,
            peak,
            avg_s,
        ];
        tail.retain(|t| !t.is_empty());
        let w = area.width as usize;
        let base: usize = head.iter().map(|s| s.width()).sum();
        let mut tail_w: usize = tail.iter().map(|t| t.chars().count()).sum();
        while base + tail_w > w && !tail.is_empty() {
            let t = tail.pop().unwrap();
            tail_w -= t.chars().count();
        }
        for t in tail {
            head.push(Span::styled(t, data.style(p.muted, false)));
        }
    }
    frame.render_widget(Paragraph::new(Line::from(head)), Rect { height: 1, ..area });

    let Some((lo, hi)) = scale else {
        // Nothing sampled for the selected series: the tab strip above
        // already rendered — and the overlay, if any, still marks its
        // own series over the empty chart.
        draw_overlay(frame.buffer_mut(), data, area, cols, bar_h);
        return;
    };
    let span = hi - lo;
    let buf = frame.buffer_mut();
    for (x, v) in values.iter().enumerate() {
        let Some(v) = v else { continue };
        // A perfectly steady series draws a flat mid-height band —
        // "unchanged", not "full".
        let height = if span <= 0.0 {
            (bar_h / 2).max(1)
        } else {
            (((v - lo) / span) * bar_h as f64).round() as usize
        };
        let rel = if span > 0.0 { (v - lo) / span } else { 0.5 };
        // One color grammar with the gauges and the head row:
        // series_color owns the bands.
        let color = data.series_color(series.kind, *v, rel);
        let style = data.style(color, false);
        for row in 0..height.min(bar_h) {
            let pos = (area.x + x as u16, area.y + area.height - 1 - row as u16);
            let mut cell = ratatui::buffer::Cell::new("█");
            cell.set_style(style);
            buf[pos] = cell;
        }
    }

    draw_overlay(buf, data, area, cols, bar_h);
}

/// The overlay markers: the marked series over the bars, one marker
/// per column at its own normalized height — the same window and
/// downsample as the bars, so a marker sits on exactly the column it
/// describes. A marker never climbs past the bar area: the head line's
/// tab strip keeps its full hit region.
fn draw_overlay(
    buf: &mut ratatui::buffer::Buffer,
    data: &UiData,
    area: Rect,
    cols: usize,
    bar_h: usize,
) {
    let p = data.theme;
    let Some(ov) = data.view.overlay.and_then(|i| data.history.get(i)) else {
        return;
    };
    let ov_values = downsample(&ov.values, cols, ov.kind, window_span(data));
    let mut lo = f64::INFINITY;
    let mut hi = f64::NEG_INFINITY;
    for v in ov_values.iter().filter_map(|v| *v) {
        lo = lo.min(v);
        hi = hi.max(v);
    }
    let span = hi - lo;
    for (x, v) in ov_values.iter().enumerate() {
        let Some(v) = v else { continue };
        // A steady series marks mid-height, like the flat band the
        // bars draw for it.
        let h = if span <= 0.0 {
            (bar_h / 2).max(1)
        } else {
            (((v - lo) / span) * bar_h as f64).round() as usize
        }
        .clamp(1, bar_h);
        let pos = (area.x + x as u16, area.y + area.height - h as u16);
        let mut cell = ratatui::buffer::Cell::new("•");
        cell.set_style(data.style(p.graph, false));
        buf[pos] = cell;
    }
}

fn render_footer(frame: &mut Frame, data: &UiData, area: Rect) {
    let p = data.theme;
    let mut spans: Vec<Span> = Vec::new();
    let w = area.width as usize;
    // Key hints have priority tiers: the escape hatch and refresh stay,
    // the rest live in the help overlay. A focused pane trades the global
    // hints for the keys that drive it; the panes hint only where the
    // right-hand status has room to survive beside it.
    let keys: Vec<(&str, &str)> = match data.focus {
        0 if w >= 112 => vec![
            ("q", "quit"),
            ("r", "refresh"),
            ("t", "theme"),
            ("tab", "graph"),
            ("o", "overlay"),
            ("1-6", "panes"),
            ("?", "help"),
        ],
        0 if w >= 100 => vec![
            ("q", "quit"),
            ("r", "refresh"),
            ("t", "theme"),
            ("tab", "graph"),
            ("space", "pause"),
            ("+/-", "zoom"),
            ("?", "help"),
        ],
        0 => vec![("q", "quit"), ("r", "refresh"), ("?", "help")],
        2 if w >= 100 => vec![
            ("j k", "move"),
            ("Enter", "details"),
            ("0", "back"),
            ("q", "quit"),
            ("?", "help"),
        ],
        2 => vec![("j/k", "move"), ("0", "back"), ("?", "help")],
        3 if w >= 100 => vec![
            ("j k", "scroll"),
            ("0", "back"),
            ("q", "quit"),
            ("?", "help"),
        ],
        3 => vec![("j/k", "scroll"), ("0", "back"), ("?", "help")],
        _ => vec![("0", "back"), ("q", "quit"), ("?", "help")],
    };
    for (key, action) in keys {
        spans.push(Span::styled(key, data.style(p.accent, true)));
        spans.push(Span::styled(
            format!(" {action}   "),
            data.style(p.muted, false),
        ));
    }
    // The pause marker rides with the key hints, ahead of the
    // droppable right-side status: a frozen display must never read as
    // live. Warn style so it stands out from the accent the keys use.
    if data.view.paused {
        spans.push(Span::styled(" PAUSED ", data.style(p.warn, true)));
    }
    if data.snap.port.is_some() || data.snap.fetch_error.is_some() {
        let mut right = String::new();
        if let Some(err) = &data.snap.fetch_error {
            // The last-known server is kept while a fetch fails: say what
            // broke and how stale the data is — "offline" would be wrong,
            // the server may well be up. The banner outranks the interval
            // and source for the scarce right-side room.
            let stale = data
                .snap
                .stale_secs
                .map(|s| format!(" · stale {s}s"))
                .unwrap_or_default();
            right.push_str(&format!(" · {}{stale}", ellipsize(err, 40)));
        } else {
            if w >= 72 {
                right.push_str(&format!("{}s", formatters::fixed(Some(data.interval), 1)));
            }
            if w >= 90 {
                if let Some(source) = &data.snap.discovery_source {
                    right.push_str(&format!(" · {source}"));
                }
            }
            if let Ok(ts) = chrono::DateTime::parse_from_rfc3339(&data.snap.timestamp) {
                let secs = (chrono::Utc::now() - ts.with_timezone(&chrono::Utc)).num_milliseconds()
                    as f64
                    / 1000.0;
                right.push_str(&format!(" · updated {:.1}s ago", secs));
            }
        }
        let used: usize = spans.iter().map(|s| s.width()).sum();
        let right_width: usize = right.chars().count();
        let gap = w.saturating_sub(used + right_width + 1);
        if gap >= 1 {
            spans.push(Span::raw(" ".repeat(gap)));
            spans.push(Span::styled(right, data.style(p.muted, false)));
        }
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

// MARK: - Not found & help

fn render_not_found(frame: &mut Frame, data: &UiData, area: Rect) {
    let p = data.theme;
    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(vec![
        Span::styled(" splash-btop ", data.style(p.accent, true)),
        Span::styled("— no Splash server found", data.style(p.crit, true)),
    ]));
    lines.push(Line::raw(""));
    if let Some(err) = &data.snap.fetch_error {
        lines.push(Line::from(Span::styled(
            format!("  last error: {err}"),
            data.style(p.warn, false),
        )));
        lines.push(Line::raw(""));
    }
    if !data.attempts.is_empty() {
        lines.push(Line::from(Span::styled(
            "  tried:",
            data.style(p.label, true),
        )));
        let room = (area.height as usize).saturating_sub(12);
        for attempt in data.attempts.iter().take(room) {
            let pad = 34usize.saturating_sub(attempt.target.chars().count());
            lines.push(Line::from(vec![
                Span::styled(format!("  {}", attempt.target), data.style(p.muted, false)),
                Span::raw(" ".repeat(pad)),
                Span::styled(&attempt.outcome, data.style(p.muted, false)),
            ]));
        }
        lines.push(Line::raw(""));
    }
    lines.push(Line::from(Span::styled(
        "  start one with:",
        data.style(p.label, true),
    )));
    lines.push(Line::from(Span::styled(
        "  splash serve --model unsloth/Qwen3.8-27B-GGUF:UD-Q4_K_M",
        data.style(p.ok, false),
    )));
    lines.push(Line::raw(""));
    lines.push(Line::from(Span::styled(
        "  or watch a server on another port:",
        data.style(p.label, true),
    )));
    lines.push(Line::from(Span::styled(
        "  splash-btop --port 8090    (or SPLASH_PORT=8090)",
        data.style(p.ok, false),
    )));
    frame.render_widget(Paragraph::new(lines), area);
}

fn render_help(frame: &mut Frame, data: &UiData, area: Rect) {
    let p = data.theme;
    frame.render_widget(Clear, area);
    let width = area.width.min(72);
    let height = area.height.min(28);
    let block_area = Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(data.style(p.border, false))
        .title(" splash-btop help ");
    let inner = block.inner(block_area);
    frame.render_widget(block, block_area);

    let mut lines: Vec<Line> = Vec::new();
    for (key, action) in [
        ("q", "quit"),
        ("r", "refresh now"),
        ("t", "pick a theme (/ filters, Enter applies)"),
        ("Tab / ⇧Tab", "pick the graph; o overlays a series"),
        ("space", "pause / resume (recording continues)"),
        ("+ / -", "zoom the history window (2m → 6h)"),
        ("click", "select a history tab"),
        ("1 – 6", "focus server/requests/events/storage/host/latency"),
        ("j / k · ↑ / ↓", "move the request selection; scroll events"),
        ("Enter", "the selected request's detail"),
        ("0", "show every panel again"),
        ("?", "this help"),
        ("Esc", "close help or the detail"),
    ] {
        lines.push(Line::from(vec![
            Span::styled(format!("  {key:<14}"), data.style(p.accent, true)),
            Span::raw(action),
        ]));
    }
    lines.push(Line::raw(""));
    for paragraph in [
        "splash-btop watches the local Splash harness: the server",
        "(/status) — throughput, scheduler, memory, cache, and the",
        "server's own counters. Read-only: it never changes your",
        "server or harness configuration.",
        "",
        "Focus 1-6: server, requests, events, storage, host, latency.",
        "In requests j/k select, Enter opens detail; in events j/k",
        "scroll. +/- zoom the history window (2m–6h); space freezes",
        "the display while recording continues. History persists.",
        "",
        "Color bands: load green <60%, yellow 60–84%, red 85%+; speed",
        "green 50+ tok/s, orange 20+, red below; hit rate green 90%+.",
    ] {
        lines.push(Line::from(Span::styled(
            format!("  {paragraph}"),
            data.style(p.muted, false),
        )));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

/// The theme picker (`t`): a popup docked to the right edge over the
/// live screen — the dashboard underneath stays visible while the app
/// previews the highlighted theme in `data.theme`. Text wears the
/// preview's colors; each row's swatch wears that row's own palette.
fn render_picker(frame: &mut Frame, data: &UiData, area: Rect) {
    let Some(picker) = data.picker else {
        return;
    };
    if area.width < 30 || area.height < 8 {
        return;
    }
    let p = data.theme;
    let matches = picker.matches();
    // The empty-state message is a row too, so the popup always fits
    // the filter line, one row, and the hint.
    let rows = matches.len().max(1);
    let width = area.width.min(44);
    let height = area.height.saturating_sub(2).min(rows as u16 + 4);
    let popup = Rect {
        x: area.x + area.width - width,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    };
    frame.render_widget(Clear, popup);
    let selected = picker.selected();
    let pos = if matches.is_empty() { 0 } else { selected + 1 };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(data.style(p.border, false))
        .title(format!(" themes {pos}/{} ", matches.len()))
        .title_style(data.style(p.accent, true));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let mut lines: Vec<Line> = Vec::new();
    // The filter line: the query with its cursor while typing, the last
    // query once filtering ends, or the hint that `/` starts one.
    let filter = picker.filter();
    let (filter_text, filter_style) = if picker.is_filtering() {
        (format!("/ {filter}█"), data.style(p.accent, false))
    } else if filter.is_empty() {
        ("/ filter".to_string(), data.style(p.muted, false))
    } else {
        (format!("/ {filter}"), data.style(p.accent, false))
    };
    lines.push(Line::from(Span::styled(
        ellipsize(&filter_text, inner.width as usize),
        filter_style,
    )));

    // The list, scrolled statelessly — the highlight sits near the
    // middle, so any redraw lands the same window.
    let visible = (inner.height as usize).saturating_sub(2);
    if matches.is_empty() {
        lines.push(Line::from(Span::styled(
            "  no matching theme",
            data.style(p.muted, false),
        )));
    } else {
        let offset = selected
            .saturating_sub(visible / 2)
            .min(matches.len().saturating_sub(visible));
        for (i, entry) in matches.iter().skip(offset).take(visible).enumerate() {
            let rp = &entry.palette;
            let marked = offset + i == selected;
            // Marker (2) + swatch (six ██ blocks = 12) + one gap cell
            // around the swatch and before the tag; the name takes the
            // rest. A tag that would squeeze the name to nothing drops.
            let tag = entry.source.tag();
            let mut name_w = (inner.width as usize).saturating_sub(16 + tag.chars().count());
            let show_tag = name_w >= 5;
            if !show_tag {
                name_w = (inner.width as usize).saturating_sub(15);
            }
            let name: String = rp.name.chars().take(name_w).collect();
            let mut spans = vec![if marked {
                Span::styled("▸ ", data.style(p.accent, true))
            } else {
                Span::raw("  ")
            }];
            spans.push(Span::styled(
                format!("{name:<name_w$}"),
                if marked {
                    data.style(p.accent, true)
                } else {
                    data.style(p.label, false)
                },
            ));
            spans.push(Span::raw(" "));
            for c in [rp.accent, rp.ok, rp.warn, rp.crit, rp.label, rp.muted] {
                spans.push(Span::styled("██", data.style(c, false)));
            }
            if show_tag {
                spans.push(Span::raw(" "));
                spans.push(Span::styled(tag, data.style(p.muted, false)));
            }
            lines.push(Line::from(spans));
        }
    }
    let hint = if picker.is_filtering() {
        "type to filter · ↵ apply · esc clear"
    } else {
        "j/k move · ↵ apply · esc cancel"
    };
    lines.push(Line::from(Span::styled(
        ellipsize(hint, inner.width as usize),
        data.style(p.muted, false),
    )));
    frame.render_widget(Paragraph::new(lines), inner);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alerts::Alert;
    use crate::procstats::{ProcEntry, ProcStats};
    use crate::sysmon::Usage;
    use crate::theme::{Entry, Picker, Source, THEMES};

    /// The HISTORY panel draws one chart per series: every label
    /// present and bars for the samples that exist.
    #[test]
    fn test_history_draws_every_series() {
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 6)).unwrap();
        let snap = Snapshot::default();
        let data = UiData {
            snap: &snap,
            theme: &THEMES[0],
            picker: None,
            color: false,
            interval: 1.0,
            help: false,
            attempts: &[],
            history: vec![
                SeriesView {
                    label: "DECODE",
                    kind: SeriesKind::Speed,
                    values: vec![Some(1.0), Some(2.0), None, Some(3.0)],
                },
                SeriesView {
                    label: "PREFILL",
                    kind: SeriesKind::Speed,
                    values: vec![Some(9.0)],
                },
                SeriesView {
                    label: "CPU",
                    kind: SeriesKind::Load,
                    values: vec![Some(0.5), Some(0.25)],
                },
                SeriesView {
                    label: "GPU",
                    kind: SeriesKind::Load,
                    values: vec![Some(1.0)],
                },
                SeriesView {
                    label: "RAM",
                    kind: SeriesKind::Load,
                    values: vec![Some(0.8), Some(0.9)],
                },
            ],
            history_tab: 1,
            focus: 0,
            view: ViewState::default(),
        };
        term.draw(|frame| render_history(frame, &data, frame.area()))
            .unwrap();
        let buffer = term.backend().buffer().clone();
        let content: String = buffer.content.iter().map(|c| c.symbol()).collect();
        for label in ["DECODE", "PREFILL", "CPU", "GPU", "RAM"] {
            assert!(
                content.contains(label),
                "{label} chart missing: {content:?}"
            );
        }
        assert!(
            content.contains("[PREFILL]"),
            "the selected tab is bracketed: {content:?}"
        );
    }

    /// The dashboard puts the six live gauges in the upper-left, the
    /// history chart beside them, and the metric panels across the bottom.
    #[test]
    fn test_dashboard_lays_out_charts_and_metric_grid() {
        let doc = StatusDoc::parse(
            br#"{"metrics":{"ttft_ms":{"p50":295.0,"p95":1300.0},
                 "itl_ms":{"p50":8.5,"p95":27.2},"decode_tokens_per_second":144.0,
                 "prefill_tokens_per_second":1339.0},
                 "scheduler":{"queued":0,"prefill":0,"decode":0},
                 "memory_governor":{"charged_bytes":36200000000,"limit_bytes":50800000000},
                 "cache":{"hit_rate":0.986},
                 "disk":{"used_bytes":8200000000,"limit_bytes":32000000000},
                 "server":{"ane_ffn_state":"off"}}"#,
        )
        .unwrap();
        let snap = Snapshot {
            port: Some(8000),
            status: Some(doc),
            ..Default::default()
        };
        let series = |label, kind| SeriesView {
            label,
            kind,
            values: (1..=20).map(|v| Some(v as f64 / 20.0)).collect(),
        };
        let data = UiData {
            snap: &snap,
            theme: &THEMES[0],
            picker: None,
            color: false,
            interval: 1.0,
            help: false,
            attempts: &[],
            history: vec![
                series("DECODE", SeriesKind::Speed),
                series("PREFILL", SeriesKind::Speed),
                series("GPU", SeriesKind::Load),
                series("CPU", SeriesKind::Load),
                series("RAM", SeriesKind::Load),
                series("CACHE", SeriesKind::Hit),
                series("TTFT", SeriesKind::Time),
                series("ITL", SeriesKind::Time),
                series("QUEUE", SeriesKind::Count),
                series("MEM", SeriesKind::Load),
            ],
            history_tab: 0,
            focus: 0,
            view: ViewState::default(),
        };
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
        term.draw(|frame| render(frame, &data)).unwrap();
        let buffer = term.backend().buffer().clone();
        let row = |y: u16| -> String { (0..120).map(|x| buffer[(x, y)].symbol()).collect() };
        let (mut live_x, mut history_x) = (None, None);
        let (mut top_title, mut bottom_title) = (None, None);
        for y in 0..30 {
            let line = row(y);
            if line.contains("THROUGHPUT") {
                bottom_title = Some(y);
            }
            if line.contains("HISTORY") {
                history_x = line.find("HISTORY");
            }
            if line.contains("DECODE") && top_title.is_none() {
                top_title = Some(y);
            }
            if line.starts_with("DECODE") {
                live_x = Some(0);
            }
        }
        assert!(top_title.is_some(), "the live gauges start at the top");
        assert!(live_x.is_some(), "DECODE is stacked at the left edge");
        assert!(
            history_x.unwrap_or(0) > 20,
            "the history chart sits to the right of the live gauges"
        );
        assert!(
            bottom_title.unwrap_or(0) >= 12,
            "the metric grid fills the bottom"
        );
        for title in [
            "THROUGHPUT",
            "SCHEDULER",
            "METAL MEMORY",
            "CACHE",
            "REQUESTS",
        ] {
            assert!(
                (0..30).any(|y| row(y).contains(title)),
                "{title} missing from the dashboard"
            );
        }
        // The narrower dashboard still keeps SERVER above the bottom row
        // and gives REQUESTS the wide column there.
        let server_y = (0..30)
            .find(|y| row(*y).contains("SERVER"))
            .expect("server summary");
        let requests_y = (0..30)
            .find(|y| row(*y).contains("REQUESTS"))
            .expect("requests panel");
        assert!(server_y < 23, "server summary rides in the top metric area");
        assert!(requests_y > server_y, "requests owns the bottom row");
        let requests_x = row(requests_y).find("REQUESTS").expect("requests title");
        assert!(
            requests_x < 40,
            "requests is not squeezed into a narrow column: {:?}",
            row(requests_y)
        );
        // The resources column leads the metric grid: METAL MEMORY sits
        // left of throughput, which keeps its place right of the gauge
        // column — directly under the history chart.
        let grid_line = row(bottom_title.expect("throughput row"));
        let memory_x = grid_line.find("METAL MEMORY").expect("resources column");
        let throughput_x = grid_line.find("THROUGHPUT").expect("throughput");
        assert!(
            memory_x < throughput_x,
            "METAL MEMORY leads the grid, grouping the resource panels"
        );
        assert!(
            throughput_x > 28,
            "throughput stays right of the gauge column, under the chart"
        );
    }

    /// On a wide terminal server joins the top metric row, leaving the
    /// bottom row to cache and a full-width requests column.
    #[test]
    fn test_wide_grid_widens_requests() {
        let doc = StatusDoc::parse(br#"{"server":{"ane_ffn_state":"off"}}"#).unwrap();
        let snap = Snapshot {
            status: Some(doc),
            ..Default::default()
        };
        let data = UiData {
            snap: &snap,
            theme: &THEMES[0],
            picker: None,
            color: false,
            interval: 1.0,
            help: false,
            attempts: &[],
            history: vec![],
            history_tab: 0,
            focus: 0,
            view: ViewState::default(),
        };
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(147, 14)).unwrap();
        term.draw(|frame| render_metrics_grid(frame, &data, frame.area()))
            .unwrap();
        let buffer = term.backend().buffer().clone();
        let row = |y: u16| -> String { (0..147).map(|x| buffer[(x, y)].symbol()).collect() };
        let find_y = |title: &str| (0..14u16).find(|y| row(*y).contains(title));
        let server_y = find_y("SERVER").expect("server panel");
        let throughput_y = find_y("THROUGHPUT").expect("throughput panel");
        let requests_y = find_y("REQUESTS").expect("requests panel");
        assert_eq!(server_y, throughput_y, "server shares the top metric row");
        assert!(requests_y > server_y, "requests owns the bottom row");
        let requests_line = row(requests_y);
        let requests_x = requests_line.find("REQUESTS").expect("requests title");
        assert!(
            requests_x < 40,
            "requests starts past the narrow cache column: {requests_line:?}"
        );
        // The resources column leads the wide grid too.
        let grid_line = row(server_y);
        let memory_x = grid_line.find("METAL MEMORY").expect("resources column");
        let throughput_x = grid_line.find("THROUGHPUT").expect("throughput");
        assert!(
            memory_x < throughput_x,
            "resources lead the wide grid: {grid_line:?}"
        );
    }

    /// The rendered buffer's text, its rows joined with newlines.
    fn buffer_text(buffer: &ratatui::buffer::Buffer, w: u16, h: u16) -> String {
        (0..h)
            .map(|y| (0..w).map(|x| buffer[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Active alerts replace the theme name at the header's right edge,
    /// critical first, and clip with an ellipsis instead of overrunning
    /// the first line; with none active the theme name stays.
    #[test]
    fn test_header_shows_alert_badge() {
        let render = |alerts: Vec<Alert>, width: u16| {
            let snap = Snapshot {
                port: Some(8000),
                alerts,
                ..Default::default()
            };
            let data = no_tab_data(&snap, false, 0);
            let mut term =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 2)).unwrap();
            term.draw(|frame| render_header(frame, &data, frame.area()))
                .unwrap();
            let text = buffer_text(term.backend().buffer(), width, 2);
            text.lines().next().unwrap().to_string()
        };
        let alert = |id, severity, message: &str| Alert {
            id,
            severity,
            message: message.to_string(),
        };

        let none = render(vec![], 110);
        assert!(none.trim_end().ends_with("default"), "{none:?}");

        let two = vec![
            alert("thermal", Severity::Crit, "thermal critical"),
            alert("memory", Severity::Warn, "memory 91.0%"),
        ];
        let line = render(two.clone(), 110);
        assert!(
            line.trim_end()
                .ends_with("▲ thermal critical · memory 91.0%"),
            "{line:?}"
        );
        assert!(!line.contains("default"), "{line:?}");

        // Narrow: the badge clips to the room left of the server cell.
        let mut three = two;
        three.push(alert("queue", Severity::Warn, "oldest wait 45s"));
        let narrow = render(three, 76);
        assert!(narrow.contains('…'), "{narrow:?}");
        assert!(narrow.chars().count() <= 76);
    }

    /// splash 1.8.1's engine state rides the SERVER section while it
    /// differs from the default: the GPU time share below 100 with its
    /// paused time, strict thinking not off with its requests counter.
    #[test]
    fn test_server_panel_shows_engine_state() {
        let doc = StatusDoc::parse(
            br#"{"gpu_share":{"percent":75,"paused_ms":1500.0},
                 "strict_thinking":{"mode":"auto","requests":12}}"#,
        )
        .unwrap();
        let snap = Snapshot {
            status: Some(doc),
            ..Default::default()
        };
        let data = no_tab_data(&snap, false, 0);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 10)).unwrap();
        term.draw(|frame| render_server_extra(frame, &data, frame.area()))
            .unwrap();
        let content = buffer_text(term.backend().buffer(), 120, 10);
        assert!(
            content.contains("gpu share   75% · 1.5 s paused"),
            "the share and its paused time: {content:?}"
        );
        assert!(
            content.contains("strict      auto · 12 req"),
            "the mode and its counter: {content:?}"
        );
    }

    /// The unthrottled default — a 100 share — and the default mode, off,
    /// are not news: neither row appears.
    #[test]
    fn test_server_panel_hides_default_engine_state() {
        let doc = StatusDoc::parse(
            br#"{"gpu_share":{"percent":100,"paused_ms":0.0},
                 "strict_thinking":{"mode":"off","requests":0}}"#,
        )
        .unwrap();
        let snap = Snapshot {
            status: Some(doc),
            ..Default::default()
        };
        let data = no_tab_data(&snap, false, 0);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 10)).unwrap();
        term.draw(|frame| render_server_extra(frame, &data, frame.area()))
            .unwrap();
        let content = buffer_text(term.backend().buffer(), 120, 10);
        assert!(
            !content.contains("gpu share"),
            "the default share is noise: {content:?}"
        );
        assert!(
            !content.contains("strict"),
            "the default mode is noise: {content:?}"
        );
    }

    /// A share below 100 with no paused time shows the bare percent; a
    /// strict mode with no counter shows the mode alone.
    #[test]
    fn test_server_panel_engine_state_minimal() {
        let doc =
            StatusDoc::parse(br#"{"gpu_share":{"percent":50},"strict_thinking":{"mode":"on"}}"#)
                .unwrap();
        let snap = Snapshot {
            status: Some(doc),
            ..Default::default()
        };
        let data = no_tab_data(&snap, false, 0);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 10)).unwrap();
        term.draw(|frame| render_server_extra(frame, &data, frame.area()))
            .unwrap();
        let content = buffer_text(term.backend().buffer(), 120, 10);
        assert!(content.contains("gpu share   50%"));
        assert!(!content.contains("paused"));
        assert!(content.contains("strict      on"));
    }

    /// splash 1.8.2's transport state rides the SERVER panel as its own
    /// engine row: a recovery under way and restarts since the server
    /// started.
    #[test]
    fn test_server_panel_shows_transport_state() {
        let doc = StatusDoc::parse(
            br#"{"transport":{"recovering":true,"status_stale":false,"restarts":3}}"#,
        )
        .unwrap();
        let snap = Snapshot {
            status: Some(doc),
            ..Default::default()
        };
        let data = no_tab_data(&snap, false, 0);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 10)).unwrap();
        term.draw(|frame| render_server_extra(frame, &data, frame.area()))
            .unwrap();
        let content = buffer_text(term.backend().buffer(), 120, 10);
        assert!(
            content.contains("engine      recovering · 3 restarts"),
            "the transport state and its restart count: {content:?}"
        );
        assert!(!content.contains("stopped"), "not stopped: {content:?}");
    }

    /// A stopped engine outranks a recovery flag, stale rides along, and
    /// one restart is singular.
    #[test]
    fn test_server_panel_transport_precedence() {
        let doc = StatusDoc::parse(
            br#"{"transport":{"stopped":true,"recovering":true,
                 "status_stale":true,"restarts":1}}"#,
        )
        .unwrap();
        let snap = Snapshot {
            status: Some(doc),
            ..Default::default()
        };
        let data = no_tab_data(&snap, false, 0);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 10)).unwrap();
        term.draw(|frame| render_server_extra(frame, &data, frame.area()))
            .unwrap();
        let content = buffer_text(term.backend().buffer(), 120, 10);
        assert!(
            content.contains("stopped · stale · 1 restart"),
            "stopped wins, stale appends, one restart is singular: {content:?}"
        );
        assert!(!content.contains("recovering"), "outranked: {content:?}");
    }

    /// A healthy transport — ready, not recovering, not stopped, fresh,
    /// no restarts — is not news: no engine row appears.
    #[test]
    fn test_server_panel_hides_healthy_transport() {
        let doc = StatusDoc::parse(
            br#"{"transport":{"ready":true,"recovering":false,"stopped":false,
                 "status_stale":false,"restarts":0}}"#,
        )
        .unwrap();
        let snap = Snapshot {
            status: Some(doc),
            ..Default::default()
        };
        let data = no_tab_data(&snap, false, 0);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 10)).unwrap();
        term.draw(|frame| render_server_extra(frame, &data, frame.area()))
            .unwrap();
        let content = buffer_text(term.backend().buffer(), 120, 10);
        assert!(!content.contains("engine"), "the default transport is noise: {content:?}");
    }

    /// The narrow dashboard's SERVER summary carries the transport state
    /// ahead of the 1.8.1 engine state.
    #[test]
    fn test_compact_server_carries_transport_state() {
        let doc = StatusDoc::parse(
            br#"{"loop":{"max_tick_ms":1200},
                 "transport":{"recovering":true,"restarts":2}}"#,
        )
        .unwrap();
        let snap = Snapshot {
            status: Some(doc),
            ..Default::default()
        };
        let data = no_tab_data(&snap, false, 0);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 3)).unwrap();
        term.draw(|frame| render_server_compact(frame, &data, frame.area()))
            .unwrap();
        let content = buffer_text(term.backend().buffer(), 60, 3);
        assert!(
            content.contains("engine recovering · 2 restarts"),
            "the transport state leads the summary line: {content:?}"
        );
    }

    /// The narrow dashboard's SERVER summary carries the 1.8.1 engine
    /// state on a third line.
    #[test]
    fn test_compact_server_carries_engine_state() {
        let doc = StatusDoc::parse(
            br#"{"loop":{"max_tick_ms":1200},
                 "gpu_share":{"percent":75,"paused_ms":1500.0},
                 "strict_thinking":{"mode":"auto","requests":12}}"#,
        )
        .unwrap();
        let snap = Snapshot {
            status: Some(doc),
            ..Default::default()
        };
        let data = no_tab_data(&snap, false, 0);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 3)).unwrap();
        term.draw(|frame| render_server_compact(frame, &data, frame.area()))
            .unwrap();
        let content = buffer_text(term.backend().buffer(), 60, 3);
        assert!(content.contains("SERVER"));
        assert!(content.contains("tick 1.2 s"));
        assert!(
            content.contains("gpu 75% · 1.5 s paused · strict auto"),
            "the engine state rides the summary: {content:?}"
        );
    }

    /// Without the 1.8.1 blocks the summary keeps its two-line shape.
    #[test]
    fn test_compact_server_without_engine_state() {
        let doc = StatusDoc::parse(br#"{"loop":{"max_tick_ms":1200}}"#).unwrap();
        let snap = Snapshot {
            status: Some(doc),
            ..Default::default()
        };
        let data = no_tab_data(&snap, false, 0);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 3)).unwrap();
        term.draw(|frame| render_server_compact(frame, &data, frame.area()))
            .unwrap();
        let content = buffer_text(term.backend().buffer(), 60, 3);
        assert!(content.contains("tick 1.2 s"));
        assert!(!content.contains("gpu "));
        assert!(!content.contains("strict"));
    }

    /// On a short terminal the SERVER section keeps its compact summary
    /// with the 1.8.1 engine state present: the section's budget grows
    /// with its rows, and where they no longer fit the summary degrades
    /// rather than vanishing.
    #[test]
    fn test_short_terminal_keeps_engine_state() {
        let doc = StatusDoc::parse(
            br#"{"loop":{"max_tick_ms":1200},
                 "gpu_share":{"percent":75,"paused_ms":1500.0}}"#,
        )
        .unwrap();
        let snap = Snapshot {
            port: Some(8000),
            status: Some(doc),
            ..Default::default()
        };
        let data = no_tab_data(&snap, false, 0);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        term.draw(|frame| render(frame, &data)).unwrap();
        let content = buffer_text(term.backend().buffer(), 80, 24);
        assert!(
            content.contains("SERVER"),
            "the summary survives: {content:?}"
        );
        assert!(content.contains("tick 1.2 s"));
    }

    /// A cramped gauge column degrades visibly: every gauge that still
    /// fits shows its label instead of the stack going blank.
    #[test]
    fn test_live_charts_degrade_to_labels() {
        let series = |label| SeriesView {
            label,
            kind: SeriesKind::Load,
            values: vec![Some(0.5)],
        };
        let data = UiData {
            snap: &Snapshot::default(),
            theme: &THEMES[0],
            picker: None,
            color: false,
            interval: 1.0,
            help: false,
            attempts: &[],
            history: vec![
                series("DECODE"),
                series("PREFILL"),
                series("GPU"),
                series("CPU"),
                series("RAM"),
                series("CACHE"),
            ],
            history_tab: 0,
            focus: 0,
            view: ViewState::default(),
        };
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(28, 5)).unwrap();
        term.draw(|frame| render_live_charts(frame, &data, frame.area()))
            .unwrap();
        let buffer = term.backend().buffer().clone();
        let content: String = buffer.content.iter().map(|c| c.symbol()).collect();
        for label in ["DECODE", "PREFILL", "GPU", "CPU", "RAM"] {
            assert!(content.contains(label), "{label} squeezed out");
        }
    }

    /// The SYSTEM panel is a 2-row × 3-col table of current values.
    #[test]
    fn test_system_table_renders_cells() {
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(90, 2)).unwrap();
        let snap = Snapshot::default();
        let data = UiData {
            snap: &snap,
            theme: &THEMES[0],
            picker: None,
            color: false,
            interval: 1.0,
            help: false,
            attempts: &[],
            history: vec![
                SeriesView {
                    label: "DECODE",
                    kind: SeriesKind::Speed,
                    values: vec![Some(264.0)],
                },
                SeriesView {
                    label: "PREFILL",
                    kind: SeriesKind::Speed,
                    values: vec![Some(1088.0)],
                },
                SeriesView {
                    label: "CPU",
                    kind: SeriesKind::Load,
                    values: vec![Some(0.04)],
                },
                SeriesView {
                    label: "GPU",
                    kind: SeriesKind::Load,
                    values: vec![Some(0.12)],
                },
                SeriesView {
                    label: "RAM",
                    kind: SeriesKind::Load,
                    values: vec![Some(0.89)],
                },
                SeriesView {
                    label: "CACHE",
                    kind: SeriesKind::Hit,
                    values: vec![Some(0.99)],
                },
            ],
            history_tab: 0,
            focus: 0,
            view: ViewState::default(),
        };
        term.draw(|frame| render_system(frame, &data, frame.area()))
            .unwrap();
        let buffer = term.backend().buffer().clone();
        let content: String = buffer.content.iter().map(|c| c.symbol()).collect();
        for label in ["DECODE", "PREFILL", "CPU", "GPU", "RAM", "CACHE"] {
            assert!(content.contains(label), "{label} cell missing: {content:?}");
        }
        assert!(
            content.contains("264/s"),
            "decode value missing: {content:?}"
        );
        assert!(content.contains("99%"), "cache value missing: {content:?}");
        // Columns stack by kind: DECODE over PREFILL, GPU over CPU,
        // RAM over CACHE, each pair starting at the same column.
        let row = |y: u16| -> String { (0..90).map(|x| buffer[(x, y)].symbol()).collect() };
        let (r0, r1) = (row(0), row(1));
        let at = |line: &str, word: &str| {
            line.find(word)
                .unwrap_or_else(|| panic!("{word} missing: {line:?}"))
        };
        assert_eq!(at(&r0, "DECODE"), at(&r1, "PREFILL"));
        assert_eq!(at(&r0, "GPU"), at(&r1, "CPU"));
        assert_eq!(at(&r0, "RAM"), at(&r1, "CACHE"));
        assert!(at(&r0, "DECODE") < at(&r0, "GPU") && at(&r0, "GPU") < at(&r0, "RAM"));
        assert!(at(&r1, "PREFILL") < at(&r1, "CPU") && at(&r1, "CPU") < at(&r1, "CACHE"));
    }

    /// The server's column grid holds even when a throughput value runs
    /// to the column edge: every scheduler label starts at the same
    /// buffer column.
    #[test]
    fn test_server_columns_keep_grid() {
        let doc = StatusDoc::parse(
            br#"{"metrics":{"ttft_ms":{"p50":2.4,"p95":258000.0},"itl_ms":{"p50":7.7,"p95":21.7}},
                 "scheduler":{"queued":0,"prefill":0,"decode":0,"waiting_resources":0},
                 "http":{"requests":{"active":0,"capacity":32},"connections":{"active":1,"capacity":96}}}"#,
        )
        .unwrap();
        let snap = Snapshot {
            status: Some(doc),
            ..Default::default()
        };
        let data = UiData {
            snap: &snap,
            theme: &THEMES[0],
            picker: None,
            color: false,
            interval: 1.0,
            help: false,
            attempts: &[],
            history: vec![],
            history_tab: 0,
            focus: 0,
            view: ViewState::default(),
        };
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 12)).unwrap();
        term.draw(|frame| render_server(frame, &data, frame.area()))
            .unwrap();
        let buffer = term.backend().buffer().clone();
        let row = |y: u16| -> String { (0..120).map(|x| buffer[(x, y)].symbol()).collect() };
        // Byte offsets lie when a row carries a multi-byte glyph (the
        // em-dash of a missing value): compare character columns.
        let start = |word: &str| -> Option<usize> {
            (0..12u16).find_map(|y| {
                let line = row(y);
                line.find(word).map(|b| line[..b].chars().count())
            })
        };
        let queued = start("queued").expect("queued row");
        let waiting = start("waiting").expect("waiting row");
        let http = start("http").expect("http row");
        let conn = start("conn").expect("conn row");
        assert_eq!(
            (waiting, http, conn),
            (queued, queued, queued),
            "scheduler labels share one column start"
        );
    }

    /// The METAL MEMORY charged gauge starts at the pane's left edge and
    /// is as long as the live gauges above it, instead of
    /// hanging under the value column.
    #[test]
    fn test_memory_gauge_is_flush_left() {
        let doc = StatusDoc::parse(
            br#"{"memory_governor":{"charged_bytes":43800000000,"limit_bytes":50800000000}}"#,
        )
        .unwrap();
        let snap = Snapshot {
            status: Some(doc),
            ..Default::default()
        };
        let data = no_tab_data(&snap, false, 0);
        let width = 36u16;
        let mut term =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 4)).unwrap();
        term.draw(|frame| render_memory(frame, &data, frame.area()))
            .unwrap();
        let text = buffer_text(term.backend().buffer(), width, 4);
        let rows: Vec<&str> = text.lines().collect();
        let charged = rows.iter().position(|r| r.contains("charged")).unwrap();
        let bar: Vec<char> = rows[charged + 1].trim_end().chars().collect();
        assert!(bar.iter().all(|c| matches!(c, '█' | '░')), "{bar:?}");
        assert_eq!(
            bar.len(),
            live_gauge_width(width) as usize,
            "gauge is as long as the live gauges"
        );
    }

    /// The server columns never smash: a long throughput row widens the
    /// grid so the next column keeps its two-space gap.
    #[test]
    fn test_server_columns_keep_gap() {
        let doc = StatusDoc::parse(
            br#"{"metrics":{"ttft_ms":{"p50":1000.0,"p95":258000.0},
                 "itl_ms":{"p50":8.9,"p95":25.0}},
                 "memory_governor":{"charged_bytes":30254171136,"limit_bytes":54549532836},
                 "memory_actual":{"allocated_bytes":29240165376},
                 "kv":{"pages_allocated":22},
                 "state":{"entries":58}}"#,
        )
        .unwrap();
        let snap = Snapshot {
            status: Some(doc),
            ..Default::default()
        };
        let data = UiData {
            snap: &snap,
            theme: &THEMES[0],
            picker: None,
            color: false,
            interval: 1.0,
            help: false,
            attempts: &[],
            history: vec![],
            history_tab: 0,
            focus: 0,
            view: ViewState::default(),
        };
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(75, 8)).unwrap();
        term.draw(|frame| render_server(frame, &data, frame.area()))
            .unwrap();
        let buffer = term.backend().buffer().clone();
        let row = |y: u16| -> String { (0..75).map(|x| buffer[(x, y)].symbol()).collect() };
        let col = |line: &str, word: &str| line.find(word).map(|b| line[..b].chars().count());
        // The 75-wide pane holds two columns; the itl row's value is
        // wider than the naive half-width grid, so the memory key on
        // that row must not land flush against it.
        let itl_y = (0..8u16)
            .find(|y| row(*y).contains("itl"))
            .expect("itl row");
        let charged_y = (0..8u16)
            .find(|y| row(*y).contains("charged"))
            .expect("charged row");
        let line = row(itl_y);
        let kv = col(&line, "kv").expect("kv key on the itl row");
        assert_eq!(
            Some(kv),
            col(&row(charged_y), "charged"),
            "memory keys share one column start"
        );
        let gap = kv - line[..kv].trim_end().chars().count();
        assert!(gap >= 2, "the columns need a gap, got {gap}: {line:?}");
    }

    /// The THROUGHPUT panel's trend arrows: a rising TTFT window marks
    /// ↑ (worse), a falling ITL window marks ↓ (better) — and the
    /// arrow never shifts the grid columns. With no history the trend
    /// cannot read and nothing marks.
    #[test]
    fn test_trend_arrows_in_throughput() {
        let doc = StatusDoc::parse(
            br#"{"metrics":{"ttft_ms":{"p50":2.4,"p95":25800.0},"itl_ms":{"p50":7.7,"p95":21.7}},
                 "scheduler":{"queued":0,"prefill":0,"decode":0,"waiting_resources":0},
                 "http":{"requests":{"active":0,"capacity":32},"connections":{"active":1,"capacity":96}}}"#,
        )
        .unwrap();
        let snap = Snapshot {
            status: Some(doc),
            ..Default::default()
        };
        // A rising TTFT window and a falling ITL window: the newest
        // ten samples sit well above the thirty before them — and
        // vice versa.
        let series = |label: &'static str, rise: bool| SeriesView {
            label,
            kind: SeriesKind::Time,
            values: (0..40)
                .map(|i| {
                    let v = if i < 30 { 1.0 } else { 2.0 };
                    Some(if rise { v } else { 3.0 - v })
                })
                .collect(),
        };
        let history = vec![series("TTFT", true), series("ITL", false)];
        let data = UiData {
            snap: &snap,
            theme: &THEMES[0],
            picker: None,
            color: false,
            interval: 1.0,
            help: false,
            attempts: &[],
            history,
            history_tab: 0,
            focus: 0,
            view: ViewState::default(),
        };
        let draw = |data: &UiData| {
            let mut term =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(140, 12)).unwrap();
            term.draw(|frame| render_server(frame, data, frame.area()))
                .unwrap();
            let buffer = term.backend().buffer().clone();
            (0..12u16)
                .map(|y| {
                    (0..140)
                        .map(|x| buffer[(x, y)].symbol())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
        };
        let rows = draw(&data);
        let row_of = |word: &str| {
            rows.iter()
                .find(|r| r.contains(word))
                .unwrap_or_else(|| panic!("{word} row missing"))
                .clone()
        };
        let ttft = row_of("ttft");
        let itl = row_of("itl");
        assert!(ttft.contains('↑'), "the rising TTFT marks up: {ttft:?}");
        assert!(itl.contains('↓'), "the falling ITL marks down: {itl:?}");
        // The arrow never shifts the grid: the scheduler labels keep
        // one column start, exactly as without the arrows.
        let start = |word: &str| -> Option<usize> {
            rows.iter()
                .position(|r| r.contains(word))
                .and_then(|y| rows[y].find(word).map(|b| rows[y][..b].chars().count()))
        };
        let queued = start("queued").expect("queued row");
        let waiting = start("waiting").expect("waiting row");
        let http = start("http").expect("http row");
        let conn = start("conn").expect("conn row");
        assert_eq!(
            (waiting, http, conn),
            (queued, queued, queued),
            "scheduler labels share one column start"
        );
        // Without history the trend cannot read: no arrows anywhere.
        let quiet = UiData {
            history: vec![],
            ..data
        };
        let quiet_rows = draw(&quiet);
        assert!(
            !quiet_rows
                .iter()
                .any(|r| r.contains('↑') || r.contains('↓')),
            "no history, no arrows: {quiet_rows:?}"
        );
    }

    /// The CACHE section is a key/value column like the other panels:
    /// one metric per row, every figure present even in a narrow pane.
    #[test]
    fn test_cache_rows_form_a_kv_column() {
        let doc = StatusDoc::parse(
            br#"{"cache":{"hit_rate":0.977,"token_hit_rate":0.991,
                 "reused_tokens":9000000,"prompt_tokens":9080000},
                 "disk":{"used_bytes":3435973836,"limit_bytes":34359738360,
                 "volume_available_bytes":1052768477000}}"#,
        )
        .unwrap();
        let snap = Snapshot {
            status: Some(doc),
            ..Default::default()
        };
        let data = UiData {
            snap: &snap,
            theme: &THEMES[0],
            picker: None,
            color: false,
            interval: 1.0,
            help: false,
            attempts: &[],
            history: vec![],
            history_tab: 0,
            focus: 0,
            view: ViewState::default(),
        };
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(30, 6)).unwrap();
        term.draw(|frame| render_cache(frame, &data, frame.area()))
            .unwrap();
        let buffer = term.backend().buffer().clone();
        let row = |y: u16| -> String { (0..30).map(|x| buffer[(x, y)].symbol()).collect() };
        assert_eq!(row(0).trim_end(), "CACHE");
        assert!(row(3).contains("9.00M/9.08M"), "reused row: {:?}", row(3));
        assert!(
            row(4).contains("3.2 GiB/32.0 GiB"),
            "disk row clipped: {:?}",
            row(4)
        );
        assert!(
            row(5).contains("980.5 GiB free"),
            "vol row clipped: {:?}",
            row(5)
        );
    }

    /// A backlog adds the waiting and admission rows (10 with the limit).
    /// Over a 9-row column the static limit folds into the conn row
    /// instead of the last row clipping away mid-backlog.
    #[test]
    fn test_scheduler_folds_limit_under_backlog() {
        let doc = StatusDoc::parse(
            br#"{"scheduler":{"queued":1,"prefilling":1,"decoding":2,
                             "waiting_resources":3},
                 "admission":{"waiting":2,"oldest_wait_ms":412},
                 "http":{"requests":{"active":3,"capacity":64},
                         "connections":{"active":4,"capacity":128}},
                 "memory_plan":{"budget":{"concurrent_requests":64}}}"#,
        )
        .unwrap();
        let snap = Snapshot::default();
        let data = UiData {
            snap: &snap,
            theme: &THEMES[0],
            picker: None,
            color: false,
            interval: 1.0,
            help: false,
            attempts: &[],
            history: vec![],
            history_tab: 0,
            focus: 0,
            view: ViewState::default(),
        };
        let rows = scheduler_lines(&data, &doc, 9, 60);
        let lines: Vec<Line> = rows.into_iter().map(Line::from).collect();
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 12)).unwrap();
        term.draw(|frame| frame.render_widget(Paragraph::new(lines), frame.area()))
            .unwrap();
        let buffer = term.backend().buffer().clone();
        let row = |y: u16| -> String { (0..60).map(|x| buffer[(x, y)].symbol()).collect() };
        let used = (0..12u16).filter(|y| !row(*y).trim().is_empty()).count();
        assert!(used <= 9, "the column budget holds: {used} rows used");
        let content: String = (0..12u16).map(row).collect::<Vec<_>>().join("\n");
        assert!(
            content.contains("admission"),
            "the live backlog signal stays: {content:?}"
        );
        assert!(
            content.contains("limit concurrent 64"),
            "the limit survives, folded or not: {content:?}"
        );
    }

    /// splash 1.9.0: the throughput panel's gap row carries the decode-gap
    /// bound where it has room, and stays as it was without one.
    #[test]
    fn test_gap_row_shows_decode_gap_bound() {
        let render = |json: &[u8], room: usize| -> String {
            let doc = StatusDoc::parse(json).unwrap();
            let snap = Snapshot::default();
            let data = no_tab_data(&snap, false, 0);
            let rows = throughput_lines(&data, &doc, room);
            let lines: Vec<Line> = rows.into_iter().map(Line::from).collect();
            let mut term =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 12)).unwrap();
            term.draw(|frame| frame.render_widget(Paragraph::new(lines), frame.area()))
                .unwrap();
            buffer_text(term.backend().buffer(), 80, 12)
        };
        let json = br#"{"metrics":{"decode_gap_ms":{"p50":12,"p95":40}},
                        "scheduler":{"decode_gap_target_ms":500}}"#;
        assert!(render(json, 60).contains("bound 500 ms"));
        assert!(!render(json, 20).contains("bound"));
        let old = br#"{"metrics":{"decode_gap_ms":{"p50":12,"p95":40}}}"#;
        assert!(!render(old, 60).contains("bound"));
    }

    /// splash 1.9.2 dropped the decode batch: the `now` row then reads
    /// the counter-derived rate from the snapshot, and a legacy batch
    /// still wins over it (with its width suffix).
    #[test]
    fn test_throughput_now_row_uses_counter_rate() {
        let render = |json: &[u8], snap: &Snapshot| -> String {
            let doc = StatusDoc::parse(json).unwrap();
            let data = no_tab_data(snap, false, 0);
            let rows = throughput_lines(&data, &doc, 60);
            let lines: Vec<Line> = rows.into_iter().map(Line::from).collect();
            let mut term =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 12)).unwrap();
            term.draw(|frame| frame.render_widget(Paragraph::new(lines), frame.area()))
                .unwrap();
            buffer_text(term.backend().buffer(), 80, 12)
        };
        let rates_snap = Snapshot {
            rates: crate::rates::Rates {
                decode_batch_tps: Some(240.0),
                ..Default::default()
            },
            ..Default::default()
        };
        // No batch (1.9.2): the counter-derived rate, no width suffix.
        let counter = render(
            br#"{"metrics":{"decode_tokens_per_second":295}}"#,
            &rates_snap,
        );
        assert!(counter.contains("now"), "{counter:?}");
        assert!(counter.contains("240 tok/s"), "{counter:?}");
        assert!(!counter.contains("(b"), "{counter:?}");
        // A legacy batch wins over the derived rate and keeps its width.
        let legacy = render(
            br#"{"metrics":{"current_decode_batch":{"width":2,"tokens_per_second":66.4}}}"#,
            &rates_snap,
        );
        assert!(legacy.contains("66 tok/s (b2)"), "{legacy:?}");
        assert!(!legacy.contains("240"), "{legacy:?}");
        // Neither a batch nor a derived rate: no `now` row at all.
        let neither = render(
            br#"{"metrics":{"decode_tokens_per_second":295}}"#,
            &Snapshot::default(),
        );
        assert!(!neither.contains("now "), "{neither:?}");
    }

    /// splash 1.9.2 dropped the prefill batch: a prefilling request's
    /// ETA then divides by the counter-derived rate from the snapshot.
    #[test]
    fn test_request_eta_uses_counter_prefill_rate() {
        let doc = StatusDoc::parse(
            br#"{"metrics":{},
                 "active_requests":[{"id":7,"phase":"prefill","priority":"normal",
                    "prompt_tokens":12000,"prompt_processed":0,"generated_tokens":0,
                    "max_new_tokens":128,"kv_mode":"full","age_ms":100}]}"#,
        )
        .unwrap();
        let snap = Snapshot {
            status: Some(doc),
            rates: crate::rates::Rates {
                prefill_batch_tps: Some(6000.0),
                ..Default::default()
            },
            ..Default::default()
        };
        let data = pane_data(&snap, 2, ViewState::default(), false);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 12)).unwrap();
        term.draw(|frame| render_requests(frame, &data, frame.area()))
            .unwrap();
        let content = buffer_text(term.backend().buffer(), 120, 12);
        // 12,000 remaining prompt tokens at 6,000 tok/s is 2 s.
        assert!(content.contains("#7"), "{content:?}");
        assert!(content.contains("eta 2s"), "{content:?}");
    }

    /// splash 1.9.0: the limit row names the lanes memory runs of the
    /// configured ones, and the fits row lists how many run at typical
    /// contexts — only while memory holds fewer than the lanes.
    #[test]
    fn test_scheduler_shows_lanes_and_fits() {
        let render = |json: &[u8]| -> String {
            let doc = StatusDoc::parse(json).unwrap();
            let snap = Snapshot::default();
            let data = no_tab_data(&snap, false, 0);
            let rows = scheduler_lines(&data, &doc, 12, 60);
            let lines: Vec<Line> = rows.into_iter().map(Line::from).collect();
            let mut term =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 12)).unwrap();
            term.draw(|frame| frame.render_widget(Paragraph::new(lines), frame.area()))
                .unwrap();
            buffer_text(term.backend().buffer(), 60, 12)
        };
        let short = render(
            br#"{"memory_plan":{"budget":{"concurrent_requests":12,"maximum_batch_width":64,
                   "typical_requests":[{"context_tokens":4096,"requests":64},
                                       {"context_tokens":16384,"requests":30},
                                       {"context_tokens":32768,"requests":12}]}}}"#,
        );
        assert!(short.contains("concurrent 12 of 64"), "{short:?}");
        assert!(short.contains("fits"), "{short:?}");
        assert!(short.contains("64×4K 30×16K 12×32K"), "{short:?}");
        // Memory holds every lane at every context: no fits row, and the
        // limit row stays plain.
        let all = render(
            br#"{"memory_plan":{"budget":{"concurrent_requests":8,"maximum_batch_width":8,
                   "typical_requests":[{"context_tokens":4096,"requests":8},
                                       {"context_tokens":16384,"requests":8}]}}}"#,
        );
        assert!(all.contains("concurrent 8"), "{all:?}");
        assert!(!all.contains("of 8"), "{all:?}");
        assert!(!all.contains("fits"), "{all:?}");
        // A pre-1.9.0 server reports neither.
        let old = render(br#"{"memory_plan":{"budget":{"concurrent_requests":4}}}"#);
        assert!(old.contains("concurrent 4"), "{old:?}");
        assert!(!old.contains("fits"), "{old:?}");
    }

    /// At dashboard widths the full tail (ctx, modalities, ready,
    /// thermal, pressure, weights) is longer than the old fixed reserve:
    /// droppable segments yield so pressure — longest exactly when it
    /// matters — never clips off the line.
    #[test]
    fn test_header_keeps_pressure_at_dashboard_width() {
        let doc = StatusDoc::parse(
            br#"{"instance":{"model":"unsloth/Qwen4-35B-A3B-GGUF:UD-Q4_K_M"},
                 "ready":true,
                 "maximum_context_tokens":1048576,
                 "memory_pressure":"critical",
                 "thermal_state":"nominal",
                 "weights":{"released":true},
                 "input_modalities":["text","image","pdf"]}"#,
        )
        .unwrap();
        let snap = Snapshot {
            port: Some(8000),
            status: Some(doc),
            ..Default::default()
        };
        let data = UiData {
            snap: &snap,
            theme: &THEMES[0],
            picker: None,
            color: false,
            interval: 1.0,
            help: false,
            attempts: &[],
            history: vec![],
            history_tab: 0,
            focus: 0,
            view: ViewState::default(),
        };
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(104, 4)).unwrap();
        term.draw(|frame| {
            render_header(
                frame,
                &data,
                Rect {
                    height: 2,
                    ..frame.area()
                },
            )
        })
        .unwrap();
        let buffer = term.backend().buffer().clone();
        let line2: String = (0..104).map(|x| buffer[(x, 1)].symbol()).collect();
        assert!(
            line2.contains("pressure critical"),
            "pressure clips no more: {line2:?}"
        );
        assert!(line2.contains("ready"), "ready stays: {line2:?}");
        // Health leads the line; the model cell trails it.
        let ready_x = line2.find("ready").expect("ready");
        let pressure_x = line2.find("pressure").expect("pressure");
        let model_x = line2.find("unsloth").expect("model cell");
        assert!(
            ready_x < pressure_x && pressure_x < model_x,
            "health leads, model trails: {line2:?}"
        );
    }

    /// The head's stats tail yields to the tab strip at narrow widths:
    /// window, avg and peak drop first, now is the last stat to go, and
    /// the selected tab always stays visible.
    #[test]
    fn test_history_head_stats_yield_to_tabs() {
        let labels = [
            "DECODE", "PREFILL", "GPU", "CPU", "RAM", "CACHE", "TTFT", "ITL", "QUEUE", "MEM",
        ];
        let history: Vec<SeriesView> = labels
            .iter()
            .map(|l| SeriesView {
                label: l,
                kind: SeriesKind::Speed,
                values: vec![Some(100.0), Some(200.0)],
            })
            .collect();
        let snap = Snapshot::default();
        let data = UiData {
            snap: &snap,
            theme: &THEMES[0],
            picker: None,
            color: false,
            interval: 1.0,
            help: false,
            attempts: &[],
            history,
            history_tab: 0,
            focus: 0,
            view: ViewState::default(),
        };
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 6)).unwrap();
        term.draw(|frame| render_history(frame, &data, frame.area()))
            .unwrap();
        let buffer = term.backend().buffer().clone();
        let head: String = (0..80).map(|x| buffer[(x, 0)].symbol()).collect();
        assert!(
            head.contains("[DECODE]"),
            "the selected tab stays: {head:?}"
        );
        assert!(head.contains("MEM"), "the tab strip fits: {head:?}");
        assert!(
            head.contains("now 200"),
            "now is the last stat kept: {head:?}"
        );
        assert!(!head.contains("peak"), "peak yields first: {head:?}");
        assert!(!head.contains("avg"), "avg yields with it: {head:?}");
    }

    /// The head labels the chart's scale: autoscaled series say "auto
    /// lo–hi" with their units, fixed-scale loads name the 0–100%
    /// range instead of leaving the color bands to speak alone.
    #[test]
    fn test_history_head_labels_scale() {
        let labels = [
            "DECODE", "PREFILL", "GPU", "CPU", "RAM", "CACHE", "TTFT", "ITL", "QUEUE", "MEM",
        ];
        let build = |kind, lo, hi| {
            labels
                .iter()
                .map(|l| SeriesView {
                    label: l,
                    kind,
                    values: vec![Some(lo), Some(hi)],
                })
                .collect::<Vec<_>>()
        };
        let snap = Snapshot::default();
        // Speed autoscales to the window: the head carries its range.
        let data = UiData {
            snap: &snap,
            theme: &THEMES[0],
            picker: None,
            color: false,
            interval: 1.0,
            help: false,
            attempts: &[],
            history: build(SeriesKind::Speed, 100.0, 200.0),
            history_tab: 0,
            focus: 0,
            view: ViewState::default(),
        };
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(130, 6)).unwrap();
        term.draw(|frame| render_history(frame, &data, frame.area()))
            .unwrap();
        let buffer = term.backend().buffer().clone();
        let head: String = (0..130).map(|x| buffer[(x, 0)].symbol()).collect();
        assert!(
            head.contains("auto 100–200/s"),
            "the autoscale is labeled: {head:?}"
        );
        assert!(head.contains("2m"), "the window is labeled: {head:?}");
        // Loads are fixed 0...100%: the head names the range.
        let data = UiData {
            snap: &snap,
            theme: &THEMES[0],
            picker: None,
            color: false,
            interval: 1.0,
            help: false,
            attempts: &[],
            history: build(SeriesKind::Load, 0.5, 0.75),
            history_tab: 0,
            focus: 0,
            view: ViewState::default(),
        };
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(130, 6)).unwrap();
        term.draw(|frame| render_history(frame, &data, frame.area()))
            .unwrap();
        let buffer = term.backend().buffer().clone();
        let head: String = (0..130).map(|x| buffer[(x, 0)].symbol()).collect();
        assert!(
            head.contains("0–100%"),
            "the fixed scale is labeled: {head:?}"
        );
    }

    /// The head names the selected zoom window, and its stats describe
    /// the shown window: the chart buckets the window down to its
    /// columns, and a count series keeps per-bucket maxima — so a spike
    /// inside the window stays visible and the scale names it.
    #[test]
    fn test_history_head_labels_window() {
        // 200 samples, 0.5s apart: a 999 spike at index 10, 50s around
        // it, and the last 100 ramp 100..=298 in steps of 2.
        let decode = SeriesView {
            label: "DECODE",
            kind: SeriesKind::Count,
            values: (0..200)
                .map(|i| {
                    if i < 100 {
                        if i == 10 {
                            Some(999.0)
                        } else {
                            Some(50.0)
                        }
                    } else {
                        Some(100.0 + (i - 100) as f64 * 2.0)
                    }
                })
                .collect(),
        };
        let flat = |label: &'static str, kind, v| SeriesView {
            label,
            kind,
            values: vec![Some(v); 200],
        };
        let snap = Snapshot::default();
        let data = UiData {
            snap: &snap,
            theme: &THEMES[0],
            picker: None,
            color: false,
            interval: 0.5,
            help: false,
            attempts: &[],
            history: vec![
                decode,
                flat("GPU", SeriesKind::Load, 0.5),
                flat("QUEUE", SeriesKind::Count, 0.0),
            ],
            history_tab: 0,
            focus: 0,
            view: view_with(false, HistoryWindow::TenMin),
        };
        // 90 chart columns bucket the 200-sample window down to 90.
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(90, 6)).unwrap();
        term.draw(|frame| render_history(frame, &data, frame.area()))
            .unwrap();
        let buffer = term.backend().buffer().clone();
        let head: String = (0..90).map(|x| buffer[(x, 0)].symbol()).collect();
        // The head names the selected window, whatever the buffer holds.
        assert!(head.contains("· 10m"), "the zoom window: {head:?}");
        // The spike sits inside the window: the bucket max keeps it,
        // and the scale names the shown range.
        assert!(head.contains("peak 999"), "the in-window spike: {head:?}");
        assert!(
            head.contains("auto 50–999"),
            "the scale covers the spike: {head:?}"
        );
        // now stays the latest sample.
        assert!(
            head.contains("now 298"),
            "now tracks the latest sample: {head:?}"
        );
    }

    /// A ViewState with the pause flag and zoom window set, the rest at
    /// their defaults.
    fn view_with(paused: bool, window: HistoryWindow) -> ViewState {
        ViewState {
            paused,
            window,
            ..ViewState::default()
        }
    }

    /// Bucket downsampling: Speed/Time/Count keep the bucket max (a
    /// spike survives), Load/Hit the bucket mean, an all-None bucket is
    /// a gap, and fewer samples than columns right-align — newest at
    /// the right edge, which is also what a window longer than the data
    /// shows.
    #[test]
    fn test_downsample_buckets() {
        // Six samples, three columns: buckets of two.
        let speed = vec![Some(1.0), Some(5.0), Some(2.0), None, Some(3.0), Some(4.0)];
        assert_eq!(
            downsample(&speed, 3, SeriesKind::Speed, 6),
            vec![Some(5.0), Some(2.0), Some(4.0)],
            "speed keeps the bucket max"
        );
        let load = vec![Some(1.0), Some(3.0), Some(2.0), None, Some(4.0), Some(6.0)];
        assert_eq!(
            downsample(&load, 3, SeriesKind::Load, 6),
            vec![Some(2.0), Some(2.0), Some(5.0)],
            "load keeps the bucket mean"
        );
        // An all-None bucket is a gap — and a Time bucket still maxes.
        let gappy = vec![None, None, Some(1.0), Some(2.0), None, None];
        assert_eq!(
            downsample(&gappy, 3, SeriesKind::Time, 6),
            vec![None, Some(2.0), None]
        );
        // A window longer than the buffered data: the data sits at the
        // right edge, the unsampled part stays empty.
        assert_eq!(
            downsample(&[Some(7.0), Some(8.0)], 5, SeriesKind::Hit, 5),
            vec![None, None, None, Some(7.0), Some(8.0)]
        );
        // A full window shorter than the chart is stretched to fill it:
        // each sample owns several columns, the chart reaches the left edge.
        assert_eq!(
            downsample(&[Some(1.0), Some(2.0)], 6, SeriesKind::Speed, 2),
            vec![
                Some(1.0),
                Some(1.0),
                Some(1.0),
                Some(2.0),
                Some(2.0),
                Some(2.0)
            ]
        );
        // Empty input: all gap.
        assert_eq!(downsample(&[], 3, SeriesKind::Speed, 3), vec![None; 3]);
    }

    /// The overlay marks the selected series over the bars: one marker
    /// per column at its own normalized height, on the same window and
    /// downsample as the bars — and never on the head line, whose tab
    /// strip keeps its full hit region.
    #[test]
    fn test_overlay_marks_series_columns() {
        let snap = Snapshot::default();
        let bars = SeriesView {
            label: "DECODE",
            kind: SeriesKind::Speed,
            values: (0..26).map(|i| Some(10.0 + i as f64)).collect(),
        };
        let gpu = SeriesView {
            label: "GPU",
            kind: SeriesKind::Load,
            values: (0..26).map(|i| Some(i as f64 / 25.0)).collect(),
        };
        let data = UiData {
            snap: &snap,
            theme: &THEMES[0],
            picker: None,
            color: false,
            // 26 samples span the 2m window at this interval, so the
            // chart maps them one to one onto its 26 columns.
            interval: 4.7,
            help: false,
            attempts: &[],
            history: vec![bars, gpu],
            history_tab: 0,
            focus: 0,
            view: ViewState {
                overlay: Some(1),
                ..ViewState::default()
            },
        };
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(26, 6)).unwrap();
        term.draw(|frame| render_history(frame, &data, frame.area()))
            .unwrap();
        let buffer = term.backend().buffer().clone();
        // One-to-one columns: column i's marker sits h = round(i/25 *
        // 5) rows up from the bottom (bar_h = 5), never on the head.
        let marker_count = |buffer: &ratatui::buffer::Buffer| -> usize {
            (0..6u16)
                .flat_map(|y| (0..26u16).map(move |x| (x, y)))
                .filter(|&(x, y)| buffer[(x, y)].symbol() == "•")
                .count()
        };
        assert_eq!(marker_count(&buffer), 26, "every column marks");
        for i in 0..26usize {
            let h = (((i as f64 / 25.0) * 5.0).round() as usize).clamp(1, 5);
            assert_eq!(
                buffer[(i as u16, 6 - h as u16)].symbol(),
                "•",
                "column {i} marks at height {h}"
            );
        }
        // The head names the overlay, and no marker touches it.
        let head: String = (0..26).map(|x| buffer[(x, 0)].symbol()).collect();
        assert!(
            head.contains("+GPU"),
            "the head names the overlay: {head:?}"
        );
        assert!(
            (0..26u16).all(|x| buffer[(x, 0)].symbol() != "•"),
            "the head row carries no marker"
        );

        // A 40-sample window buckets onto the same 26 columns (Load
        // keeps the mean): the markers follow the very buckets the
        // downsample yields — and an all-gap bucket marks nothing.
        let ov40: Vec<Option<f64>> = (0..40)
            .map(|i| {
                if i < 1 {
                    None // the first bucket samples only this: a gap
                } else {
                    Some((i % 20) as f64 / 19.0)
                }
            })
            .collect();
        let expected = downsample(&ov40, 26, SeriesKind::Load, 40);
        assert!(expected[0].is_none(), "the fixture opens with a gap");
        let lo = expected
            .iter()
            .filter_map(|v| *v)
            .fold(f64::INFINITY, f64::min);
        let hi = expected
            .iter()
            .filter_map(|v| *v)
            .fold(f64::NEG_INFINITY, f64::max);
        assert!(hi > lo, "the fixture spans a range");
        let bars = SeriesView {
            label: "DECODE",
            kind: SeriesKind::Speed,
            values: (0..26).map(|i| Some(10.0 + i as f64)).collect(),
        };
        let gpu = SeriesView {
            label: "GPU",
            kind: SeriesKind::Load,
            values: ov40,
        };
        let data = UiData {
            history: vec![bars, gpu],
            interval: 3.0, // 40 samples span the window
            ..data
        };
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(26, 6)).unwrap();
        term.draw(|frame| render_history(frame, &data, frame.area()))
            .unwrap();
        let buffer = term.backend().buffer().clone();
        for (x, v) in expected.iter().enumerate() {
            let col: String = (1..6u16).map(|y| buffer[(x as u16, y)].symbol()).collect();
            match v {
                Some(v) => {
                    let h = (((v - lo) / (hi - lo) * 5.0).round() as usize).clamp(1, 5);
                    assert_eq!(
                        buffer[(x as u16, 6 - h as u16)].symbol(),
                        "•",
                        "column {x} marks its bucket"
                    );
                }
                None => assert!(!col.contains('•'), "a gap column marks nothing: {col:?}"),
            }
        }
    }

    /// The zoom window steps 2m → 10m → 1h → 6h with matching labels
    /// and second counts, clamped at both ends.
    #[test]
    fn test_history_window_cycling_bounds() {
        assert_eq!(HistoryWindow::default(), HistoryWindow::TwoMin);
        let mut w = HistoryWindow::TwoMin;
        for (label, secs) in [("2m", 120u64), ("10m", 600), ("1h", 3600), ("6h", 21600)] {
            assert_eq!(w.label(), label);
            assert_eq!(w.secs(), secs);
            w = w.zoom_out();
        }
        // Clamped at the widest window.
        assert_eq!(w, HistoryWindow::SixHour);
        assert_eq!(w.zoom_out(), HistoryWindow::SixHour);
        // And back down, clamped at the narrowest.
        while w != HistoryWindow::TwoMin {
            w = w.zoom_in();
        }
        assert_eq!(w.zoom_in(), HistoryWindow::TwoMin);
    }

    /// The dashboard renders the selected zoom window's label in the
    /// chart head, still draws bars for it, and the footer marks the
    /// pause.
    #[test]
    fn test_head_shows_window_and_footer_shows_paused() {
        let series = SeriesView {
            label: "DECODE",
            kind: SeriesKind::Speed,
            values: vec![Some(50.0); 100],
        };
        let snap = Snapshot {
            port: Some(8000),
            ..Default::default()
        };
        let data = UiData {
            snap: &snap,
            theme: &THEMES[0],
            picker: None,
            color: false,
            interval: 1.0,
            help: false,
            attempts: &[],
            history: vec![series],
            history_tab: 0,
            focus: 0,
            view: view_with(true, HistoryWindow::TenMin),
        };
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(160, 48)).unwrap();
        term.draw(|frame| render(frame, &data)).unwrap();
        let buffer = term.backend().buffer().clone();
        let row = |y: u16| -> String { (0..160).map(|x| buffer[(x, y)].symbol()).collect() };
        // The chart head names the selected window.
        let head_y = (0..48u16)
            .find(|y| row(*y).contains("HISTORY"))
            .expect("head line");
        let head = row(head_y);
        assert!(head.contains("10m"), "the window label: {head}");
        // The chart still draws: bars sit under the head, right of the
        // gauge column (100 right-aligned samples in the 126-wide
        // chart column at x = 34).
        let has_bar = (head_y + 1..head_y + 18).any(|y| row(y).chars().skip(34).any(|c| c == '█'));
        assert!(has_bar, "the chart draws bars under the head");
        // The footer marks the pause.
        assert!(
            (0..48u16).any(|y| row(y).contains("PAUSED")),
            "the footer marks the pause"
        );
    }

    /// The layout degrades without panicking at every size the
    /// dashboard targets — the 160x48 and 120x30 dashboards, the
    /// 100x24 and 80x24 fallbacks, a 20x5 sliver — with a populated,
    /// paused history and a zoomed window behind them.
    #[test]
    fn test_renders_at_every_target_size() {
        let labels = [
            "DECODE", "PREFILL", "GPU", "CPU", "RAM", "CACHE", "TTFT", "ITL", "QUEUE", "MEM",
            "REQ/s", "SSD W", "KV",
        ];
        let kinds = [
            SeriesKind::Speed,
            SeriesKind::Speed,
            SeriesKind::Load,
            SeriesKind::Load,
            SeriesKind::Load,
            SeriesKind::Hit,
            SeriesKind::Time,
            SeriesKind::Time,
            SeriesKind::Count,
            SeriesKind::Load,
            SeriesKind::Count,
            SeriesKind::Count,
            SeriesKind::Load,
        ];
        // A ten-minute window at 1 s: 600 samples downsample onto
        // whatever column count each size's chart gets.
        let history: Vec<SeriesView> = labels
            .iter()
            .zip(kinds)
            .map(|(label, kind)| SeriesView {
                label,
                kind,
                values: (0..600).map(|t| Some((t % 100) as f64)).collect(),
            })
            .collect();
        let snap = Snapshot {
            port: Some(8000),
            ..Default::default()
        };
        let data = UiData {
            snap: &snap,
            theme: &THEMES[0],
            picker: None,
            color: false,
            interval: 1.0,
            help: false,
            attempts: &[],
            history,
            history_tab: 0,
            focus: 0,
            view: view_with(true, HistoryWindow::TenMin),
        };
        for (w, h) in [(160u16, 48u16), (120, 30), (100, 24), (80, 24), (20, 5)] {
            let mut term =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
            term.draw(|frame| render(frame, &data)).unwrap();
        }
    }

    /// Mouse clicks select exactly the drawn tabs: each tab's x-range —
    /// derived from the same history_head_texts the renderer lays out —
    /// maps to its series, and everything else (the HISTORY word, the
    /// stats tail, the chart body, cells off the head) misses.
    #[test]
    fn test_history_tab_hit_selects_drawn_tabs() {
        let labels = ["DECODE", "PREFILL", "GPU"];
        // Head at the origin. With DECODE selected the pieces are
        // "HISTORY"(0-6), " [DECODE]"(7-15), " PREFILL"(16-23),
        // " GPU"(24-27).
        let head = Rect {
            x: 0,
            y: 0,
            width: 40,
            height: 1,
        };
        // The HISTORY word never selects a tab.
        assert_eq!(history_tab_hit(head, 0, 0, &labels, 0), None);
        assert_eq!(history_tab_hit(head, 6, 0, &labels, 0), None);
        // Each tab's first and last cell select it.
        assert_eq!(history_tab_hit(head, 7, 0, &labels, 0), Some(0));
        assert_eq!(history_tab_hit(head, 15, 0, &labels, 0), Some(0));
        assert_eq!(history_tab_hit(head, 16, 0, &labels, 0), Some(1));
        assert_eq!(history_tab_hit(head, 23, 0, &labels, 0), Some(1));
        assert_eq!(history_tab_hit(head, 24, 0, &labels, 0), Some(2));
        assert_eq!(history_tab_hit(head, 27, 0, &labels, 0), Some(2));
        // Past the last tab (the stats tail) and off the head: no tab.
        assert_eq!(history_tab_hit(head, 28, 0, &labels, 0), None);
        assert_eq!(history_tab_hit(head, 40, 0, &labels, 0), None);
        assert_eq!(history_tab_hit(head, 5, 1, &labels, 0), None); // chart body row
                                                                   // A different selection widens the bracketed tab and shifts the
                                                                   // offsets that follow.
        assert_eq!(history_tab_hit(head, 7, 0, &labels, 1), Some(0));
        assert_eq!(history_tab_hit(head, 14, 0, &labels, 1), Some(1));
        // The real label set: the first tab starts right after HISTORY.
        assert_eq!(history_tab_hit(head, 8, 0, &HISTORY_LABELS, 0), Some(0));
    }

    /// The hit-test agrees with the actual rendered geometry: clicking
    /// where the buffer shows each tab label selects that series, so the
    /// coordinates can never drift between draw and click.
    #[test]
    fn test_history_tab_hit_matches_rendered_tabs() {
        let labels: [&str; 3] = ["DECODE", "PREFILL", "GPU"];
        let history = labels
            .iter()
            .map(|&l| SeriesView {
                label: l,
                kind: SeriesKind::Count,
                values: vec![Some(1.0), Some(2.0)],
            })
            .collect::<Vec<_>>();
        let snap = Snapshot::default();
        let data = UiData {
            snap: &snap,
            theme: &THEMES[0],
            picker: None,
            color: false,
            interval: 1.0,
            help: false,
            attempts: &[],
            history,
            history_tab: 0,
            focus: 0,
            view: ViewState::default(),
        };
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 6)).unwrap();
        term.draw(|frame| render_history(frame, &data, frame.area()))
            .unwrap();
        let buffer = term.backend().buffer().clone();
        let head: String = (0..60).map(|x| buffer[(x, 0)].symbol()).collect();
        let head_rect = Rect {
            x: 0,
            y: 0,
            width: 60,
            height: 1,
        };
        for (i, &label) in labels.iter().enumerate() {
            let pos = head
                .find(label)
                .unwrap_or_else(|| panic!("{label} missing from head: {head:?}"));
            assert_eq!(
                history_tab_hit(head_rect, pos as u16, 0, &labels, 0),
                Some(i),
                "clicking the drawn {label} (col {pos}) must select tab {i}"
            );
        }
    }

    /// Renders `data` into a `width`x`height` TestBackend and returns
    /// render_capture's hit rect alongside the resulting buffer, so a
    /// test can derive click coordinates from what was actually drawn.
    fn capture_at(
        width: u16,
        height: u16,
        data: &UiData<'_>,
    ) -> (Option<Rect>, ratatui::buffer::Buffer) {
        let mut term =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        let mut rect = None;
        term.draw(|frame| {
            rect = render_capture(frame, data);
        })
        .unwrap();
        (rect, term.backend().buffer().clone())
    }

    /// A UiData with an empty history, for the no-tab-strip cases.
    fn no_tab_data<'a>(snap: &'a Snapshot, help: bool, focus: u8) -> UiData<'a> {
        UiData {
            snap,
            theme: &THEMES[0],
            picker: None,
            color: false,
            interval: 1.0,
            help,
            attempts: &[],
            history: vec![],
            history_tab: 0,
            focus,
            view: ViewState::default(),
        }
    }

    /// render_capture's hit rect lines up with the drawn tabs at both a
    /// dashboard and a fallback size: the first and last cell of every
    /// label select its series, while the HISTORY word, a stats-tail
    /// cell, and the row below the head select nothing. Click coordinates
    /// come from the rendered buffer and the returned rect — never
    /// hardcoded positions.
    #[test]
    fn test_render_capture_hit_dashboard_and_fallback() {
        let doc = StatusDoc::parse(br#"{"ready":true,"instance":{"model":"m"}}"#).unwrap();
        let snap = Snapshot {
            status: Some(doc),
            port: Some(8000),
            ..Default::default()
        };
        let sel = 2; // GPU selected: exercises the bracketed tab.
        let history = HISTORY_LABELS
            .iter()
            .map(|&l| SeriesView {
                label: l,
                kind: SeriesKind::Count,
                values: vec![Some(1.0), Some(2.0)],
            })
            .collect::<Vec<_>>();
        let data = UiData {
            snap: &snap,
            theme: &THEMES[0],
            picker: None,
            color: false,
            interval: 1.0,
            help: false,
            attempts: &[],
            history,
            history_tab: sel,
            focus: 0,
            view: ViewState::default(),
        };
        for (w, h) in [(130u16, 40u16), (80, 24)] {
            let (rect, buffer) = capture_at(w, h, &data);
            let rect = rect.unwrap_or_else(|| panic!("no hit rect at {w}x{h}"));
            let line: String = (rect.x..rect.x + rect.width)
                .map(|x| buffer[(x, rect.y)].symbol())
                .collect();
            for (i, &label) in HISTORY_LABELS.iter().enumerate() {
                let start = line
                    .find(label)
                    .unwrap_or_else(|| panic!("{label} missing at {w}x{h}: {line:?}"));
                let end = start + label.chars().count() - 1;
                for col in [start, end] {
                    assert_eq!(
                        history_tab_hit(rect, rect.x + col as u16, rect.y, &HISTORY_LABELS, sel),
                        Some(i),
                        "click on {label} (col {col}) at {w}x{h} should select tab {i}"
                    );
                }
            }
            // The HISTORY word, a cell past the last tab (the stats
            // tail), and the row below the head never select a tab.
            assert_eq!(
                history_tab_hit(rect, rect.x + 3, rect.y, &HISTORY_LABELS, sel),
                None,
                "HISTORY word at {w}x{h}"
            );
            let tail_col = line.find("KV").expect("KV tab") + "KV".len();
            assert_eq!(
                history_tab_hit(rect, rect.x + tail_col as u16, rect.y, &HISTORY_LABELS, sel),
                None,
                "stats-tail cell at {w}x{h}"
            );
            assert_eq!(
                history_tab_hit(rect, rect.x + 10, rect.y + 1, &HISTORY_LABELS, sel),
                None,
                "row below the head at {w}x{h}"
            );
        }
    }

    /// render_capture returns no hit rect whenever the tab strip is not
    /// drawn: help, a focus pane, not-found, a too-small terminal, or an
    /// empty history (render_history then draws nothing).
    #[test]
    fn test_render_capture_no_rect_without_tabs() {
        let doc = StatusDoc::parse(br#"{"ready":true}"#).unwrap();
        let snap = Snapshot {
            status: Some(doc),
            port: Some(8000),
            ..Default::default()
        };
        let no_port = Snapshot {
            port: None,
            ..Default::default()
        };
        assert!(
            capture_at(130, 40, &no_tab_data(&snap, true, 0))
                .0
                .is_none(),
            "help mode"
        );
        assert!(
            capture_at(130, 40, &no_tab_data(&snap, false, 1))
                .0
                .is_none(),
            "focus pane"
        );
        assert!(
            capture_at(130, 40, &no_tab_data(&no_port, false, 0))
                .0
                .is_none(),
            "not-found"
        );
        assert!(
            capture_at(10, 3, &no_tab_data(&snap, false, 0)).0.is_none(),
            "tiny terminal"
        );
        assert!(
            capture_at(130, 40, &no_tab_data(&snap, false, 0))
                .0
                .is_none(),
            "empty history has no phantom hit rect"
        );
    }

    /// splash-btop and the ready/status line start at the same left
    /// column — the flush-left column the dashboard uses — in both the
    /// ready and the status-unavailable states.
    #[test]
    fn test_header_lines_share_left_column() {
        let column_of = |buf: &ratatui::buffer::Buffer, y: u16| -> usize {
            let line: String = (0..120).map(|x| buf[(x, y)].symbol()).collect();
            line.find(|c: char| !c.is_whitespace()).unwrap_or(120)
        };
        let render_cols = |snap: Snapshot| {
            let data = UiData {
                snap: &snap,
                theme: &THEMES[0],
                picker: None,
                color: false,
                interval: 1.0,
                help: false,
                attempts: &[],
                history: vec![],
                history_tab: 0,
                focus: 0,
                view: ViewState::default(),
            };
            let mut term =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 2)).unwrap();
            term.draw(|f| render_header(f, &data, f.area())).unwrap();
            let buf = term.backend().buffer().clone();
            (column_of(&buf, 0), column_of(&buf, 1))
        };
        // Ready state: line 1 "splash-btop …", line 2 "ready …".
        let doc = StatusDoc::parse(br#"{"ready":true,"instance":{"model":"m"}}"#).unwrap();
        let snap = Snapshot {
            status: Some(doc),
            port: Some(8000),
            ..Default::default()
        };
        let (l1, l2) = render_cols(snap);
        assert_eq!(
            l1, l2,
            "ready-state header lines start at different columns"
        );
        assert_eq!(l1, 0, "the header is flush-left");
        // Status-unavailable state: line 2 "status unavailable: …".
        let snap = Snapshot {
            port: Some(8000),
            fetch_error: Some("conn refused".to_string()),
            ..Default::default()
        };
        let (l1, l2) = render_cols(snap);
        assert_eq!(
            l1, l2,
            "error-state header lines start at different columns"
        );
        assert_eq!(l1, 0);
    }

    /// A short terminal degrades the SERVER section to its two-line
    /// summary instead of dropping it: the loop's tick and today's
    /// counts — the server's vital signs — survive.
    #[test]
    fn test_short_terminal_keeps_server_summary() {
        let doc = StatusDoc::parse(br#"{"loop":{"max_tick_ms":1200},"requests":{"submitted":3}}"#)
            .unwrap();
        let snap = Snapshot {
            port: Some(8000),
            status: Some(doc),
            ..Default::default()
        };
        let data = UiData {
            snap: &snap,
            theme: &THEMES[0],
            picker: None,
            color: false,
            interval: 1.0,
            help: false,
            attempts: &[],
            history: vec![],
            history_tab: 0,
            focus: 0,
            view: ViewState::default(),
        };
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        term.draw(|frame| render(frame, &data)).unwrap();
        let buffer = term.backend().buffer().clone();
        let content: String = (0..24u16)
            .map(|y| (0..80).map(|x| buffer[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            content.contains("SERVER"),
            "the summary survives: {content:?}"
        );
        assert!(
            content.contains("tick 1.2 s"),
            "the loop health survives: {content:?}"
        );
    }

    /// order (title > active > counters > finished) and shows what it
    /// dropped instead of silently clipping the ledger away.
    #[test]
    fn test_requests_budget_shows_dropped_count() {
        let doc = StatusDoc::parse(
            br#"{"requests":{"submitted":2854,"completed":2819,"cancelled":35,
                 "timed_out":7,"failed":0}}"#,
        )
        .unwrap();
        let snap = Snapshot {
            status: Some(doc),
            ..Default::default()
        };
        let data = UiData {
            snap: &snap,
            theme: &THEMES[0],
            picker: None,
            color: false,
            interval: 1.0,
            help: false,
            attempts: &[],
            history: vec![],
            history_tab: 0,
            focus: 0,
            view: ViewState::default(),
        };
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(30, 6)).unwrap();
        term.draw(|frame| render_requests(frame, &data, frame.area()))
            .unwrap();
        let buffer = term.backend().buffer().clone();
        let content: String = (0..6u16)
            .map(|y| (0..30).map(|x| buffer[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            content.contains("counters"),
            "the ledger survives: {content:?}"
        );
        assert!(
            content.contains("… 1 more"),
            "the drop is visible, not silent: {content:?}"
        );
        assert!(
            !content.contains("no server log"),
            "the finished note yielded to the ledger: {content:?}"
        );
    }

    /// A UiData for the pane tests: the caller picks focus, view state
    /// and whether colors matter to what it checks.
    fn pane_data<'a>(snap: &'a Snapshot, focus: u8, view: ViewState, color: bool) -> UiData<'a> {
        UiData {
            snap,
            theme: &THEMES[0],
            picker: None,
            color,
            interval: 1.0,
            help: false,
            attempts: &[],
            history: vec![],
            history_tab: 0,
            focus,
            view,
        }
    }

    /// The Host pane (focus 5): per-core CPU bars with the load average,
    /// RAM and swap gauges, the GPU, and the server's process tree with
    /// its total — at a roomy size and at a narrow one.
    #[test]
    fn test_host_pane_renders() {
        let snap = Snapshot {
            port: Some(8000),
            usage: Usage {
                gpu: Some(0.3),
                memory_used: Some(16 * 1024 * 1024 * 1024),
                memory_total: Some(48 * 1024 * 1024 * 1024),
                swap_used: Some(512 * 1024 * 1024),
                swap_total: Some(8 * 1024 * 1024 * 1024),
                load_avg: Some((1.5, 1.2, 1.0)),
                per_core_cpu: vec![0.1, 0.9, 0.5, 0.2, 0.7, 0.3, 0.4, 0.6],
                ..Default::default()
            },
            process: Some(ProcStats {
                pid: 93793,
                rss_bytes: 50 * 1024 * 1024 * 1024,
                cpu: 2.5,
                processes: vec![
                    ProcEntry {
                        pid: 93801,
                        name: "serve-native".into(),
                        rss_bytes: 48 * 1024 * 1024 * 1024,
                        cpu: 2.0,
                    },
                    ProcEntry {
                        pid: 93793,
                        name: "python3.14".into(),
                        rss_bytes: 2 * 1024 * 1024 * 1024,
                        cpu: 0.5,
                    },
                ],
                threads: None,
            }),
            ..Default::default()
        };
        let data = pane_data(&snap, 5, ViewState::default(), true);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
        term.draw(|frame| render(frame, &data)).unwrap();
        let text = buffer_text(term.backend().buffer(), 120, 30);
        assert!(text.contains("CPU"));
        assert!(text.contains("MEMORY"));
        assert!(text.contains("1.50"), "load average missing: {text}");
        assert!(text.contains("SPLASH PROCESSES"));
        assert!(text.contains("serve-native"));
        assert!(text.contains("total"));
        // The gauges carry their value and percent — never a debug-
        // formatted string with quotes around it.
        let ram_line = text.lines().find(|l| l.starts_with("ram")).unwrap();
        assert!(ram_line.contains("33%"), "ram gauge: {ram_line}");
        let gpu_line = text.lines().find(|l| l.starts_with("gpu")).unwrap();
        assert!(gpu_line.contains("30%"), "gpu gauge: {gpu_line}");
        assert!(!text.contains('"'), "quoted value in pane: {text}");
        // The narrow size keeps every block, clipped rather than panicked.
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 12)).unwrap();
        term.draw(|frame| render(frame, &data)).unwrap();
    }

    /// The Host pane degrades without panicking across sizes — including
    /// the 20x5 floor — with and without a server process.
    #[test]
    fn test_host_pane_no_panic_across_sizes() {
        for (w, h) in [(20, 5), (40, 12), (80, 24), (100, 24), (120, 30), (160, 48)] {
            let snap = Snapshot {
                port: Some(8000),
                ..Default::default()
            };
            let data = pane_data(&snap, 5, ViewState::default(), false);
            let mut term =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
            term.draw(|frame| render(frame, &data)).unwrap();
        }
    }

    /// The events pane (focus 3): the timeline newest-first with the kind
    /// colors — a worsened thermal reads warn, a serious one crit, Ready
    /// ok — the AGENTS block under it, and j/k scrolling past the newest.
    #[test]
    fn test_events_pane_timeline_and_agents() {
        let snap = Snapshot {
            port: Some(8000),
            log_path: Some(std::path::PathBuf::from("/tmp/server.log")),
            log_events: vec![
                LogEvent {
                    kind: "thermal".into(),
                    text: "thermal nominal → fair".into(),
                    clock: Some("13:59:21".into()),
                },
                LogEvent {
                    kind: "thermal".into(),
                    text: "thermal fair → serious".into(),
                    clock: Some("13:58:00".into()),
                },
                LogEvent {
                    kind: "ready".into(),
                    text: "Ready · model · context 1024K".into(),
                    clock: Some("13:57:32".into()),
                },
            ],
            harness_states: vec![
                ("omp".into(), "omp".into(), HarnessConfigState::Connected),
                (
                    "pi".into(),
                    "pi".into(),
                    HarnessConfigState::Elsewhere("http://127.0.0.1:8081/v1".into()),
                ),
                (
                    "claude".into(),
                    "Claude Code".into(),
                    HarnessConfigState::NotConfigured,
                ),
            ],
            ..Default::default()
        };
        let data = pane_data(&snap, 3, ViewState::default(), true);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 20)).unwrap();
        term.draw(|frame| render_events(frame, &data, frame.area()))
            .unwrap();
        let buffer = term.backend().buffer().clone();
        let row = |y: u16| -> String { (0..100).map(|x| buffer[(x, y)].symbol()).collect() };
        let content = (0..20u16).map(row).collect::<Vec<_>>().join("\n");
        assert!(content.contains("EVENTS"), "{content:?}");
        assert!(content.contains("thermal nominal → fair"), "{content:?}");
        assert!(content.contains("13:59:21"), "{content:?}");
        assert!(content.contains("AGENTS"), "{content:?}");
        assert!(content.contains("Claude Code"), "{content:?}");
        assert!(content.contains("http://127.0.0.1:8081/v1"), "{content:?}");
        // The kind colors: the text starts two columns past the clock
        // (column 10). The worsened thermal is warn, the serious one
        // crit, Ready ok.
        let row_of = |needle: &str| {
            (0..20u16)
                .find(|y| row(*y).contains(needle))
                .unwrap_or_else(|| panic!("{needle} missing"))
        };
        assert_eq!(
            buffer[(10, row_of("thermal nominal → fair"))].fg,
            THEMES[0].warn
        );
        assert_eq!(
            buffer[(10, row_of("thermal fair → serious"))].fg,
            THEMES[0].crit
        );
        assert_eq!(buffer[(10, row_of("Ready · model"))].fg, THEMES[0].ok);
        // Scrolled: the newest event steps aside and the title says how
        // many sit above the fold.
        let data = pane_data(
            &snap,
            3,
            ViewState {
                events_scroll: 1,
                ..Default::default()
            },
            true,
        );
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 20)).unwrap();
        term.draw(|frame| render_events(frame, &data, frame.area()))
            .unwrap();
        let buffer = term.backend().buffer().clone();
        let content = (0..20u16)
            .map(|y| {
                (0..100)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!content.contains("13:59:21"), "the newest scrolled away");
        assert!(content.contains("13:58:00"), "{content:?}");
        assert!(content.contains("↑ 1 newer"), "{content:?}");
    }

    /// Finished rows are fixed-width cells: a request the log reports
    /// without input or output tokens never shifts the cells behind it,
    /// and the cache reuse reads as a percent of the input.
    #[test]
    fn test_finished_rows_stay_aligned_with_missing_fields() {
        let finished = vec![
            LogRequest {
                request_id: Some(4),
                is_started: false,
                clock: Some("14:01:29".into()),
                input: Some(93_200),
                cached: Some(56_852),
                deduplicated: Some(384),
                output: Some(381),
                ttft_seconds: Some(2.7),
                tokens_per_second: Some(90.7),
                tokens_per_cycle: Some(3.1),
                retried: false,
            },
            LogRequest {
                request_id: Some(3),
                is_started: false,
                clock: Some("14:01:22".into()),
                input: None,
                cached: None,
                deduplicated: Some(512),
                output: None,
                ttft_seconds: Some(1.2),
                tokens_per_second: Some(70.0),
                tokens_per_cycle: Some(2.6),
                retried: false,
            },
        ];
        let snap = Snapshot {
            port: Some(8000),
            log_path: Some(std::path::PathBuf::from("/tmp/server.log")),
            log_finished: finished,
            ..Default::default()
        };
        let data = pane_data(&snap, 2, ViewState::default(), false);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 12)).unwrap();
        term.draw(|frame| render_requests(frame, &data, frame.area()))
            .unwrap();
        let buffer = term.backend().buffer().clone();
        let row = |y: u16| -> String { (0..120).map(|x| buffer[(x, y)].symbol()).collect() };
        let find = |needle: &str| {
            (0..12u16)
                .find(|y| row(*y).contains(needle))
                .unwrap_or_else(|| panic!("{needle} missing"))
        };
        let row4 = row(find("#4"));
        let row3 = row(find("#3"));
        // The cache reuse: 56,852 of 93,200 reads 61%.
        assert!(row4.contains("in 93.2K"), "{row4:?}");
        assert!(row4.contains("cached 61%"), "{row4:?}");
        // #3 lacks in/out: the cells behind them hold their columns.
        for col in ["dedup", "TTFT", "tok/s", "cyc", "took"] {
            let c4 = row4
                .find(col)
                .unwrap_or_else(|| panic!("{col} on #4: {row4:?}"));
            let c3 = row3
                .find(col)
                .unwrap_or_else(|| panic!("{col} on #3: {row3:?}"));
            assert_eq!(c4, c3, "{col} column shifts between rows");
        }
    }

    /// A pane whose log carries no input tokens — the shape this
    /// server's log has: the in/cached columns are not drawn at all,
    /// so no blank gap opens after the state column, and the trailing
    /// cells stay visible down to an 80-column pane.
    #[test]
    fn test_no_input_rows_drop_in_and_cached_columns() {
        let row = |id: i64, ttft: f64| LogRequest {
            request_id: Some(id),
            is_started: false,
            clock: None,
            deduplicated: Some(512),
            output: Some(489),
            ttft_seconds: Some(ttft),
            tokens_per_second: Some(85.5),
            tokens_per_cycle: Some(3.2),
            ..Default::default()
        };
        let snap = Snapshot {
            port: Some(8000),
            log_path: Some(std::path::PathBuf::from("/tmp/server.log")),
            log_finished: vec![row(2, 158.6), row(4, 2.7)],
            ..Default::default()
        };
        for (width, height) in [(120, 30), (100, 24), (80, 24)] {
            let data = pane_data(&snap, 2, ViewState::default(), false);
            let mut term =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
            term.draw(|frame| render_requests(frame, &data, frame.area()))
                .unwrap();
            let buffer = term.backend().buffer().clone();
            let content = (0..height)
                .map(|y| {
                    (0..width)
                        .map(|x| buffer[(x, y)].symbol())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                !content.contains("cached"),
                "{width}: the cached column must not be drawn: {content:?}"
            );
            let row_line = content.lines().find(|l| l.contains("#2")).expect("#2");
            // No blank gap: the first data column follows the state
            // column within a few spaces — the blank in/cached columns
            // used to cost 21.
            let state_end = row_line.find("done").expect("state") + "done".len();
            let first_col = ["dedup", "out", "TTFT"]
                .iter()
                .filter_map(|needle| row_line.find(needle))
                .min()
                .expect("a data column");
            assert!(
                first_col <= state_end + 6,
                "{width}: the row opens with a blank gap: {row_line:?}"
            );
            // The trailing cells survive to the narrowest pane.
            assert!(
                content.contains("took"),
                "{width}: took is clipped: {content:?}"
            );
            assert!(content.contains("cyc"), "{width}: cyc is clipped");
        }
    }

    /// Every field present at 160 columns: all eight optional columns
    /// draw, at their own widths, nothing clipped.
    #[test]
    fn test_all_fields_present_at_wide_width() {
        let snap = Snapshot {
            port: Some(8000),
            log_path: Some(std::path::PathBuf::from("/tmp/server.log")),
            log_finished: vec![LogRequest {
                request_id: Some(31),
                is_started: false,
                clock: Some("13:56:28".into()),
                input: Some(93_200),
                cached: Some(56_852),
                deduplicated: Some(384),
                output: Some(1234),
                ttft_seconds: Some(2.7),
                tokens_per_second: Some(90.7),
                tokens_per_cycle: Some(3.1),
                retried: false,
            }],
            ..Default::default()
        };
        let data = pane_data(&snap, 2, ViewState::default(), false);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(160, 12)).unwrap();
        term.draw(|frame| render_requests(frame, &data, frame.area()))
            .unwrap();
        let buffer = term.backend().buffer().clone();
        let content = (0..12u16)
            .map(|y| {
                (0..160u16)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        let row_line = content.lines().find(|l| l.contains("#31")).expect("#31");
        for needle in [
            "in 93.2K",
            "cached 61%",
            "dedup 384",
            "out 1.2K",
            "TTFT 2.7s",
            "91 tok/s",
            "3.1 cyc",
            "took 16s",
        ] {
            assert!(row_line.contains(needle), "{needle} missing: {row_line:?}");
        }
        assert!(!content.contains('…'), "nothing is clipped: {content:?}");
    }

    /// A pane too narrow for every column: they drop from the least
    /// important end — cyc, then dedup, then cached%, then in — and the
    /// essentials (out, TTFT, tok/s, took) survive whole, unclipped.
    #[test]
    fn test_narrow_pane_drops_least_important_columns() {
        let snap = Snapshot {
            port: Some(8000),
            log_path: Some(std::path::PathBuf::from("/tmp/server.log")),
            log_finished: vec![LogRequest {
                request_id: Some(31),
                is_started: false,
                clock: Some("13:56:28".into()),
                input: Some(93_200),
                cached: Some(56_852),
                deduplicated: Some(384),
                output: Some(1234),
                ttft_seconds: Some(2.7),
                tokens_per_second: Some(90.7),
                tokens_per_cycle: Some(3.1),
                retried: false,
            }],
            ..Default::default()
        };
        let data = pane_data(&snap, 2, ViewState::default(), false);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(55, 10)).unwrap();
        term.draw(|frame| render_requests(frame, &data, frame.area()))
            .unwrap();
        let buffer = term.backend().buffer().clone();
        let content = (0..10u16)
            .map(|y| {
                (0..55u16)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        let row_line = content.lines().find(|l| l.contains("#31")).expect("#31");
        for gone in ["in 93.2K", "cached", "dedup", "cyc"] {
            assert!(
                !row_line.contains(gone),
                "{gone} should have dropped: {row_line:?}"
            );
        }
        for kept in ["out 1.2K", "TTFT 2.7s", "tok/s", "took 16s"] {
            assert!(row_line.contains(kept), "{kept} must survive: {row_line:?}");
        }
        assert!(
            !row_line.contains('…'),
            "the essentials fit, nothing clipped: {row_line:?}"
        );
    }

    /// A TTFT past three times the visible rows' median — and over ten
    /// seconds — is a stall: that row's TTFT wears warn where the rest
    /// stay muted.
    #[test]
    fn test_outlier_ttft_flagged() {
        let row = |id: i64, ttft: f64| LogRequest {
            request_id: Some(id),
            is_started: false,
            clock: None,
            output: Some(100),
            ttft_seconds: Some(ttft),
            tokens_per_second: Some(100.0),
            ..Default::default()
        };
        let snap = Snapshot {
            port: Some(8000),
            log_path: Some(std::path::PathBuf::from("/tmp/server.log")),
            log_finished: vec![row(2, 158.6), row(1, 1.2), row(0, 0.9)],
            ..Default::default()
        };
        let data = pane_data(&snap, 2, ViewState::default(), true);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 10)).unwrap();
        term.draw(|frame| render_requests(frame, &data, frame.area()))
            .unwrap();
        let buffer = term.backend().buffer().clone();
        let row_text = |y: u16| -> String { (0..120).map(|x| buffer[(x, y)].symbol()).collect() };
        let find = |needle: &str| {
            (0..10u16)
                .find(|y| row_text(*y).contains(needle))
                .unwrap_or_else(|| panic!("{needle} missing"))
        };
        // The median of [0.9, 1.2, 158.6] is 1.2 → the limit is 10 s.
        let outlier = find("158.6s");
        let quiet = find("1.2s");
        let ttft_x = |y: u16| row_text(y).find("TTFT").expect("TTFT cell") as u16;
        assert_eq!(buffer[(ttft_x(outlier), outlier)].fg, THEMES[0].warn);
        assert_eq!(buffer[(ttft_x(quiet), quiet)].fg, THEMES[0].muted);
    }

    /// The admission row exists only with a backlog: it explains memory
    /// versus slots, the oldest wait, and the stall/held flags — and
    /// pushes no other row out when no backlog is reported.
    #[test]
    fn test_admission_row_only_with_backlog() {
        let snap = Snapshot::default();
        let data = pane_data(&snap, 0, ViewState::default(), false);
        let quiet =
            StatusDoc::parse(br#"{"scheduler":{"queued":0,"prefilling":0,"decoding":0}}"#).unwrap();
        let rows = scheduler_lines(&data, &quiet, 12, 80);
        assert!(
            !rows
                .iter()
                .any(|r| r.iter().any(|s| s.content.contains("admission"))),
            "no backlog, no admission row"
        );
        let backlog = StatusDoc::parse(
            br#"{"admission":{"waiting":2,"waiting_memory":1,"waiting_concurrency":1,
                 "oldest_wait_ms":3200,"stalled_wait_ms":1500,"held_behind_refusal":1}}"#,
        )
        .unwrap();
        let rows = scheduler_lines(&data, &backlog, 12, 80);
        let row = rows
            .iter()
            .find(|r| r.iter().any(|s| s.content.contains("admission")))
            .expect("admission row");
        let text: String = row.iter().flat_map(|s| s.content.chars()).collect();
        assert!(text.contains("mem 1 · slots 1 · oldest 3.2 s"), "{text:?}");
        assert!(text.contains("stalled 1.5 s"), "{text:?}");
        assert!(text.contains("held 1"), "{text:?}");
    }

    /// The storage pane: three columns side by side on a wide terminal,
    /// one column when narrow — the same rows either way.
    #[test]
    fn test_storage_pane_columns() {
        let doc = StatusDoc::parse(
            br#"{"kv":{"pages_active":10,"pages_cache":20,"pages_free":5,
                       "active_bytes":1073741824,"reclaimable_bytes":536870912},
                 "kv_spill":{"pages":{"spilled":2,"spilled_bytes":1073741824},
                             "quota":{"committed_bytes":536870912,
                                      "active_limit_bytes":10737418240},
                             "restores":{"ms":{"p95":12.5}}},
                 "disk":{"written_last_hour_bytes":107374182,
                         "written_last_day_bytes":1073741824,
                         "write_budget_bytes":21474836480,"writes_deferred_ms":85.4,
                         "damage":{"checksum_failures":2}},
                 "image_cache":{"entries":3,"bytes":268435456,"budget_bytes":536870912},
                 "images":{"encodes":7},
                 "grammar_cache":{"entries":2,"hits":5,"misses":1},
                 "draft_context":{"resets":4}}"#,
        )
        .unwrap();
        let snap = Snapshot {
            status: Some(doc),
            ..Default::default()
        };
        // Wide: KV, SPILL and SSD share one row.
        let data = pane_data(&snap, 4, ViewState::default(), false);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(150, 16)).unwrap();
        term.draw(|frame| render_storage(frame, &data, frame.area()))
            .unwrap();
        let buffer = term.backend().buffer().clone();
        let row = |y: u16| -> String { (0..150).map(|x| buffer[(x, y)].symbol()).collect() };
        let top = row(0);
        let (kv_x, spill_x, ssd_x) = (
            top.find("KV").expect("KV column"),
            top.find("SPILL").expect("SPILL column"),
            top.find("SSD").expect("SSD column"),
        );
        assert!(kv_x < spill_x && spill_x < ssd_x, "{top:?}");
        let content: String = (0..16u16).map(row).collect::<Vec<_>>().join("\n");
        for needle in [
            "act 10 · cache 20 · free 5",
            "p95 12.5 ms",
            "2 failures",
            "4 resets",
            "0.1 GiB",
            "budget",
        ] {
            assert!(content.contains(needle), "{needle} missing: {content:?}");
        }
        // Narrow: one column — the sections stack.
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 30)).unwrap();
        term.draw(|frame| render_storage(frame, &data, frame.area()))
            .unwrap();
        let buffer = term.backend().buffer().clone();
        let row = |y: u16| -> String { (0..60).map(|x| buffer[(x, y)].symbol()).collect() };
        let y_of = |needle: &str| {
            (0..30u16)
                .find(|y| row(*y).contains(needle))
                .unwrap_or_else(|| panic!("{needle} missing"))
        };
        let (kv_y, spill_y, ssd_y) = (y_of("KV"), y_of("SPILL"), y_of("SSD"));
        assert!(
            kv_y < spill_y && spill_y < ssd_y,
            "the sections stack when narrow"
        );
        let content: String = (0..30u16).map(row).collect::<Vec<_>>().join("\n");
        assert!(content.contains("4 resets"), "{content:?}");
    }

    /// The detail overlay (focus 2, Enter): every field the server and
    /// the log carry for the selected request, merged in one block.
    #[test]
    fn test_request_detail_overlay() {
        let doc = StatusDoc::parse(
            br#"{"maximum_context_tokens":1048576,
                 "active_requests":[{"id":53,"phase":"decode","priority":"high",
                   "prompt_tokens":43258,"prompt_processed":43258,
                   "generated_tokens":5737,"max_new_tokens":32768,
                   "kv_mode":"resident","age_ms":60371.5}]}"#,
        )
        .unwrap();
        let snap = Snapshot {
            port: Some(8000),
            status: Some(doc),
            log_path: Some(std::path::PathBuf::from("/tmp/server.log")),
            log_finished: vec![LogRequest {
                request_id: Some(53),
                is_started: false,
                clock: Some("14:01:31".into()),
                input: Some(43258),
                cached: Some(224),
                output: Some(5737),
                ttft_seconds: Some(1.2),
                tokens_per_second: Some(90.7),
                tokens_per_cycle: Some(3.1),
                retried: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        let data = pane_data(
            &snap,
            2,
            ViewState {
                request_selected: Some(53),
                request_detail: true,
                ..Default::default()
            },
            false,
        );
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
        term.draw(|frame| render(frame, &data)).unwrap();
        let buffer = term.backend().buffer().clone();
        let content = buffer_text(&buffer, 100, 30);
        assert!(
            content.contains("request #53"),
            "the block is titled: {content:?}"
        );
        for needle in [
            "phase",
            "decode",
            "priority",
            "high",
            "resident",
            "43.3K/43.3K", // prompt processed/total
            "5.7K/32.8K",  // generated/max
            "age",
            "14:01:31",
            "TTFT",
            "1.2s",
            "90.7",
            "3.1",
            "retried",
            "yes",
        ] {
            assert!(content.contains(needle), "{needle} missing: {content:?}");
        }
        // The prompt gauge drew under the prompt row.
        assert!(
            content.contains('█') || content.contains('░'),
            "{content:?}"
        );
    }

    /// The selection is an id, not a row: a newly finished request
    /// arriving above the selection never moves the highlight.
    #[test]
    fn test_selection_survives_new_finished_request() {
        let req = |id: i64| LogRequest {
            request_id: Some(id),
            is_started: false,
            clock: Some("14:00:00".into()),
            output: Some(10),
            ttft_seconds: Some(1.0),
            ..Default::default()
        };
        let before = Snapshot {
            port: Some(8000),
            log_path: Some(std::path::PathBuf::from("/tmp/server.log")),
            log_finished: vec![req(4), req(3)],
            ..Default::default()
        };
        let after = Snapshot {
            port: Some(8000),
            log_path: Some(std::path::PathBuf::from("/tmp/server.log")),
            // #5 arrives newest; #3 slid one row down.
            log_finished: vec![req(5), req(4), req(3)],
            ..Default::default()
        };
        let view = ViewState {
            request_selected: Some(3),
            ..Default::default()
        };
        let highlighted = |buffer: &ratatui::buffer::Buffer, id: i64| -> bool {
            let row = |y: u16| -> String { (0..120).map(|x| buffer[(x, y)].symbol()).collect() };
            let y = (0..12u16)
                .find(|y| row(*y).contains(format!("#{id}").as_str()))
                .unwrap_or_else(|| panic!("#{id} missing"));
            (0..120).any(|x| buffer[(x, y)].modifier.contains(Modifier::REVERSED))
        };
        let data = pane_data(&before, 2, view.clone(), false);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 12)).unwrap();
        term.draw(|frame| render_requests(frame, &data, frame.area()))
            .unwrap();
        let buffer = term.backend().buffer().clone();
        assert!(highlighted(&buffer, 3), "#3 is the selected row");
        assert!(!highlighted(&buffer, 4), "only the selection is reversed");
        let data = pane_data(&after, 2, view, false);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 12)).unwrap();
        term.draw(|frame| render_requests(frame, &data, frame.area()))
            .unwrap();
        let buffer = term.backend().buffer().clone();
        assert!(
            highlighted(&buffer, 3),
            "the new arrival did not move the mark"
        );
        assert!(!highlighted(&buffer, 5), "the new arrival is not selected");
    }

    /// Nothing panics at the smallest size, in any pane or view state —
    /// the frame degrades, it never crashes.
    #[test]
    fn test_tiny_terminal_never_panics() {
        let doc = StatusDoc::parse(
            br#"{"maximum_context_tokens":1048576,
                 "active_requests":[{"id":53,"phase":"decode","priority":"normal",
                   "prompt_tokens":100,"prompt_processed":100,"generated_tokens":5,
                   "max_new_tokens":1000,"kv_mode":"resident","age_ms":1000}],
                 "admission":{"waiting":1,"waiting_memory":1,"oldest_wait_ms":500},
                 "kv":{"pages_active":1},"disk":{"written_last_day_bytes":1000},
                 "memory_governor":{"charged_bytes":10,"limit_bytes":100}}"#,
        )
        .unwrap();
        let snap = Snapshot {
            port: Some(8000),
            status: Some(doc),
            log_path: Some(std::path::PathBuf::from("/tmp/server.log")),
            log_events: vec![LogEvent {
                kind: "thermal".into(),
                text: "thermal nominal → fair".into(),
                clock: Some("13:59:21".into()),
            }],
            harness_states: vec![("omp".into(), "omp".into(), HarnessConfigState::Connected)],
            log_finished: vec![LogRequest {
                request_id: Some(53),
                is_started: false,
                clock: None,
                output: Some(5),
                ..Default::default()
            }],
            ..Default::default()
        };
        for (width, height) in [(20, 5), (80, 24), (100, 24), (120, 30), (160, 48)] {
            for focus in 0..=6u8 {
                for view in [
                    ViewState::default(),
                    ViewState {
                        request_selected: Some(53),
                        request_detail: true,
                        events_scroll: 99,
                        ..ViewState::default()
                    },
                ] {
                    let data = pane_data(&snap, focus, view, false);
                    let mut term =
                        ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height))
                            .unwrap();
                    term.draw(|frame| render(frame, &data)).unwrap();
                }
            }
        }
    }

    /// The LATENCY pane (focus 6) renders at every target size: the
    /// histogram rows and the RATES block at the usable sizes, and no
    /// panic at the 20x5 sliver, where the pane keeps its title and
    /// drops the rest.
    #[test]
    fn test_latency_pane_at_sizes() {
        let row = |name: &str, count: i64| histogram::LatencyRow {
            name: name.to_string(),
            count,
            mean: Some(0.25),
            p50: Some(0.1),
            p95: Some(1.5),
            p99: Some(30.0),
            occupancy: vec![0.2, 0.6, 1.0, 0.4],
        };
        let latency: Vec<histogram::LatencyRow> = histogram::PRIMARY
            .iter()
            .map(|n| row(n, 100))
            .chain(std::iter::once(row("upload", 7)))
            .collect();
        let snap = Snapshot {
            port: Some(8000),
            latency,
            rates: crate::rates::Rates {
                requests_per_second: Some(1.5),
                output_tps: Some(340.0),
                ssd_write_mbs: Some(12.5),
                ..Default::default()
            },
            ..Default::default()
        };
        let data = pane_data(&snap, 6, ViewState::default(), false);
        for (w, h) in [(160u16, 48u16), (120, 30), (80, 24), (20, 5)] {
            let mut term =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
            term.draw(|frame| render(frame, &data)).unwrap();
            let content = buffer_text(term.backend().buffer(), w, h);
            assert!(content.contains("LATENCY"), "{w}x{h}: {content:?}");
            if (w, h) == (20, 5) {
                continue; // the sliver keeps the title and drops the rest
            }
            assert!(content.contains("http_request"), "{w}x{h}: {content:?}");
            assert!(
                content.contains("upload"),
                "{w}x{h}: extras trail: {content:?}"
            );
            assert!(content.contains("RATES"), "{w}x{h}");
            assert!(content.contains("req 1.5/s"), "{w}x{h}");
            assert!(content.contains("ssdW 12.5MB/s"), "{w}x{h}");
            // The occupancy bar draws: the fullest bucket is a full block.
            assert!(content.contains('█'), "{w}x{h}: {content:?}");
        }
    }

    /// A painted theme's bg/fg reach every cell, even a `Clear`ed popup;
    /// `--no-color` and unpainted themes leave the terminal's colors.
    #[test]
    fn test_theme_ground_fills_every_cell_including_popups() {
        let theme = THEMES.iter().find(|t| t.name == "solarized-light").unwrap();
        let (bg, fg) = (theme.bg.unwrap(), theme.fg.unwrap());
        let snap = Snapshot::default();
        let picker = crate::theme::Picker::new(
            THEMES
                .iter()
                .map(|p| crate::theme::Entry {
                    palette: p.clone(),
                    source: crate::theme::Source::Builtin,
                })
                .collect(),
            theme,
        );
        let render_with = |color: bool| {
            let data = UiData {
                snap: &snap,
                theme,
                picker: Some(&picker),
                color,
                interval: 1.0,
                help: false,
                attempts: &[],
                history: vec![],
                history_tab: 0,
                focus: 0,
                view: ViewState::default(),
            };
            let mut term =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
            term.draw(|frame| render(frame, &data)).unwrap();
            term.backend().buffer().clone()
        };
        // The picker's Clear'd popup is inside this: no cell keeps the
        // terminal's background.
        let buf = render_with(true);
        assert!(buf.content.iter().all(|c| c.bg == bg));
        // Plain text takes the theme's foreground; explicit colors win.
        assert!(buf.content.iter().any(|c| c.fg == fg && c.symbol() != " "));
        assert!(buf.content.iter().any(|c| c.fg == theme.accent));
        // --no-color paints nothing.
        let plain = render_with(false);
        assert!(plain
            .content
            .iter()
            .all(|c| c.bg == Color::Reset && c.fg == Color::Reset));
        // A theme without bg/fg leaves the terminal's colors.
        let data = UiData {
            snap: &snap,
            theme: &THEMES[0],
            picker: None,
            color: true,
            interval: 1.0,
            help: false,
            attempts: &[],
            history: vec![],
            history_tab: 0,
            focus: 0,
            view: ViewState::default(),
        };
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
        term.draw(|frame| render(frame, &data)).unwrap();
        assert!(term
            .backend()
            .buffer()
            .content
            .iter()
            .all(|c| c.bg == Color::Reset));
    }

    /// The custom palette's roles reach the frame and the color logic:
    /// the dashboard renders with them, the help pane's outline wears
    /// `border`, and a 0.7 load fraction lands in the `gauge_mid` band —
    /// not the built-in warn.
    #[test]
    fn test_custom_palette_roles() {
        let mut theme = THEMES[0].clone();
        theme.border = Color::Rgb(0x01, 0x02, 0x03);
        theme.gauge_mid = Color::Rgb(0x04, 0x05, 0x06);
        theme.graph = Color::Rgb(0x07, 0x08, 0x09);
        let doc = StatusDoc::parse(
            br#"{"metrics":{"ttft_ms":{"p50":295.0,"p95":1300.0},
                 "itl_ms":{"p50":8.5,"p95":27.2},"decode_tokens_per_second":144.0,
                 "prefill_tokens_per_second":1339.0},
                 "scheduler":{"queued":0,"prefill":0,"decode":0},
                 "memory_governor":{"charged_bytes":36200000000,"limit_bytes":50800000000},
                 "cache":{"hit_rate":0.986},
                 "disk":{"used_bytes":8200000000,"limit_bytes":32000000000},
                 "server":{"ane_ffn_state":"off"}}"#,
        )
        .unwrap();
        let snap = Snapshot {
            port: Some(8000),
            status: Some(doc),
            ..Default::default()
        };
        let series = |label, kind| SeriesView {
            label,
            kind,
            values: (1..=20).map(|v| Some(v as f64 / 20.0)).collect(),
        };
        let data = UiData {
            snap: &snap,
            theme: &theme,
            picker: None,
            color: true,
            interval: 1.0,
            help: false,
            attempts: &[],
            history: vec![
                series("DECODE", SeriesKind::Speed),
                series("CPU", SeriesKind::Load),
                series("CACHE", SeriesKind::Hit),
            ],
            history_tab: 0,
            focus: 0,
            view: ViewState::default(),
        };
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
        term.draw(|frame| render(frame, &data)).unwrap();
        // The mid band of the gradient is gauge_mid, not the built-in warn.
        assert_eq!(data.level_color(0.7), theme.gauge_mid);
        assert_eq!(
            data.series_color(SeriesKind::Load, 0.7, 0.0),
            theme.gauge_mid
        );
        // The help pane's outline is drawn in the palette's border role.
        let help_data = UiData {
            snap: &snap,
            theme: &theme,
            picker: None,
            color: true,
            interval: 1.0,
            help: true,
            attempts: &[],
            history: vec![],
            history_tab: 0,
            focus: 0,
            view: ViewState::default(),
        };
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
        term.draw(|frame| render(frame, &help_data)).unwrap();
        let buffer = term.backend().buffer().clone();
        let mut outline = None;
        'scan: for y in 0..30u16 {
            for x in 0..120u16 {
                if buffer[(x, y)].fg == theme.border {
                    outline = Some(&buffer[(x, y)]);
                    break 'scan;
                }
            }
        }
        let outline = outline.expect("the pane outline wears the custom border color");
        assert!(
            matches!(outline.symbol(), "─" | "│" | "┌" | "┐" | "└" | "┘"),
            "the border role paints a box glyph: {:?}",
            outline.symbol()
        );
    }

    /// A picker over the built-ins, as `t` opens it on the current
    /// theme.
    fn builtins_picker() -> Picker {
        Picker::new(
            THEMES
                .iter()
                .map(|p| Entry {
                    palette: p.clone(),
                    source: Source::Builtin,
                })
                .collect(),
            &THEMES[0],
        )
    }

    /// The picker overlays the live screen: the highlighted row is the
    /// only one marked, and its swatch wears that theme's own colors —
    /// here dracula's crit.
    #[test]
    fn test_picker_marks_selection_and_own_swatch() {
        let mut picker = builtins_picker();
        picker.move_by(1); // highlight dracula; the app previews it live
        let preview = picker.highlighted().expect("a match").clone();
        assert_eq!(preview.name, "dracula");
        let snap = Snapshot {
            port: Some(8000),
            ..Default::default()
        };
        let data = UiData {
            snap: &snap,
            theme: &preview,
            color: true,
            interval: 1.0,
            help: false,
            attempts: &[],
            history: vec![],
            history_tab: 0,
            focus: 0,
            view: ViewState::default(),
            picker: Some(&picker),
        };
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
        term.draw(|frame| render(frame, &data)).unwrap();
        let buffer = term.backend().buffer().clone();
        // The header also shows the preview's name, so the picker's own
        // rows are the ones carrying the source tag.
        let rows: Vec<String> = (0..30)
            .map(|y| {
                (0..100)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect();
        let marked = rows
            .iter()
            .position(|r| r.contains("dracula") && r.contains("built-in"))
            .expect("the dracula row is drawn");
        assert!(
            rows[marked].contains('▸'),
            "the highlight marks its row: {:?}",
            rows[marked]
        );
        // Scan inside the right-docked popup (width min(100, 44)) so a
        // dashboard cell cannot answer for the swatch.
        let left = 100u16.saturating_sub(44);
        let crit = (left..100).any(|x| {
            let c = &buffer[(x, marked as u16)];
            c.fg == THEMES[1].crit && c.symbol() == "█"
        });
        assert!(
            crit,
            "the swatch shows the theme's own crit: {:?}",
            rows[marked]
        );
        // The row the highlight left keeps no marker.
        let left = rows
            .iter()
            .position(|r| r.contains("default") && r.contains("built-in"))
            .expect("the default row is drawn");
        assert!(
            !rows[left].contains('▸'),
            "only the selected row is marked: {:?}",
            rows[left]
        );
    }

    /// A list taller than the popup scrolls statelessly: with the
    /// highlight clamped to the last theme, that row stays on screen
    /// and the first theme scrolls away.
    #[test]
    fn test_picker_scrolls_to_the_highlight() {
        let mut picker = builtins_picker();
        picker.move_by(20); // clamps to the last theme
        let preview = picker.highlighted().expect("a match").clone();
        let first = picker
            .matches()
            .first()
            .expect("themes")
            .palette
            .name
            .clone();
        let snap = Snapshot {
            port: Some(8000),
            ..Default::default()
        };
        let data = UiData {
            snap: &snap,
            theme: &preview,
            color: true,
            interval: 1.0,
            help: false,
            attempts: &[],
            history: vec![],
            history_tab: 0,
            focus: 0,
            view: ViewState::default(),
            picker: Some(&picker),
        };
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 12)).unwrap();
        term.draw(|frame| render(frame, &data)).unwrap();
        let buffer = term.backend().buffer().clone();
        let rows: Vec<String> = (0..12)
            .map(|y| {
                (0..100)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect();
        let last = rows
            .iter()
            .position(|r| r.contains(&*preview.name) && r.contains("built-in"))
            .expect("the last theme's row is on screen");
        assert!(
            rows[last].contains('▸'),
            "the highlight stays marked after scrolling: {:?}",
            rows[last]
        );
        assert!(
            !rows
                .iter()
                .any(|r| r.contains(&*first) && r.contains("built-in")),
            "the first theme scrolled away: {rows:?}"
        );
    }

    /// A filter that matches nothing says so inside the picker, and the
    /// query itself stays visible in the filter line.
    #[test]
    fn test_picker_filter_with_no_matches() {
        let mut picker = builtins_picker();
        picker.start_filter();
        for c in "zzz".chars() {
            picker.push_filter(c);
        }
        let snap = Snapshot {
            port: Some(8000),
            ..Default::default()
        };
        let data = UiData {
            snap: &snap,
            theme: &THEMES[0],
            color: true,
            interval: 1.0,
            help: false,
            attempts: &[],
            history: vec![],
            history_tab: 0,
            focus: 0,
            view: ViewState::default(),
            picker: Some(&picker),
        };
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
        term.draw(|frame| render(frame, &data)).unwrap();
        let buffer = term.backend().buffer().clone();
        let content = buffer_text(&buffer, 100, 30);
        assert!(
            content.contains("no matching theme"),
            "the empty list says so: {content:?}"
        );
        assert!(
            content.contains("/ zzz"),
            "the query stays visible: {content:?}"
        );
    }
}
