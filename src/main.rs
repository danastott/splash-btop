//! splash-btop — a terminal monitor for the Splash harness.
//!
//! Like abtop, but for Splash: it watches the local inference server
//! (/status) — throughput, scheduler, memory, cache and the server's own
//! health counters — read-only, no keys, no configuration changes.

mod alerts;
mod client;
mod config;
mod discovery;
mod formatters;
mod harness;
mod histogram;
mod history;
mod http;
mod logtail;
mod procstats;
mod procutil;
mod rates;
mod snapshot;
mod status;
mod sysmon;
mod term;
mod theme;
mod today;
mod ui;

use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
use ratatui::{
    backend::{CrosstermBackend, TestBackend},
    layout::Rect,
    Terminal,
};

use crate::alerts::AlertState;
use crate::client::ModelInfo;
use crate::discovery::{Attempt, Discovered};
use crate::history::{History, Sample};
use crate::logtail::RequestLog;
use crate::procstats::{ProcSampler, ProcStats};
use crate::snapshot::Snapshot;
use crate::sysmon::{SysMon, Usage};
use crate::today::Today;
use crate::ui::UiData;
use crate::ui::{SeriesKind, SeriesView};

static QUIT: AtomicBool = AtomicBool::new(false);

/// Total budget for one discovery pass's probing: the worst case is this
/// plus one fetch deadline, instead of one deadline per candidate.
const DISCOVERY_BUDGET: Duration = Duration::from_secs(5);

fn install_signal_handlers() {
    // Ctrl-C / SIGTERM set the flag; the event loop notices and restores
    // the terminal on the way out.
    let _ = ctrlc::set_handler(|| QUIT.store(true, Ordering::Relaxed));
}

#[derive(Default)]
struct Options {
    port: Option<u16>,
    interval: Option<f64>,
    once: bool,
    json: bool,
    no_color: bool,
    theme: Option<theme::Palette>,
    /// `--theme list`: print every available theme and exit.
    list_themes: bool,
    log: Option<String>,
    help: bool,
    version: bool,
}

const USAGE: &str = "\
splash-btop — a terminal monitor for the Splash harness

usage: splash-btop [options]

options:
  --port PORT        watch this port instead of discovering one (forces it)
  --interval SEC     refresh interval in seconds (default 1.0)
  --once             print one snapshot and exit
  --json             print one JSON snapshot and exit (for scripts)
  --no-color         disable ANSI color
  --theme NAME|FILE  a theme name, or a .json / btop .theme file; t opens
                    the picker, --theme list shows every available theme
  --log PATH         tail this splash server log for request history
  -h, --help         this help
  --version          print the version

keys:
  q quit · r refresh · t theme picker · Tab graph · o overlay · 1-6 focus ·
  j/k move · Enter details · 0 back · space pause · +/- zoom history ·
  ? help

discovery order: --port (forces it), $SPLASH_PORT, splash's
serve-<port>.json records, running splash server processes, then common
ports. Read-only: it never changes your server or harness configuration.

