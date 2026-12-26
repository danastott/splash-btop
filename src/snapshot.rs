//! Everything one tick collected: what the TUI renders and what --json
//! prints.

use std::path::PathBuf;

use serde_json::{json, Map, Value};

use crate::alerts::Alert;
use crate::client::ModelInfo;
use crate::harness::HarnessConfigState;
use crate::histogram::LatencyRow;
use crate::logtail::{LogEvent, LogRequest};
use crate::procstats::ProcStats;
use crate::rates::Rates;
use crate::status::StatusDoc;
use crate::sysmon::Usage;

#[derive(Default)]
pub struct Snapshot {
    pub timestamp: String,
    pub port: Option<u16>,
    pub discovery_source: Option<String>,
    pub server_pid: Option<i64>,
    pub status: Option<StatusDoc>,
    pub models: Vec<ModelInfo>,
    pub fetch_error: Option<String>,
    /// Seconds since the last successful /status fetch; None until the
    /// first success. The TUI's staleness banner reads it; --json does
    /// not serialize it.
    pub stale_secs: Option<u64>,
    pub today_done: u64,
    pub today_output: u64,
    pub harness_states: Vec<(String, String, HarnessConfigState)>,
    pub log_path: Option<PathBuf>,
    pub log_finished: Vec<LogRequest>,
    pub log_open: Vec<LogRequest>,
    pub log_events: Vec<LogEvent>,
    pub usage: Usage,
    /// The server process tree — the pid and its descendants, which
    /// carry the real memory and CPU — when the server is running.
    pub process: Option<ProcStats>,
    /// Active alerts from the latest evaluate(); the TUI and --json read
    /// them from the snapshot.
    pub alerts: Vec<Alert>,
    /// Per-second rates of the lifetime counters. Filled in right
    /// after the snapshot is built (like alerts), by the tick that
    /// observed the counters.
    pub rates: Rates,
    /// The LATENCY pane's rows: one per histogram /status carries, with
    /// the windowed figures computed from the run's rings.
    pub latency: Vec<LatencyRow>,
}

fn log_request_json(r: &LogRequest) -> Value {
    let mut d = json!({ "started": r.is_started });
    if let Some(id) = r.request_id {
        d["request_id"] = json!(id);
    }
    if let Some(clock) = &r.clock {
        d["clock"] = json!(clock);
    }
    if let Some(v) = r.input {
        d["input_tokens"] = json!(v);
    }
    if let Some(v) = r.cached {
        d["cached_tokens"] = json!(v);
    }
    if let Some(v) = r.deduplicated {
        d["deduplicated_tokens"] = json!(v);
    }
    if let Some(v) = r.output {
        d["output_tokens"] = json!(v);
    }
    if let Some(v) = r.ttft_seconds {
        d["ttft_seconds"] = json!(v);
    }
    if let Some(v) = r.tokens_per_second {
        d["tokens_per_second"] = json!(v);
    }
    if let Some(v) = r.tokens_per_cycle {
        d["tokens_per_cycle"] = json!(v);
    }
    if r.retried {
        d["retried"] = json!(true);
    }
    d
}

