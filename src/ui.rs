//! The TUI's layout: panel sections assembled from a snapshot. When the
//! terminal is short, the least sticky sections drop first (system, harness
//! config, events, requests); the header and the footer always survive.
//! Nothing ever scrolls — the frame always fits.

use ratatui::{
    prelude::*,
    widgets::{Block, Borders, Clear, Paragraph, Wrap},
};

use crate::discovery::Attempt;
use crate::formatters;
use crate::logtail::LogRequest;
use crate::procutil;
use crate::snapshot::Snapshot;
use crate::status::StatusDoc;

#[derive(Clone, Copy)]
pub struct Palette {
    pub name: &'static str,
    pub accent: Color,
    pub ok: Color,
    pub warn: Color,
    pub crit: Color,
    pub muted: Color,
    pub label: Color,
}

pub const THEMES: &[Palette] = &[
    Palette {
        name: "default",
        accent: Color::Rgb(0x7D, 0xCF, 0xFF),
        ok: Color::Rgb(0x9E, 0xCE, 0x6A),
        warn: Color::Rgb(0xE0, 0xAF, 0x68),
        crit: Color::Rgb(0xF7, 0x76, 0x8E),
        muted: Color::Rgb(0x8A, 0x93, 0xB8),
        label: Color::Rgb(0x7A, 0xA2, 0xF7),
    },
    Palette {
        name: "dracula",
        accent: Color::Rgb(0xBD, 0x93, 0xF9),
        ok: Color::Rgb(0x50, 0xFA, 0x7B),
        warn: Color::Rgb(0xF1, 0xFA, 0x8C),
        crit: Color::Rgb(0xFF, 0x55, 0x55),
        muted: Color::Rgb(0x62, 0x72, 0xA4),
        label: Color::Rgb(0x8B, 0xE9, 0xFD),
    },
    Palette {
        name: "light",
        accent: Color::Rgb(0x09, 0x69, 0xDA),
        ok: Color::Rgb(0x1A, 0x7F, 0x37),
        warn: Color::Rgb(0x9A, 0x67, 0x00),
        crit: Color::Rgb(0xCF, 0x22, 0x2E),
        muted: Color::Rgb(0x57, 0x60, 0x6A),
        label: Color::Rgb(0x05, 0x50, 0xAE),
    },
];

pub fn theme_named(name: &str) -> Option<&'static Palette> {
    THEMES.iter().find(|t| t.name == name)
}

pub fn theme_next(after: &str) -> &'static Palette {
    let idx = THEMES.iter().position(|t| t.name == after);
    THEMES
        .get(idx.map(|i| (i + 1) % THEMES.len()).unwrap_or(0))
        .unwrap_or(&THEMES[0])
}

/// Everything the layout needs beyond the snapshot itself.
pub struct UiData<'a> {
    pub snap: &'a Snapshot,
    pub theme: &'static Palette,
    pub color: bool,
    pub interval: f64,
    pub help: bool,
    pub attempts: &'a [Attempt],
    pub history: Vec<SeriesView>,
    pub history_tab: usize,
    pub focus: u8,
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

pub struct SeriesView {
    pub label: &'static str,
    pub kind: SeriesKind,
    pub values: Vec<Option<f64>>,
}

