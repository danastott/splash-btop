# splash-btop — Screen Layout Review

**Scope:** the live TUI (`src/ui.rs`): reading order, information density, accuracy, responsive behaviour, and what should be removed, moved, or added for a btop-like monitor.

**Method:** I rendered the real `render()` with a realistic schema-8 `/status` fixture, sessions, harness states, finished requests, log events, and 120 history samples at five terminal sizes: **160×48, 120×40, 100×30, 80×24, 70×20** (colour off). Findings below are from that output plus the layout code. No live server was needed.

---

## Verdict

The information architecture is right. A Splash monitor should read **server → sessions → requests → configuration → host health → trend**, and that is exactly the order here. The borderless, label-per-section style also suits a btop-like tool better than heavy boxes: it is quieter, denser, and cheaper in cells.

The execution, however, breaks at the sizes people actually use:

- At **80 columns**, columns collide; below **96** the scheduler silently disappears; at **100** the dashboard drops live request data while keeping static configuration.
- At **160 columns**, eight rows sit empty below the history chart.
- At any size, lower panels **reflow vertically every second** as requests come and go.
- The same words ("decode", "prefill") mean **two different rates** in two places.
- A btop-like session list shows **no CPU or memory per session**, which is the single biggest information gap.

Fix the geometry, make the priority order match user value, label the two rate semantics, and add per-session resource use. The result would be a strong, distinctive monitor rather than a wall of server telemetry.

---

## 1. How it flows today

The vertical order is:

1. Header: identity, model, capabilities, readiness, thermal, pressure, weights.
2. Server block: THROUGHPUT + SCHEDULER + METAL MEMORY, then a full-width CACHE line.
3. SESSIONS: the variable-length process list.
4. REQUESTS: active, finished-from-log, counters.
5. EVENTS: a one-line log ticker.
6. HARNESS CONFIG: static per-harness configuration state.
7. SYSTEM: 2×3 current-value table.
8. HISTORY: one selected series as a bar chart.
9. Footer: key hints and refresh/source/pid.

That is a coherent story: **what the server is doing → who is using it → what is in flight → how it is configured → how the host is doing → the trend.** Server-first is the correct choice for this tool; a CPU-first btop layout would bury the reason you opened it.

### Survival by terminal size

| Section | 160×48 | 120×40 | 100×30 | 80×24 | 70×20 |
|---|---|---|---|---|---|
| Header | ✓ | ✓ | ✓ | clipped | clipped |
| Throughput + memory | ✓ | ✓ | ✓ | ✓ (collides) | ✓ (collides) |
| Scheduler | ✓ | ✓ | ✓ | **gone** | **gone** |
| Cache | ✓ | ✓ | ✓ | ✓ (clipped) | ✓ (clipped) |
| Sessions | ✓ | ✓ | ✓ | ✓ | ✓ |
| Requests | ✓ | ✓ | **gone** | **gone** | **gone** |
| Events | ✓ | ✓ | ✓ | **gone** | **gone** |
| Harness config | ✓ | ✓ | clipped | **gone** | **gone** |
| System | ✓ | ✓ | ✓ | **gone** | **gone** |
| History | ✓ | ✓ | ✓ | ✓ | **gone** |
| Footer | ✓ | ✓ | clipped | clipped | clipped |

The keep logic (`src/ui.rs:204–216`) sorts by hard-coded stickiness:

```
sessions 95, server 85, history 84, system 83,
requests 80, events 60, harness 55
```

So at 100×30 the budget is 27 rows; sessions (6) + server (11) + history (4) + system (2) + events (2) + harness (2) fit, and **REQUESTS (10 rows) is dropped**. At 80×24 the budget is 21; sessions + server + history consume it and **SYSTEM is dropped too**.

`README.md:2–4` says the least sticky sections are "system, harness config, events, requests", but the code treats **system as one of the most sticky** and **requests as less sticky than events and harness**. Documentation and behaviour disagree, and the behaviour is the wrong way round for a monitor.

### What works well