config: ~/.config/splash-btop/config.json (port, interval, theme)
themes: ~/.config/splash-btop/themes/*.json, btop .theme files (see --theme list)
";

fn parse_options(args: Vec<String>) -> Result<Options, String> {
    let mut o = Options::default();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].clone();
        match arg.as_str() {
            "--port" => {
                i += 1;
                let v = args.get(i).ok_or("--port needs a value")?;
                let port: u16 = v
                    .parse()
                    .map_err(|_| "--port needs a number in 1...65535".to_string())?;
                if port == 0 {
                    return Err("--port needs a number in 1...65535".to_string());
                }
                o.port = Some(port);
            }
            "--interval" => {
                i += 1;
                let v = args.get(i).ok_or("--interval needs a value")?;
                let interval: f64 = v
                    .parse()
                    .map_err(|_| "--interval needs a number in 0.1...86400".to_string())?;
                // NaN and inf compare false against every bound, and 1e300
                // would panic Duration::from_secs_f64 downstream — screen
                // for finite and in-range explicitly.
                if !(interval.is_finite() && (0.1..=86400.0).contains(&interval)) {
                    return Err("--interval needs a number in 0.1...86400".to_string());
                }
                o.interval = Some(interval);
            }
            "--once" => o.once = true,
            "--json" => o.json = true,
            "--no-color" => o.no_color = true,
            "--theme" => {
                i += 1;
                let v = args.get(i).ok_or("--theme needs a value")?;
                if v == "list" {
                    o.list_themes = true;
                } else {
                    // resolve's Err is already the user-facing message.
                    o.theme = Some(theme::resolve(v)?);
                }
            }
            "--log" => {
                i += 1;
                o.log = Some(args.get(i).ok_or("--log needs a value")?.clone());
            }
            "-h" | "--help" => o.help = true,
            "--version" => o.version = true,
            other => return Err(format!("unknown option {other}")),
        }
        i += 1;
    }
    Ok(o)
}

/// The interval the run loop uses: the flag, else the config, else 1.0 —
/// screened, because `Duration::from_secs_f64` panics on negative or
/// non-finite values and 0 would busy-loop the tick at 100% CPU.
fn sanitize_interval(v: Option<f64>) -> f64 {
    v.filter(|v| v.is_finite() && (0.1..=86400.0).contains(v))
        .unwrap_or(1.0)
}

/// The display view captured when `space` paused: the snapshot and the
/// chart series as they were. Polling and recording continue
/// underneath, so the ring keeps moving and may roll past the capture;
/// resuming drops it and jumps to live. The capture is a one-time copy
/// — the live `snap` and ring stay the recording path.
struct Frozen {
    snap: Snapshot,
    history: Vec<SeriesView>,
}

/// What a keypress did while the theme picker was open.
enum PickerOutcome {
    /// The key is not a picker action; nothing changed.
    Idle,
    /// The picker acted — moved, filtered, previewed or cancelled; the
    /// screen may have changed, but nothing persisted.
    Changed,
    /// Enter confirmed the highlighted theme: it is the app's theme now
    /// and the caller persists it.
    Confirmed,
}

struct App {
    opts: Options,
    config: config::AppConfig,
    theme: theme::Palette,
    /// The open theme picker (`t`), if any: it previews themes live as
    /// the highlight moves; Enter confirms, cancel restores.
    picker: Option<theme::Picker>,
    color: bool,
    interval: f64,
    forced_port: Option<u16>,
    preferred_port: Option<u16>,
    sysmon: SysMon,
    history: History,
    history_tab: usize,
    focus: u8,
    logtail: RequestLog,
    server: Option<Discovered>,
    models: Vec<ModelInfo>,
    fetch_error: Option<String>,
    /// Consecutive /status failures while keeping the last-known server.
    fetch_failures: u32,
    /// Tick of the last /v1/models attempt (0 = never tried).
    models_last_attempt: u64,
    /// When the last /status fetch succeeded — the staleness banner's
    /// reference point.
    last_good: Option<Instant>,
    last_attempts: Vec<Attempt>,
    today: Today,
    usage: Usage,
    /// Samples the server's process tree; splash's engine child carries
    /// the real memory and CPU, so the pid alone would understate it.
    proc_sampler: ProcSampler,
    /// The latest tree reading; None while the server is down.
    process: Option<ProcStats>,
    harness_states: Vec<(String, String, harness::HarnessConfigState)>,
    snap: Snapshot,
    /// Alert engine: which alerts are active, and the counter baselines
    /// the delta rules measure against.
    alert_state: AlertState,
    /// Ids raised by the latest tick's evaluate — the bell's trigger.
    alerts_raised: Vec<&'static str>,
    /// Per-second rates of the lifetime counters: the previous tick's
    /// counters live here; the elapsed seconds are passed in, never
    /// read from a clock.
    rate_tracker: rates::RateTracker,
    /// When the rate tracker last observed counters — the elapsed
    /// seconds the next observation divides by.
    last_rates: Option<Instant>,
    /// The latency histograms' windowed rings, one per histogram the
    /// server reports.
    latency: histogram::LatencyWindows,
    today_done: u64,
    today_output: u64,
    help: bool,
    tick_count: u64,
    /// Transient view state the keys drive: pane selection, the requests
    /// pane's selection and overlay, the events pane's scroll, the pause
    /// flag and the chart's zoom window.
    view: ui::ViewState,
    /// The display captured at the pause — see [Frozen].
    frozen: Option<Frozen>,
    /// When the history ring was last persisted (60 s cadence).
    last_save: Instant,
}

impl App {
    fn new(opts: Options) -> App {
        let config = config::load();
        // The flag's palette is already resolved; the config's is a name.
        // `opts` moves into the struct below, so clone what we need out.
        let theme = opts
            .theme
            .clone()
            .or_else(|| theme::find(config.theme.as_deref().unwrap_or("default")))
            .unwrap_or_else(|| theme::THEMES[0].clone());
        let interval = sanitize_interval(opts.interval.or(config.interval));
        let env_port = std::env::var("SPLASH_PORT")
            .ok()
            .and_then(|v| v.parse().ok());
        let no_color = opts.no_color
            || std::env::var("NO_COLOR").is_ok()
            || std::env::var("TERM").as_deref() == Ok("dumb");

        let mut logtail = RequestLog::new();
        if let Some(path) = &opts.log {
            logtail.use_log(std::path::PathBuf::from(path));
        }

        let forced_port = opts.port;
        let preferred_port = if opts.port.is_none() {
            config.port.or(env_port)
        } else {
            None
        };

        // The ring holds six hours at this interval (capped), so the
        // chart's zoom windows have something to show; [Self::seed_history]
        // fills it from the persisted file once the run starts.
        let history = History::new(history::ring_capacity(interval));

        App {
            opts,
            config,
            theme,
            picker: None,
            color: !no_color,
            interval,
            forced_port,
            preferred_port,
            sysmon: SysMon::new(),
            history,
            history_tab: 0,
            focus: 0,
            logtail,
            server: None,
            models: Vec::new(),
            fetch_error: None,
            fetch_failures: 0,
            models_last_attempt: 0,
            last_good: None,
            last_attempts: Vec::new(),
            today: Today::load(),
            usage: Usage::default(),
            proc_sampler: ProcSampler::new(),
            process: None,
            harness_states: Vec::new(),
            snap: Snapshot::default(),
            alert_state: AlertState::new(),
            alerts_raised: Vec::new(),
            rate_tracker: rates::RateTracker::new(),
            last_rates: None,
            latency: histogram::LatencyWindows::new(),
            today_done: 0,
            today_output: 0,
            help: false,
            tick_count: 0,
            view: ui::ViewState::default(),
            frozen: None,
            last_save: Instant::now(),
        }
    }

    /// Seed the ring from the persisted file, best-effort like the
    /// saves: a restart resumes the chart instead of starting empty.
    /// The elapsed time since the save goes in as an honest None gap;
    /// a missing, corrupt or interval-mismatched file seeds nothing.
    fn seed_history(&mut self) {
        let loaded = history::load(self.interval);
        self.history.pad(loaded.gap);
        for sample in loaded.samples {
            self.history.push(sample);
        }
    }

    // MARK: - One tick

    fn tick(&mut self) {
        self.tick_count += 1;

        // 1. Find (or re-find) the server. A transient fetch failure keeps
        //    the last-known server and its doc, so the dashboard degrades
        //    to a staleness banner instead of flipping to not-found; only
        //    MAX_FETCH_FAILURES consecutive failures give up, and then the
        //    next tick runs full discovery again. A forced --port just
        //    retries it.
        const MAX_FETCH_FAILURES: u32 = 5;
        let mut doc_fresh = false;
        if self.server.is_none() {
            match discovery::resolve(
                self.forced_port,
                self.preferred_port,
                None,
                None,
                |port| client::fetch_status(port).map_err(|e| e.to_string()),
                DISCOVERY_BUDGET,
            ) {
                Ok(found) => {
                    // The probe already fetched this port's /status, so
                    // its doc is fresh — no re-fetch of the same port.
                    self.server = Some(found);
                    self.fetch_error = None;
                    self.fetch_failures = 0;
                    self.last_good = Some(Instant::now());
                    doc_fresh = true;
                }
                Err(attempts) => {
                    self.last_attempts = attempts;
                }
            }
        }
        if !doc_fresh {
            if let Some(server) = self.server.take() {
                match client::fetch_status(server.port) {
                    Ok(doc) => {
                        let source = server.source.clone();
                        let port = server.port;
                        self.server = Some(Discovered { port, source, doc });
                        self.fetch_error = None;
                        self.fetch_failures = 0;
                        self.last_good = Some(Instant::now());
                        doc_fresh = true;
                    }
                    Err(e) => {
                        self.fetch_error = Some(e.to_string());
                        self.fetch_failures += 1;
                        if self.fetch_failures >= MAX_FETCH_FAILURES {
                            self.server = None;
                            self.fetch_failures = 0;
                        } else {
                            self.server = Some(server);
                        }
                    }
                }
            }
        }
        if doc_fresh {
            // The model list barely changes: try once, then every tenth
            // tick regardless of outcome — an empty or missing list used
            // to re-fire the fetch on every single tick.
            if self.models_last_attempt == 0
                || self.tick_count.saturating_sub(self.models_last_attempt) >= 10
            {
                self.models_last_attempt = self.tick_count;
                if let Some(port) = self.server.as_ref().map(|s| s.port) {
                    if let Ok(fresh) = client::fetch_models(port) {
                        if !fresh.is_empty() {
                            self.models = fresh;
                        }
                    }
                }
            }
        }

        // 2. Host load for this tick: CPU, GPU and memory.
        self.usage = self.sysmon.sample();

        // The server's process tree: its descendants carry the real
        // memory and CPU, so sample the pid's tree, not just the pid.
        let server_pid = self.server.as_ref().and_then(|s| s.doc.server_pid());
        self.process = self.proc_sampler.sample(server_pid);

        // 3. Harness configuration states, then coding-agent sessions.
        self.harness_states = self
            .server
            .as_ref()
            .map(|s| harness::all_states(&harness::HarnessTarget { port: s.port }, None))
            .unwrap_or_default();
        // 4. Today's request/output counts: splashmenubar persists a daily
        // baseline of splash's lifetime counters so its TODAY block
        // survives restarts; /status carries no date (the server log only
        // since splash 1.9.3), so do the same against a small state file
        // beside the config. Only roll with live counters: rebasing to
        // (0, 0) during an outage would store a zero baseline, and the
        // server's whole lifetime would read as "today" once it returns.
        if let Some(doc) = self.server.as_ref().map(|s| &s.doc) {
            let completed = doc.requests_completed().unwrap_or(0).max(0) as u64;
            let output = doc.decode_output_tokens().unwrap_or(0.0).max(0.0) as u64;
            let (done, out) = self.today.roll(chrono::Local::now(), completed, output);
            self.today_done = done;
            self.today_output = out;
        }

        // 5. The server log, when one exists.
        self.logtail.poll();
        // While a fetch is failing, the kept doc is stale: gap the
        // server-side series instead of charting frozen values as live.
        let doc = if self.fetch_error.is_some() {
            None
        } else {
            self.server.as_ref().map(|s| &s.doc)
        };
        // Per-second rates: the real seconds since the previous
        // observation, passed in — the tracker never reads a clock. A
        // failing fetch carries no fresh counters: the rates read
        // absent and the tracker keeps its baseline for recovery.
        let elapsed = self.last_rates.map(|t| t.elapsed().as_secs_f64());
        self.last_rates = Some(Instant::now());
        let rates = self.rate_tracker.update(doc, elapsed);
        // The latency rings record this tick's histograms; the pane's
        // rows difference each against its own window — about 60 s of
        // ticks at this run's interval.
        self.latency
            .record(doc, (60.0 / self.interval).ceil() as usize);
        let decoding_now = doc.and_then(|d| d.decoding()).unwrap_or(0) > 0;
        let prefilling_now = doc.and_then(|d| d.prefilling()).unwrap_or(0) > 0;
        self.history.push(Sample {
            // Splash Menu Bar's semantics: the live batch speed while
            // the phase runs, nil between phases. The server's smoothed
            // decode_tokens_per_second barely moves and made flat graphs.
            // The live speed comes from the server's batch where it
            // reports one (splash <= 1.9.1) and from the counters
            // otherwise (splash 1.9.2 dropped the batch).
            decode_tps: if decoding_now {
                doc.and_then(|d| crate::rates::live_decode_tps(d, &rates))
            } else {
                None
            },
            prefill_tps: if prefilling_now {
                doc.and_then(|d| crate::rates::live_prefill_tps(d, &rates))
            } else {
                None
            },
            cache_hit: doc.and_then(|d| d.cache_block_hit_rate()),
            gpu: self.usage.gpu,
            cpu: self.usage.cpu,
            ram: self.usage.ram(),
            ttft_ms: doc.and_then(|d| d.ttft_p50_ms()),
            itl_ms: doc.and_then(|d| d.itl_p50_ms()),
            queue: doc.and_then(|d| d.queued()).map(|v| v as f64),
            mem_frac: doc.and_then(|d| {
                let charged = d.charged_bytes()?;
                let limit = d.memory_limit_bytes()?;
                if limit > 0.0 {
                    Some((charged / limit).clamp(0.0, 1.0))
                } else {
                    None
                }
            }),
            req_rate: rates.requests_per_second,
            ssd_write_mbs: rates.ssd_write_mbs,
            kv_frac: doc.and_then(|d| {
                let active = d.kv_pages_active()?;
                let allocated = d.kv_pages_allocated()?;
                if allocated > 0 {
                    Some((active as f64 / allocated as f64).clamp(0.0, 1.0))
                } else {
                    None
                }
            }),
        });

        // 5. The snapshot the TUI and --json render from.
        self.snap = self.build_snapshot();
        // Rates and latency rows ride in the snapshot itself, filled
        // here the way alerts are filled below — build_snapshot leaves
        // them empty.
        self.snap.rates = rates;
        self.snap.latency = self.latency.rows(doc);

        // A request that left both lists — cancelled, or aged past the
        // finished cap — clears its selection and overlay with it, so the
        // selection never points at a row the pane no longer shows.
        if let Some(id) = self.view.request_selected {
            let known = self
                .snap
                .status
                .as_ref()
                .map(|d| d.active_requests().into_iter().any(|r| r.id == id))
                .unwrap_or(false)
                || self
                    .snap
                    .log_finished
                    .iter()
                    .any(|r| r.request_id == Some(id))
                || self.snap.log_open.iter().any(|r| r.request_id == Some(id));
            if !known {
                self.view.request_selected = None;
                self.view.request_detail = false;
            }
        }

        // 6. Alerts over the fresh snapshot: they ride in the snapshot
        //    itself, and the raised ids drive the bell in event_loop.
        let report = self.alert_state.evaluate(&self.snap, &self.config.alerts);
        self.alerts_raised = report.raised;
        self.snap.alerts = report.alerts;
    }

    /// Ring the terminal bell once per tick when the latest evaluate
    /// raised a new alert (config `alerts.bell`).
    fn ring_bell(&self) {
        if self.config.alerts.bell && !self.alerts_raised.is_empty() {
            let _ = std::io::stdout().write_all(b"\x07");
            let _ = std::io::stdout().flush();
        }
    }

    fn build_snapshot(&self) -> Snapshot {
        Snapshot {
            timestamp: chrono::Utc::now().to_rfc3339(),
            port: self.server.as_ref().map(|s| s.port),
            discovery_source: self.server.as_ref().map(|s| s.source.clone()),
            server_pid: self.server.as_ref().and_then(|s| s.doc.server_pid()),
            status: self.server.as_ref().map(|s| s.doc.clone()),
            models: self.models.clone(),
            fetch_error: self.fetch_error.clone(),
            stale_secs: self.last_good.map(|t| t.elapsed().as_secs()),
            today_done: self.today_done,
            today_output: self.today_output,
            harness_states: self.harness_states.clone(),
            log_path: self.logtail.source_path().map(|p| p.to_path_buf()),
            log_finished: self.logtail.finished().to_vec(),
            log_open: self.logtail.open(),
            log_events: self.logtail.events().to_vec(),
            usage: self.usage.clone(),
            process: self.process.clone(),
            // tick() fills these right after building the snapshot:
            // alerts via the alert engine's evaluate(), rates and
            // latency rows from the tick's own observations.
            alerts: Vec::new(),
            rates: rates::Rates::default(),
            latency: Vec::new(),
        }
    }

    /// The chart series for the current zoom window: the newest
    /// `window / interval` samples of the ring, one values vec per
    /// series, in tab order. Pausing captures this; resuming rebuilds
    /// it live.
    fn history_series(&self) -> Vec<SeriesView> {
        let n = (self.view.window.secs() as f64 / self.interval).ceil() as usize;
        let history = &self.history;
        vec![
            SeriesView {
                label: ui::HISTORY_LABELS[0],
                kind: SeriesKind::Speed,
                values: history.values_tail(|s| s.decode_tps, n),
            },
            SeriesView {
                label: ui::HISTORY_LABELS[1],
                kind: SeriesKind::Speed,
                values: history.values_tail(|s| s.prefill_tps, n),
            },
            SeriesView {
                label: ui::HISTORY_LABELS[2],
                kind: SeriesKind::Load,
                values: history.values_tail(|s| s.gpu, n),
            },
            SeriesView {
                label: ui::HISTORY_LABELS[3],
                kind: SeriesKind::Load,
                values: history.values_tail(|s| s.cpu, n),
            },
            SeriesView {
                label: ui::HISTORY_LABELS[4],
                kind: SeriesKind::Load,
                values: history.values_tail(|s| s.ram, n),
            },
            SeriesView {
                label: ui::HISTORY_LABELS[5],
                kind: SeriesKind::Hit,
                values: history.values_tail(|s| s.cache_hit, n),
            },
            SeriesView {
                label: ui::HISTORY_LABELS[6],
                kind: SeriesKind::Time,
                values: history.values_tail(|s| s.ttft_ms, n),
            },
            SeriesView {
                label: ui::HISTORY_LABELS[7],
                kind: SeriesKind::Time,
                values: history.values_tail(|s| s.itl_ms, n),
            },
            SeriesView {
                label: ui::HISTORY_LABELS[8],
                kind: SeriesKind::Count,
                values: history.values_tail(|s| s.queue, n),
            },
            SeriesView {
                label: ui::HISTORY_LABELS[9],
                kind: SeriesKind::Load,
                values: history.values_tail(|s| s.mem_frac, n),
            },
            SeriesView {
                label: ui::HISTORY_LABELS[10],
                kind: SeriesKind::Count,
                values: history.values_tail(|s| s.req_rate, n),
            },
            SeriesView {
                label: ui::HISTORY_LABELS[11],
                kind: SeriesKind::Count,
                values: history.values_tail(|s| s.ssd_write_mbs, n),
            },
            SeriesView {
                label: ui::HISTORY_LABELS[12],
                kind: SeriesKind::Load,
                values: history.values_tail(|s| s.kv_frac, n),
            },
        ]
    }

    /// `space`: freeze or resume the display. Pausing captures the
    /// snapshot and the chart series — a one-time copy; polling and
    /// recording continue underneath. Resuming drops the capture and
    /// jumps to live.
    fn toggle_pause(&mut self) {
        if self.frozen.is_some() {
            self.resume();
        } else {
            let mut snap = self.build_snapshot();
            // build_snapshot() leaves alerts, rates and latency rows for
            // tick() to fill; carry the live ones over so the badge and
            // the figures do not vanish while frozen.
            snap.alerts = self.snap.alerts.clone();
            snap.rates = self.snap.rates;
            snap.latency = self.snap.latency.clone();
            let history = self.history_series();
            self.view.paused = true;
            self.frozen = Some(Frozen { snap, history });
        }
    }

    fn resume(&mut self) {
        self.view.paused = false;
        self.frozen = None;
    }

    fn ui_data(&self) -> UiData<'_> {
        // Paused: render the capture — the display stops changing while
        // the live snapshot and the ring keep recording underneath.
        let frozen = self.frozen.as_ref();
        UiData {
            snap: frozen.map(|f| &f.snap).unwrap_or(&self.snap),
            theme: &self.theme,
            color: self.color,
            interval: self.interval,
            help: self.help,
            attempts: &self.last_attempts,
            history: match frozen {
                Some(f) => f.history.clone(),
                None => self.history_series(),
            },
            history_tab: self.history_tab,
            focus: self.focus,
            view: self.view.clone(),
            picker: self.picker.as_ref(),
        }
    }

    /// The request ids the requests pane walks: active first (as /status
    /// reports them), then finished (newest first), duplicates dropped —
    /// a request can sit in both lists while its Done line lands.
    fn request_ids(&self) -> Vec<i64> {
        let mut ids: Vec<i64> = self
            .snap
            .status
            .as_ref()
            .map(|d| d.active_requests().into_iter().map(|r| r.id).collect())
            .unwrap_or_default();
        for id in self.snap.log_finished.iter().filter_map(|r| r.request_id) {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        ids
    }

    /// j/k (and the arrows) in the focused pane: the requests pane moves
    /// the selection across active-then-finished rows; the events pane
    /// scrolls the timeline. Both clamp at their ends.
    fn move_selection(&mut self, dir: i32) {
        match self.focus {
            2 => {
                let ids = self.request_ids();
                if ids.is_empty() {
                    return;
                }
                let next = match self
                    .view
                    .request_selected
                    .and_then(|id| ids.iter().position(|x| *x == id))
                {
                    Some(i) => {
                        let n = i as i32 + dir;
                        if n < 0 || n as usize >= ids.len() {
                            None
                        } else {
                            Some(n as usize)
                        }
                    }
                    // Nothing selected yet: the first press lands on an
                    // end nearest the direction of travel.
                    None => {
                        if dir > 0 {
                            Some(0)
                        } else {
                            Some(ids.len() - 1)
                        }
                    }
                };
                if let Some(i) = next {
                    self.view.request_selected = Some(ids[i]);
                }
            }
            3 => {
                let len = self.snap.log_events.len() as i32;
                self.view.events_scroll =
                    (self.view.events_scroll as i32 + dir).clamp(0, len) as usize;
            }
            _ => {}
        }
    }

    // MARK: - Theme picker

    /// One keypress while the picker is open: movement and filter edits
    /// preview the highlighted theme live, Enter confirms, cancel
    /// restores. No I/O — the run loop persists a confirmation.
    fn picker_key(&mut self, key: KeyEvent) -> PickerOutcome {
        let filtering = self.picker.as_ref().is_some_and(|p| p.is_filtering());
        // Only unmodified (or Shift-only) characters append to the filter;
        // Ctrl/Alt chords never reach it.
        let printable = key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT;
        match key.code {
            // Up/Down move in both modes; j/k, g and G move only outside
            // filter mode, where printable characters go to the filter.
            KeyCode::Down => self.picker_edit(|p| p.move_by(1)),
            KeyCode::Char('j') if !filtering => self.picker_edit(|p| p.move_by(1)),
            KeyCode::Up => self.picker_edit(|p| p.move_by(-1)),
            KeyCode::Char('k') if !filtering => self.picker_edit(|p| p.move_by(-1)),
            KeyCode::PageDown => self.picker_edit(|p| p.move_by(5)),
            KeyCode::PageUp => self.picker_edit(|p| p.move_by(-5)),
            KeyCode::Home => self.picker_edit(|p| p.first()),
            KeyCode::Char('g') if !filtering => self.picker_edit(|p| p.first()),
            KeyCode::End => self.picker_edit(|p| p.last()),
            KeyCode::Char('G') if !filtering => self.picker_edit(|p| p.last()),
            KeyCode::Char('/') if !filtering => self.picker_edit(|p| p.start_filter()),
            KeyCode::Esc if filtering => {
                // The first Esc clears the filter and leaves filter
                // mode; the picker stays open.
                self.picker_edit(|p| p.cancel_filter())
            }
            KeyCode::Char('t') | KeyCode::Char('q') if !filtering => {
                self.cancel_picker();
                PickerOutcome::Changed
            }
            KeyCode::Esc => {
                self.cancel_picker();
                PickerOutcome::Changed
            }
            KeyCode::Enter => {
                // Confirm on a match; Enter on an empty filtered list
                // cancels, like Esc.
                let confirmed = self.picker.as_ref().and_then(|p| p.highlighted()).cloned();
                match confirmed {
                    Some(p) => {
                        self.theme = p;
                        self.picker = None;
                        PickerOutcome::Confirmed
                    }
                    None => {
                        self.cancel_picker();
                        PickerOutcome::Changed
                    }
                }
            }
            KeyCode::Backspace if filtering => self.picker_edit(|p| p.pop_filter()),
            KeyCode::Char(c) if filtering && printable => self.picker_edit(|p| p.push_filter(c)),
            _ => PickerOutcome::Idle,
        }
    }

    /// Applies a picker edit — a move or a filter change — and previews
    /// the result: every edit deserves a redraw, so the outcome is
    /// always Changed.
    fn picker_edit(&mut self, edit: impl FnOnce(&mut theme::Picker)) -> PickerOutcome {
        if let Some(picker) = self.picker.as_mut() {
            edit(picker);
        }
        self.preview_theme();
        PickerOutcome::Changed
    }

    /// The live preview: the highlighted theme restyles the app as the
    /// picker moves. An empty filter list previews nothing.
    fn preview_theme(&mut self) {
        let highlighted = self.picker.as_ref().and_then(|p| p.highlighted()).cloned();
        if let Some(p) = highlighted {
            self.theme = p;
        }
    }

    /// Cancelling the picker: the theme from before it opened comes
    /// back and the overlay closes. Nothing persists.
    fn cancel_picker(&mut self) {
        let original = self.picker.as_ref().map(|p| p.original()).cloned();
        if let Some(p) = original {
            self.theme = p;
        }
        self.picker = None;
    }

    // MARK: - Run

    fn run(&mut self) -> std::io::Result<()> {
        if self.opts.json {
            self.tick();
            let value = self.snap.to_json(env!("CARGO_PKG_VERSION"));
            println!(
                "{}",
                serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".to_string())
            );
            return Ok(());
        }

        let stdout_tty = std::io::stdout().is_terminal();
        let stdin_tty = std::io::stdin().is_terminal();
        if self.opts.once || !stdout_tty || !stdin_tty {
            if (!stdout_tty || !stdin_tty) && !self.opts.once {
                eprintln!(
                    "splash-btop: not a terminal — printing one snapshot \
                     (use --once or --json explicitly)"
                );
            }
            self.tick();
            return self.print_once();
        }

        // Live TUI. Seed the ring from the persisted file before the
        // first tick: the saved samples land oldest-first behind an
        // honest gap, and this run's samples newest. --once/--json
        // skip both the seed and the save — they are unaffected.
        self.seed_history();
        term::setup()?;
        install_signal_handlers();
        let result = self.event_loop();
        // The final save on every TUI exit path — q, Ctrl-C, and the
        // SIGTERM/SIGINT flag through QUIT — best-effort like the
        // periodic one.
        history::save(&self.history, self.interval);
        term::teardown();
        result
    }

    fn print_once(&self) -> std::io::Result<()> {
        let (width, height) = crossterm::terminal::size().unwrap_or((100, 40));
        if std::io::stdout().is_terminal() {
            let mut terminal = Terminal::new(CrosstermBackend::new(std::io::stdout()))?;
            // The snapshot stays in the shell's scrollback with no
            // alternate screen to restore, so it must not paint the
            // theme's background over the terminal.
            let unpainted = theme::Palette {
                bg: None,
                fg: None,
                ..self.theme.clone()
            };
            let mut data = self.ui_data();
            data.theme = &unpainted;
            terminal.draw(|frame| ui::render(frame, &data))?;
            std::io::stdout().flush()?;
        } else {
            // Plain text through a TestBackend: no ANSI, scripts read it.
            let mut terminal = Terminal::new(TestBackend::new(width, height))?;
            let data = self.ui_data();
            terminal.draw(|frame| ui::render(frame, &data))?;
            let buffer = terminal.backend().buffer().clone();
            let mut out = std::io::stdout();
            for y in 0..height {
                let mut line = String::new();
                for x in 0..width {
                    line.push_str(buffer[(x, y)].symbol());
                }
                writeln!(out, "{}", line.trim_end())?;
            }
        }
        Ok(())
    }

    fn event_loop(&mut self) -> std::io::Result<()> {
        let mut terminal = Terminal::new(CrosstermBackend::new(std::io::stdout()))?;
        let mut last_tick = Instant::now() - Duration::from_secs(10); // tick immediately
                                                                      // Draw only when something changed: a tick, a state-changing key,
                                                                      // or a resize. Idle polls must not cycle the cursor.
        let mut needs_draw = true;
        // The HISTORY head line's rect from the latest draw — the tab
        // strip's hit region for mouse clicks. None until the first draw
        // and in modes without a tab strip (help, focus, not-found).
        let mut history_head: Option<Rect> = None;
        // Size the history ring to the terminal width so the chart's bars
        // span the panel on wide terminals; growth keeps the 120-sample
        // floor and any samples already buffered.
        let (term_width, _) = crossterm::terminal::size().unwrap_or((100, 40));
        self.history.grow(term_width as usize);
        loop {
            if QUIT.load(Ordering::Relaxed) {
                return Ok(());
            }
            let timeout = (last_tick + Duration::from_secs_f64(self.interval))
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(100));
            if event::poll(timeout)? {
                match event::read()? {
                    Event::Key(key) if key.kind == KeyEventKind::Press => {
                        // Ctrl-C quits from anywhere — including with
                        // the picker open, where every other key belongs
                        // to it.
                        if key.code == KeyCode::Char('c')
                            && key.modifiers.contains(KeyModifiers::CONTROL)
                        {
                            return Ok(());
                        }
                        if self.picker.is_some() {
                            // The picker owns every key while open: the
                            // move keys preview the highlighted theme,
                            // Enter confirms and persists, cancel
                            // restores. Normal key handling is skipped —
                            // `?` must not toggle help over the overlay
                            // and `q` must not quit mid-preview.
                            match self.picker_key(key) {
                                PickerOutcome::Confirmed => {
                                    self.config.theme = Some(self.theme.name.to_string());
                                    config::save(&self.config);
                                    needs_draw = true;
                                }
                                PickerOutcome::Changed => needs_draw = true,
                                PickerOutcome::Idle => {}
                            }
                        } else {
                            match key.code {
                                KeyCode::Char('q') => return Ok(()),
                                KeyCode::Char('r') => {
                                    // Refresh — and resume: r jumps a paused
                                    // display back to live like space does.
                                    self.resume();
                                    last_tick = Instant::now();
                                    self.tick();
                                    self.ring_bell();
                                    needs_draw = true;
                                }
                                KeyCode::Char('t') => {
                                    // The picker replaces `t`'s old cycle:
                                    // it closes the help overlay and opens
                                    // on the current theme.
                                    self.help = false;
                                    let entries = theme::all().to_vec();
                                    self.picker = Some(theme::Picker::new(entries, &self.theme));
                                    needs_draw = true;
                                }
                                KeyCode::Char('o') => {
                                    // Cycle the chart overlay: off → GPU →
                                    // MEM → DECODE → RAM → off. The stored
                                    // value is a series index; the cycle
                                    // names the series, so a reorder of the
                                    // tabs cannot strand it.
                                    const CYCLE: [&str; 4] = ["GPU", "MEM", "DECODE", "RAM"];
                                    let next = match self.view.overlay {
                                        None => Some(0),
                                        Some(i) if i + 1 < CYCLE.len() => Some(i + 1),
                                        _ => None,
                                    };
                                    self.view.overlay = next.and_then(|i| {
                                        ui::HISTORY_LABELS.iter().position(|l| *l == CYCLE[i])
                                    });
                                    needs_draw = true;
                                }
                                KeyCode::Tab => {
                                    // Thirteen series, see ui_data's history vec.
                                    self.history_tab = (self.history_tab + 1) % ui::HISTORY_SERIES;
                                    needs_draw = true;
                                }
                                KeyCode::BackTab => {
                                    self.history_tab = (self.history_tab + ui::HISTORY_SERIES - 1)
                                        % ui::HISTORY_SERIES;
                                    needs_draw = true;
                                }
                                KeyCode::Char('1') => {
                                    self.focus = 1;
                                    needs_draw = true;
                                }
                                KeyCode::Char('2') => {
                                    self.focus = 2;
                                    needs_draw = true;
                                }
                                KeyCode::Char('3') => {
                                    self.focus = 3;
                                    needs_draw = true;
                                }
                                KeyCode::Char('4') => {
                                    self.focus = 4;
                                    needs_draw = true;
                                }
                                KeyCode::Char('5') => {
                                    self.focus = 5;
                                    needs_draw = true;
                                }
                                KeyCode::Char('6') => {
                                    self.focus = 6;
                                    needs_draw = true;
                                }
                                KeyCode::Char('j') | KeyCode::Down => {
                                    self.move_selection(1);
                                    needs_draw = true;
                                }
                                KeyCode::Char('k') | KeyCode::Up => {
                                    self.move_selection(-1);
                                    needs_draw = true;
                                }
                                KeyCode::Enter if self.focus == 2 => {
                                    if self.view.request_detail {
                                        self.view.request_detail = false;
                                    } else {
                                        // Opening the detail with nothing
                                        // selected lands on the newest row.
                                        if self.view.request_selected.is_none() {
                                            self.view.request_selected =
                                                self.request_ids().into_iter().next();
                                        }
                                        if self.view.request_selected.is_some() {
                                            self.view.request_detail = true;
                                        }
                                    }
                                    needs_draw = true;
                                }
                                KeyCode::Char('0') => {
                                    self.focus = 0;
                                    self.view.request_selected = None;
                                    self.view.request_detail = false;
                                    self.view.events_scroll = 0;
                                    needs_draw = true;
                                }
                                KeyCode::Char(' ') => {
                                    self.toggle_pause();
                                    needs_draw = true;
                                }
                                // Zoom steps the chart window. While paused
                                // the display is the frozen capture, so the
                                // keys wait: the window applies on resume.
                                KeyCode::Char('+') | KeyCode::Char('=')
                                    if self.frozen.is_none() =>
                                {
                                    self.view.window = self.view.window.zoom_in();
                                    needs_draw = true;
                                }
                                KeyCode::Char('-') | KeyCode::Char('_')
                                    if self.frozen.is_none() =>
                                {
                                    self.view.window = self.view.window.zoom_out();
                                    needs_draw = true;
                                }
                                KeyCode::Char('?') => {
                                    self.help = !self.help;
                                    needs_draw = true;
                                }
                                KeyCode::Esc if self.help => {
                                    self.help = false;
                                    needs_draw = true;
                                }
                                KeyCode::Esc if self.view.request_detail => {
                                    self.view.request_detail = false;
                                    needs_draw = true;
                                }
                                _ => {}
                            }
                        }
                    }
                    Event::Resize(columns, _) => {
                        // Widen the ring to the new terminal width so the
                        // chart keeps spanning after a resize; existing
                        // samples are preserved.
                        self.history.grow(columns as usize);
                        needs_draw = true;
                    }
                    // Only a left-button press on a HISTORY tab acts: it
                    // selects that series. Every other mouse event —
                    // right/middle buttons, drags, scrolls, and clicks
                    // that miss the tabs — is ignored, so a click never
                    // fires a key-action equivalent; with the picker
                    // open, every mouse event is ignored outright.
                    Event::Mouse(mouse)
                        if mouse.kind == MouseEventKind::Down(MouseButton::Left)
                            && self.picker.is_none() =>
                    {
                        if let Some(head) = history_head {
                            if let Some(idx) = ui::history_tab_hit(
                                head,
                                mouse.column,
                                mouse.row,
                                &ui::HISTORY_LABELS,
                                self.history_tab,
                            ) {
                                if idx != self.history_tab {
                                    self.history_tab = idx;
                                    needs_draw = true;
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            if Instant::now() - last_tick >= Duration::from_secs_f64(self.interval) {
                last_tick = Instant::now();
                self.tick();
                self.ring_bell();
                // Paused: the ring records underneath, but the display
                // is the frozen capture — nothing on screen changed, so
                // skip the redraw (and the "updated … ago" tick with
                // it).
                if self.frozen.is_none() {
                    needs_draw = true;
                }
                // Persistence: best-effort save every 60 s of wall
                // time; the final save rides on run()'s exit path.
                if self.last_save.elapsed() >= Duration::from_secs(60) {
                    self.last_save = Instant::now();
                    history::save(&self.history, self.interval);
                }
            }
            if needs_draw {
                let data = self.ui_data();
                terminal.draw(|frame| {
                    history_head = ui::render_capture(frame, &data);
                })?;
                needs_draw = false;
            }
        }
    }
}

fn main() {
    let opts = match parse_options(std::env::args().skip(1).collect()) {
        Ok(opts) => opts,
        Err(e) => {
            eprintln!("splash-btop: {e}");
            std::process::exit(2);
        }
    };
    if opts.help {
        print!("{USAGE}");
        return;
    }
    if opts.version {
        println!("splash-btop {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if opts.list_themes {
        print!("{}", theme::listing());
        for w in theme::warnings() {
            eprintln!("splash-btop: skipped theme {w}");
        }
        return;
    }

    let mut app = App::new(opts);
    if let Err(e) = app.run() {
        term::teardown();
        eprintln!("splash-btop: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Flags parse into the options the run loop consumes.
    #[test]
    fn test_parse_options_flags() {
        let opts = parse_options(vec![
            "--port".into(),
            "8090".into(),
            "--interval".into(),
            "0.5".into(),
            "--once".into(),
            "--json".into(),
            "--theme".into(),
            "dracula".into(),
        ])
        .unwrap();
        assert_eq!(opts.port, Some(8090));
        assert_eq!(opts.interval, Some(0.5));
        assert!(opts.once && opts.json);
        assert_eq!(
            opts.theme.as_ref().map(|p| p.name.as_ref()),
            Some("dracula")
        );
    }

    /// `--theme list` lists instead of selecting; an unknown name fails
    /// with the user-facing message that points at `--theme list`.
    #[test]
    fn test_parse_options_theme_list_and_unknown() {
        let opts = parse_options(vec!["--theme".into(), "list".into()]).unwrap();
        assert!(opts.list_themes);
        assert!(opts.theme.is_none());
        let err = parse_options(vec!["--theme".into(), "no-such-theme".into()])
            .err()
            .expect("an unknown theme must fail");
        assert!(err.contains("--theme list"), "{err}");
    }

    /// Bad flags fail with a message, never a panic or a wrong run.
    #[test]
    fn test_parse_options_rejects_bad() {
        assert!(parse_options(vec!["--port".into(), "0".into()]).is_err());
        assert!(parse_options(vec!["--port".into(), "x".into()]).is_err());
        assert!(parse_options(vec!["--interval".into(), "0.01".into()]).is_err());
        assert!(parse_options(vec!["--interval".into(), "0".into()]).is_err());
        assert!(parse_options(vec!["--interval".into(), "-1".into()]).is_err());
        assert!(parse_options(vec!["--interval".into(), "nan".into()]).is_err());
        assert!(parse_options(vec!["--interval".into(), "inf".into()]).is_err());
        assert!(parse_options(vec!["--interval".into(), "1e300".into()]).is_err());
        assert!(parse_options(vec!["--nope".into()]).is_err());
        assert!(parse_options(vec!["--port".into()]).is_err());
    }

    /// The run-loop interval is screened: bad shapes from either source
    /// (flag or config) fall back to 1.0, never a panic or a busy loop.
    #[test]
    fn test_sanitize_interval() {
        assert_eq!(sanitize_interval(None), 1.0);
        assert_eq!(sanitize_interval(Some(0.5)), 0.5);
        assert_eq!(sanitize_interval(Some(86400.0)), 86400.0);
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1e300] {
            assert_eq!(sanitize_interval(Some(bad)), 1.0, "{bad} must fall back");
        }
    }

    /// The history tab strip cycles in the same kind grouping the
    /// system table stacks: throughput first, then GPU over CPU and
    /// RAM over CACHE.
    #[test]
    fn test_history_tab_order() {
        let app = App::new(parse_options(vec![]).unwrap());
        let data = app.ui_data();
        let labels: Vec<&str> = data.history.iter().map(|s| s.label).collect();
        assert_eq!(
            &labels[..6],
            ["DECODE", "PREFILL", "GPU", "CPU", "RAM", "CACHE"]
        );
        // The rate, disk and KV tabs follow MEM.
        assert_eq!(&labels[10..], ["REQ/s", "SSD W", "KV"]);
        // The tab strip cycles modulo ui::HISTORY_SERIES: a series vec of
        // a different length would make tabs unreachable or mislabelled.
        assert_eq!(data.history.len(), ui::HISTORY_SERIES);
    }

    /// Pause freezes the display — the chart series and the snapshot
    /// stop following the live state — while recording continues
    /// underneath; resuming jumps back to live.
    #[test]
    fn test_pause_freezes_display_keeps_recording() {
        let mut app = App::new(parse_options(vec![]).unwrap());
        app.interval = 1.0;
        app.history.push(Sample {
            decode_tps: Some(111.0),
            ..Default::default()
        });
        app.snap = Snapshot {
            port: Some(8000),
            ..Default::default()
        };
        app.toggle_pause();
        assert!(app.view.paused);
        // Recording continues while the display is frozen.
        app.history.push(Sample {
            decode_tps: Some(222.0),
            ..Default::default()
        });
        app.snap.port = Some(9000);
        let data = app.ui_data();
        assert!(data.view.paused);
        assert_eq!(
            data.history[0].values.last(),
            Some(&Some(111.0)),
            "the chart froze at the pause"
        );
        assert_eq!(
            data.snap.port, None,
            "the snapshot froze: the capture predates the live change"
        );
        // Resume jumps to live.
        app.toggle_pause();
        let data = app.ui_data();
        assert!(!data.view.paused);
        assert_eq!(data.history[0].values.last(), Some(&Some(222.0)));
        assert_eq!(data.snap.port, Some(9000));
    }

    /// The chart series carry the selected zoom window: the newest
    /// `window / interval` samples of the ring, right-aligned at "now",
    /// clamped at the data.
    #[test]
    fn test_window_slices_series() {
        let mut app = App::new(parse_options(vec![]).unwrap());
        app.interval = 1.0;
        for i in 0..300 {
            app.history.push(Sample {
                decode_tps: Some(i as f64),
                ..Default::default()
            });
        }
        // Default window: two minutes at 1 s — the newest 120 samples.
        let data = app.ui_data();
        assert_eq!(data.history[0].values.len(), 120);
        assert_eq!(data.history[0].values.last(), Some(&Some(299.0)));
        // Zooming out widens the slice; a window past the data is
        // clamped at what exists.
        app.view.window = ui::HistoryWindow::OneHour;
        let data = app.ui_data();
        assert_eq!(data.history[0].values.len(), 300);
        assert_eq!(data.history[0].values.first(), Some(&Some(0.0)));
    }

    /// The picker's entries without the machine's user themes: the
    /// tests must not depend on what lives in ~/.config.
    fn builtin_entries() -> Vec<theme::Entry> {
        theme::THEMES
            .iter()
            .map(|p| theme::Entry {
                palette: p.clone(),
                source: theme::Source::Builtin,
            })
            .collect()
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// The picker previews live: moving the highlight restyles the app,
    /// and Esc restores the theme from before it opened.
    #[test]
    fn test_picker_move_previews_esc_restores() {
        let mut app = App::new(parse_options(vec![]).unwrap());
        app.theme = theme::THEMES[0].clone();
        let original = app.theme.name.to_string();
        app.picker = Some(theme::Picker::new(builtin_entries(), &app.theme));
        app.picker_key(key(KeyCode::Down));
        assert_eq!(app.theme.name, theme::THEMES[1].name);
        app.picker_key(key(KeyCode::Esc));
        assert_eq!(app.theme.name, original);
        assert!(app.picker.is_none());
    }

    /// Filtering narrows the list; Enter on a match confirms it — the
    /// theme sticks and the picker closes.
    #[test]
    fn test_picker_filter_enter_confirms() {
        let mut app = App::new(parse_options(vec![]).unwrap());
        app.theme = theme::THEMES[0].clone();
        app.picker = Some(theme::Picker::new(builtin_entries(), &app.theme));
        for c in "/nord".chars() {
            app.picker_key(key(KeyCode::Char(c)));
        }
        assert!(matches!(
            app.picker_key(key(KeyCode::Enter)),
            PickerOutcome::Confirmed
        ));
        assert_eq!(app.theme.name, "nord");
        assert!(app.picker.is_none());
    }

    /// A filter that matches nothing previews nothing: Enter cancels,
    /// restoring the original. Esc in filter mode clears the filter but
    /// keeps the picker open.
    #[test]
    fn test_picker_empty_filter_cancels_esc_leaves_filter_mode() {
        let mut app = App::new(parse_options(vec![]).unwrap());
        app.theme = theme::THEMES[0].clone();
        let original = app.theme.name.to_string();
        app.picker = Some(theme::Picker::new(builtin_entries(), &app.theme));
        for c in "/zzz".chars() {
            app.picker_key(key(KeyCode::Char(c)));
        }
        let outcome = app.picker_key(key(KeyCode::Enter));
        assert!(!matches!(outcome, PickerOutcome::Confirmed));
        assert_eq!(app.theme.name, original);
        assert!(app.picker.is_none());

        // Esc in filter mode: the filter clears, the picker stays open.
        app.picker = Some(theme::Picker::new(builtin_entries(), &app.theme));
        app.picker_key(key(KeyCode::Char('/')));
        app.picker_key(key(KeyCode::Char('z')));
        app.picker_key(key(KeyCode::Esc));
        let picker = app.picker.as_ref().expect("the picker stays open");
        assert_eq!(picker.filter(), "");
        assert!(!picker.is_filtering());
        assert_eq!(app.theme.name, picker.highlighted().unwrap().name);
    }
}
