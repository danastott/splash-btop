//! splash-btop — a terminal monitor for the Splash harness.
//!
//! Like abtop, but for Splash: it watches the local inference server
//! (/status), the coding-agent sessions connected to it, and the requests
//! flowing through — read-only, no keys, no configuration changes.

mod client;
mod config;
mod discovery;
mod formatters;
mod harness;
mod history;
mod http;
mod logtail;
mod procutil;
mod processes;
mod snapshot;
mod status;
mod sysmon;
mod term;
mod ui;

use std::collections::HashMap;
use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::{
    backend::{CrosstermBackend, TestBackend},
    Terminal,
};

use crate::client::ModelInfo;
use crate::discovery::{Attempt, Discovered};
use crate::history::{History, Sample};
use crate::logtail::RequestLog;
use crate::processes::Session;
use crate::snapshot::Snapshot;
use crate::sysmon::{SysMon, Usage};
use crate::ui::{SeriesKind, SeriesView};
use crate::ui::UiData;

static QUIT: AtomicBool = AtomicBool::new(false);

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
    theme: Option<String>,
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
  --theme NAME       default | dracula | light (t cycles at runtime)
  --log PATH         tail this splash server log for request history
  -h, --help         this help
  --version          print the version

keys:
  q quit · r refresh · ↑/↓ select session · enter expand command
  t cycle theme · ? help

discovery order: --port (forces it), $SPLASH_PORT, splash's
serve-<port>.json records, running splash server processes, then common
ports. Read-only: it never changes your server or harness configuration.