- The header is genuinely information-dense and well chosen: server identity, model, context, modalities, readiness, thermal, memory pressure, and weight-release state in two lines.
- Consistent label/value grammar and a consistent em-dash for missing data.
- The gauge colour convention (green → yellow → red) and the speed gauges scaling to the recent window peak are good btop instincts.
- The steady-series mid-band rule in HISTORY (`ui.rs:1193–1199`) is a thoughtful touch; a flat decode graph should mean "unchanged", not "full".
- Session connection markers (`ANTHROPIC_BASE_URL`, `model_providers.splash`, `--provider splash`, …) are the tool's differentiator and are worth the space.
- The harness-config panel complements the running-session list: "configured" and "running now" are different questions.
- The read-only contract is visible in the help text and builds trust.

---

## 2. Geometry and flow problems

### P0 — the two-column server block uses three-column widths

`render_server()` always computes `col_width = (w - 6) / 3` (`ui.rs:394`), then chooses 2 or 3 columns (`ui.rs:395`). At 80 and 70 columns only two columns are drawn, but each is still ~24 cells wide, leaving roughly a third of the screen blank. Worse, the THROUGHPUT rows are ~30 cells long, so they bleed into the METAL MEMORY column:

```
80×24:
ttft     p50 100 ms  p95 200 ms  peak     48.8 GiB
itl      p50 7.6 ms  p95 21.6 ms  kv       6,656 pg (4,200 active)
```

`peak` and `kv` are METAL MEMORY rows being overwritten by the overflowing throughput text. Fix: `col_width = (w - separators) / columns`, and use the actual maximum line width to decide whether 3 columns fit.

### P0 — missing separator after a nine-character key

`kv_spans()` formats keys as `{key:<9}` and appends the value with no space (`ui.rs:434–439`). "admission" is exactly nine characters, so the scheduler row renders:

```
admission2, oldest 412 ms
```

This is visible in every size where the scheduler appears. Use a minimum key field of 10 or an explicit space, and audit the other nine-character labels.

### P1 — the scheduler vanishes below 96 columns instead of stacking

`columns = if w >= 96 { 3 } else { 2 }` (`ui.rs:395`), and when `columns == 2` the scheduler is simply not added (`ui.rs:401–405`). At 80×24 — a very common terminal — queued/prefilling/decoding, admission waits, HTTP load, connection load, and the concurrent-request limit all disappear. These are core to an inference monitor.

Stack the scheduler under throughput at narrow widths, or collapse it to one compact line:

```
sched  q0 · pre1 · dec2 · wait0 · adm2 (412ms) · http 3/64 · conn 4/128 · limit 64
```

A dropped panel should be the last resort, not the first response to width.

### P1 — the drop order drops live data before static data

At 100×30, REQUESTS is dropped while HARNESS CONFIG (static files), EVENTS (a ticker), SYSTEM, and HISTORY survive. At 80×24, SYSTEM is dropped too. For a monitor, the order should be closer to:

```
sessions / server > requests > system > history > harness > events
```

and panels should degrade to a **summary** before disappearing. REQUESTS can become two rows — title + active count + oldest age + counters — at short heights. That is far more useful than an all-or-nothing 10-row panel.

### P1 — fixed heights waste tall screens and starve short ones

- At 160×48, the kept sections total 37 rows in a 45-row budget. The spare 8 rows are placed **after** HISTORY, producing a large blank band above the footer. The chart is the natural elastic element here; let it consume the slack (or give it to sessions/requests).
- `server_h` is hard-coded to 11 whenever status exists (`ui.rs:152–158`). If `now`, `draft`, `admission`, `http`, `conn`, `limit`, or `denied` are absent, the block is still 11 rows high. At 80×24 that can waste 2–3 rows — enough for the compact REQUESTS summary above.
- `events_h = 2` while `render_events()` writes one line, so one row is always blank.
- `harness_height()` (`ui.rs:244–264`) undercounts. It sums `name + 4 + URL` but the renderer also adds a leading indent and three-space separators. At 100×30 the computed height is 2 rows, the renderer needs 3, and the seventh harness is clipped:

```
HARNESS CONFIG
  Claude Code ●   Codex ●   OpenCode ○ http://127.0.0.1:8081/v1   pi –   Hermes –   omp –
                                     (Kilo missing)
```

Fix by simulating the wrap with the same layout rules, or by using `width - 2` and the real entry widths.

### P1 — the dashboard reflows every second

`requests_h` changes with the number of active requests (0–6) and whether finished requests exist; `events_h` toggles between 0 and 2. Because the layout is a single vertical stack, every change shifts EVENTS, HARNESS CONFIG, SYSTEM, and HISTORY up or down. A chart that jumps vertically while you are reading it is worse than a slightly less efficient use of rows.