impl Snapshot {
    /// The JSON form for --json: the raw /status document, the sessions and
    /// their markers, the harness configuration states, the request data,
    /// and the host readings.
    pub fn to_json(&self, version: &str) -> Value {
        let mut server = Map::new();
        if let Some(port) = self.port {
            server.insert("port".into(), json!(port));
        }
        if let Some(pid) = self.server_pid {
            server.insert("pid".into(), json!(pid));
        }
        if let Some(source) = &self.discovery_source {
            server.insert("source".into(), json!(source));
        }
        if let Some(doc) = &self.status {
            server.insert("status".into(), doc.raw.clone());
        }
        if let Some(err) = &self.fetch_error {
            server.insert("error".into(), json!(err));
        }

        let mut requests = Map::new();
        if let Some(doc) = &self.status {
            requests.insert(
                "active".into(),
                Value::Array(
                    doc.active_requests()
                        .iter()
                        .map(|r| {
                            json!({
                                "id": r.id,
                                "phase": r.phase,
                                "priority": r.priority,
                                "prompt_tokens": r.prompt_tokens,
                                "prompt_processed": r.prompt_processed,
                                "generated_tokens": r.generated_tokens,
                                "max_new_tokens": r.max_new_tokens,
                                "kv_mode": r.kv_mode,
                                "age_ms": r.age_ms,
                            })
                        })
                        .collect(),
                ),
            );
            requests.insert(
                "counters".into(),
                json!({
                    "submitted": doc.requests_submitted().unwrap_or(0),
                    "completed": doc.requests_completed().unwrap_or(0),
                    "cancelled": doc.requests_cancelled().unwrap_or(0),
                    "timed_out": doc.requests_timed_out().unwrap_or(0),
                    "failed": doc.requests_failed().unwrap_or(0),
                }),
            );
        }
        if let Some(path) = &self.log_path {
            requests.insert("log".into(), json!(path.display().to_string()));
        }
        requests.insert(
            "finished".into(),
            Value::Array(self.log_finished.iter().map(log_request_json).collect()),
        );
        requests.insert(
            "open".into(),
            Value::Array(self.log_open.iter().map(log_request_json).collect()),
        );

        let mut system = Map::new();
        if let Some(cpu) = self.usage.cpu {
            system.insert("cpu".into(), json!(cpu));
        }
        if let Some(gpu) = self.usage.gpu {
            system.insert("gpu".into(), json!(gpu));
        }
        if let Some(used) = self.usage.memory_used {
            system.insert("memory_used_bytes".into(), json!(used));
            if let Some(total) = self.usage.memory_total {
                system.insert("memory_total_bytes".into(), json!(total));
                if total > 0 {
                    system.insert("memory".into(), json!(used as f64 / total as f64));
                }
            }
        }
        if let Some(used) = self.usage.swap_used {
            system.insert("swap_used_bytes".into(), json!(used));
        }
        if let Some(total) = self.usage.swap_total {
            system.insert("swap_total_bytes".into(), json!(total));
        }
        if let Some((one, five, fifteen)) = self.usage.load_avg {
            system.insert("load_avg".into(), json!([one, five, fifteen]));
        }
        // Empty until the first CPU baseline, like `cpu` itself.
        if !self.usage.per_core_cpu.is_empty() {
            system.insert("per_core_cpu".into(), json!(self.usage.per_core_cpu));
        }

        // The rates: only the figures that exist — a single snapshot
        // has none (a rate differences two observations), and a
        // restart or a missing counter reads absent rather than zero.
        let mut rates = Map::new();
        if let Some(v) = self.rates.requests_per_second {
            rates.insert("requests_per_second".into(), json!(v));
        }
        if let Some(v) = self.rates.error_rate {
            rates.insert("error_rate".into(), json!(v));
        }
        if let Some(v) = self.rates.output_tps {
            rates.insert("output_tps".into(), json!(v));
        }
        if let Some(v) = self.rates.prompt_tps {
            rates.insert("prompt_tps".into(), json!(v));
        }
        if let Some(v) = self.rates.decode_batch_tps {
            rates.insert("decode_batch_tps".into(), json!(v));
        }
        if let Some(v) = self.rates.prefill_batch_tps {
            rates.insert("prefill_batch_tps".into(), json!(v));
        }
        if let Some(v) = self.rates.ssd_write_mbs {
            rates.insert("ssd_write_mbs".into(), json!(v));
        }
        if let Some(v) = self.rates.ssd_read_mbs {
            rates.insert("ssd_read_mbs".into(), json!(v));
        }
        if let Some(v) = self.rates.weights_read_mbs {
            rates.insert("weights_read_mbs".into(), json!(v));
        }
        if let Some(v) = self.rates.cache_reuse_tps {
            rates.insert("cache_reuse_tps".into(), json!(v));
        }

        let mut value = json!({
            "tool": "splash-btop",
            "version": version,
            "timestamp": self.timestamp,
            "server": Value::Object(server),
            "models": Value::Array(self.models.iter().map(|m| json!({
                "id": m.id,
                "context_length": m.context_length,
                "vision": m.vision,
                "modalities": m.modalities,
                "reasoning_efforts": m.reasoning_efforts,
                "default_reasoning": m.default_reasoning,
            })).collect()),
            "today_done": self.today_done,
            "today_output": self.today_output,
            "harness_config": Value::Array(self.harness_states.iter().map(|(id, name, state)| {
                let mut d = json!({ "id": id, "name": name });
                match state {
                    HarnessConfigState::Connected => {
                        d["state"] = json!("connected");
                    }
                    HarnessConfigState::Elsewhere(url) => {
                        d["state"] = json!("elsewhere");
                        d["url"] = json!(url);
                    }
                    HarnessConfigState::NotConfigured => {
                        d["state"] = json!("not_configured");
                    }
                    HarnessConfigState::Unreadable(why) => {
                        d["state"] = json!("unreadable");
                        d["detail"] = json!(why);
                    }
                }
                d
            }).collect()),
            "requests": Value::Object(requests),
            "events": Value::Array(self.log_events.iter().map(|e| json!({
                "kind": e.kind,
                "text": e.text,
                "clock": e.clock,
            })).collect()),
            "system": Value::Object(system),
            "rates": Value::Object(rates),
            "alerts": Value::Array(self.alerts.iter().map(|a| json!({
                "id": a.id,
                "severity": a.severity.as_str(),
                "message": a.message,
            })).collect()),
        });
        // The server's process tree rides along when the server is up.
        if let Some(proc) = &self.process {
            value["process"] = json!({
                "pid": proc.pid,
                "rss_bytes": proc.rss_bytes,
                "cpu": proc.cpu,
                "threads": proc.threads,
                "processes": Value::Array(proc.processes.iter().map(|e| json!({
                    "pid": e.pid,
                    "name": e.name,
                    "rss_bytes": e.rss_bytes,
                    "cpu": e.cpu,
                })).collect()),
            });
        }
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alerts::{Alert, Severity};
    use crate::procstats::{ProcEntry, ProcStats};

    /// --json pins the contract scripts read: server identity and the
    /// system readings.
    #[test]
    fn test_snapshot_json_contract() {
        let snap = Snapshot {
            port: Some(8000),
            usage: Usage {
                cpu: Some(0.5),
                gpu: None,
                memory_used: Some(1024),
                memory_total: Some(2048),
                ..Default::default()
            },
            ..Default::default()
        };
        let v = snap.to_json("0.1.5");
        assert_eq!(v["server"]["port"], 8000);
        assert_eq!(v["system"]["cpu"], 0.5);
        assert!(v["system"].get("gpu").is_none());
        assert_eq!(v["system"]["memory_used_bytes"], 1024);
        assert_eq!(v["system"]["memory"], 0.5);
    }

    /// splash 1.8.1's new /status blocks ride through --json untouched.
    #[test]
    fn test_snapshot_json_passes_new_status_blocks() {
        let doc = StatusDoc::parse(
            br#"{"gpu_share":{"percent":75,"paused_ms":1234.0},
                 "strict_thinking":{"mode":"auto","requests":12,
                   "thinking_open_at_length":1}}"#,
        )
        .unwrap();
        let snap = Snapshot {
            status: Some(doc),
            ..Default::default()
        };
        let v = snap.to_json("0.1.5");
        assert_eq!(v["server"]["status"]["gpu_share"]["percent"], 75);
        assert_eq!(v["server"]["status"]["gpu_share"]["paused_ms"], 1234.0);
        assert_eq!(v["server"]["status"]["strict_thinking"]["mode"], "auto");
        assert_eq!(v["server"]["status"]["strict_thinking"]["requests"], 12);
        assert_eq!(
            v["server"]["status"]["strict_thinking"]["thinking_open_at_length"],
            1
        );
    }

