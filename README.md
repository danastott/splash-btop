# splash-btop

Like [abtop](https://github.com/graykode/abtop), but for the
[Splash](https://github.com/incoai/splash) harness: a terminal monitor
for the local Splash inference server and the coding-agent sessions
connected to it.

It finds the running splash server the same way
[Splash Menu Bar](https://github.com/danastott/splashmenubar) does
(serve records, process scan, port list), reads its `GET /status`,
lists the coding-agent sessions pointed at that server, tails the
server log for finished requests
when one exists, and samples CPU/GPU/memory — all read-only: no keys,
no changes to your server or harness configuration.

Built on Splash Menu Bar's domain logic (ported read-only pieces: the
`/status` subset, the harness config readers, the request-log grammar,
the system sampler) and inspired by abtop's sessions monitor.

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
splash-btop --theme dracula    # default | dracula | light
splash-btop --log ~/path/server.log
splash-btop --no-color
```

### Keys

| Key | Action |
| --- | --- |
| `q` | quit |
| `r` | refresh now |
| `↑` / `↓` | select a session |
| `enter` | expand the selected session's command line |
| `t` | cycle theme (saved to the config) |
| `Tab` / `Shift-Tab` | pick which history graph the bars show |
| `1` / `2` / `3` | focus the server / sessions / requests pane |
| `0` | back to every panel |
| `?` / `Esc` | help |

### Panels

- **Header** — server, port, pid, uptime; the served model, context,
  modalities, ready/thermal/pressure state.
- **Throughput** — prefill and decode tok/s, current
  batch speed, TTFT and ITL percentiles, DFlash2 draft acceptance.
- **Scheduler** — queued/prefilling/decoding, admission waits, HTTP and
  connection load, the concurrent-request limit.
- **Metal memory** — the governor's charged bytes against its limit with
  a gauge, allocated/peak, KV pages, recurrent-state entries.
- **Cache & disk** — prefix-cache hit rates, SSD cache use, write gating.
- **Sessions** — only the coding-agent sessions pointed at this server
  (the catalog Splash Menu Bar knows: Claude Code, Codex, pi, omp,
  Hermes, OpenCode, Copilot, Droid, Grok, Kilo, Kimi, Mastra Code,
  Qwen Code), with its CPU, memory, connection marker, working
  directory and git branch; agents on cloud models are not this tool's
  business.
- **Requests** — live in-flight requests from `/status` (tokens, phase,
  age), finished requests from the server log when one exists, and the
  lifetime counters.
- **Harness config** — where each harness's persistent configuration
  points: ● this server, ○ elsewhere, – not configured, ! unreadable.
- **System** — the current values in a 2-row × 3-col table: DECODE and
  PREFILL tok/s (live batch speed while the phase runs), CPU, GPU,
  RAM and cache hit rate, each with a short gauge; the speed gauges
  scale against the recent window peak.
- **History** — the selected metric as a real-time bar chart over the
  last two minutes, newest sample on the right; `Tab` / `Shift-Tab`
  tabs through DECODE, PREFILL, CPU, GPU, RAM and CACHE. GPU
  utilization is the driver's PerformanceStatistics — the figure
  Activity Monitor's GPU history uses — read without privileges.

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

Flags always win. `t` in the TUI cycles the theme and saves it.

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