Fix by anchoring the bottom band (SYSTEM + HISTORY) to the bottom, or by reserving stable heights for REQUESTS/EVENTS and letting a spacer absorb the difference. btop keeps its graph and process panes fixed; this should too.

### P2 — header and footer are not responsive

At 80×24 the second header line is cut mid-word (`…   rea`), and the right-aligned theme/interval disappears. At 100 columns the footer's right side (interval, source, pid) disappears; at 70 the key hints themselves are cut after `tab graph`, hiding `? help`. Nothing uses an ellipsis or a priority order.

Give the header and footer explicit priority tiers: at narrow widths keep `q quit · r refresh · ? help`, drop the rest into help; truncate model/path cells with `…` rather than hard clipping.

### P2 — duplicate chrome

`pid` appears in the header and footer; `interval` appears in the header right and footer right; the theme name appears in the header right while `t theme` is also in the footer. This is harmless at 160 columns and costly at 80. Pick one home per datum; use the freed space for **freshness** (`updated 0.3s ago`) instead.

### P2 — selected-row colour ignores `--no-color`

`render_sessions()` sets `row_highlight_style(Style::default().bg(p.selected_bg).add_modifier(BOLD))` unconditionally (`ui.rs:817–821`). `data.style()` respects `self.color`, but this style does not, so `--no-color` still emits a background colour. In no-colour mode use reverse video or bold only.

---

## 3. Is the information sufficient, accurate, and adequate?

### Coverage map

| Area | Available in data | Rendered | Verdict |
|---|---|---|---|
| Server identity | pid, port, host, schema, uptime, model, context, modalities, ready, thermal, pressure, weights | almost all | Sufficient. Trim `schema`, redundant `vision`, hard-coded host. |
| Throughput | avg prefill/decode, live batch, TTFT/ITL p50/p95, draft acceptance | almost all | Good. Label avg vs live; add live prefill. |
| Scheduler | queued, prefilling, decoding, waiting, admission, HTTP, connections, limit | almost all | Good, but disappears <96 columns. |
| Metal memory | charged/limit, headroom, allocated, peak, current, physical, device, denied | charged/limit/alloc/peak/KV/state/denied | Good. Headroom/current/device unused; consider headroom. |
| Cache/disk | block and token hit rate, prompt/reused, KV-disk hits, used/limit/volume, writes gated, written last hour | most | Good. Add write rate; distinguish "prefix" from "tokens". |
| Requests | active phase/tokens/processed/generated/max/age/KV/priority; counters incl. timed-out; log open/finished | most | **Prompt progress, priority, and timed-out are missing.** |
| Sessions | harness, pid, ppid, uptime, command, marker/port, cwd, branch | most | **No CPU or RSS.** This is the btop gap. |
| Harness config | 7 readers, four states | all | Good. Add a glyph legend. |
| System | CPU, GPU, RAM, cache, live decode/prefill | all | Good. Fixed 3-column table overflows below ~72 columns. |
| History | 6 series | 6 | Add TTFT/ITL/queue/memory trend; label the window and scale. |
| Models | id, context, vision, modalities, reasoning efforts/default | **none** | Fetched every 10 ticks but never shown. Surface it or stop fetching. |

### The most important omissions

1. **Per-session CPU and memory.** A btop-like session list should answer "which agent is busy?" Today it shows PID, uptime, connection, directory, and branch, but no CPU%, RSS, or request correlation. `sysinfo` is already a dependency and the process list is already scanned. Add `CPU%` and `MEM` columns with a responsive priority: `HARNESS · CPU · MEM · CONNECTION · DIRECTORY · PID · UP`. At 80 columns, drop `UP` and `DIRECTORY` first.
2. **Prefill progress.** `prompt_processed` is parsed (`status.rs:207`) but unused. A prefill request currently reads `gen 0/2.0K`, which is the least useful number while prefill runs. Show `prefill 6.4K/12.8K`, then `gen 0/2.0K` once decoding starts.
3. **Timed-out counter.** `requests.timed_out` exists but the counters line omits it. If `submitted = completed + cancelled + timed_out + failed`, omitting one makes the arithmetic look wrong. Add it, or use a compact five-number form.
4. **Latency and queue trends.** HISTORY covers DECODE, PREFILL, CPU, GPU, RAM, CACHE. TTFT p50, ITL p50, queue depth, and charged memory are exactly the series an inference operator wants to see move. Extend `History::Sample`; if eight or ten tabs crowd the strip, abbreviate or show the selected tab plus a count.
5. **Staleness and last-known state.** `snapshot.timestamp` exists but the UI never says how fresh it is. A monitor needs an "updated 0.3s ago" cue, and a failed fetch should not look identical to a healthy one.
6. **Request priority.** `ActiveRequest.priority` is parsed but unrendered. For scheduler diagnosis, a non-normal priority is worth a few characters.
7. **Disk write rate / transport state.** `disk.written_last_hour_bytes` and `transport.ready/stopped` are available. The former matters for SSD-cache health; the latter matters when the engine is down but `/status` still answers.

