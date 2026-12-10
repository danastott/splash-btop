//! The TUI's layout: panel sections assembled from a snapshot. When the
//! terminal is short, the least sticky sections drop first (system, harness
//! config, events, requests); the header and the footer always survive.
//! Nothing ever scrolls — the frame always fits.

use ratatui::{
    prelude::*,
    widgets::{Block, Borders, Cell, Clear, Paragraph, Row, Table, TableState},
};

use crate::discovery::Attempt;
use crate::formatters;
use crate::harness::HarnessConfigState;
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
    pub selected_bg: Color,
}

pub const THEMES: &[Palette] = &[
    Palette {
        name: "default",
        accent: Color::Rgb(0x7D, 0xCF, 0xFF),
        ok: Color::Rgb(0x9E, 0xCE, 0x6A),
        warn: Color::Rgb(0xE0, 0xAF, 0x68),
        crit: Color::Rgb(0xF7, 0x76, 0x8E),
        muted: Color::Rgb(0x56, 0x5F, 0x89),
        label: Color::Rgb(0x7A, 0xA2, 0xF7),
        selected_bg: Color::Rgb(0x29, 0x2E, 0x42),
    },
    Palette {
        name: "dracula",
        accent: Color::Rgb(0xBD, 0x93, 0xF9),
        ok: Color::Rgb(0x50, 0xFA, 0x7B),
        warn: Color::Rgb(0xF1, 0xFA, 0x8C),
        crit: Color::Rgb(0xFF, 0x55, 0x55),
        muted: Color::Rgb(0x62, 0x72, 0xA4),
        label: Color::Rgb(0x8B, 0xE9, 0xFD),
        selected_bg: Color::Rgb(0x44, 0x47, 0x5A),
    },
    Palette {
        name: "light",
        accent: Color::Rgb(0x09, 0x69, 0xDA),
        ok: Color::Rgb(0x1A, 0x7F, 0x37),
        warn: Color::Rgb(0x9A, 0x67, 0x00),
        crit: Color::Rgb(0xCF, 0x22, 0x2E),
        muted: Color::Rgb(0x57, 0x60, 0x6A),
        label: Color::Rgb(0x05, 0x50, 0xAE),
        selected_bg: Color::Rgb(0xD8, 0xDE, 0xE4),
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
    pub selected: usize,
    pub expanded: bool,
    pub help: bool,
    pub attempts: &'a [Attempt],
    pub history: Vec<SeriesView>,
    pub history_tab: usize,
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
}

pub struct SeriesView {
    pub label: &'static str,
    pub kind: SeriesKind,
    pub values: Vec<Option<f64>>,
}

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
    // Section heights. Widgets clip to their area anyway; these only drive
    // the keep/drop decision.
    let server_h = if data.snap.status.is_some() {
        11
    } else if data.snap.fetch_error.is_some() {
        2
    } else {
        0
    };
    let active_count = data
        .snap
        .status
        .as_ref()
        .map(|d| d.active_requests().len())
        .unwrap_or(0);
    let requests_h = 1
        + active_count.min(6)
        + if !data.snap.log_finished.is_empty() {
            1 + data.snap.log_finished.len().min(4)
        } else {
            1
        }
        + 1;
    let events_h = if data.snap.log_events.is_empty() {
        0
    } else {
        2
    };
    let harness_h = harness_height(data, area.width as usize);
    let system_h = 2;
    let history_h = 4;
    let sessions_wanted = data.snap.sessions.len().min(12) + 2
        + if data.expanded && !data.snap.sessions.is_empty() {
            1
        } else {
            0
        };

    struct Section {
        sticky: i64,
        display: u8,
        height: usize,
    }
    let mut sections = vec![
        Section { sticky: 85, display: 0, height: server_h },
        Section { sticky: 95, display: 1, height: sessions_wanted },
        Section { sticky: 80, display: 2, height: requests_h },
        Section { sticky: 60, display: 3, height: events_h },
        Section { sticky: 55, display: 4, height: harness_h },
        Section { sticky: 83, display: 5, height: system_h },
        Section { sticky: 84, display: 6, height: history_h },
    ];
    sections.retain(|s| s.height > 0);

    // Keep pass: highest sticky first, each kept only if it fully fits the
    // remaining budget.
    let mut budget = area.height.saturating_sub(3) as i64; // header 2 + footer 1
    let mut kept_sticky: Vec<i64> = Vec::new();
    let mut order: Vec<&Section> = sections.iter().collect();
    order.sort_by(|a, b| b.sticky.cmp(&a.sticky));
    for s in order {
        if (s.height as i64) <= budget {
            budget -= s.height as i64;
            kept_sticky.push(s.sticky);
        }
    }
    sections.retain(|s| kept_sticky.contains(&s.sticky));
    sections.sort_by_key(|s| s.display);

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
            1 => render_sessions(frame, data, section_area),
            2 => render_requests(frame, data, section_area),
            3 => render_events(frame, data, section_area),
            4 => render_harness(frame, data, section_area),
            5 => render_system(frame, data, section_area),
            6 => render_history(frame, data, section_area),
            _ => {}
        }
    }
    render_footer(frame, data, layout[layout.len() - 1]);
}

