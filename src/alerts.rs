//! The alert engine: each tick turns a [`Snapshot`] into the list of
//! active alerts the TUI renders and `--json` reports.
//!
//! Every rule reads optional fields — a field splash drops or retypes
//! never alerts, it just stays quiet. Most rules are stateless; the
//! counter-delta rules (`denied`, `dropped`, `failed`, `timed_out`)
//! are not, because splash's counters are lifetime totals: an alert
//! means "the counter moved since the last look", not "the counter is
//! above some level". A counter's first observation only records a
//! baseline (startup totals are history, not an alert), a counter that
//! goes down — a server restart — re-baselines silently, and a raised
//! alert is held for [`HOLD_TICKS`] evaluations so one blip does not
//! flicker, re-armed by any further increase.
//!
//! Everything here is deterministic: no wall clock, only what the
//! snapshot and the config carry, so tests can pin every transition.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::snapshot::Snapshot;
use crate::status::StatusDoc;

/// How a rule rates its finding. Derived `Ord` gives Warn < Crit, which
/// is what the report's "Crit first" sort keys on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Warn,
    Crit,
}

impl Severity {
    pub fn as_str(&self) -> &'static str {
        match self {
            Severity::Warn => "warn",
            Severity::Crit => "crit",
        }
    }
}

/// One active alert. The `id` is a stable literal: the `raised` list,
/// the bell, and any future alert history all key on it.
#[derive(Debug, Clone, PartialEq)]
pub struct Alert {
    pub id: &'static str,
    pub severity: Severity,
    pub message: String,
}

/// The `alerts` block of the config. `#[serde(default)]` on the struct
/// makes every field optional in the file, so a partial block — or a
/// config written before alerts existed — loads with the rest at their
/// defaults.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AlertConfig {
    /// Master switch: when false, evaluate() returns an empty report.
    pub enabled: bool,
    /// Ring the terminal bell when a NEW alert is raised.
    pub bell: bool,
    /// p95 time-to-first-token above this many milliseconds is slow.
    pub ttft_p95_ms: f64,
    /// Oldest admission wait above this many seconds, while work is
    /// queued or waiting, is slow.
    pub queue_wait_secs: f64,
    /// Engine loop max tick above this many milliseconds is slow.
    pub loop_tick_ms: f64,
    /// Charged/limit fraction at or above which memory warns.
    pub mem_warn: f64,
    /// Charged/limit fraction at or above which memory is critical.
    pub mem_crit: f64,
}

impl Default for AlertConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            bell: false,
            ttft_p95_ms: 60_000.0,
            queue_wait_secs: 30.0,
            loop_tick_ms: 1_000.0,
            mem_warn: 0.90,
            mem_crit: 0.97,
        }
    }
}

/// One evaluate()'s output: the active alerts, Crit first then by id,
/// and the ids that were NOT active on the previous evaluate() — the
/// bell rings on those, once per tick.
pub struct AlertReport {
    pub alerts: Vec<Alert>,
    pub raised: Vec<&'static str>,
}

/// A counter-delta rule holds its alert this many evaluations after the
/// increase that raised it; a further increase re-arms the hold.
const HOLD_TICKS: u32 = 30;

/// Baseline bookkeeping for one counter-delta rule.
struct Counter {
    /// Last seen value: increases are measured against it.
    baseline: i64,
    /// Evaluations the alert is still held for after the raise.
    held: u32,
}

/// Advances one counter-delta rule and reports whether its alert is
/// active this evaluation.
///
/// - Missing field: never alerts, and leaves the baseline alone.
/// - First observation: records a baseline only — startup lifetime
///   totals are not alerts.
/// - Decrease (server restart): re-baselines silently.
/// - Increase: alerts, and re-arms the hold.
/// - Unchanged: the alert stays active while the hold has not expired.
fn step_counter(track: &mut Option<Counter>, value: Option<i64>) -> bool {
    let Some(v) = value else {
        return false;
    };
    let Some(c) = track else {
        *track = Some(Counter {
            baseline: v,
            held: 0,
        });
        return false;
    };
    if v < c.baseline {
        c.baseline = v;
        c.held = 0;
        false
    } else if v > c.baseline {
        c.baseline = v;
        c.held = HOLD_TICKS;
        true
    } else {
        let active = c.held > 0;
        if active {
            c.held -= 1;
        }
        active
    }
}