### Accuracy and clarity problems

| Display | Problem | Recommendation |
|---|---|---|
| `decode 295 tok/s` in THROUGHPUT vs `DECODE 223/s` in SYSTEM/HISTORY | Same word, two meanings: the top is the server's smoothed metric, the bottom is the live batch rate. On one screen they disagree. | Label them `avg` and `now` (or `server` and `live`); use the same term in all three places. |
| `admission2, oldest 412 ms` | Missing separator after a 9-character key. | Key width ≥10, or explicit space. |
| `counters 2,854 submitted · 2,819 done · 35 cancelled · 0 failed` | `timed_out` omitted; numbers may not add up. | Add `timed out`, or show raw totals. |
| `HISTORY … last two minutes` (README/help) | The buffer is 120 **samples**, not seconds. At `--interval 0.5` it is one minute; at `2.0` it is four. | Label the actual window (`2m` at 1s) or size the ring from the interval. |
| `→ --provider splash:8000` | A port is appended to a flag that does not carry one; the string is also truncated without an ellipsis. | Normalise markers: `provider splash`, `splash-8000`, `127.0.0.1:8000`, `model`, `SPLASH_API_KEY`; keep the raw string in the expanded command line. |
| `denied reservations 6,038` | Reads like a current condition; it is a lifetime counter. | `denied 6,038 (total)` or move beside counters. |
| `CACHE prefix 99.5% · tokens 92.6%` and SYSTEM `CACHE 92%` | "CACHE" is ambiguous; prefix hit rate and token hit rate differ. | Name the series (`prefix hit`, `token hit`) consistently. |
| `limit concurrent 64` | Awkward label. | `limit 64` or `concurrent 64`. |
| Bar chart at startup | Samples are drawn from the left, so with fewer samples than columns the newest value is not at the right edge, contradicting "newest sample on the right". | Left-pad with `None` so the right edge is always "now". |
| Speed chart | Autoscaled to the window min/max with no scale cue; a 4/6-char bar is meaningless without the peak. | Add `peak 300/s` and a `2m` window label; optionally a faint max line. |
| Header `splash @ 127.0.0.1:8000` | Hard-coded probe host; `instance.host` (`bind_host`) is ignored. | Use the status host if you mean "where it listens", or label it "probe". |
| `schema 8` | Support detail, not runtime information. | Move to help/footer or a debug line. |
| `vision · text+image+pdf` | Redundant when `image` is already in the modality list. | Show `vision` only when modalities are absent. |
| `formatters::int` uses `trunc()` | 99.9 tok/s displays as 99. | Round rather than truncate for rates. |

### Freshness and failure behaviour

The current failure path is too aggressive. When a fetch fails, `tick()` clears `self.server` (`main.rs:263–267`), so `snap.port` becomes `None` and `render()` switches to the **not-found screen** (`ui.rs:140–144`). A transient 2.5-second timeout therefore replaces the entire dashboard with "no Splash server found" and a start command. For a monitor, that is jarring and loses the last-known values.

Recommended behaviour:

- Keep the last successful `StatusDoc` and render it with a dim `offline · last update 4s ago` banner.
- Use the not-found screen only when no server has ever been found, or after a longer grace period.
- Add a freshness indicator to the header/footer in all states: `updated 0.3s ago`, `stale 6s`, `offline`.
- On the not-found screen, still show running harness processes (the scan works without a server) so the user can see agents that are up but unconnected.

---

## 4. Remove, relocate, add

### Remove