/// The series the HISTORY strip tabs through, in order.
pub const HISTORY_SERIES: usize = 10;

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
            self.theme.ok
        } else if fraction < 0.85 {
            self.theme.warn
        } else {
            self.theme.crit
        }
    }

    /// The color for one history sample, shared by the big chart and the
    /// stacked live gauges.
    fn series_color(&self, kind: SeriesKind, value: f64, rel: f64) -> Color {
        match kind {
            SeriesKind::Speed => speed_color(self.theme, value),
            SeriesKind::Hit => {
                if value >= 0.9 {
                    self.theme.ok
                } else if value >= 0.5 {
                    ORANGE
                } else {
                    self.theme.crit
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
    let area = frame.area();
    if area.width < 20 || area.height < 4 {
        return; // too small to draw anything meaningful
    }
    if data.help {
        render_help(frame, data, area);
    } else if data.snap.port.is_none() {
        render_not_found(frame, data, area);
    } else {
        render_main(frame, data, area);
    }
}

// MARK: - Main frame

fn render_main(frame: &mut Frame, data: &UiData, area: Rect) {
    // Focus mode (1/2/3): one pane at a time; header and footer stay.
    if data.focus != 0 {
        render_header(frame, data, Rect { height: 2, ..area });
        let band = Rect {
            y: area.y + 2,
            height: area.height.saturating_sub(3),
            ..area
        };
        match data.focus {
            1 => render_server(frame, data, band),
            2 => render_requests(frame, data, band),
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
        return;
    }
    // The dashboard: live gauges stacked upper left, the big history chart
    // to their right, and the text metrics in a grid across the bottom.
    // Below this width/height the single-column fallback keeps things
    // readable instead of squeezing the grid.
    if area.width >= 104 && area.height >= 26 {
        render_dashboard(frame, data, area);
        return;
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
    // before (ANE, SSD reads, loop health, weights) plus TODAY.
    let server_x_h = if data.snap.status.is_some() { 6 } else { 0 };

    struct Section {
        sticky: i64,
        display: u8,
        height: usize,
        /// Height kept when the full height does not fit: panels that
        /// degrade to a summary row instead of vanishing.
        fallback: usize,
    }
    let mut sections = vec![
        Section {
            sticky: 85,
            display: 0,
            height: server_h,
            fallback: 0,
        },
        Section {
            sticky: 84,
            display: 1,
            height: system_h,
            fallback: 0,
        },
        Section {
            sticky: 83,
            display: 2,
            height: history_h,
            fallback: 0,
        },
        Section {
            sticky: 70,
            display: 3,
            height: cache_h,
            fallback: 0,
        },
        Section {
            sticky: 80,
            display: 4,
            height: requests_h,
            fallback: 2,
        },
        Section {
            sticky: 62,
            display: 5,
            height: server_x_h,
            fallback: 0,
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
    for (idx, s) in sections.iter().enumerate() {
        let section_area = layout[idx + 1];
        match s.display {
            0 => render_server(frame, data, section_area),
            1 => render_system(frame, data, section_area),
            2 => render_history(frame, data, section_area),
            3 => render_cache(frame, data, section_area),
            4 => render_requests(frame, data, section_area),
            5 => render_server_extra(frame, data, section_area),
            _ => {}
        }
    }
    render_footer(frame, data, layout[layout.len() - 1]);
}

// MARK: - Dashboard layout

/// The six live gauges stacked in the dashboard's upper-left corner.
const LIVE_SERIES: [&str; 6] = ["DECODE", "PREFILL", "GPU", "CPU", "RAM", "CACHE"];

/// The dashboard at normal terminal sizes: live gauges stacked upper
/// left, the selected history chart filling the upper right, and the
/// textual metrics in a grid across the bottom.
fn render_dashboard(frame: &mut Frame, data: &UiData, area: Rect) {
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
    let left_w = if area.width >= 128 { 32 } else { 28 };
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

/// The bottom half of the dashboard: three metric columns over three
/// more, sized so throughput/scheduler/memory get their full rows and
/// cache/server/requests share the remainder.
fn render_metrics_grid(frame: &mut Frame, data: &UiData, area: Rect) {
    if area.height == 0 {
        return;
    }
    let row1_h = area.height.min(9);
    let row1 = Rect {
        height: row1_h,
        ..area
    };
    let cols = Layout::horizontal([
        Constraint::Percentage(40),
        Constraint::Length(2),
        Constraint::Percentage(30),
        Constraint::Length(2),
        Constraint::Percentage(30),
    ])
    .split(row1);
    render_throughput(frame, data, cols[0]);
    render_scheduler(frame, data, cols[2]);
    render_memory(frame, data, cols[4]);

    if area.height > row1_h {
        let row2 = Rect {
            y: area.y + row1_h,
            height: area.height - row1_h,
            ..area
        };
        // Cache and server take content-fit widths; requests keeps the
        // leftover so its counters wrap in the widest column available.
        let cols = Layout::horizontal([
            Constraint::Length(30),
            Constraint::Length(2),
            Constraint::Length(38),
            Constraint::Length(2),
            Constraint::Min(0),
        ])
        .split(row2);
        render_cache(frame, data, cols[0]);
        render_server_extra(frame, data, cols[2]);
        render_requests(frame, data, cols[4]);
    }
}

fn render_throughput(frame: &mut Frame, data: &UiData, area: Rect) {
    let Some(doc) = &data.snap.status else {
        return;
    };
    let lines: Vec<Line> = throughput_lines(data, doc)
        .into_iter()
        .map(Line::from)
        .collect();
    frame.render_widget(Paragraph::new(lines), area);
}

fn render_scheduler(frame: &mut Frame, data: &UiData, area: Rect) {
    let Some(doc) = &data.snap.status else {
        return;
    };
    let lines: Vec<Line> = scheduler_lines(data, doc, area.height as usize)
        .into_iter()
        .map(Line::from)
        .collect();
    frame.render_widget(Paragraph::new(lines), area);
}

fn render_memory(frame: &mut Frame, data: &UiData, area: Rect) {
    let Some(doc) = &data.snap.status else {
        return;
    };
    let lines: Vec<Line> = memory_lines(data, doc, area.width as usize, area.height as usize)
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
    line1.push_span(Span::styled(" splash-btop ", data.style(p.accent, true)));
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
    let right = p.name.to_string();
    let used: usize = line1.iter().map(|s| s.width()).sum();
    let right_width: usize = right.chars().count();
    if w >= 72 && w > used + right_width + 1 {
        line1.push_span(Span::raw(" ".repeat(w - used - right_width)));
        line1.push_span(Span::styled(right, data.style(p.muted, false)));
    }

    let mut line2 = Line::default();
    if let Some(doc) = &data.snap.status {
        // Line 2 is the model cell plus ranked tail segments. The old
        // fixed reserves (56/34 cols) were smaller than the measured tail
        // (74-100 cols), so pressure and weights hard-clipped at every
        // width the dashboard uses. Instead: rank the droppable segments,
        // keep as many as fit (most important first), and give the model
        // cell whatever room remains. The operational signals (ready,
        // pressure) and the separator never drop.
        const MIN_MODEL: usize = 8;
        struct Seg {
            text: String,
            color: Color,
            bold: bool,
            /// 0 never drops; higher ranks drop first under pressure.
            rank: usize,
        }
        let mut segs: Vec<Seg> = Vec::new();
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
        segs.push(Seg {
            text: "    ".to_string(),
            color: p.muted,
            bold: false,
            rank: 0,
        });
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
        line2.push_span(Span::styled(
            format!(
                " {} ",
                ellipsize(doc.served_model().unwrap_or("?"), model_w)
            ),
            data.style(p.accent, true),
        ));
        for (i, s) in segs.iter().enumerate() {
            if s.rank == 0 || kept.contains(&i) {
                line2.push_span(Span::styled(s.text.clone(), data.style(s.color, s.bold)));
            }
        }
    } else if let Some(err) = &data.snap.fetch_error {
        line2.push_span(Span::styled(
            format!(" status unavailable: {err}"),
            data.style(p.warn, false),
        ));
    }
    frame.render_widget(Paragraph::new(vec![line1, line2]), area);
}

/// The mid-band color: orange between the healthy and the unhealthy.
const ORANGE: Color = Color::Rgb(0xE8, 0x8A, 0x2A);

/// Decode/prefill health color: 50+ tok/s green, 20+ orange, under 20
/// red — an absolute reading, not window-relative.
fn speed_color(p: &Palette, v: f64) -> Color {
    if v >= 50.0 {
        p.ok
    } else if v >= 20.0 {
        ORANGE
    } else {
        p.crit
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

    let throughput = throughput_lines(data, doc);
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
    let scheduler = scheduler_lines(data, doc, area.height as usize);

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

    let memory = memory_lines(data, doc, col_width, area.height as usize);
    chosen.push(&memory);

    let rows = chosen.iter().map(|c| c.len()).max().unwrap_or(0);
    let mut lines: Vec<Line> = Vec::with_capacity(rows + 2);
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
    if columns == 2 {
        if let Some(line) = compact_scheduler_line(data, doc) {
            lines.push(line);
        }
    }
    frame.render_widget(Paragraph::new(lines), area);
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

fn throughput_lines<'a>(data: &UiData, doc: &StatusDoc) -> Vec<Vec<Span<'a>>> {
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

    if let Some(now) = doc.current_decode_tps() {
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
    out.push(kv_spans(
        data,
        "ttft",
        &format!(
            "p50 {}  p95 {}",
            formatters::ms(doc.ttft_p50_ms()),
            formatters::ms(doc.ttft_p95_ms())
        ),
        data.style(p.label, false),
    ));
    out.push(kv_spans(
        data,
        "itl",
        &format!(
            "p50 {}  p95 {}",
            formatters::ms(doc.itl_p50_ms()),
            formatters::ms(doc.itl_p95_ms())
        ),
        data.style(p.label, false),
    ));
    out.push(kv_spans(
        data,
        "gap",
        &format!(
            "p50 {}  p95 {}",
            formatters::ms(doc.decode_gap_p50_ms()),
            formatters::ms(doc.decode_gap_p95_ms())
        ),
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

fn scheduler_lines<'a>(data: &UiData, doc: &StatusDoc, max_rows: usize) -> Vec<Vec<Span<'a>>> {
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
    if let Some(waiting) = doc.admission_waiting() {
        if waiting > 0 {
            let oldest = doc
                .admission_oldest_wait_ms()
                .map(|v| format!(", oldest {}", formatters::ms(Some(v))))
                .unwrap_or_default();
            out.push(kv_spans(
                data,
                "admission",
                &format!("{}{oldest}", formatters::int(Some(waiting as f64))),
                data.style(p.warn, false),
            ));
        }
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
    if let Some(limit) = doc.concurrent_request_limit() {
        if out.len() + 1 > max_rows {
            // Over budget — a backlog adds the admission row (10 total).
            // Fold the static limit into the conn row instead of letting
            // the last row clip silently; without a conn row, drop it.
            if let Some(idx) = conn_idx {
                out[idx].push(Span::styled(
                    format!(" · limit concurrent {limit}"),
                    data.style(p.muted, false),
                ));
            }
        } else {
            out.push(kv_spans(
                data,
                "limit",
                &format!("concurrent {limit}"),
                data.style(p.label, false),
            ));
        }
    }
    if out.len() > max_rows {
        out.truncate(max_rows);
    }
    out
}

fn memory_lines<'a>(
    data: &UiData,
    doc: &StatusDoc,
    width: usize,
    max_rows: usize,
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
            let bar_width = width.saturating_sub(12).max(8);
            out.push(kv_spans(
                data,
                "",
                &formatters::bar(Some(fraction), bar_width),
                data.style(data.level_color(fraction), false),
            ));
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
    if let Some(block) = doc.cache_block_hit_rate() {
        out.push(kv_spans(
            data,
            "prefix",
            &formatters::pct(Some(block * 100.0), 1),
            data.style(p.ok, false),
        ));
    }
    if let Some(token) = doc.cache_token_hit_rate() {
        out.push(kv_spans(
            data,
            "tokens",
            &formatters::pct(Some(token * 100.0), 1),
            data.style(p.muted, false),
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
    // prefill batch rate, falling back to the server's prefill rate.
    let prefill_rate = data.snap.status.as_ref().and_then(|d| {
        d.current_prefill_tps()
            .or(d.prefill_tps())
            .filter(|v| *v > 0.0)
    });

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
        active_lines.push(Line::from(vec![
            Span::styled(format!("#{}      ", r.id), data.style(p.accent, false)),
            Span::styled(
                format!("{:<9}", r.phase),
                data.style(if r.phase == "decode" { p.ok } else { p.warn }, false),
            ),
            Span::raw(format!(
                "in {}",
                formatters::tokens(Some(r.prompt_tokens as f64))
            )),
            Span::styled(gen, data.style(p.muted, false)),
            // The prefill ETA stands out in the theme's accent: it is the
            // one number worth watching while a request loads.
            Span::styled(eta, data.style(p.accent, true)),
            Span::styled(
                format!(" · age {}", formatters::ms(Some(r.age_ms))),
                data.style(p.muted, false),
            ),
            Span::styled(format!(" · {}", r.kv_mode), data.style(p.muted, false)),
        ]));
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
        for r in data.snap.log_finished.iter().take(4) {
            finished_lines.push(log_request_line(data, r));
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
    let col = area.width as usize;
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

fn log_request_line<'a>(data: &UiData, r: &LogRequest) -> Line<'a> {
    let p = data.theme;
    let mut spans = vec![
        Span::styled(
            format!(
                "{:<9}",
                r.request_id
                    .map(|id| format!("#{id}"))
                    .unwrap_or_else(|| "#—".to_string())
            ),
            data.style(p.muted, false),
        ),
        Span::styled(
            format!("{:<7}", if r.retried { "retry " } else { "done  " }),
            data.style(if r.retried { p.warn } else { p.ok }, false),
        ),
    ];
    if let Some(input) = r.input {
        let mut s = format!("in {}", formatters::tokens(Some(input as f64)));
        if let Some(cached) = r.cached {
            if cached > 0 {
                s.push_str(&format!(
                    " (cached {})",
                    formatters::tokens(Some(cached as f64))
                ));
            }
        }
        spans.push(Span::raw(s));
    }
    if let Some(output) = r.output {
        spans.push(Span::styled(
            format!(" · out {}", formatters::tokens(Some(output as f64))),
            data.style(p.muted, false),
        ));
    }
    if let Some(ttft) = r.ttft_seconds {
        spans.push(Span::styled(
            format!(" · TTFT {}", formatters::seconds(Some(ttft))),
            data.style(p.muted, false),
        ));
    }
    if let Some(tps) = r.tokens_per_second {
        spans.push(Span::styled(
            format!(" · {} tok/s", formatters::int(Some(tps))),
            data.style(p.accent, false),
        ));
    }
    if let Some(secs) = r.estimated_seconds() {
        spans.push(Span::styled(
            format!(" · took {}", formatters::duration(secs)),
            data.style(p.muted, false),
        ));
    }
    Line::from(spans)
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
            let (text, color, frac) = match (s.kind, cur) {
                (SeriesKind::Speed, Some(v)) => {
                    let pk = peak(s.label);
                    (
                        format!("{}/s", formatters::int(Some(v))),
                        speed_color(p, v),
                        if pk > 0.0 { Some(v / pk) } else { None },
                    )
                }
                (SeriesKind::Load, Some(v)) => {
                    (formatters::percent(Some(v)), data.level_color(v), Some(v))
                }
                (SeriesKind::Hit, Some(v)) => (
                    formatters::percent(Some(v)),
                    if v >= 0.9 {
                        p.ok
                    } else if v >= 0.5 {
                        ORANGE
                    } else {
                        p.crit
                    },
                    Some(v),
                ),
                (_, _) => ("—".to_string(), p.muted, None),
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

/// The HISTORY panel: the selected metric as a real-time bar chart —
/// chunky thermometer-colored columns, newest sample on the right —
/// with a tab strip on top; Tab / Shift-Tab cycles the series.
fn render_history(frame: &mut Frame, data: &UiData, area: Rect) {
    let p = data.theme;
    if area.height < 2 || data.history.is_empty() {
        return;
    }
    let sel = data.history_tab.min(data.history.len() - 1);

    let mut head: Vec<Span> = vec![Span::styled("HISTORY", data.style(p.label, true))];
    for (i, s) in data.history.iter().enumerate() {
        let label = if i == sel {
            format!(" [{}]", s.label)
        } else {
            format!(" {}", s.label)
        };
        head.push(Span::styled(
            label,
            if i == sel {
                data.style(p.accent, true)
            } else {
                data.style(p.muted, false)
            },
        ));
    }
    let win_secs = data.history[sel].values.len() as f64 * data.interval;
    let win = if win_secs >= 60.0 {
        format!("{}m", (win_secs / 60.0) as u64)
    } else {
        format!("{}s", win_secs as u64)
    };
    if let Some(v) = data.history[sel].values.last().copied().flatten() {
        let now = match data.history[sel].kind {
            SeriesKind::Speed => format!("{} tok/s", formatters::int(Some(v))),
            SeriesKind::Time => format!("{:.1} ms", v),
            SeriesKind::Count => formatters::int(Some(v)),
            _ => formatters::percent(Some(v)),
        };
        let pk = data.history[sel]
            .values
            .iter()
            .filter_map(|v| *v)
            .fold(0.0f64, f64::max);
        let peak = match data.history[sel].kind {
            SeriesKind::Speed => format!(" · peak {}/s", formatters::int(Some(pk))),
            SeriesKind::Time => format!(" · peak {:.1} ms", pk),
            SeriesKind::Count => format!(" · peak {}", formatters::int(Some(pk))),
            _ => String::new(),
        };
        let count = data.history[sel]
            .values
            .iter()
            .filter(|v| v.is_some())
            .count();
        let avg = if count > 0 {
            data.history[sel]
                .values
                .iter()
                .filter_map(|v| *v)
                .sum::<f64>()
                / count as f64
        } else {
            0.0
        };
        let avg_s = match data.history[sel].kind {
            SeriesKind::Speed => format!(" · avg {:.1}", avg),
            SeriesKind::Time => format!(" · avg {:.1} ms", avg),
            SeriesKind::Count => format!(" · avg {:.0}", avg),
            _ => format!(" · avg {}", formatters::percent(Some(avg))),
        };
        // The stats tail is dropped piece by piece below when the head
        // line would overflow the column — the tab strip and the
        // selected tab always stay visible.
        let mut tail: Vec<String> =
            vec![format!("  · now {now}"), peak, avg_s, format!(" · {win}")];
        tail.retain(|t| !t.is_empty());
        // Drop in priority order (window first, then avg, peak, now).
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

    let bar_h = (area.height - 1) as usize;
    let series = &data.history[sel];
    let cols = area.width as usize;
    let sampled: Vec<Option<f64>> = series
        .values
        .iter()
        .rev()
        .take(cols)
        .rev()
        .cloned()
        .collect();
    // The right edge is "now": pad the left so short history hugs it.
    let mut values: Vec<Option<f64>> = vec![None; cols.saturating_sub(sampled.len())];
    values.extend(sampled);
    let (lo, hi) = match series.kind {
        SeriesKind::Load | SeriesKind::Hit => (0.0, 1.0),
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
                return;
            }
            (lo, hi)
        }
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
        let color = match series.kind {
            SeriesKind::Speed => speed_color(p, *v),
            SeriesKind::Hit => {
                if *v >= 0.9 {
                    p.ok
                } else if *v >= 0.5 {
                    ORANGE
                } else {
                    p.crit
                }
            }
            // Latency and queue depth: higher is worse, so color by
            // position in the window, not by an absolute band.
            SeriesKind::Time | SeriesKind::Count => data.level_color(rel),
            SeriesKind::Load => data.level_color(*v),
        };
        let style = data.style(color, false);
        for row in 0..height.min(bar_h) {
            let pos = (area.x + x as u16, area.y + area.height - 1 - row as u16);
            let mut cell = ratatui::buffer::Cell::new("█");
            cell.set_style(style);
            buf[pos] = cell;
        }
    }
}

fn render_footer(frame: &mut Frame, data: &UiData, area: Rect) {
    let p = data.theme;
    let mut spans: Vec<Span> = Vec::new();
    let w = area.width as usize;
    // Key hints have priority tiers: the escape hatch and refresh stay,
    // the rest live in the help overlay.
    let keys: Vec<(&str, &str)> = if w >= 100 {
        vec![
            ("q", "quit"),
            ("r", "refresh"),
            ("t", "theme"),
            ("tab", "graph"),
            ("?", "help"),
        ]
    } else {
        vec![("q", "quit"), ("r", "refresh"), ("?", "help")]
    };
    for (key, action) in keys {
        spans.push(Span::styled(key, data.style(p.accent, true)));
        spans.push(Span::styled(
            format!(" {action}   "),
            data.style(p.muted, false),
        ));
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
    let height = area.height.min(22);
    let block_area = Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(data.style(p.muted, false))
        .title(" splash-btop help ");
    let inner = block.inner(block_area);
    frame.render_widget(block, block_area);

    let mut lines: Vec<Line> = Vec::new();
    for (key, action) in [
        ("q", "quit"),
        ("r", "refresh now"),
        ("t", "cycle theme (default → dracula → light)"),
        ("Tab / ⇧Tab", "pick the history graph shown"),
        ("1 / 2", "focus the server / requests pane"),
        ("0", "show every panel again"),
        ("?", "this help"),
        ("Esc", "close this help"),
    ] {
        lines.push(Line::from(vec![
            Span::styled(format!("  {key:<8}"), data.style(p.accent, true)),
            Span::raw(action),
        ]));
    }
    lines.push(Line::raw(""));
    for paragraph in [
        "splash-btop watches the local Splash harness: the server",
        "(/status) — throughput, scheduler, memory, cache, and the",
        "server's own health counters. Read-only — it never changes",
        "your server or harness configuration.",
        "",
        "History tabs: DECODE/PREFILL are the live batch speed while the",
        "phase runs (the server block shows averages);",
        "TTFT/ITL are ms; QUEUE is depth; MEM is charged Metal memory;",
        "newest sample sits at the right edge of the chart.",
        "",
        "discovery: --port, $SPLASH_PORT, splash's serve-<port>.json",
        "records, running splash server processes, then common ports.",
    ] {
        lines.push(Line::from(Span::styled(
            format!("  {paragraph}"),
            data.style(p.muted, false),
        )));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The HISTORY panel draws one chart per series: every label
    /// present and bars for the samples that exist.
    #[test]
    fn test_history_draws_every_series() {
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 6)).unwrap();
        let snap = Snapshot::default();
        let data = UiData {
            snap: &snap,
            theme: &THEMES[0],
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
            color: false,
            interval: 1.0,
            help: false,
            attempts: &[],
            history: vec![],
            history_tab: 0,
            focus: 0,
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
            color: false,
            interval: 1.0,
            help: false,
            attempts: &[],
            history: vec![],
            history_tab: 0,
            focus: 0,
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
            color: false,
            interval: 1.0,
            help: false,
            attempts: &[],
            history: vec![],
            history_tab: 0,
            focus: 0,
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
            color: false,
            interval: 1.0,
            help: false,
            attempts: &[],
            history: vec![],
            history_tab: 0,
            focus: 0,
        };
        let rows = scheduler_lines(&data, &doc, 9);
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
            color: false,
            interval: 1.0,
            help: false,
            attempts: &[],
            history: vec![],
            history_tab: 0,
            focus: 0,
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
            color: false,
            interval: 1.0,
            help: false,
            attempts: &[],
            history,
            history_tab: 0,
            focus: 0,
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

    /// Under a cramped column the panel budgets wrapped rows in priority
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
            color: false,
            interval: 1.0,
            help: false,
            attempts: &[],
            history: vec![],
            history_tab: 0,
            focus: 0,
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
}