fn harness_height(data: &UiData, width: usize) -> usize {
    if data.snap.harness_states.is_empty() {
        return 0;
    }
    let per: usize = data
        .snap
        .harness_states
        .iter()
        .map(|(_, name, state)| {
            name.chars().count()
                + 4
                + match state {
                    HarnessConfigState::Elsewhere(url) => url.chars().count().min(28),
                    _ => 0,
                }
        })
        .sum();
    let usable = width.saturating_sub(6).max(10);
    let rows = per.saturating_add(usable - 1) / usable;
    1 + rows.min(3)
}

// MARK: - Header

fn render_header(frame: &mut Frame, data: &UiData, area: Rect) {
    let p = data.theme;
    let mut line1 = Line::default();
    line1.push_span(Span::styled(" splash-btop ", data.style(p.accent, true)));
    if let Some(port) = data.snap.port {
        line1.push_span(Span::styled(
            format!("· splash @ 127.0.0.1:{port}"),
            data.style(p.label, false),
        ));
        if let Some(pid) = data.snap.server_pid {
            line1.push_span(Span::styled(
                format!(" · pid {pid}"),
                data.style(p.muted, false),
            ));
        }
        if let Some(doc) = &data.snap.status {
            line1.push_span(Span::styled(
                format!(" · up {}", formatters::duration(doc.uptime_seconds())),
                data.style(p.muted, false),
            ));
            if let Some(schema) = doc.schema_version() {
                line1.push_span(Span::styled(
                    format!(" · schema {schema}"),
                    data.style(p.muted, false),
                ));
            }
        }
    } else {
        line1.push_span(Span::styled("· no server", data.style(p.crit, true)));
    }
    let right = format!(
        "{} · {}s",
        p.name,
        formatters::fixed(Some(data.interval), 1)
    );
    let used: usize = line1.iter().map(|s| s.width()).sum();
    let right_width: usize = right.chars().count();
    if (area.width as usize) > used + right_width + 1 {
        line1.push_span(Span::raw(" ".repeat(
            area.width as usize - used - right_width,
        )));
        line1.push_span(Span::styled(right, data.style(p.muted, false)));
    }

    let mut line2 = Line::default();
    if let Some(doc) = &data.snap.status {
        line2.push_span(Span::styled(
            format!(" {} ", doc.served_model().unwrap_or("?")),
            data.style(p.accent, true),
        ));
        if let Some(ctx) = doc.maximum_context_tokens() {
            line2.push_span(Span::styled(
                format!("ctx {}", formatters::tokens(Some(ctx as f64))),
                data.style(p.muted, false),
            ));
        }
        if doc.vision() == Some(true) {
            line2.push_span(Span::styled(" · vision", data.style(p.muted, false)));
        }
        let modalities = doc.input_modalities();
        if !modalities.is_empty() {
            line2.push_span(Span::styled(
                format!(" · {}", modalities.join("+")),
                data.style(p.muted, false),
            ));
        }
        line2.push_span(Span::raw("    "));
        let ready = doc.ready() == Some(true);
        line2.push_span(Span::styled(
            if ready { "ready" } else { "not ready" },
            data.style(if ready { p.ok } else { p.crit }, true),
        ));
        if let Some(thermal) = doc.thermal_state() {
            let color = match thermal {
                "nominal" => p.ok,
                "fair" | "serious" => p.warn,
                _ => p.crit,
            };
            line2.push_span(Span::styled(
                format!(" · thermal {thermal}"),
                data.style(color, false),
            ));
        }
        if let Some(pressure) = doc.memory_pressure() {
            line2.push_span(Span::styled(
                format!(" · pressure {pressure}"),
                data.style(
                    if pressure == "normal" { p.muted } else { p.warn },
                    false,
                ),
            ));
        }
        if doc.weights_released() == Some(true) {
            line2.push_span(Span::styled(
                " · weights released (idle)",
                data.style(p.warn, false),
            ));
        } else if doc.weights_restoring() == Some(true) {
            line2.push_span(Span::styled(
                " · restoring weights",
                data.style(p.warn, false),
            ));
        }
    } else if let Some(err) = &data.snap.fetch_error {
        line2.push_span(Span::styled(
            format!(" status unavailable: {err}"),
            data.style(p.warn, false),
        ));
    }
    frame.render_widget(Paragraph::new(vec![line1, line2]), area);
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
    let col_width = ((w.saturating_sub(6)) / 3).max(26);
    let columns: usize = if w >= 96 { 3 } else { 2 };

    let throughput = throughput_lines(data, doc);
    let scheduler = scheduler_lines(data, doc, col_width);
    let memory = memory_lines(data, doc, col_width);

    let mut chosen: Vec<&Vec<Vec<Span>>> = vec![&throughput];
    if columns == 3 {
        chosen.push(&scheduler);
    }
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
                spans.push(Span::raw(" ".repeat(
                    col_width.saturating_sub(text_len).max(2),
                )));
            }
        }
        lines.push(Line::from(spans));
    }
    lines.push(Line::raw(""));
    if let Some(cache) = cache_line(data, doc, w) {
        lines.push(cache);
    }
    frame.render_widget(Paragraph::new(lines), area);
}