| Element | Why |
|---|---|
| `pid` from the header or footer (keep one) | Duplicated on one screen; costs scarce width. |
| `interval` from the header or footer (keep one) | Duplicated; the footer already has `1.0s`. |
| Theme name from the header | Belongs in help/footer; rarely needed at a glance. |
| `schema 8` | Support metadata, not monitoring data. |
| `vision` when modalities already include an image modality | Redundant. |
| `pid` prefix inside the PID cell | The column header already says PID. |
| The standalone EVENTS panel (or make it transient) | It duplicates header state and consumes 2 rows to show one line. Fold the latest event into the header or a one-line ticker. |
| The full log path line under "finished" | Move to footer/help; keep the finished count in the panel title. |
| 4 rows of finished requests | Keep 1–2 and a count; active requests deserve the rows. |

### Relocate

| Element | Move to |
|---|---|
| REQUESTS | Above SESSIONS, or at least raise its stickiness above SYSTEM/HISTORY/EVENTS/HARNESS. Degrade to a 2-row summary at short heights. |
| SYSTEM + HISTORY | Treat as one bottom band and pin it to the bottom; let a spacer absorb height changes above. |
| CACHE | Into the server block's third column, or remove the blank spacer row; it is currently a full-width line costing 2 rows. |
| Scheduler (narrow widths) | Stack under throughput as a compact line instead of disappearing. |
| Theme / interval | One of them to the footer; use the other slot for freshness. |
| Harness config | Keep as a low-priority compact line, or move to help/secondary view; add the glyph legend to help. |
| History tabs | Right-align or abbreviate when the strip exceeds the width; always keep the selected series visible. |

### Add

| Element | Why |
|---|---|
| Per-session **CPU%** and **RSS** | The core btop-like question: which agent is actually working. |
| **Prefill progress** (`processed/total`) | The current `gen 0/2.0K` is the wrong progress signal during prefill. |
| **timed_out** in counters | Completes the request accounting. |
| **TTFT / ITL / queue / charged-memory** history tabs | Latency and queueing trends are the reason to watch an inference server. |
| **Freshness / staleness** indicator | Trust: is this frame live, stale, or offline? |
| **Responsive header/footer** with ellipsis and priority tiers | Prevent mid-word clipping and disappearing hints. |
| **Harness glyph legend** (`● here  ○ elsewhere  – none  ! unreadable`) | The panel is unreadable without the README; put the legend in help or the panel title. |
| **"showing 12 of N"** when sessions are capped | The title shows the total, but not that the list is scrollable/capped. |
| **Ellipsis truncation** for connection/directory/model cells | Hard clipping hides which server or path a row refers to. |
| Optional: **server process CPU/RSS** in the header | The splash process itself is currently only a pid. |
| Optional: **request-rate / tokens-per-second** history | Useful for capacity and load-shape questions. |

---

## 5. Suggested target layouts

### Wide (≥120 columns)

Keep the server-first story, but stop leaving the bottom third empty and give the eye anchors:

```text
splash @ :8000 · model · ready · thermal · pressure · updated 0.2s
THROUGHPUT              SCHEDULER               METAL MEMORY
avg / now / TTFT / ITL  queued/decoding/admission  charged/limit + bar
CACHE  prefix · tokens · disk · writes gated

SESSIONS  N running · M on this server
HARNESS   CPU   MEM   CONNECTION        DIRECTORY / BRANCH
...

REQUESTS  K active  · oldest 3.0s  · 2,854 submitted / 2,819 done
#id  phase  in  gen  age  kv  [priority]
... last 1–2 finished ...

SYSTEM   DECODE  PREFILL  CPU
         GPU     RAM      CACHE
HISTORY  [DECODE] [TTFT] [ITL] [QUEUE] [GPU] [RAM] [MEM]   peak 300/s · 2m
<chart grows to fill remaining height>
footer: q quit · r refresh · ? help            theme · 1.0s · source · updated
```

At ≥140 columns, consider a two-column dashboard: server metrics on the left; sessions/requests on the right; SYSTEM + HISTORY across the bottom. The current full-width bands leave a lot of unused space to the right of short session rows.

### Narrow (80×24)

This is the size that matters most and where the current design loses the most:

