# splash-btop

[![CI](https://github.com/danastott/splash-btop/actions/workflows/ci.yml/badge.svg)](https://github.com/danastott/splash-btop/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue)](LICENSE)
[![Platform](https://img.shields.io/badge/platform-Apple%20silicon-black.svg)](https://github.com/incoai/splash)

Like [abtop](https://github.com/graykode/abtop), but for the
[Splash](https://github.com/incoai/splash) harness: a terminal monitor
for the local Splash inference server — the same counters Splash Menu
Bar shows, in a terminal.

Inspired by [Splash Menu Bar](https://github.com/danastott/splashmenubar).

It finds the running splash server the same way
[Splash Menu Bar](https://github.com/danastott/splashmenubar) does
(serve records, process scan, port list), reads its `GET /status`,
— every counter the menu bar's gauges, LOAD, TODAY and SERVER
blocks show, tails the server log for finished requests
when one exists, and samples CPU/GPU/memory — all read-only: no keys,
no changes to your server or harness configuration.

Built on Splash Menu Bar's domain logic (ported read-only pieces: the
`/status` subset, the harness config readers, the request-log grammar,
the system sampler) and abtop's top-style layout.

## Screenshots

The dashboard at a normal terminal size — live gauges stacked left,
the selected history chart to their right, the metric panels in a grid
below:

![The dashboard: live gauges, history chart and metric grid](screenshots/dashboard.png)

`Tab` cycles the chart through the thirteen series — the brackets show
the selected one, here GPU:

![The history chart on the GPU series](screenshots/history-gpu.png)

`t` opens the theme picker, which previews each theme live:

![The theme picker over the dashboard, previewing gruvbox-dark](screenshots/theme-picker.png)

monokai:

![The monokai theme](screenshots/theme-monokai.png)

and catppuccin-latte, a light theme:

![The catppuccin-latte theme](screenshots/theme-catppuccin-latte.png)

## Requirements

- macOS 13+ on Apple silicon (Splash's own floor)
- A running splash server — or none at all: it shows a not-found screen
  with discovery details and the `splash serve` hint

## Install

```bash
brew install danastott/tap/splash-btop   # the tap tracks the releases
```

Or from source:

```bash
cargo install --path .       # → ~/.cargo/bin/splash-btop
# or, anywhere on your PATH:
cargo build --release && cp target/release/splash-btop /usr/local/bin/
```

## Usage

```bash
splash-btop                    # live TUI, auto-discovery
splash-btop --port 8090        # force a port (no fallback wandering)
splash-btop --once             # one snapshot, then exit
splash-btop --json             # one JSON snapshot (for scripts)
splash-btop --interval 0.5     # refresh faster
splash-btop --theme dracula    # name | path | list
splash-btop --log ~/path/server.log
splash-btop --no-color
```

### Keys

| Key | Action |
| --- | --- |
| `q` | quit |
| `r` | refresh now |
| `t` | open the theme picker |
| `Tab` / `Shift-Tab` | pick which history graph the bars show |
| `o` | overlay a series on the history chart (GPU → MEM → DECODE → RAM) |
| `1` – `6` | focus the server / requests / events / storage / host / latency pane |
| `space` | pause / resume the display (recording continues underneath) |
| `+` / `-` | zoom the history window (2m → 10m → 1h → 6h) |
| `j` / `k` (or ↑ / ↓) | move the request selection; scroll the events timeline |
| `Enter` | the selected request's detail (requests pane) |
| `0` | back to every panel (clears the selection) |
| `?` / `Esc` | help; Esc also closes the detail |

### Panels

- **Header** — server, port, pid, uptime; the served model, context,
  modalities, ready/thermal/pressure state.
- **Throughput** — prefill and decode tok/s, current
  batch speed, TTFT, ITL and decode-gap percentiles (splash 1.8.1+
  counts the engine's GPU-share pauses among the gaps; splash 1.9.0 adds
  the `--decode-gap` bound beside them when the row has room), total
  output tokens, DFlash2 draft acceptance. splash 1.9.2 removed the batch
  speeds from `/status` (schema 9), so the live decode and prefill speed
  is derived from the change in the server's cumulative token and
  GPU-time counters between two polls; older servers' batch speeds are
  used as before, and the `now` row shows the batch width `(bN)` only
  where the server reports one. A trend arrow rides the TTFT and
  ITL p50s when the recent window turns against them: ↑ for a rise,
  ↓ for a fall — higher TTFT and ITL are worse.
- **Scheduler** — active state (idle/prefilling/decoding),
  queued/prefilling/decoding, admission waits, HTTP and
  connection load, the concurrent-request limit. With splash 1.9.0's up
  to 64 lanes, the limit reads `concurrent 12 of 64` when memory runs
  fewer lanes than configured, and a `fits` row lists how many requests
  memory runs at once at 4K, 16K and 32K contexts (`64×4K 30×16K 12×32K`),
  shown only while it is fewer than the lanes.
- **Metal memory** — the governor's charged bytes against its limit with
  a gauge, allocated/peak, KV pages, recurrent-state entries.
- **Cache & disk** — prefix-cache hit rates, SSD cache use, write gating.
- **Server** — the menu bar's server-side counters: ANE state and
  share, SSD weight reads, event-loop age and tick, weights released /
  restored, and TODAY: today's completed requests and output tokens
  against a persisted baseline of the lifetime counters. splash 1.8.1
  adds the engine's GPU time share (Energy Mode) and strict-thinking
  mode; the panel shows each while it differs from the default.
- **Requests** — live in-flight requests from `/status` (tokens, phase,
  context fill, age), finished requests from the server log when one
  exists — input tokens, cache reuse, output, TTFT, tok/s and tokens per
  cycle in aligned columns, a stalled TTFT flagged in warn — and the
  lifetime counters. `2` focuses the pane; `j`/`k` select a request and
  `Enter` opens every field the server and the log carry for it.
- **Events** — the server log's notable lines (thermal changes, Ready,
  weight loads) as a timeline, newest first, `j`/`k` scrolling it when
  focused — and the AGENTS block: every harness configuration this TUI
  checks, whether it points at this server, another URL, or nothing at
  all.
- **Storage & KV** — KV pages by state with their bytes, the spill
  counters (spilled pages, quota, restore p95), the SSD write budget
  gauge with its gate, deferred time and checksum damage, and the
  image/grammar/draft counters.
- **Latency** — the per-stage latency histograms `/status` carries
  (request, TTFT, queue, output interval, grammar, images, and any
  other stage the server reports) over the last ~60 seconds of
  traffic: the window's count and mean, p50/p95/p99 interpolated
  within the Prometheus-style buckets, and a per-bucket occupancy
  bar. A RATES block under them carries the per-second counter
  rates — requests, errors, output and prompt tokens, SSD
  read/write, weights reads, cache reuse — each an em-dash until its
  counter has two observations to difference. `6` focuses the pane.
- **System** — the current values in a 2-row × 3-col table: DECODE and
  PREFILL tok/s (live batch speed while the phase runs), GPU and CPU,
  RAM and cache hit rate, each column pairing two metrics, each with a
  short gauge; the speed gauges scale against the recent window peak.
- **Host** — the machine's own numbers: per-core CPU bars with the load
  average, RAM and swap gauges (swap only while configured) with the
  GPU, and the server's process tree — the engine child carries the
  real memory and CPU — as a table with its total. `5` focuses the pane.
- **History** — the selected metric as a real-time bar chart, newest
  sample on the right. `+` / `-` zoom the window through 2m, 10m, 1h
  and 6h (default 2m); the chart buckets the window down to its
  columns, keeping the max for speeds, latencies and counts (so
  spikes stay visible) and the mean for loads and hit rates. `space`
  freezes the display — polling and recording continue underneath,
  and resuming jumps back to live. The ring holds six hours of
  samples at the refresh interval (capped at 50k samples) and
  persists to `~/.config/splash-btop/history.json`: saved every
  60 s and on exit, reloaded on the next run behind an honest gap
  for the elapsed time; a changed `--interval` starts the chart
  fresh. `Tab` / `Shift-Tab` tabs through DECODE, PREFILL, GPU, CPU,
  RAM, CACHE, TTFT, ITL, QUEUE, MEM, REQ/s (requests per second),
  SSD W (megabytes written per second) and KV (the share of KV pages
  in use). `o` overlays a second series — GPU, MEM, DECODE or RAM —
  as markers over the bars at their own height, named on the head
  line. GPU utilization is the
  driver's PerformanceStatistics — the figure Activity Monitor's GPU
  history uses — read without privileges.

### Discovery

In order: `--port` (forces it), `$SPLASH_PORT`, splash's
`serve-<port>.json` records under
`~/Library/Application Support/Splash/runtime`, ports named by running
splash server processes (`server.server` / `serve-native`), then a list
of common ports. Every candidate is probed with `/status` until one
answers as splash (the `instance` block check).

### Configuration

`~/.config/splash-btop/config.json`:

```json
{ "port": 8000, "interval": 1.0, "theme": "default" }
```

Flags always win. `t` opens the theme picker; Enter applies a theme and saves it.

### Themes

Fourteen built-ins — `default`, `dracula`, `light`, `nord`,
`gruvbox-dark`, `gruvbox-light`, `solarized-dark`, `solarized-light`,
`tokyo-night`, `onedark`, `catppuccin-mocha`, `catppuccin-latte`,
`monokai` and `tty` (the last follows your terminal's own 16 colors) —
plus anything you add. `--theme list` shows every theme with its
origin; `--theme NAME` picks one by name (case and `_`/`-`
insensitive), `--theme FILE` takes a path to a theme file directly.

`t` opens the picker: each row shows the theme's name, a swatch of its
colors and where it came from (built-in, user or btop). The dashboard
previews the highlighted theme live. `j`/`k` or `↑`/`↓` move (`PgUp`/`PgDn`
jump five, `g`/`G` the ends), `/` filters by name, `Enter` applies and
saves, `Esc` (or `t`/`q`) cancels and restores the previous theme.

Each theme is a set of roles:

| Role | Paints |
| --- | --- |
| `accent` | headlines, the selection, keys |
| `ok` / `warn` / `crit` | status text |
| `muted` | secondary text |
| `label` | titles and values |
| `border` | pane outlines |
| `gauge_low` / `gauge_mid` / `gauge_high` | the gauge and chart's three-band gradient |
| `graph` | chart overlay markers |
| `bg` / `fg` | optional: the background under the whole screen and the default text color |

**Backgrounds.** Themes that set `bg`/`fg` paint the whole screen, so a
light theme reads the same on a dark terminal (and a dark one on a light
terminal). The built-ins paint everything except `default` and `tty`, which
use your terminal's own colors. Painting replaces the terminal's background,
including any transparency or blur. A theme without `bg` — and `--no-color` —
leaves the terminal's colors alone. Imported btop themes paint when they set
`main_bg`.

**Custom JSON themes** live in `~/.config/splash-btop/themes/*.json`.
The six core roles are required; the rest derive from them when absent
(`border` from `muted`, the gauge ends from `ok` and `crit`, the gauge
mid from `warn`, `graph` from `accent`; `bg` and `fg` stay unset). A
same-named file replaces a built-in, and unknown keys are rejected:

```json
{
  "name": "my-theme",
  "accent": "#7dcfff",
  "ok": "#9ece6a",
  "warn": "#e0af68",
  "crit": "#f7768e",
  "muted": "#8a93b8",
  "label": "#7aa2f7",
  "border": "#414868",
  "gauge_low": "#9ece6a",
  "gauge_mid": "#e0af68",
  "gauge_high": "#f7768e",
  "graph": "#bb9af7",
  "bg": "#1a1b26",
  "fg": "#c0caf5"
}
```

Colors are `#rrggbb`, `#rgb`, `#rr` (a gray), `r g b` decimals (0–255
each), ANSI names like `lightred`, or a 0–255 index.

**btop themes** import automatically: `.theme` files in
`~/.config/btop/themes` and btop's system directories
(`/opt/homebrew/share/btop/themes`, `/usr/local/share/btop/themes`,
`/usr/share/btop/themes`) show up under their file name, adding only
names not already taken; a path also works with `--theme`. Each role
takes the first btop key that is set:

| Role | btop keys |
| --- | --- |
| gauge low / mid / high | `cpu_start` / `cpu_mid` / `cpu_end` (fallback `used_*`; mid defaults to the midpoint of low and high) |
| ok / warn / crit | gauge low / mid / high |
| accent | `cpu_box`, `hi_fg`, `proc_misc`, `title` |
| label | `title`, `main_fg` |
| muted | halfway between `inactive_fg` and `main_fg` |
| border | `div_line`, else muted |
| graph | `proc_misc`, `download_mid`, else accent |
| bg / fg | `main_bg` / `main_fg` (an empty `main_bg` keeps the terminal's) |

Theme files that fail to load are skipped and reported by
`--theme list`.

### Alerts

Active alerts replace the theme name at the header's right edge
(`▲ thermal serious · memory 91.0%`, critical first, red for critical and
yellow for warnings) and are listed under `alerts` in `--json`. The rules:
server unreachable (critical), thermal `serious`/`critical`, memory pressure
not `normal`, charged Metal memory near its limit, a queue whose oldest wait
is too long, TTFT p95 over budget, gated disk writes, a slow engine loop
tick, and counters that moved since the last look — denied reservations,
dropped console lines, failed and timed-out requests (held for 30 ticks;
the first reading after startup only sets the baseline). Tune them in the
config; every key is optional:

```json
{ "alerts": { "enabled": true, "bell": false, "ttft_p95_ms": 60000,
              "queue_wait_secs": 30, "loop_tick_ms": 1000,
              "mem_warn": 0.90, "mem_crit": 0.97 } }
```

`bell` rings the terminal bell when a new alert is raised.

## Development

```bash
cargo build             # debug build
cargo test              # unit tests
cargo run -- --once     # one snapshot against the live server
```

## License

Apache-2.0 — see [LICENSE](LICENSE). Includes code ported from
[Splash Menu Bar](https://github.com/danastott/splashmenubar) and
[Splash](https://github.com/incoai/splash) (both Apache-2.0).