fn kv_spans<'a>(data: &UiData, key: &str, value: &str, value_style: Style) -> Vec<Span<'a>> {
    vec![
        Span::styled(format!("{key:<9}"), data.style(data.theme.muted, false)),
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
    if let Some(acc) = doc.draft_acceptance() {
        out.push(kv_spans(
            data,
            "draft",
            &format!("accept {}", formatters::pct(Some(acc * 100.0), 1)),
            data.style(p.label, false),
        ));
    }
    out
}

fn scheduler_lines<'a>(data: &UiData, doc: &StatusDoc, width: usize) -> Vec<Vec<Span<'a>>> {
    let p = data.theme;
    let mut out: Vec<Vec<Span>> = Vec::new();
    out.push(vec![Span::styled("SCHEDULER", data.style(p.label, true))]);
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
    if let (Some(active), Some(capacity)) =
        (doc.connections_active(), doc.connections_capacity())
    {
        out.push(kv_spans(
            data,
            "conn",
            &format!("{active}/{capacity}"),
            data.style(p.label, false),
        ));
    }
    if let Some(limit) = doc.concurrent_request_limit() {
        out.push(kv_spans(
            data,
            "limit",
            &format!("concurrent {limit}"),
            data.style(p.label, false),
        ));
    }
    let _ = width;
    out
}

fn memory_lines<'a>(data: &UiData, doc: &StatusDoc, width: usize) -> Vec<Vec<Span<'a>>> {
    let p = data.theme;
    let mut out: Vec<Vec<Span>> = Vec::new();
    out.push(vec![Span::styled("METAL MEMORY", data.style(p.label, true))]);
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
    out
}

fn cache_line<'a>(data: &UiData, doc: &StatusDoc, width: usize) -> Option<Line<'a>> {
    let p = data.theme;
    if doc.cache_block_hit_rate().is_none() && doc.disk_used_bytes().is_none() {
        return None;
    }
    let mut spans = vec![Span::styled("CACHE   ", data.style(p.label, true))];
    if let Some(block) = doc.cache_block_hit_rate() {
        spans.push(Span::styled(
            format!("prefix {}", formatters::pct(Some(block * 100.0), 1)),
            data.style(p.ok, false),
        ));
    }
    if let Some(token) = doc.cache_token_hit_rate() {
        spans.push(Span::styled(
            format!(" · tokens {}", formatters::pct(Some(token * 100.0), 1)),
            data.style(p.muted, false),
        ));
    }
    if let (Some(reused), Some(prompt)) = (doc.cache_reused_tokens(), doc.cache_prompt_tokens()) {
        spans.push(Span::styled(
            format!(
                " · reused {}/{}",
                formatters::tokens(Some(reused)),
                formatters::tokens(Some(prompt))
            ),
            data.style(p.muted, false),
        ));
    }
    if let (Some(used), Some(limit)) = (doc.disk_used_bytes(), doc.disk_limit_bytes()) {
        if limit > 0.0 {
            spans.push(Span::styled(
                format!(
                    " · disk {}/{}",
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
            ));
            if doc.disk_writes_gated() {
                spans.push(Span::styled(" (writes gated)", data.style(p.crit, true)));
            }
        }
    }
    if let Some(free) = doc.disk_volume_available_bytes() {
        spans.push(Span::styled(
            format!(" · vol {} free", formatters::bytes(Some(free))),
            data.style(p.muted, false),
        ));
    }
    let _ = width;
    Some(Line::from(spans))
}

// MARK: - Sessions

fn render_sessions(frame: &mut Frame, data: &UiData, area: Rect) {
    let p = data.theme;
    let sessions = &data.snap.sessions;
    let connected = sessions.iter().filter(|s| s.connected()).count();

    let title = Line::from(vec![
        Span::styled("SESSIONS", data.style(p.label, true)),
        Span::styled(
            format!(
                "  {} running · {} on this server",
                sessions.len(),
                connected
            ),
            data.style(p.muted, false),
        ),
    ]);
    if area.height < 2 {
        frame.render_widget(Paragraph::new(title), area);
        return;
    }
    let title_area = Rect {
        height: 1,
        ..area
    };
    frame.render_widget(Paragraph::new(title), title_area);

    let mut table_area = Rect {
        y: area.y + 1,
        height: area.height - 1,
        ..area
    };
    if data.expanded && area.height > 3 {
        table_area.height -= 1;
    }

    if sessions.is_empty() {
        let hint = Line::from(Span::styled(
            "  no harness processes — start one with:  splash claude · splash codex · splash opencode",
            data.style(p.muted, false),
        ));
        frame.render_widget(Paragraph::new(hint), table_area);
        return;
    }

    let header = Row::new(vec![
        Cell::from("HARNESS"),
        Cell::from("PID"),
        Cell::from("UP"),
        Cell::from("CONNECTION"),
        Cell::from("DIRECTORY"),
    ])
    .style(data.style(p.muted, false));

    let rows: Vec<Row> = sessions
        .iter()
        .enumerate()
        .map(|(_, s)| {
            let connection = match &s.marker {
                Some(marker) => {
                    // URL markers already carry their port; provider flags
                    // and model markers do not.
                    let port_text = match (s.port, marker.contains(':')) {
                        (Some(port), false) => format!(":{port}"),
                        _ => String::new(),
                    };
                    format!("→ {marker}{port_text}")
                }
                None => "— not connected".to_string(),
            };
            let connection_style = if s.connected() {
                data.style(p.ok, false)
            } else {
                data.style(p.muted, false)
            };
            let directory = match (&s.cwd, &s.branch) {
                (Some(cwd), Some(branch)) => format!("{}  {branch}", shorten_home(cwd)),
                (Some(cwd), None) => shorten_home(cwd),
                _ => String::new(),
            };
            let elapsed: String = s.elapsed.chars().take(10).collect();
            let name_style = if s.connected() {
                data.style(p.accent, false)
            } else {
                data.style(Color::Reset, false)
            };
            Row::new(vec![
                Cell::from(s.harness.name).style(name_style),
                Cell::from(format!("pid {}", s.pid)),
                Cell::from(elapsed),
                Cell::from(connection).style(connection_style),
                Cell::from(directory),
            ])
        })
        .collect();

    let table = Table::new(
        rows,
        [
            Constraint::Length(12),
            Constraint::Length(11),
            Constraint::Length(11),
            Constraint::Length(22),
            Constraint::Min(10),
        ],
    )
    .header(header)
    .row_highlight_style(
        Style::default()
            .bg(p.selected_bg)
            .add_modifier(Modifier::BOLD),
    );
    let mut state =
        TableState::default().with_selected(Some(data.selected.min(sessions.len() - 1)));
    frame.render_stateful_widget(table, table_area, &mut state);

    if data.expanded && area.height > 3 {
        if let Some(s) = sessions.get(data.selected) {
            let cmd_area = Rect {
                y: area.y + area.height - 1,
                height: 1,
                ..area
            };
            let cmd: String = s
                .command
                .chars()
                .take(area.width.saturating_sub(7) as usize)
                .collect();
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    format!("     {cmd}"),
                    data.style(p.muted, false),
                ))),
                cmd_area,
            );
        }
    }
}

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
    let mut lines: Vec<Line> = Vec::new();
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
            if active.is_empty() {
                p.muted
            } else {
                p.ok
            },
            !active.is_empty(),
        ),
    ));
    lines.push(Line::from(title));

    for r in active.iter().take(6) {
        let gen = if r.max_new_tokens > 0 {
            format!(
                " · gen {}/{}",
                formatters::tokens(Some(r.generated_tokens as f64)),
                formatters::tokens(Some(r.max_new_tokens as f64))
            )
        } else {
            format!(" · gen {}", formatters::tokens(Some(r.generated_tokens as f64)))
        };
        lines.push(Line::from(vec![
            Span::styled(
                format!("#{}      ", r.id),
                data.style(p.accent, false),
            ),
            Span::styled(
                format!("{:<9}", r.phase),
                data.style(if r.phase == "decode" { p.ok } else { p.warn }, false),
            ),
            Span::raw(format!("in {}", formatters::tokens(Some(r.prompt_tokens as f64)))),
            Span::styled(gen, data.style(p.muted, false)),
            Span::styled(
                format!(" · age {}", formatters::ms(Some(r.age_ms))),
                data.style(p.muted, false),
            ),
            Span::styled(
                format!(" · {}", r.kv_mode),
                data.style(p.muted, false),
            ),
        ]));
    }

    if !data.snap.log_finished.is_empty() {
        let mut head = vec![Span::styled("  finished", data.style(p.muted, false))];
        if let Some(path) = &data.snap.log_path {
            head.push(Span::styled(
                format!(" (from {})", shorten_home(&path.display().to_string())),
                data.style(p.muted, false),
            ));
        }
        lines.push(Line::from(head));
        for r in data.snap.log_finished.iter().take(4) {
            lines.push(log_request_line(data, r));
        }
    } else if data.snap.log_path.is_none() {
        lines.push(Line::from(Span::styled(
            "  finished: — (no server log; a hand-started server logs to its terminal)",
            data.style(p.muted, false),
        )));
    }

    if let Some(doc) = &data.snap.status {
        lines.push(Line::from(vec![
            Span::styled("  counters", data.style(p.muted, false)),
            Span::styled(
                format!(
                    "  {} submitted · {} done · {} cancelled · {} failed",
                    formatters::int(doc.requests_submitted().map(|v| v as f64)),
                    formatters::int(doc.requests_completed().map(|v| v as f64)),
                    formatters::int(doc.requests_cancelled().map(|v| v as f64)),
                    formatters::int(doc.requests_failed().map(|v| v as f64)),
                ),
                data.style(p.muted, false),
            ),
        ]));
    }
    frame.render_widget(Paragraph::new(lines), area);
}