```text
header (2 rows, compact; drop schema/theme, ellipsis the model)
THROUGHPUT | MEMORY          (2 columns at full width, no bleeding)
sched  q0 · pre1 · dec2 · wait0 · adm2 (412ms) · http 3/64 · conn 4/128
CACHE  prefix 99.5% · tokens 92.6% · disk 32/32 GiB
SESSIONS  N running · M connected
HARNESS  CPU   MEM   CONNECTION       (drop UP/PID/DIR first)
...
REQUESTS  K active · oldest 3.0s · 2,854 sub / 2,819 done   (summary)
SYSTEM    DECODE/PREFILL/CPU  GPU/RAM/CACHE   (2 columns if <72)
HISTORY   [DECODE] ... · now 223 tok/s · 2m
<chart>
footer: q quit · r refresh · ? help
```

The key moves are: **stack the scheduler, summarize requests, compress the server block, and drop directory/uptime before dropping whole panels.** If even that does not fit, add a focus mode: `1/2/3` switches the main pane between Server, Sessions, and Requests, like btop's process view, while the header stays constant.

### On borders

Do not add boxes by default. The current whitespace-and-label style is readable and saves two rows and two columns per panel. If grouping needs strengthening, use a single separator line or a subtle background tint, not full borders.

### On colour

The `muted` default (`#565F89`) is used for units, counters, directory paths, and footer action labels. On a dark terminal that is roughly 3:1 contrast — below comfortable reading for small text. Raise it to ~`#8A93B8` (or reserve the current muted for truly tertiary details) and keep the brighter `label` colour for values that matter.

---

## 6. Prioritised backlog

### P0 — visible bugs / correctness

1. `col_width` must divide by the **number of columns actually drawn**; re-check the 3-column threshold against real line widths.
2. Fix the 9-character key spacing (`admission2`).
3. Fix `harness_height()` so the last harness is not clipped at 100 columns.
4. Make `--no-color` suppress the selected-row background.

### P1 — flow and responsive behaviour

5. Reorder stickiness: sessions/server > requests > system > history > harness > events; update README to match.
6. Degrade REQUESTS to a 2-row summary instead of dropping it.
7. Stack the scheduler at <96 columns; never silently drop it.
8. Pin the bottom band (SYSTEM + HISTORY) or fix pane heights so the dashboard does not reflow each tick.
9. Make HISTORY elastic on tall terminals; remove the 8-row blank band.
10. Make `server_h` content-driven; remove the events blank row.
11. Responsive header/footer with ellipsis and priority tiers.

### P2 — information and accuracy

12. Add per-session CPU% and RSS; define responsive column priorities.
13. Add prefill progress, request priority, and timed-out.
14. Label smoothed vs live decode/prefill consistently.
15. Add TTFT/ITL/queue/charged-memory history series; label the window and peak.
16. Add freshness/staleness; keep last-known data on fetch failure.
17. Normalise session connection markers; add ellipsis to table cells.
18. Surface or remove `/v1/models` data (reasoning efforts/default); it is currently fetched and unused.

### P3 — polish

19. Remove duplicate pid/interval/theme; move schema/vision to help or conditional display.
20. Add the harness glyph legend to help; document the history semantics there.
21. Improve labels (`denied (total)`, `limit 64`, `prefix hit`/`token hit`).
22. Right-align history samples so the newest is always at the right edge.
23. Consider a focus mode (`1/2/3`) for narrow terminals.
24. Consider a two-column dashboard at ≥140 columns.

---

## Bottom line

- **Does it flow?** The story is right and the server-first reading order is correct, but the geometry does not survive 80–100 columns, the drop order sacrifices live data for static data, and the lower half reflows every second. Fix those and the flow is good.
- **Is the information sufficient, accurate, adequate?** The server side is unusually complete. It is **not yet adequate as a btop-like session monitor** because sessions have no CPU/RSS, prefill progress is hidden, and the two decode/prefill rates are ambiguous. A handful of display bugs (`admission2`, missing `timed_out`, clipped harness) undercut trust in otherwise good data.
- **Remove / relocate / add?** Remove duplicated chrome, the standalone EVENTS section, the full log path, and most finished-request rows. Relocate REQUESTS above the static panels, CACHE into the server block, and SYSTEM+HISTORY into a pinned bottom band. Add per-session CPU/RSS, prefill progress, timed-out, latency/queue/memory trends, freshness/staleness, and responsive header/footer behaviour.