    /// --json always carries the rates object — empty when no rate has
    /// a value yet (a single snapshot differences nothing), and shaped
    /// by name when it does.
    #[test]
    fn test_snapshot_json_rates() {
        let v = Snapshot::default().to_json("0.1.5");
        assert_eq!(v["rates"], Value::Object(Map::new()));
        let snap = Snapshot {
            rates: Rates {
                requests_per_second: Some(2.5),
                ssd_write_mbs: Some(1.25),
                decode_batch_tps: Some(240.0),
                ..Default::default()
            },
            ..Default::default()
        };
        let v = snap.to_json("0.1.5");
        assert_eq!(v["rates"]["requests_per_second"], 2.5);
        assert_eq!(v["rates"]["ssd_write_mbs"], 1.25);
        assert_eq!(v["rates"]["decode_batch_tps"], 240.0);
        assert!(v["rates"].get("error_rate").is_none(), "absent, not null");
        assert!(
            v["rates"].get("prefill_batch_tps").is_none(),
            "absent, not null"
        );
    }

    /// --json always carries the alerts array — empty when nothing is
    /// firing, and shaped {id, severity, message} when it is.
    #[test]
    fn test_snapshot_json_alerts() {
        let v = Snapshot::default().to_json("0.1.5");
        assert_eq!(v["alerts"], Value::Array(Vec::new()));
        let snap = Snapshot {
            alerts: vec![Alert {
                id: "ttft",
                severity: Severity::Warn,
                message: "ttft p95 61s".into(),
            }],
            ..Default::default()
        };
        let v = snap.to_json("0.1.5");
        assert_eq!(v["alerts"][0]["id"], "ttft");
        assert_eq!(v["alerts"][0]["severity"], "warn");
        assert_eq!(v["alerts"][0]["message"], "ttft p95 61s");
    }