fn log_request_line<'a>(data: &UiData, r: &LogRequest) -> Line<'a> {
    let p = data.theme;
    let mut spans = vec![
        Span::styled(
            format!("{:<9}", r.request_id.map(|id| format!("#{id}")).unwrap_or_else(|| "#—".to_string())),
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

fn render_events(frame: &mut Frame, data: &UiData, area: Rect) {
    let p = data.theme;
    let text: Vec<String> = data.snap.log_events.iter().map(|e| e.text.clone()).collect();
    let line = Line::from(vec![
        Span::styled("EVENTS  ", data.style(p.label, true)),
        Span::styled(text.join(" · "), data.style(p.muted, false)),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

// MARK: - Harness config

fn render_harness(frame: &mut Frame, data: &UiData, area: Rect) {
    let p = data.theme;
    let mut lines = vec![Line::from(
        Span::styled("HARNESS CONFIG", data.style(p.label, true)),
    )];
    let mut current: Vec<Span> = vec![Span::raw("  ")];
    let mut used = 2usize;
    for (_id, name, state) in &data.snap.harness_states {
        let (entry, style) = match state {
            HarnessConfigState::Connected => (format!("{name} ●"), data.style(p.ok, false)),
            HarnessConfigState::Elsewhere(url) => {
                let short: String = url.chars().take(24).collect();
                let suffix = if url.chars().count() > 24 { "…" } else { "" };
                (format!("{name} ○ {short}{suffix}"), data.style(p.muted, false))
            }
            HarnessConfigState::NotConfigured => (format!("{name} –"), data.style(p.muted, false)),
            HarnessConfigState::Unreadable(_) => (format!("{name} !"), data.style(p.warn, false)),
        };
        if used + entry.chars().count() + 3 > area.width.saturating_sub(2) as usize && used > 2 {
            lines.push(Line::from(std::mem::take(&mut current)));
            current = vec![Span::raw("  ")];
            used = 2;
        }
        let entry_width = entry.chars().count();
        current.push(Span::styled(entry, style));
        current.push(Span::raw("   "));
        used += entry_width + 3;
    }
    if used > 2 {
        lines.push(Line::from(current));
    }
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
    let mut lines: Vec<Line> = Vec::new();
    for row in 0..2.min(area.height as usize) {
        let mut spans: Vec<Span> = Vec::new();
        for col in 0..3 {
            if col > 0 {
                spans.push(Span::raw("  "));
            }
            let Some(s) = data.history.get(row * 3 + col) else {
                continue;
            };
            let cur = s.values.last().copied().flatten();
            let (text, color, frac) = match (s.kind, cur) {
                (SeriesKind::Speed, Some(v)) => {
                    let pk = peak(s.label);
                    let color = if s.label == "DECODE" {
                        p.accent
                    } else {
                        p.ok
                    };
                    (
                        format!("{}/s", formatters::int(Some(v))),
                        color,
                        if pk > 0.0 { Some(v / pk) } else { None },
                    )
                }
                (SeriesKind::Load, Some(v)) => {
                    (formatters::percent(Some(v)), data.level_color(v), Some(v))
                }
                (SeriesKind::Hit, Some(v)) => {
                    (formatters::percent(Some(v)), p.ok, Some(v))
                }
                (_, _) => ("—".to_string(), p.muted, None),
            };
            spans.push(Span::styled(
                format!(
                    "{:<7}{:>8} {}",
                    s.label,
                    text,
                    formatters::bar(frac, 6)
                ),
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
    if area.height < 2 {
        return;
    }
    let sel = data.history_tab.min(data.history.len().saturating_sub(1));

    let mut head: Vec<Span> =
        vec![Span::styled("HISTORY", data.style(p.label, true))];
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
    if let Some(v) = data.history[sel].values.last().copied().flatten() {
        let now = match data.history[sel].kind {
            SeriesKind::Speed => format!("{} tok/s", formatters::int(Some(v))),
            _ => formatters::percent(Some(v)),
        };
        head.push(Span::styled(
            format!("  · now {now}"),
            data.style(p.muted, false),
        ));
    }
    frame.render_widget(
        Paragraph::new(Line::from(head)),
        Rect { height: 1, ..area },
    );

    let bar_h = (area.height - 1) as usize;
    let series = &data.history[sel];
    let cols = area.width as usize;
    let values: Vec<Option<f64>> =
        series.values.iter().rev().take(cols).rev().cloned().collect();
    let (lo, hi) = match series.kind {
        SeriesKind::Load | SeriesKind::Hit => (0.0, 1.0),
        // Speed autoscales to the window's own range: a steady decode
        // with a few percent of jitter would otherwise round to a
        // solid block against a zero-based max.
        SeriesKind::Speed => {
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
        for row in 0..height.min(bar_h) {
            let frac = (row + 1) as f64 / bar_h as f64;
            // Higher tok/s or hit rate is better: invert the
            // thermometer so fast bars end green and slow ones red.
            let quality = match series.kind {
                SeriesKind::Speed | SeriesKind::Hit => 1.0 - frac,
                SeriesKind::Load => frac,
            };
            let style = data.style(data.level_color(quality), false);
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
    for (key, action) in [
        ("q", "quit"),
        ("r", "refresh"),
        ("↑/↓", "select"),
        ("enter", "expand"),
        ("t", "theme"),
        ("tab", "graph"),
        ("?", "help"),
    ] {
        spans.push(Span::styled(key, data.style(p.accent, true)));
        spans.push(Span::styled(format!(" {action}   "), data.style(p.muted, false)));
    }
    if data.snap.port.is_some() {
        let mut right = format!("{}s", formatters::fixed(Some(data.interval), 1));
        if let Some(source) = &data.snap.discovery_source {
            right.push_str(&format!(" · {source}"));
        }
        if let Some(pid) = data.snap.server_pid {
            right.push_str(&format!(" · pid {pid}"));
        }
        let used: usize = spans.iter().map(|s| s.width()).sum();
        let right_width: usize = right.chars().count();
        let gap = (area.width as usize)
            .saturating_sub(used + right_width + 1);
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
        lines.push(Line::from(
            Span::styled("  tried:", data.style(p.label, true)),
        ));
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
    lines.push(Line::from(
        Span::styled("  start one with:", data.style(p.label, true)),
    ));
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
    lines.push(Line::raw(""));
    for (key, action) in [
        ("q", "quit"),
        ("r", "refresh now"),
        ("↑ / ↓", "select a session"),
        ("enter", "expand the selected session's command line"),
        ("t", "cycle theme (default → dracula → light)"),
        ("Tab / ⇧Tab", "pick the history graph shown"),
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
        "(/status), the coding-agent sessions connected to it, and the",
        "requests flowing through. Read-only — it never changes your",
        "server or harness configuration.",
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
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 6))
            .unwrap();
        let snap = Snapshot::default();
        let data = UiData {
            snap: &snap,
            theme: &THEMES[0],
            color: false,
            interval: 1.0,
            selected: 0,
            expanded: false,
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
        };
        term.draw(|frame| render_history(frame, &data, frame.area()))
            .unwrap();
        let buffer = term.backend().buffer().clone();
        let content: String = buffer.content.iter().map(|c| c.symbol()).collect();
        for label in ["DECODE", "PREFILL", "CPU", "GPU", "RAM"] {
            assert!(content.contains(label), "{label} chart missing: {content:?}");
        }
        assert!(
            content.contains("[PREFILL]"),
            "the selected tab is bracketed: {content:?}"
        );
    }

    /// The SYSTEM panel is a 2-row × 3-col table of current values.
    #[test]
    fn test_system_table_renders_cells() {
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(90, 2))
            .unwrap();
        let snap = Snapshot::default();
        let data = UiData {
            snap: &snap,
            theme: &THEMES[0],
            color: false,
            interval: 1.0,
            selected: 0,
            expanded: false,
            help: false,
            attempts: &[],
            history: vec![
                SeriesView { label: "DECODE", kind: SeriesKind::Speed, values: vec![Some(264.0)] },
                SeriesView { label: "PREFILL", kind: SeriesKind::Speed, values: vec![Some(1088.0)] },
                SeriesView { label: "CPU", kind: SeriesKind::Load, values: vec![Some(0.04)] },
                SeriesView { label: "GPU", kind: SeriesKind::Load, values: vec![Some(0.12)] },
                SeriesView { label: "RAM", kind: SeriesKind::Load, values: vec![Some(0.89)] },
                SeriesView { label: "CACHE", kind: SeriesKind::Hit, values: vec![Some(0.99)] },
            ],
            history_tab: 0,
        };
        term.draw(|frame| render_system(frame, &data, frame.area()))
            .unwrap();
        let buffer = term.backend().buffer().clone();
        let content: String = buffer.content.iter().map(|c| c.symbol()).collect();
        for label in ["DECODE", "PREFILL", "CPU", "GPU", "RAM", "CACHE"] {
            assert!(content.contains(label), "{label} cell missing: {content:?}");
        }
        assert!(content.contains("264/s"), "decode value missing: {content:?}");
        assert!(content.contains("99%"), "cache value missing: {content:?}");
    }

    fn layout_fixture() -> Snapshot {
        const FIXTURE: &str = r#"{
          "schema_version": 8,
          "ready": true,
          "maximum_context_tokens": 1048576,
          "memory_pressure": "normal",
          "thermal_state": "nominal",
          "instance": { "id": "abc", "pid": 93793, "model": "unsloth/Qwen4-35B-A3B-GGUF:UD-Q4_K_M", "host": "127.0.0.1", "port": 8000, "started_at": 1796842250.8 },
          "scheduler": { "queued": 0, "prefilling": 1, "decoding": 2, "waiting_resources": 0 },
          "admission": { "waiting": 2, "oldest_wait_ms": 412.0 },
          "requests": { "submitted": 2854, "completed": 2819, "cancelled": 35, "timed_out": 0, "failed": 0 },
          "http": { "requests": { "active": 3, "capacity": 64 }, "connections": { "active": 4, "capacity": 128 } },
          "metrics": {
            "prefill_tokens_per_second": 931.79, "decode_tokens_per_second": 295.17,
            "ttft_ms": { "p50": 100.5, "p95": 200.5 }, "itl_ms": { "p50": 7.6, "p95": 21.6 },
            "draft_acceptance_rate": 0.626,
            "current_decode_batch": { "width": 3, "tokens_per_second": 266.4 },
            "current_prefill_batch": { "width": 2, "tokens_per_second": 931.8 }
          },
          "memory_governor": { "charged_bytes": 40254171136, "limit_bytes": 54549532836, "system_pressure": "normal", "denied_reservations": 6038 },
          "memory_actual": { "allocated_bytes": 29240165376, "peak_bytes": 52386381824 },
          "cache": { "hit_rate": 0.9947, "token_hit_rate": 0.9258, "prompt_tokens": 7784609, "reused_tokens": 7206944 },
          "disk": { "used_bytes": 34359312384, "limit_bytes": 34359738368, "writes_gated": "no", "volume_available_bytes": 132875550720 },
          "kv": { "pages_allocated": 6656, "pages_active": 4200 },
          "state": { "entries": 1406 },
          "weights": { "released": false, "idle_release_seconds": 600 },
          "vision": true,
          "input_modalities": ["text", "image", "pdf"],
          "active_requests": [
            { "id": 2858, "phase": "decode", "priority": "normal", "prompt_tokens": 38, "prompt_processed": 38, "generated_tokens": 961, "max_new_tokens": 3000, "kv_mode": "resident", "age_ms": 3024.7 },
            { "id": 2859, "phase": "prefill", "priority": "normal", "prompt_tokens": 12800, "prompt_processed": 6400, "generated_tokens": 0, "max_new_tokens": 2048, "kv_mode": "paged", "age_ms": 812.2 },
            { "id": 2860, "phase": "decode", "priority": "high", "prompt_tokens": 512, "prompt_processed": 512, "generated_tokens": 120, "max_new_tokens": 1000, "kv_mode": "resident", "age_ms": 1200.0 }
          ]
        }"#;
        let doc = StatusDoc::parse(FIXTURE.as_bytes()).unwrap();
        let catalog = crate::processes::HARNESS_CATALOG;
        let session = |id: &str, pid: i64, marker: Option<&str>, cwd: &str| crate::processes::Session {
            harness: catalog.iter().find(|h| h.id == id).unwrap(),
            pid,
            ppid: 1,
            elapsed: "01:23:45".to_string(),
            command: format!("{id} --model unsloth/Qwen4-35B-A3B-GGUF:UD-Q4_K_M"),
            marker: marker.map(String::from),
            port: marker.map(|_| 8000),
            cwd: Some(cwd.to_string()),
            branch: Some("main".to_string()),
        };
        let mut finished = Vec::new();
        for i in 0..6 {
            finished.push(LogRequest {
                request_id: Some(2800 + i),
                is_started: false,
                clock: Some(format!("09:4{}:00", i)),
                input: Some(1200 + i * 300),
                cached: Some(1100),
                deduplicated: None,
                output: Some(300 + i * 50),
                ttft_seconds: Some(1.2 + i as f64 * 0.1),
                tokens_per_second: Some(290.0 + i as f64),
                tokens_per_cycle: None,
                retried: false,
            });
        }
        Snapshot {
            timestamp: "2026-12-10T12:00:00Z".into(),
            port: Some(8000),
            discovery_source: Some("serve record".into()),
            server_pid: Some(93793),
            status: Some(doc),
            models: vec![],
            fetch_error: None,
            sessions: vec![
                session("claude", 91001, Some("127.0.0.1:8000"), "/Users/dan/src/app"),
                session("codex", 91002, Some("splash"), "/Users/dan/src/other"),
                session("opencode", 91003, None, "/Users/dan/src/third"),
                session("pi", 91004, Some("--provider splash"), "/Users/dan/projects/big"),
            ],
            harness_states: vec![
                ("claude".into(), "Claude Code".into(), HarnessConfigState::Connected),
                ("codex".into(), "Codex".into(), HarnessConfigState::Connected),
                ("opencode".into(), "OpenCode".into(), HarnessConfigState::Elsewhere("http://127.0.0.1:8081/v1".into())),
                ("pi".into(), "pi".into(), HarnessConfigState::NotConfigured),
                ("hermes".into(), "Hermes".into(), HarnessConfigState::NotConfigured),
                ("omp".into(), "omp".into(), HarnessConfigState::NotConfigured),
                ("kilo".into(), "Kilo".into(), HarnessConfigState::NotConfigured),
            ],
            log_path: Some("/Users/dan/Library/Logs/Splash/server.log".into()),
            log_finished: finished,
            log_open: vec![],
            log_events: vec![
                crate::logtail::LogEvent { kind: "ready".into(), text: "Ready · Qwen4-35B-A3B · context 1M · http://127.0.0.1:8000".into(), clock: Some("09:40:00".into()) },
                crate::logtail::LogEvent { kind: "thermal".into(), text: "thermal nominal → fair".into(), clock: Some("09:41:00".into()) },
            ],
            usage: crate::sysmon::Usage { cpu: Some(0.34), gpu: Some(0.72), memory_used: Some(40_000_000_000), memory_total: Some(68_719_476_736) },
        }
    }

    fn layout_history() -> Vec<SeriesView> {
        let series = |label: &'static str, kind: SeriesKind, base: f64, amp: f64| SeriesView {
            label,
            kind,
            values: (0..120)
                .map(|i| Some((base + amp * ((i as f64) * 0.3).sin()).max(0.0)))
                .collect(),
        };
        vec![
            series("DECODE", SeriesKind::Speed, 260.0, 40.0),
            series("PREFILL", SeriesKind::Speed, 900.0, 120.0),
            series("CPU", SeriesKind::Load, 0.34, 0.1),
            series("GPU", SeriesKind::Load, 0.72, 0.1),
            series("RAM", SeriesKind::Load, 0.58, 0.02),
            series("CACHE", SeriesKind::Hit, 0.95, 0.03),
        ]
    }

    #[test]
    fn test_dump_layout() {
        let snap = layout_fixture();
        for (w, h) in [(160u16, 48u16), (120, 40), (100, 30), (80, 24), (70, 20)] {
            let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
            let data = UiData {
                snap: &snap,
                theme: &THEMES[0],
                color: false,
                interval: 1.0,
                selected: 0,
                expanded: false,
                help: false,
                attempts: &[],
                history: layout_history(),
                history_tab: 0,
            };
            term.draw(|frame| render(frame, &data)).unwrap();
            let buffer = term.backend().buffer().clone();
            println!("\n===== {w}x{h} =====");
            for y in 0..h {
                let mut line = String::new();
                for x in 0..w {
                    line.push_str(buffer[(x, y)].symbol());
                }
                println!("{}", line.trim_end());
            }
        }
    }
}