config: ~/.config/splash-btop/config.json (port, interval, theme)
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
                    .map_err(|_| "--interval needs seconds ≥ 0.1".to_string())?;
                if interval < 0.1 {
                    return Err("--interval needs seconds ≥ 0.1".to_string());
                }
                o.interval = Some(interval);
            }
            "--once" => o.once = true,
            "--json" => o.json = true,
            "--no-color" => o.no_color = true,
            "--theme" => {
                i += 1;
                o.theme = Some(args.get(i).ok_or("--theme needs a value")?.clone());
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

struct App {
    opts: Options,
    config: config::AppConfig,
    theme: &'static ui::Palette,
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
    last_attempts: Vec<Attempt>,
    sessions: Vec<Session>,
    usage: Usage,
    harness_states: Vec<(String, String, harness::HarnessConfigState)>,
    snap: Snapshot,
    selected: usize,
    expanded: bool,
    help: bool,
    tick_count: u64,
}

impl App {
    fn new(opts: Options) -> App {
        let config = config::load();
        let theme_name = opts
            .theme
            .as_deref()
            .or(config.theme.as_deref())
            .unwrap_or("default");
        let theme = ui::theme_named(theme_name).unwrap_or(&ui::THEMES[0]);
        let interval = opts.interval.or(config.interval).unwrap_or(1.0);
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

        App {
            opts,
            config,
            theme,
            color: !no_color,
            interval,
            forced_port,
            preferred_port,
            sysmon: SysMon::new(),
            history: History::new(120),
            history_tab: 0,
            focus: 0,
            logtail,
            server: None,
            models: Vec::new(),
            fetch_error: None,
            last_attempts: Vec::new(),
            sessions: Vec::new(),
            usage: Usage::default(),
            harness_states: Vec::new(),
            snap: Snapshot::default(),
            selected: 0,
            expanded: false,
            help: false,
            tick_count: 0,
        }
    }

    // MARK: - One tick

    fn tick(&mut self) {
        self.tick_count += 1;

        // 1. Find (or re-find) the server. A failed fetch drops `server`,
        //    so the next tick rediscovers; a forced --port just retries it.
        if self.server.is_none() {
            match discovery::resolve(
                self.forced_port,
                self.preferred_port,
                None,
                None,
                |port| client::fetch_status(port).map_err(|e| e.to_string()),
            ) {
                Ok(found) => {
                    self.server = Some(found);
                    self.fetch_error = None;
                }
                Err(attempts) => {
                    self.last_attempts = attempts;
                    self.server = None;
                }
            }
        }
        if let Some(server) = self.server.take() {
            match client::fetch_status(server.port) {
                Ok(doc) => {
                    let source = server.source.clone();
                    let port = server.port;
                    self.server = Some(Discovered { port, source, doc });
                    // The model list barely changes; read it every tenth
                    // tick (and always once).
                    if self.models.is_empty() || self.tick_count % 10 == 1 {
                        if let Ok(fresh) = client::fetch_models(port) {
                            if !fresh.is_empty() {
                                self.models = fresh;
                            }
                        }
                    }
                    self.fetch_error = None;
                }
                Err(e) => {
                    self.fetch_error = Some(e.to_string());
                    self.server = None;
                }
            }
        }

        // 2. Host load first: the session scan reads per-process CPU and
        // memory from this tick's refresh.
        self.usage = self.sysmon.sample();

        // 3. Harness configuration states, then coding-agent sessions.
        self.harness_states = self
            .server
            .as_ref()
            .map(|s| harness::all_states(&harness::HarnessTarget { port: s.port }, None))
            .unwrap_or_default();
        // Config-file connections (omp's models.yml, pi's models.json,
        // …) point at a port; feed the connected ones to the scan so
        // those harnesses' processes count as connected.
        let config_links: HashMap<String, (String, u16)> = self
            .harness_states
            .iter()
            .filter(|(_, _, state)| matches!(state, harness::HarnessConfigState::Connected))
            .filter_map(|(id, _, _)| {
                self.server.as_ref().map(|s| {
                    (
                        id.clone(),
                        (harness::config_file_label(id).to_string(), s.port),
                    )
                })
            })
            .collect();
        self.sessions = processes::scan(
            &self.sysmon,
            self.server.as_ref().map(|s| s.port),
            self.server.as_ref().and_then(|s| s.doc.served_model()),
            &config_links,
        );

        // 4. The server log, when one exists.
        self.logtail.poll();
        let doc = self.server.as_ref().map(|s| &s.doc);
        let decoding_now = doc.and_then(|d| d.decoding()).unwrap_or(0) > 0;
        let prefilling_now = doc.and_then(|d| d.prefilling()).unwrap_or(0) > 0;
        self.history.push(Sample {
            // Splash Menu Bar's semantics: the live batch speed while
            // the phase runs, nil between phases. The server's smoothed
            // decode_tokens_per_second barely moves and made flat graphs.
            decode_tps: if decoding_now {
                doc.and_then(|d| d.current_decode_tps())
            } else {
                None
            },
            prefill_tps: if prefilling_now {
                doc.and_then(|d| d.current_prefill_tps())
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
                    Some((charged as f64 / limit as f64).clamp(0.0, 1.0))
                } else {
                    None
                }
            }),
        });

        // 5. The snapshot the TUI and --json render from.
        self.snap = self.build_snapshot();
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
            sessions: self.sessions.clone(),
            harness_states: self.harness_states.clone(),
            log_path: self.logtail.source_path().map(|p| p.to_path_buf()),
            log_finished: self.logtail.finished().to_vec(),
            log_open: self.logtail.open(),
            log_events: self.logtail.events().to_vec(),
            usage: self.usage,
        }
    }

    fn ui_data(&self) -> UiData<'_> {
        UiData {
            snap: &self.snap,
            theme: self.theme,
            color: self.color,
            interval: self.interval,
            selected: self.selected.min(self.snap.sessions.len().saturating_sub(1)),
            expanded: self.expanded,
            help: self.help,
            attempts: &self.last_attempts,
            history: vec![
                SeriesView {
                    label: "DECODE",
                    kind: SeriesKind::Speed,
                    values: self.history.values(|s| s.decode_tps),
                },
                SeriesView {
                    label: "PREFILL",
                    kind: SeriesKind::Speed,
                    values: self.history.values(|s| s.prefill_tps),
                },
                SeriesView {
                    label: "CPU",
                    kind: SeriesKind::Load,
                    values: self.history.values(|s| s.cpu),
                },
                SeriesView {
                    label: "GPU",
                    kind: SeriesKind::Load,
                    values: self.history.values(|s| s.gpu),
                },
                SeriesView {
                    label: "RAM",
                    kind: SeriesKind::Load,
                    values: self.history.values(|s| s.ram),
                },
                SeriesView {
                    label: "CACHE",
                    kind: SeriesKind::Hit,
                    values: self.history.values(|s| s.cache_hit),
                },
                SeriesView {
                    label: "TTFT",
                    kind: SeriesKind::Time,
                    values: self.history.values(|s| s.ttft_ms),
                },
                SeriesView {
                    label: "ITL",
                    kind: SeriesKind::Time,
                    values: self.history.values(|s| s.itl_ms),
                },
                SeriesView {
                    label: "QUEUE",
                    kind: SeriesKind::Count,
                    values: self.history.values(|s| s.queue),
                },
                SeriesView {
                    label: "MEM",
                    kind: SeriesKind::Load,
                    values: self.history.values(|s| s.mem_frac),
                },
            ],
            history_tab: self.history_tab,
            focus: self.focus,
        }
    }

    // MARK: - Run

    fn run(&mut self) -> std::io::Result<()> {
        if self.opts.json {
            self.tick();
            let value = self.snap.to_json(env!("CARGO_PKG_VERSION"));
            println!(
                "{}",
                serde_json::to_string_pretty(&value)
                    .unwrap_or_else(|_| "{}".to_string())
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

        // Live TUI.
        term::setup()?;
        install_signal_handlers();
        let result = self.event_loop();
        term::teardown();
        result
    }

    fn print_once(&self) -> std::io::Result<()> {
        let (width, height) = crossterm::terminal::size().unwrap_or((100, 40));
        if std::io::stdout().is_terminal() {
            let mut terminal = Terminal::new(CrosstermBackend::new(std::io::stdout()))?;
            let data = self.ui_data();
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
                        match key.code {
                            KeyCode::Char('q') => return Ok(()),
                            KeyCode::Char('c')
                                if key.modifiers.contains(KeyModifiers::CONTROL) =>
                            {
                                return Ok(());
                            }
                            KeyCode::Char('r') => {
                                last_tick = Instant::now();
                                self.tick();
                                needs_draw = true;
                            }
                            KeyCode::Char('t') => {
                                self.theme = ui::theme_next(self.theme.name);
                                self.config.theme = Some(self.theme.name.to_string());
                                config::save(&self.config);
                                needs_draw = true;
                            }
                            KeyCode::Tab => {
                                // Ten series, see ui_data's history vec.
                                self.history_tab =
                                    (self.history_tab + 1) % ui::HISTORY_SERIES;
                                needs_draw = true;
                            }
                            KeyCode::BackTab => {
                                self.history_tab = (self.history_tab
                                    + ui::HISTORY_SERIES - 1)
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
                            KeyCode::Char('0') => {
                                self.focus = 0;
                                needs_draw = true;
                            }
                            KeyCode::Char('?') => {
                                self.help = !self.help;
                                needs_draw = true;
                            }
                            KeyCode::Esc => {
                                if self.help {
                                    self.help = false;
                                    needs_draw = true;
                                }
                            }
                            KeyCode::Up | KeyCode::Char('k') => {
                                if self.selected > 0 {
                                    self.selected -= 1;
                                    needs_draw = true;
                                }
                            }
                            KeyCode::Down | KeyCode::Char('j') => {
                                if self.selected + 1 < self.sessions.len() {
                                    self.selected += 1;
                                    needs_draw = true;
                                }
                            }
                            KeyCode::Enter => {
                                if !self.sessions.is_empty() {
                                    self.expanded = !self.expanded;
                                    needs_draw = true;
                                }
                            }
                            _ => {}
                        }
                    }
                    Event::Resize(_, _) => needs_draw = true,
                    _ => {}
                }
            }
            if Instant::now() - last_tick >= Duration::from_secs_f64(self.interval) {
                last_tick = Instant::now();
                self.tick();
                needs_draw = true;
            }
            if needs_draw {
                terminal.draw(|frame| {
                    let data = self.ui_data();
                    ui::render(frame, &data);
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
        assert_eq!(opts.theme.as_deref(), Some("dracula"));
    }

    /// Bad flags fail with a message, never a panic or a wrong run.
    #[test]
    fn test_parse_options_rejects_bad() {
        assert!(parse_options(vec!["--port".into(), "0".into()]).is_err());
        assert!(parse_options(vec!["--port".into(), "x".into()]).is_err());
        assert!(parse_options(vec!["--interval".into(), "0.01".into()]).is_err());
        assert!(parse_options(vec!["--nope".into()]).is_err());
        assert!(parse_options(vec!["--port".into()]).is_err());
    }
}