    /// The host extras ride --json — swap, load averages, per-core CPU —
    /// and the server's process tree as a top-level object, absent while
    /// the server is down.
    #[test]
    fn test_snapshot_json_host_and_process() {
        let snap = Snapshot {
            usage: Usage {
                swap_used: Some(512),
                swap_total: Some(1024),
                load_avg: Some((1.0, 2.0, 3.0)),
                per_core_cpu: vec![0.5, 0.25],
                ..Default::default()
            },
            process: Some(ProcStats {
                pid: 42,
                rss_bytes: 1024,
                cpu: 1.5,
                processes: vec![ProcEntry {
                    pid: 42,
                    name: "splash".into(),
                    rss_bytes: 1024,
                    cpu: 1.5,
                }],
                threads: None,
            }),
            ..Default::default()
        };
        let v = snap.to_json("0.1.5");
        assert_eq!(v["system"]["swap_used_bytes"], 512);
        assert_eq!(v["system"]["swap_total_bytes"], 1024);
        assert_eq!(v["system"]["load_avg"], json!([1.0, 2.0, 3.0]));
        assert_eq!(v["system"]["per_core_cpu"], json!([0.5, 0.25]));
        assert_eq!(v["process"]["pid"], 42);
        assert_eq!(v["process"]["rss_bytes"], 1024);
        assert_eq!(v["process"]["processes"][0]["name"], "splash");
        assert!(Snapshot::default()
            .to_json("0.1.5")
            .get("process")
            .is_none());
    }

    /// The GPU cell the TUI renders rides along in --json when there is one.
    #[test]
    fn test_snapshot_json_gpu() {
        let snap = Snapshot {
            usage: Usage {
                gpu: Some(0.25),
                ..Default::default()
            },
            ..Default::default()
        };
        let v = snap.to_json("0.1.5");
        assert_eq!(v["system"]["gpu"], 0.25);
    }
}