/// The alert engine's cross-tick state: which alerts were active on the
/// previous evaluate(), and each counter rule's baseline.
#[derive(Default)]
pub struct AlertState {
    prev_active: HashSet<&'static str>,
    denied: Option<Counter>,
    dropped: Option<Counter>,
    failed: Option<Counter>,
    timed_out: Option<Counter>,
}

impl AlertState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Evaluates every rule against `snap`. Deterministic: no wall
    /// clock, only the snapshot and the config. With `enabled == false`
    /// the report is empty, but the internal state still advances, so
    /// re-enabling does not fire on changes from while alerts were off.
    pub fn evaluate(&mut self, snap: &Snapshot, cfg: &AlertConfig) -> AlertReport {
        let mut alerts = Vec::new();
        if snap.fetch_error.is_some() {
            // Offline: the kept doc is stale, so only the offline alert
            // speaks — every server-derived rule is skipped.
            let message = match snap.stale_secs {
                Some(secs) => format!("status unreachable · stale {secs}s"),
                None => "status unreachable".to_string(),
            };
            alerts.push(Alert {
                id: "offline",
                severity: Severity::Crit,
                message,
            });
        } else if let Some(doc) = snap.status.as_ref() {
            self.server_rules(doc, cfg, &mut alerts);
        }

        let raised: Vec<&'static str> = alerts
            .iter()
            .map(|a| a.id)
            .filter(|id| !self.prev_active.contains(id))
            .collect();
        self.prev_active = alerts.iter().map(|a| a.id).collect();
        alerts.sort_by(|a, b| b.severity.cmp(&a.severity).then_with(|| a.id.cmp(b.id)));
        if cfg.enabled {
            AlertReport { alerts, raised }
        } else {
            AlertReport {
                alerts: Vec::new(),
                raised: Vec::new(),
            }
        }
    }

    /// The rules that read the server's status document; runs only when
    /// the doc is fresh (offline skips them entirely).
    fn server_rules(&mut self, doc: &StatusDoc, cfg: &AlertConfig, alerts: &mut Vec<Alert>) {
        // thermal: splash names its states; anything but the two bad
        // ones (nominal, fair, future states) stays quiet.
        if let Some(state) = doc.thermal_state() {
            let severity = match state.to_ascii_lowercase().as_str() {
                "serious" => Some(Severity::Warn),
                "critical" => Some(Severity::Crit),
                _ => None,
            };
            if let Some(severity) = severity {
                alerts.push(Alert {
                    id: "thermal",
                    severity,
                    message: format!("thermal {state}"),
                });
            }
        }

        // pressure: only "normal" is quiet; an unknown future state is
        // treated as a warning rather than silently ignored.
        if let Some(p) = doc.memory_pressure() {
            let severity = if p.eq_ignore_ascii_case("critical") {
                Some(Severity::Crit)
            } else if !p.eq_ignore_ascii_case("normal") {
                Some(Severity::Warn)
            } else {
                None
            };
            if let Some(severity) = severity {
                alerts.push(Alert {
                    id: "pressure",
                    severity,
                    message: format!("memory pressure {p}"),
                });
            }
        }

        // memory: charged/limit against both configured fractions; a
        // missing or non-positive limit never alerts.
        if let (Some(charged), Some(limit)) = (doc.charged_bytes(), doc.memory_limit_bytes()) {
            if limit > 0.0 {
                let frac = charged / limit;
                let severity = if frac >= cfg.mem_crit {
                    Some(Severity::Crit)
                } else if frac >= cfg.mem_warn {
                    Some(Severity::Warn)
                } else {
                    None
                };
                if let Some(severity) = severity {
                    alerts.push(Alert {
                        id: "memory",
                        severity,
                        message: format!("memory {:.1}%", frac * 100.0),
                    });
                }
            }
        }

        // queue: work waiting AND the oldest wait past the threshold.
        // stalled_wait_ms is splash's newer name; either field feeds it.
        let queued = doc.queued().unwrap_or(0) > 0 || doc.admission_waiting().unwrap_or(0) > 0;
        if queued {
            if let Some(ms) = doc
                .num(&["admission", "stalled_wait_ms"])
                .or(doc.admission_oldest_wait_ms())
            {
                if ms >= cfg.queue_wait_secs * 1000.0 {
                    alerts.push(Alert {
                        id: "queue",
                        severity: Severity::Warn,
                        message: format!("oldest wait {:.0}s", ms / 1000.0),
                    });
                }
            }
        }

        // ttft: p95 above the configured budget.
        if let Some(ms) = doc.ttft_p95_ms() {
            if ms > cfg.ttft_p95_ms {
                alerts.push(Alert {
                    id: "ttft",
                    severity: Severity::Warn,
                    message: format!("ttft p95 {:.0}s", ms / 1000.0),
                });
            }
        }

        // disk: the server gated writes — the sharpest disk signal it
        // exposes, and not a counter, so it fires while true.
        if doc.disk_writes_gated() {
            alerts.push(Alert {
                id: "disk",
                severity: Severity::Warn,
                message: "disk writes gated".to_string(),
            });
        }

        // loop: the engine's worst tick over the budget.
        if let Some(ms) = doc.loop_max_tick_ms() {
            if ms > cfg.loop_tick_ms {
                alerts.push(Alert {
                    id: "loop",
                    severity: Severity::Warn,
                    message: format!("loop max tick {:.0}ms", ms),
                });
            }
        }

        // The counter-delta rules: lifetime totals, so "increased since
        // the last look" is the signal, held against flicker.
        if step_counter(&mut self.denied, doc.denied_reservations()) {
            alerts.push(Alert {
                id: "denied",
                severity: Severity::Warn,
                message: "denied reservations".to_string(),
            });
        }
        if step_counter(&mut self.dropped, doc.int(&["console", "dropped_lines"])) {
            alerts.push(Alert {
                id: "dropped",
                severity: Severity::Warn,
                message: "console lines dropped".to_string(),
            });
        }
        if step_counter(&mut self.failed, doc.requests_failed()) {
            alerts.push(Alert {
                id: "failed",
                severity: Severity::Warn,
                message: "requests failed".to_string(),
            });
        }
        if step_counter(&mut self.timed_out, doc.requests_timed_out()) {
            alerts.push(Alert {
                id: "timed_out",
                severity: Severity::Warn,
                message: "requests timed out".to_string(),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap_with_status(json: &str) -> Snapshot {
        let doc = StatusDoc::parse(json.as_bytes()).unwrap();
        Snapshot {
            status: Some(doc),
            ..Default::default()
        }
    }

    fn ids(alerts: &[Alert]) -> Vec<&'static str> {
        alerts.iter().map(|a| a.id).collect()
    }

    fn find<'a>(alerts: &'a [Alert], id: &str) -> Option<&'a Alert> {
        alerts.iter().find(|a| a.id == id)
    }

    fn active(alerts: &[Alert], id: &str) -> bool {
        find(alerts, id).is_some()
    }

    /// Offline is the only alert while the fetch fails — the kept doc is
    /// stale, so every server-derived rule stays quiet — and the message
    /// carries the staleness only when there is a reading for it.
    #[test]
    fn test_offline_alert_suppresses_server_rules() {
        let mut state = AlertState::new();
        let cfg = AlertConfig::default();
        let mut snap = snap_with_status(
            r#"{"thermal_state":"critical","memory_pressure":"critical",
                 "memory_governor":{"charged_bytes":99,"limit_bytes":100},
                 "disk":{"writes_gated":"yes"}}"#,
        );
        snap.fetch_error = Some("connection refused".into());
        snap.stale_secs = Some(12);
        let report = state.evaluate(&snap, &cfg);
        assert_eq!(ids(&report.alerts), ["offline"]);
        assert_eq!(report.raised, ["offline"]);
        assert_eq!(report.alerts[0].severity, Severity::Crit);
        assert_eq!(report.alerts[0].message, "status unreachable · stale 12s");

        // Without a staleness reading the message drops the stale part.
        snap.stale_secs = None;
        let report = state.evaluate(&snap, &cfg);
        assert_eq!(report.alerts[0].message, "status unreachable");

        // Back online: the server rules speak again.
        snap.fetch_error = None;
        let report = state.evaluate(&snap, &cfg);
        assert!(!active(&report.alerts, "offline"));
        assert!(active(&report.alerts, "thermal"));
        assert!(active(&report.alerts, "pressure"));
        assert!(active(&report.alerts, "memory"));
        assert!(active(&report.alerts, "disk"));
    }

    /// thermal maps its state strings case-insensitively; nominal, fair
    /// and anything else stays quiet, and clearing the state clears the
    /// alert.
    #[test]
    fn test_thermal_rule_fires_and_clears() {
        let mut state = AlertState::new();
        let cfg = AlertConfig::default();
        for (json, expect) in [
            (r#"{"thermal_state":"serious"}"#, Some(Severity::Warn)),
            (r#"{"thermal_state":"critical"}"#, Some(Severity::Crit)),
            (r#"{"thermal_state":"CRITICAL"}"#, Some(Severity::Crit)),
            (r#"{"thermal_state":"nominal"}"#, None),
            (r#"{"thermal_state":"fair"}"#, None),
            (r#"{"thermal_state":"warm"}"#, None),
            ("{}", None),
        ] {
            let report = state.evaluate(&snap_with_status(json), &cfg);
            let severity = find(&report.alerts, "thermal").map(|a| a.severity);
            assert_eq!(severity, expect, "{json}");
        }
    }

    /// pressure treats only "normal" as quiet; critical is Crit, every
    /// other non-normal state — including an unknown future one — is
    /// Warn.
    #[test]
    fn test_pressure_rule_fires_and_clears() {
        let mut state = AlertState::new();
        let cfg = AlertConfig::default();
        for (json, expect) in [
            (r#"{"memory_pressure":"warn"}"#, Some(Severity::Warn)),
            (r#"{"memory_pressure":"warning"}"#, Some(Severity::Warn)),
            (r#"{"memory_pressure":"critical"}"#, Some(Severity::Crit)),
            (r#"{"memory_pressure":"CRITICAL"}"#, Some(Severity::Crit)),
            (r#"{"memory_pressure":"NORMAL"}"#, None),
            (r#"{"memory_pressure":"normal"}"#, None),
            (
                r#"{"memory_pressure":"something_new"}"#,
                Some(Severity::Warn),
            ),
            ("{}", None),
        ] {
            let report = state.evaluate(&snap_with_status(json), &cfg);
            let severity = find(&report.alerts, "pressure").map(|a| a.severity);
            assert_eq!(severity, expect, "{json}");
        }
    }

    /// memory fires at the configured charged/limit fractions — the
    /// thresholds come from the config, boundaries included — and the
    /// message carries the percent.
    #[test]
    fn test_memory_rule_thresholds() {
        let mut state = AlertState::new();
        let cfg = AlertConfig {
            mem_warn: 0.5,
            mem_crit: 0.8,
            ..Default::default()
        };
        // Below both thresholds: quiet.
        let snap =
            snap_with_status(r#"{"memory_governor":{"charged_bytes":40,"limit_bytes":100}}"#);
        assert!(!active(&state.evaluate(&snap, &cfg).alerts, "memory"));
        // Warn band, boundary at mem_warn.
        let snap =
            snap_with_status(r#"{"memory_governor":{"charged_bytes":50,"limit_bytes":100}}"#);
        let report = state.evaluate(&snap, &cfg);
        let a = find(&report.alerts, "memory").expect("warn at the boundary");
        assert_eq!(a.severity, Severity::Warn);
        assert_eq!(a.message, "memory 50.0%");
        // Crit band, boundary at mem_crit.
        let snap =
            snap_with_status(r#"{"memory_governor":{"charged_bytes":80,"limit_bytes":100}}"#);
        let report = state.evaluate(&snap, &cfg);
        assert_eq!(
            find(&report.alerts, "memory")
                .expect("crit at the boundary")
                .severity,
            Severity::Crit
        );
        // Clears when the fraction drops back.
        let snap =
            snap_with_status(r#"{"memory_governor":{"charged_bytes":10,"limit_bytes":100}}"#);
        assert!(!active(&state.evaluate(&snap, &cfg).alerts, "memory"));
        // A missing or non-positive limit never alerts.
        assert!(!active(
            &state.evaluate(&snap_with_status("{}"), &cfg).alerts,
            "memory"
        ));
        assert!(!active(
            &state
                .evaluate(
                    &snap_with_status(
                        r#"{"memory_governor":{"charged_bytes":99,"limit_bytes":0}}"#
                    ),
                    &cfg,
                )
                .alerts,
            "memory"
        ));
    }

    /// queue needs queued (or admission-waiting) work AND an oldest wait
    /// past the threshold; either stalled_wait_ms or oldest_wait_ms
    /// feeds the wait.
    #[test]
    fn test_queue_rule_fires_and_clears() {
        let mut state = AlertState::new();
        let cfg = AlertConfig {
            queue_wait_secs: 30.0,
            ..Default::default()
        };
        // No queued work: quiet even with a long wait.
        let snap =
            snap_with_status(r#"{"scheduler":{"queued":0},"admission":{"oldest_wait_ms":99000}}"#);
        assert!(!active(&state.evaluate(&snap, &cfg).alerts, "queue"));
        // Queued but under the threshold.
        let snap =
            snap_with_status(r#"{"scheduler":{"queued":2},"admission":{"oldest_wait_ms":10000}}"#);
        assert!(!active(&state.evaluate(&snap, &cfg).alerts, "queue"));
        // Queued and over: warns with the wait in seconds.
        let snap =
            snap_with_status(r#"{"scheduler":{"queued":2},"admission":{"oldest_wait_ms":45000}}"#);
        let report = state.evaluate(&snap, &cfg);
        assert_eq!(
            find(&report.alerts, "queue")
                .expect("over threshold")
                .message,
            "oldest wait 45s"
        );
        // Threshold boundary: exactly queue_wait_secs fires.
        let snap =
            snap_with_status(r#"{"scheduler":{"queued":2},"admission":{"oldest_wait_ms":30000}}"#);
        assert!(active(&state.evaluate(&snap, &cfg).alerts, "queue"));
        // Admission waiting counts as work, and stalled_wait_ms feeds it.
        let snap = snap_with_status(r#"{"admission":{"waiting":1,"stalled_wait_ms":31000}}"#);
        let report = state.evaluate(&snap, &cfg);
        assert_eq!(
            find(&report.alerts, "queue")
                .expect("stalled_wait_ms")
                .message,
            "oldest wait 31s"
        );
        // Work drains: clears.
        let snap = snap_with_status(r#"{"scheduler":{"queued":0},"admission":{"waiting":0}}"#);
        assert!(!active(&state.evaluate(&snap, &cfg).alerts, "queue"));
    }

    /// ttft and loop compare against the configured budgets — above the
    /// budget fires, at or below is quiet — and disk fires while gated.
    #[test]
    fn test_ttft_loop_disk_rules() {
        let mut state = AlertState::new();
        // Default budgets: p95 70s > 60s, loop 1500ms > 1000ms.
        let snap = snap_with_status(
            r#"{"metrics":{"ttft_ms":{"p95":70000}},"loop":{"max_tick_ms":1500},
                 "disk":{"writes_gated":"yes"}}"#,
        );
        let report = state.evaluate(&snap, &AlertConfig::default());
        assert_eq!(
            find(&report.alerts, "ttft").expect("slow ttft").message,
            "ttft p95 70s"
        );
        assert_eq!(
            find(&report.alerts, "loop").expect("slow loop").message,
            "loop max tick 1500ms"
        );
        assert_eq!(
            find(&report.alerts, "disk").expect("gated").message,
            "disk writes gated"
        );
        // Configured budgets honoured: 150ms > 100ms fires, 1500ms is
        // under a 2000ms budget, and "no"/missing disk stays quiet.
        let cfg = AlertConfig {
            ttft_p95_ms: 100.0,
            loop_tick_ms: 2000.0,
            ..Default::default()
        };
        let snap = snap_with_status(
            r#"{"metrics":{"ttft_ms":{"p95":150}},"loop":{"max_tick_ms":1500},
                 "disk":{"writes_gated":"no"}}"#,
        );
        let report = state.evaluate(&snap, &cfg);
        assert!(active(&report.alerts, "ttft"));
        assert!(!active(&report.alerts, "loop"));
        assert!(!active(&report.alerts, "disk"));
        // All quiet again when the signals clear.
        let snap = snap_with_status(
            r#"{"metrics":{"ttft_ms":{"p95":50}},"loop":{"max_tick_ms":100},
                 "disk":{"writes_gated":"no"}}"#,
        );
        let report = state.evaluate(&snap, &cfg);
        assert!(!active(&report.alerts, "ttft"));
        assert!(!active(&report.alerts, "loop"));
        assert!(!active(&report.alerts, "disk"));
    }

    /// A counter's first observation is a baseline, not an alert; an
    /// increase raises it and is held for HOLD_TICKS evaluations; the
    /// hold then expires.
    #[test]
    fn test_counter_baseline_hold_and_expiry() {
        let mut state = AlertState::new();
        let cfg = AlertConfig::default();
        // First observation: baseline only, nothing raised.
        let base = snap_with_status(r#"{"requests":{"failed":7}}"#);
        let report = state.evaluate(&base, &cfg);
        assert!(!active(&report.alerts, "failed"));
        assert!(report.raised.is_empty());
        // Unchanged: still quiet.
        assert!(!active(&state.evaluate(&base, &cfg).alerts, "failed"));
        // Increase: raises, and is listed as raised.
        let bump = snap_with_status(r#"{"requests":{"failed":8}}"#);
        let report = state.evaluate(&bump, &cfg);
        assert!(active(&report.alerts, "failed"));
        assert_eq!(report.raised, ["failed"]);
        // Held for HOLD_TICKS more evaluations ...
        for i in 0..HOLD_TICKS {
            let report = state.evaluate(&bump, &cfg);
            assert!(active(&report.alerts, "failed"), "eval {i} must stay held");
            assert!(report.raised.is_empty(), "eval {i} must not re-raise");
        }
        // ... then expires.
        assert!(!active(&state.evaluate(&bump, &cfg).alerts, "failed"));
    }

    /// A further increase re-arms the hold, so the alert outlives what
    /// the original raise would have covered.
    #[test]
    fn test_counter_increase_rearms_hold() {
        let mut state = AlertState::new();
        let cfg = AlertConfig::default();
        state.evaluate(&snap_with_status(r#"{"requests":{"failed":1}}"#), &cfg);
        let bump = snap_with_status(r#"{"requests":{"failed":2}}"#);
        assert!(active(&state.evaluate(&bump, &cfg).alerts, "failed"));
        // Burn most of the hold ...
        for _ in 0..(HOLD_TICKS - 5) {
            assert!(active(&state.evaluate(&bump, &cfg).alerts, "failed"));
        }
        // ... re-arm with a further increase ...
        let bump2 = snap_with_status(r#"{"requests":{"failed":3}}"#);
        assert!(active(&state.evaluate(&bump2, &cfg).alerts, "failed"));
        // ... and the fresh hold runs its full HOLD_TICKS: without the
        // re-arm only 5 evaluations would have been left.
        for _ in 0..HOLD_TICKS {
            assert!(active(&state.evaluate(&bump2, &cfg).alerts, "failed"));
        }
        assert!(!active(&state.evaluate(&bump2, &cfg).alerts, "failed"));
    }

    /// A counter going down — a server restart — re-baselines silently:
    /// no alert on the drop, and the new baseline is what increases are
    /// measured against afterwards.
    #[test]
    fn test_counter_decrease_resets_baseline() {
        let mut state = AlertState::new();
        let cfg = AlertConfig::default();
        state.evaluate(&snap_with_status(r#"{"requests":{"failed":5}}"#), &cfg);
        let bump = snap_with_status(r#"{"requests":{"failed":6}}"#);
        assert!(active(&state.evaluate(&bump, &cfg).alerts, "failed"));
        // Restart: the counter drops below the baseline.
        let restart = snap_with_status(r#"{"requests":{"failed":1}}"#);
        let report = state.evaluate(&restart, &cfg);
        assert!(!active(&report.alerts, "failed"));
        // The new baseline holds: equal stays quiet ...
        assert!(!active(&state.evaluate(&restart, &cfg).alerts, "failed"));
        // ... and +1 over it raises again.
        let again = snap_with_status(r#"{"requests":{"failed":2}}"#);
        assert!(active(&state.evaluate(&again, &cfg).alerts, "failed"));
    }

    /// The dropped and denied counter rules behave the same: baseline on
    /// first sight, raise on increase, hold covers the other counter's
    /// still-held alert.
    #[test]
    fn test_dropped_and_denied_counter_rules() {
        let mut state = AlertState::new();
        let cfg = AlertConfig::default();
        let base = snap_with_status(
            r#"{"console":{"dropped_lines":3},"memory_governor":{"denied_reservations":10}}"#,
        );
        let report = state.evaluate(&base, &cfg);
        assert!(!active(&report.alerts, "dropped"));
        assert!(!active(&report.alerts, "denied"));
        // Only dropped moves: it raises, denied stays baselined.
        let bumped = snap_with_status(
            r#"{"console":{"dropped_lines":4},"memory_governor":{"denied_reservations":10}}"#,
        );
        let report = state.evaluate(&bumped, &cfg);
        assert!(active(&report.alerts, "dropped"));
        assert!(!active(&report.alerts, "denied"));
        // Then denied moves: it raises too, dropped is still held.
        let bumped2 = snap_with_status(
            r#"{"console":{"dropped_lines":4},"memory_governor":{"denied_reservations":11}}"#,
        );
        let report = state.evaluate(&bumped2, &cfg);
        assert!(active(&report.alerts, "denied"));
        assert!(active(&report.alerts, "dropped"));
    }

    /// raised lists only ids that were not active on the previous
    /// evaluate(): a persisting alert does not re-ring, and a rule that
    /// fires while another persists raises only itself.
    #[test]
    fn test_raised_lists_only_new_alerts() {
        let mut state = AlertState::new();
        let cfg = AlertConfig {
            ttft_p95_ms: 1000.0,
            ..Default::default()
        };
        // Two rules fire at once: both are raised.
        let snap = snap_with_status(
            r#"{"metrics":{"ttft_ms":{"p95":5000}},"disk":{"writes_gated":"yes"}}"#,
        );
        let report = state.evaluate(&snap, &cfg);
        let mut raised = report.raised.clone();
        raised.sort();
        assert_eq!(raised, ["disk", "ttft"]);
        // Same snapshot again: nothing new.
        let report = state.evaluate(&snap, &cfg);
        assert!(report.raised.is_empty());
        assert!(active(&report.alerts, "disk"));
        // Disk clears, ttft stays: nothing new is raised.
        let snap2 = snap_with_status(r#"{"metrics":{"ttft_ms":{"p95":5000}}}"#);
        let report = state.evaluate(&snap2, &cfg);
        assert!(report.raised.is_empty());
        assert!(!active(&report.alerts, "disk"));
        assert!(active(&report.alerts, "ttft"));
        // A third rule fires: only it is raised.
        let snap3 =
            snap_with_status(r#"{"metrics":{"ttft_ms":{"p95":5000}},"thermal_state":"serious"}"#);
        let report = state.evaluate(&snap3, &cfg);
        assert_eq!(report.raised, ["thermal"]);
    }

    /// The report puts Crit alerts first, then Warn, each group by id.
    #[test]
    fn test_crit_sorts_before_warn() {
        let mut state = AlertState::new();
        let cfg = AlertConfig {
            ttft_p95_ms: 1000.0,
            ..Default::default()
        };
        let snap = snap_with_status(
            r#"{"metrics":{"ttft_ms":{"p95":5000}},"disk":{"writes_gated":"yes"},
                 "memory_governor":{"charged_bytes":98,"limit_bytes":100}}"#,
        );
        let report = state.evaluate(&snap, &cfg);
        // memory 98% is Crit; disk and ttft are Warn, sorted by id.
        assert_eq!(ids(&report.alerts), ["memory", "disk", "ttft"]);
    }

    /// Disabled returns an empty report but keeps its state honest:
    /// counters still baseline while alerts are off, so re-enabling does
    /// not fire on changes from the dark period.
    #[test]
    fn test_disabled_returns_empty_report() {
        let cfg = AlertConfig {
            enabled: false,
            ..Default::default()
        };
        let mut state = AlertState::new();
        let bad = snap_with_status(
            r#"{"thermal_state":"critical","disk":{"writes_gated":"yes"},
                 "requests":{"failed":9}}"#,
        );
        let report = state.evaluate(&bad, &cfg);
        assert!(report.alerts.is_empty());
        assert!(report.raised.is_empty());
        // Re-enabled: the stateless rules fire on their current values,
        // but the counter baselined while disabled — no alert on the
        // same value ...
        let cfg_on = AlertConfig::default();
        let report = state.evaluate(&bad, &cfg_on);
        assert!(active(&report.alerts, "thermal"));
        assert!(active(&report.alerts, "disk"));
        assert!(!active(&report.alerts, "failed"));
        // ... and only a further increase raises it.
        let bumped = snap_with_status(r#"{"requests":{"failed":10}}"#);
        let report = state.evaluate(&bumped, &cfg_on);
        assert!(active(&report.alerts, "failed"));
    }

    /// A document missing every watched field never alerts.
    #[test]
    fn test_missing_fields_never_alert() {
        let mut state = AlertState::new();
        let report = state.evaluate(&snap_with_status("{}"), &AlertConfig::default());
        assert!(report.alerts.is_empty());
        assert!(report.raised.is_empty());
    }
}
