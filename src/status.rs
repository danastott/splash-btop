//! A lenient view of `GET /status` (schema 9): every field optional and
//! every lookup a dictionary dig, so a field splash adds, drops, or retypes
//! can never blank the whole document the way one bad `Decodable` would.
//! Schemas 8 and older read too: every field is optional, so a document
//! missing a field added later — or carrying a batch schema 9 dropped —
//! still decodes per-field instead of failing whole-document.
//! splashmenubar's StatusClient decodes a fixed subset; this reads the same
//! schema but fails per-field instead of per-document.

use serde_json::Value;

/// One in-flight request as `GET /status`'s `active_requests` reports it.
#[derive(Debug, Clone)]
pub struct ActiveRequest {
    pub id: i64,
    pub phase: String,
    pub priority: String,
    pub prompt_tokens: i64,
    pub prompt_processed: i64,
    pub generated_tokens: i64,
    pub max_new_tokens: i64,
    pub kv_mode: String,
    pub age_ms: f64,
}

#[derive(Debug, Clone)]
pub struct StatusDoc {
    pub raw: Value,
}

fn as_i64_lenient(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_f64().map(|f| f as i64))
}

// The accessor macros below generate the field diggers; macro_rules must
// live at module scope, and are invoked inside the impl.
macro_rules! num_accessors {
    ($($name:ident => [$($key:literal),* $(,)?] $(,)?)*) => {
        $(
            pub fn $name(&self) -> Option<f64> { self.num(&[$($key),*]) }
        )*
    };
}
macro_rules! int_accessors {
    ($($name:ident => [$($key:literal),* $(,)?] $(,)?)*) => {
        $(
            pub fn $name(&self) -> Option<i64> { self.int(&[$($key),*]) }
        )*
    };
}
macro_rules! str_accessors {
    ($($name:ident => [$($key:literal),* $(,)?] $(,)?)*) => {
        $(
            pub fn $name(&self) -> Option<&str> { self.string(&[$($key),*]) }
        )*
    };
}
macro_rules! bool_accessors {
    ($($name:ident => [$($key:literal),* $(,)?] $(,)?)*) => {
        $(
            pub fn $name(&self) -> Option<bool> { self.boolean(&[$($key),*]) }
        )*
    };
}

// The accessor surface mirrors splash's /status schema (the subset
// splashmenubar's StatusClient decodes, plus the fields the TUI shows);
// accessors for fields not rendered today are kept — splash versions
// move — so they are allowed as dead code rather than deleted.
#[allow(dead_code)]
impl StatusDoc {
    pub fn parse(body: &[u8]) -> Result<Self, serde_json::Error> {
        Ok(StatusDoc {
            raw: serde_json::from_slice(body)?,
        })
    }

    fn get(&self, path: &[&str]) -> Option<&Value> {
        let mut cur = &self.raw;
        for key in path {
            cur = cur.get(*key)?;
        }
        Some(cur)
    }

    pub fn num(&self, path: &[&str]) -> Option<f64> {
        self.get(path).and_then(Value::as_f64)
    }

    pub fn int(&self, path: &[&str]) -> Option<i64> {
        self.get(path).and_then(as_i64_lenient)
    }

    pub fn string(&self, path: &[&str]) -> Option<&str> {
        self.get(path).and_then(Value::as_str)
    }

    pub fn boolean(&self, path: &[&str]) -> Option<bool> {
        self.get(path).and_then(Value::as_bool)
    }

    pub fn list(&self, path: &[&str]) -> Option<&Vec<Value>> {
        self.get(path).and_then(Value::as_array)
    }

    // The accessors below are the fields the TUI shows; each is a dig plus
    // a type coercion, missing or mistyped reading as None.

    // MARK: - Identity & state

    int_accessors! {
        schema_version => ["schema_version"],
        maximum_context_tokens => ["maximum_context_tokens"],
        server_pid => ["instance", "pid"],
        bind_port => ["instance", "port"],
    }
    str_accessors! {
        thermal_state => ["thermal_state"],
        memory_pressure => ["memory_pressure"],
        served_model => ["instance", "model"],
        bind_host => ["instance", "host"],
        build_id => ["identity", "cache", "build_id"],
        ane_ffn_state => ["ane_ffn", "state"],
    }
    bool_accessors! {
        ready => ["ready"],
    }
    num_accessors! {
        started_at => ["instance", "started_at"],
    }

    /// splash's /status always carries an `instance` block naming the
    /// server's pid and port (splashmenubar's isSplash check).
    pub fn is_splash(&self) -> bool {
        self.server_pid().is_some()
    }

    /// Seconds the server has been up (0 when the clock or field is absent).
    pub fn uptime_seconds(&self) -> f64 {
        self.started_at()
            .map(|t| {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs_f64())
                    .unwrap_or(0.0);
                (now - t).max(0.0)
            })
            .unwrap_or(0.0)
    }

    // MARK: - Throughput

    num_accessors! {
        prefill_tps => ["metrics", "prefill_tokens_per_second"],
        decode_tps => ["metrics", "decode_tokens_per_second"],
        prefill_input_tokens => ["metrics", "prefill_input_tokens"],
        prefill_wall_ms => ["metrics", "prefill_wall_ms"],
        decode_output_tokens => ["metrics", "decode_output_tokens"],
        decode_wall_ms => ["metrics", "decode_wall_ms"],
        ttft_p50_ms => ["metrics", "ttft_ms", "p50"],
        ttft_p95_ms => ["metrics", "ttft_ms", "p95"],
        itl_p50_ms => ["metrics", "itl_ms", "p50"],
        itl_p95_ms => ["metrics", "itl_ms", "p95"],
        decode_gap_p50_ms => ["metrics", "decode_gap_ms", "p50"],
        decode_gap_p95_ms => ["metrics", "decode_gap_ms", "p95"],
        status_age_ms => ["transport", "status_age_ms"],
        ane_ffn_share => ["ane_ffn", "share"],
        weights_read_bytes => ["disk", "weights_read_bytes"],
        loop_max_tick_ms => ["loop", "max_tick_ms"],
        draft_acceptance => ["metrics", "draft_acceptance_rate"],
        current_decode_tps => ["metrics", "current_decode_batch", "tokens_per_second"],
        current_prefill_tps => ["metrics", "current_prefill_batch", "tokens_per_second"],
    }
    int_accessors! {
        current_decode_width => ["metrics", "current_decode_batch", "width"],
    }

    // MARK: - Scheduler, admission, requests

    int_accessors! {
        queued => ["scheduler", "queued"],
        prefilling => ["scheduler", "prefilling"],
        decoding => ["scheduler", "decoding"],
        waiting_resources => ["scheduler", "waiting_resources"],
        admission_waiting => ["admission", "waiting"],
        requests_submitted => ["requests", "submitted"],
        requests_completed => ["requests", "completed"],
        requests_cancelled => ["requests", "cancelled"],
        requests_timed_out => ["requests", "timed_out"],
        requests_failed => ["requests", "failed"],
        weights_restores => ["weights", "restores"],
        http_active => ["http", "requests", "active"],
        http_capacity => ["http", "requests", "capacity"],
        connections_active => ["http", "connections", "active"],
        connections_capacity => ["http", "connections", "capacity"],
    }
    num_accessors! {
        admission_oldest_wait_ms => ["admission", "oldest_wait_ms"],
        admission_stalled_wait_ms => ["admission", "stalled_wait_ms"],
    }
    int_accessors! {
        admission_waiting_memory => ["admission", "waiting_memory"],
        admission_waiting_concurrency => ["admission", "waiting_concurrency"],
        admission_held_behind_refusal => ["admission", "held_behind_refusal"],
        admission_suspended => ["admission", "suspended"],
    }

    pub fn active_requests(&self) -> Vec<ActiveRequest> {
        let Some(list) = self.list(&["active_requests"]) else {
            return Vec::new();
        };
        list.iter()
            .filter_map(|r| {
                let id = as_i64_lenient(r.get("id")?)?;
                Some(ActiveRequest {
                    id,
                    phase: r
                        .get("phase")
                        .and_then(Value::as_str)
                        .unwrap_or("?")
                        .to_string(),
                    priority: r
                        .get("priority")
                        .and_then(Value::as_str)
                        .unwrap_or("normal")
                        .to_string(),
                    prompt_tokens: r.get("prompt_tokens").and_then(as_i64_lenient).unwrap_or(0),
                    prompt_processed: r
                        .get("prompt_processed")
                        .and_then(as_i64_lenient)
                        .unwrap_or(0),
                    generated_tokens: r
                        .get("generated_tokens")
                        .and_then(as_i64_lenient)
                        .unwrap_or(0),
                    max_new_tokens: r
                        .get("max_new_tokens")
                        .and_then(as_i64_lenient)
                        .unwrap_or(0),
                    kv_mode: r
                        .get("kv_mode")
                        .and_then(Value::as_str)
                        .unwrap_or("?")
                        .to_string(),
                    age_ms: r.get("age_ms").and_then(Value::as_f64).unwrap_or(0.0),
                })
            })
            .collect()
    }

    // MARK: - Engine state (splash 1.8.1)

    // The engine's target share of GPU time — Energy Mode's
    // High Performance / Balanced / Power Saver — with the milliseconds
    // it has paused since engine start to pay its owed pauses, and the
    // strict-thinking mode with its since-start request counters. A 1.8.0
    // document carries none of these; every read stays optional.

    int_accessors! {
        gpu_share_percent => ["gpu_share", "percent"],
        strict_thinking_requests => ["strict_thinking", "requests"],
        strict_thinking_open_at_length => ["strict_thinking", "thinking_open_at_length"],
    }
    num_accessors! {
        gpu_share_paused_ms => ["gpu_share", "paused_ms"],
    }
    str_accessors! {
        strict_thinking_mode => ["strict_thinking", "mode"],
    }

    // MARK: - Concurrency and scheduling (splash 1.9.0)

    // `--max-concurrent-requests` now runs up to 64 lanes: the configured
    // limit is `maximum_batch_width`, and `typical_requests` says how many
    // of them this Mac's memory runs at once when each holds 4K, 16K and
    // 32K tokens of context (those up to the context served). The
    // scheduler's `--decode-gap` bound rides along as
    // `decode_gap_target_ms`. A pre-1.9.0 document carries none of these.

    int_accessors! {
        maximum_batch_width => ["memory_plan", "budget", "maximum_batch_width"],
    }
    num_accessors! {
        decode_gap_target_ms => ["scheduler", "decode_gap_target_ms"],
    }

    /// `(context tokens, requests)` pairs of `memory_plan.budget.
    /// typical_requests`, in the server's order. An entry missing either
    /// field is dropped rather than failing the list.
    pub fn typical_requests(&self) -> Vec<(i64, i64)> {
        let Some(list) = self.list(&["memory_plan", "budget", "typical_requests"]) else {
            return Vec::new();
        };
        list.iter()
            .filter_map(|e| {
                let context = as_i64_lenient(e.get("context_tokens")?)?;
                let requests = as_i64_lenient(e.get("requests")?)?;
                (context > 0 && requests >= 0).then_some((context, requests))
            })
            .collect()
    }

    // MARK: - Memory

    num_accessors! {
        charged_bytes => ["memory_governor", "charged_bytes"],
        memory_limit_bytes => ["memory_governor", "limit_bytes"],
        headroom_bytes => ["memory_governor", "headroom_bytes"],
        allocated_bytes => ["memory_actual", "allocated_bytes"],
        current_memory_bytes => ["memory_actual", "current_bytes"],
        peak_memory_bytes => ["memory_actual", "peak_bytes"],
        physical_memory_bytes => ["memory_plan", "device", "physical_memory_bytes"],
    }
    str_accessors! {
        governor_pressure => ["memory_governor", "system_pressure"],
        device_name => ["memory_plan", "device", "device_name"],
    }
    int_accessors! {
        denied_reservations => ["memory_governor", "denied_reservations"],
        gpu_core_count => ["memory_plan", "device", "gpu_core_count"],
        concurrent_request_limit => ["memory_plan", "budget", "concurrent_requests"],
        kv_capacity_tokens => ["memory_plan", "budget", "kv_capacity_tokens"],
    }

    // MARK: - KV, states, cache, disk

    int_accessors! {
        kv_pages_allocated => ["kv", "pages_allocated"],
        kv_pages_active => ["kv", "pages_active"],
        kv_pages_cache => ["kv", "pages_cache"],
        kv_pages_free => ["kv", "pages_free"],
        state_entries => ["state", "entries"],
        state_in_use => ["state", "in_use"],
        kv_spill_pages_spilled => ["kv_spill", "pages", "spilled"],
        image_cache_entries => ["image_cache", "entries"],
        image_encodes => ["images", "encodes"],
        grammar_cache_entries => ["grammar_cache", "entries"],
        grammar_cache_hits => ["grammar_cache", "hits"],
        grammar_cache_misses => ["grammar_cache", "misses"],
        draft_context_resets => ["draft_context", "resets"],
        console_dropped_lines => ["console", "dropped_lines"],
        // The lifetime SSD byte counters, for the per-second rates.
        disk_written_bytes => ["disk", "written_bytes"],
        disk_read_bytes => ["disk", "read_bytes"],
        // The damage counter lives under `disk` in schema 8.
        disk_checksum_failures => ["disk", "damage", "checksum_failures"],
    }
    num_accessors! {
        kv_allocated_bytes => ["kv", "allocated_bytes"],
        kv_active_bytes => ["kv", "active_bytes"],
        kv_reclaimable_bytes => ["kv", "reclaimable_bytes"],
        state_bytes => ["state", "bytes"],
        cache_block_hit_rate => ["cache", "hit_rate"],
        cache_token_hit_rate => ["cache", "token_hit_rate"],
        cache_prompt_tokens => ["cache", "prompt_tokens"],
        cache_reused_tokens => ["cache", "reused_tokens"],
        cache_kv_disk_hit_tokens => ["cache", "kv_disk_hit_tokens"],
        disk_used_bytes => ["disk", "used_bytes"],
        disk_limit_bytes => ["disk", "limit_bytes"],
        disk_volume_available_bytes => ["disk", "volume_available_bytes"],
        disk_written_last_hour_bytes => ["disk", "written_last_hour_bytes"],
        disk_written_last_day_bytes => ["disk", "written_last_day_bytes"],
        disk_write_budget_bytes => ["disk", "write_budget_bytes"],
        disk_writes_deferred_ms => ["disk", "writes_deferred_ms"],
        kv_spill_spilled_bytes => ["kv_spill", "pages", "spilled_bytes"],
        kv_spill_quota_active_limit_bytes => ["kv_spill", "quota", "active_limit_bytes"],
        kv_spill_quota_committed_bytes => ["kv_spill", "quota", "committed_bytes"],
        kv_spill_restore_p95_ms => ["kv_spill", "restores", "ms", "p95"],
        image_cache_bytes => ["image_cache", "bytes"],
        image_cache_budget_bytes => ["image_cache", "budget_bytes"],
    }

    /// splash reports `disk.writes_gated` as a yes/no string in some schema
    /// versions; anything unrecognized reads as not gated.
    pub fn disk_writes_gated(&self) -> bool {
        self.string(&["disk", "writes_gated"]) == Some("yes")
    }

    // MARK: - Weights & transport

    bool_accessors! {
        weights_released => ["weights", "released"],
        weights_restoring => ["weights", "restoring"],
        transport_ready => ["transport", "ready"],
        transport_stopped => ["transport", "stopped"],
        transport_recovering => ["transport", "recovering"],
        transport_status_stale => ["transport", "status_stale"],
        vision => ["vision"],
    }
    int_accessors! {
        transport_restarts => ["transport", "restarts"],
    }
    num_accessors! {
        idle_release_seconds => ["weights", "idle_release_seconds"],
    }

    // MARK: - Model capabilities

    pub fn input_modalities(&self) -> Vec<String> {
        self.get(&["input_modalities"])
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A trimmed-but-real shape of splash's schema-8 /status.
    const FIXTURE: &str = r#"{
      "schema_version": 8,
      "ready": true,
      "maximum_context_tokens": 1048576,
      "memory_pressure": "normal",
      "thermal_state": "nominal",
      "instance": {
        "id": "abc", "pid": 93793,
        "model": "unsloth/Qwen4-35B-A3B-GGUF:UD-Q4_K_M",
        "host": "127.0.0.1", "port": 8000,
        "started_at": 1796842250.8
      },
      "scheduler": { "queued": 0, "prefilling": 1, "decoding": 2 },
      "requests": { "submitted": 2854, "completed": 2819,
                    "cancelled": 35, "timed_out": 0, "failed": 0 },
      "metrics": {
        "prefill_tokens_per_second": 931.79,
        "decode_tokens_per_second": 295.17,
        "ttft_ms": { "p50": 100.5, "p95": 200.5 },
        "itl_ms": { "p50": 7.6, "p95": 21.6 },
        "draft_acceptance_rate": 0.626,
        "current_decode_batch": { "width": 1, "tokens_per_second": 66.4 },
        "current_prefill_batch": { "width": 2, "tokens_per_second": 931.8 }
      },
      "memory_governor": {
        "charged_bytes": 30254171136, "limit_bytes": 54549532836,
        "system_pressure": "normal", "denied_reservations": 6038
      },
      "memory_actual": { "allocated_bytes": 29240165376,
                         "peak_bytes": 52386381824 },
      "cache": { "hit_rate": 0.9947, "token_hit_rate": 0.9258,
                 "prompt_tokens": 7784609, "reused_tokens": 7206944 },
      "disk": { "used_bytes": 34359312384, "limit_bytes": 34359738368,
                "writes_gated": "no" },
      "kv": { "pages_allocated": 6656, "pages_active": 0 },
      "state": { "entries": 1406 },
      "weights": { "released": false, "idle_release_seconds": 600 },
      "vision": true,
      "input_modalities": ["text", "image", "pdf"],
      "active_requests": [
        { "id": 2858, "phase": "decode", "priority": "normal",
          "prompt_tokens": 38, "prompt_processed": 38,
          "generated_tokens": 961, "max_new_tokens": 3000,
          "kv_mode": "resident", "age_ms": 3024.7 }
      ]
    }"#;

    fn doc() -> StatusDoc {
        StatusDoc::parse(FIXTURE.as_bytes()).unwrap()
    }

    #[test]
    fn test_identity_and_state() {
        let doc = doc();
        assert!(doc.is_splash());
        assert_eq!(doc.schema_version(), Some(8));
        assert_eq!(doc.ready(), Some(true));
        assert_eq!(doc.thermal_state(), Some("nominal"));
        assert_eq!(doc.server_pid(), Some(93793));
        assert_eq!(doc.bind_port(), Some(8000));
        assert_eq!(
            doc.served_model(),
            Some("unsloth/Qwen4-35B-A3B-GGUF:UD-Q4_K_M")
        );
        assert_eq!(doc.maximum_context_tokens(), Some(1_048_576));
        assert!(doc.uptime_seconds() > 0.0);
    }

    #[test]
    fn test_throughput_and_scheduler() {
        let doc = doc();
        assert_eq!(doc.prefill_tps(), Some(931.79));
        assert_eq!(doc.decode_tps(), Some(295.17));
        assert_eq!(doc.ttft_p50_ms(), Some(100.5));
        assert_eq!(doc.itl_p95_ms(), Some(21.6));
        assert_eq!(doc.draft_acceptance(), Some(0.626));
        assert_eq!(doc.current_decode_width(), Some(1));
        assert_eq!(doc.current_prefill_tps(), Some(931.8));
        assert_eq!(doc.prefilling(), Some(1));
        assert_eq!(doc.decoding(), Some(2));
        assert_eq!(doc.requests_submitted(), Some(2854));
        assert_eq!(doc.requests_cancelled(), Some(35));
    }

    #[test]
    fn test_memory_and_cache() {
        let doc = doc();
        assert_eq!(doc.charged_bytes(), Some(30_254_171_136.0));
        assert_eq!(doc.memory_limit_bytes(), Some(54_549_532_836.0));
        assert_eq!(doc.peak_memory_bytes(), Some(52_386_381_824.0));
        assert_eq!(doc.cache_block_hit_rate(), Some(0.9947));
        assert_eq!(doc.kv_pages_allocated(), Some(6656));
        assert_eq!(doc.state_entries(), Some(1406));
        assert!(!doc.disk_writes_gated());
        assert_eq!(doc.vision(), Some(true));
        assert_eq!(doc.input_modalities(), vec!["text", "image", "pdf"]);
    }

    #[test]
    fn test_active_requests() {
        let doc = doc();
        let active = doc.active_requests();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id, 2858);
        assert_eq!(active[0].phase, "decode");
        assert_eq!(active[0].prompt_tokens, 38);
        assert_eq!(active[0].generated_tokens, 961);
        assert_eq!(active[0].max_new_tokens, 3000);
        assert_eq!(active[0].kv_mode, "resident");
        assert!((active[0].age_ms - 3024.7).abs() < 0.1);
    }

    /// The admission, spill and cache-detail blocks the storage and
    /// scheduler panes read — the shape a live splash 1.8.1 server
    /// reports (verified against GET /status).
    const FIXTURE_SURFACE: &str = r#"{
      "admission": {
        "waiting": 2, "waiting_memory": 1, "waiting_concurrency": 1,
        "oldest_wait_ms": 3200.0, "stalled_wait_ms": 1500.5,
        "held_behind_refusal": 1, "suspended": 0
      },
      "disk": {
        "write_budget_bytes": 34359738368.0,
        "written_last_day_bytes": 3670507520.0,
        "writes_deferred_ms": 85.364,
        "damage": { "checksum_failures": 2, "cut_copies": 0 }
      },
      "kv": { "active_bytes": 994836480.0, "reclaimable_bytes": 5242880.0 },
      "kv_spill": {
        "pages": { "spilled": 3, "spilled_bytes": 1059840 },
        "quota": { "active_limit_bytes": 34359738368.0, "committed_bytes": 737476608.0 },
        "restores": { "ms": { "p95": 32.768 } }
      },
      "image_cache": { "entries": 4, "bytes": 1048576.0, "budget_bytes": 268435456.0 },
      "images": { "encodes": 12 },
      "grammar_cache": { "entries": 2, "hits": 5, "misses": 1 },
      "draft_context": { "resets": 68 },
      "console": { "dropped_lines": 3 }
    }"#;

    #[test]
    fn test_surface_accessors() {
        let doc = StatusDoc::parse(FIXTURE_SURFACE.as_bytes()).unwrap();
        assert_eq!(doc.admission_waiting_memory(), Some(1));
        assert_eq!(doc.admission_waiting_concurrency(), Some(1));
        assert_eq!(doc.admission_stalled_wait_ms(), Some(1500.5));
        assert_eq!(doc.admission_held_behind_refusal(), Some(1));
        assert_eq!(doc.admission_suspended(), Some(0));
        assert_eq!(doc.disk_write_budget_bytes(), Some(34_359_738_368.0));
        assert_eq!(doc.disk_written_last_day_bytes(), Some(3_670_507_520.0));
        assert_eq!(doc.disk_writes_deferred_ms(), Some(85.364));
        assert_eq!(doc.disk_checksum_failures(), Some(2));
        assert_eq!(doc.kv_active_bytes(), Some(994_836_480.0));
        assert_eq!(doc.kv_reclaimable_bytes(), Some(5_242_880.0));
        assert_eq!(doc.kv_spill_pages_spilled(), Some(3));
        assert_eq!(doc.kv_spill_spilled_bytes(), Some(1_059_840.0));
        assert_eq!(
            doc.kv_spill_quota_active_limit_bytes(),
            Some(34_359_738_368.0)
        );
        assert_eq!(doc.kv_spill_quota_committed_bytes(), Some(737_476_608.0));
        assert_eq!(doc.kv_spill_restore_p95_ms(), Some(32.768));
        assert_eq!(doc.image_cache_entries(), Some(4));
        assert_eq!(doc.image_cache_bytes(), Some(1_048_576.0));
        assert_eq!(doc.image_cache_budget_bytes(), Some(268_435_456.0));
        assert_eq!(doc.image_encodes(), Some(12));
        assert_eq!(doc.grammar_cache_entries(), Some(2));
        assert_eq!(doc.grammar_cache_hits(), Some(5));
        assert_eq!(doc.grammar_cache_misses(), Some(1));
        assert_eq!(doc.draft_context_resets(), Some(68));
        assert_eq!(doc.console_dropped_lines(), Some(3));
    }

    /// A document without the surface blocks reads None everywhere —
    /// every pane row stays conditional on the field it shows.
    #[test]
    fn test_surface_accessors_absent() {
        let doc = doc();
        assert_eq!(doc.admission_waiting_memory(), None);
        assert_eq!(doc.admission_waiting_concurrency(), None);
        assert_eq!(doc.admission_stalled_wait_ms(), None);
        assert_eq!(doc.admission_held_behind_refusal(), None);
        assert_eq!(doc.admission_suspended(), None);
        assert_eq!(doc.disk_write_budget_bytes(), None);
        assert_eq!(doc.disk_written_last_day_bytes(), None);
        assert_eq!(doc.disk_writes_deferred_ms(), None);
        assert_eq!(doc.disk_checksum_failures(), None);
        assert_eq!(doc.kv_active_bytes(), None);
        assert_eq!(doc.kv_reclaimable_bytes(), None);
        assert_eq!(doc.kv_spill_pages_spilled(), None);
        assert_eq!(doc.kv_spill_spilled_bytes(), None);
        assert_eq!(doc.kv_spill_quota_active_limit_bytes(), None);
        assert_eq!(doc.kv_spill_quota_committed_bytes(), None);
        assert_eq!(doc.kv_spill_restore_p95_ms(), None);
        assert_eq!(doc.image_cache_entries(), None);
        assert_eq!(doc.image_cache_bytes(), None);
        assert_eq!(doc.image_cache_budget_bytes(), None);
        assert_eq!(doc.image_encodes(), None);
        assert_eq!(doc.grammar_cache_entries(), None);
        assert_eq!(doc.grammar_cache_hits(), None);
        assert_eq!(doc.grammar_cache_misses(), None);
        assert_eq!(doc.draft_context_resets(), None);
        assert_eq!(doc.console_dropped_lines(), None);
    }

    #[test]
    fn test_writes_gated_string() {
        let yes =
            StatusDoc::parse(br#"{"instance":{"pid":1},"disk":{"writes_gated":"yes"}}"#).unwrap();
        assert!(yes.disk_writes_gated());
        let no =
            StatusDoc::parse(br#"{"instance":{"pid":1},"disk":{"writes_gated":"no"}}"#).unwrap();
        assert!(!no.disk_writes_gated());
    }

    /// splash 1.8.1 added these blocks to /status: the engine's GPU time
    /// share and the strict-thinking mode with its counters.
    const FIXTURE_181: &str = r#"{
      "schema_version": 8,
      "ready": true,
      "gpu_share": { "percent": 75, "paused_ms": 1234.5 },
      "strict_thinking": {
        "mode": "auto",
        "requests": 12,
        "thinking_open_at_length": 1
      }
    }"#;

    #[test]
    fn test_engine_state_181() {
        let doc = StatusDoc::parse(FIXTURE_181.as_bytes()).unwrap();
        assert_eq!(doc.gpu_share_percent(), Some(75));
        assert_eq!(doc.gpu_share_paused_ms(), Some(1234.5));
        assert_eq!(doc.strict_thinking_mode(), Some("auto"));
        assert_eq!(doc.strict_thinking_requests(), Some(12));
        assert_eq!(doc.strict_thinking_open_at_length(), Some(1));
    }

    #[test]
    fn test_engine_state_absent_and_mistyped() {
        // A 1.8.0 document carries neither block.
        let doc = doc();
        assert_eq!(doc.gpu_share_percent(), None);
        assert_eq!(doc.gpu_share_paused_ms(), None);
        assert_eq!(doc.strict_thinking_mode(), None);
        assert_eq!(doc.strict_thinking_requests(), None);
        assert_eq!(doc.strict_thinking_open_at_length(), None);

        // Mistyped values read as None and never fail the document.
        let doc = StatusDoc::parse(
            br#"{"gpu_share": {"percent": "75", "paused_ms": {"ms": 1}},
                 "strict_thinking": {"mode": {"on": true}, "requests": "12"}}"#,
        )
        .unwrap();
        assert_eq!(doc.gpu_share_percent(), None);
        assert_eq!(doc.gpu_share_paused_ms(), None);
        assert_eq!(doc.strict_thinking_mode(), None);
        assert_eq!(doc.strict_thinking_requests(), None);
        assert_eq!(doc.strict_thinking_open_at_length(), None);
    }

    #[test]
    fn test_transport_182() {
        let doc = StatusDoc::parse(
            br#"{"transport": {"recovering": true, "status_stale": false, "restarts": 3}}"#,
        )
        .unwrap();
        assert_eq!(doc.transport_recovering(), Some(true));
        assert_eq!(doc.transport_status_stale(), Some(false));
        assert_eq!(doc.transport_restarts(), Some(3));
        // A pre-1.8.2 document carries neither new field.
        let doc = StatusDoc::parse(br#"{"transport": {"ready": true}}"#).unwrap();
        assert_eq!(doc.transport_recovering(), None);
        assert_eq!(doc.transport_restarts(), None);
    }

    #[test]
    fn test_concurrency_190() {
        let doc = StatusDoc::parse(
            br#"{"memory_plan":{"budget":{"maximum_batch_width":16,
                   "typical_requests":[{"context_tokens":4096,"requests":16},
                                       {"context_tokens":16384,"requests":9},
                                       {"requests":3},
                                       {"context_tokens":32768,"requests":4}]}},
                 "scheduler":{"decode_gap_target_ms":500}}"#,
        )
        .unwrap();
        assert_eq!(doc.maximum_batch_width(), Some(16));
        assert_eq!(doc.decode_gap_target_ms(), Some(500.0));
        // The entry without a context is dropped; the rest keep order.
        assert_eq!(
            doc.typical_requests(),
            vec![(4096, 16), (16384, 9), (32768, 4)]
        );
        // A pre-1.9.0 document carries none of it.
        let doc = StatusDoc::parse(br#"{"memory_plan":{"budget":{"concurrent_requests":4}}}"#)
            .unwrap();
        assert_eq!(doc.maximum_batch_width(), None);
        assert_eq!(doc.decode_gap_target_ms(), None);
        assert!(doc.typical_requests().is_empty());
    }

    #[test]
    fn test_engine_state_integer_json() {
        // The engine writes percent as a whole number and paused_ms as a
        // float; either numeric JSON form reads.
        let doc = StatusDoc::parse(br#"{"gpu_share": {"percent": 50, "paused_ms": 0}}"#).unwrap();
        assert_eq!(doc.gpu_share_percent(), Some(50));
        assert_eq!(doc.gpu_share_paused_ms(), Some(0.0));
    }

    #[test]
    fn test_non_splash_document() {
        let doc = StatusDoc::parse(br#"{"hello":"world"}"#).unwrap();
        assert!(!doc.is_splash());
        assert_eq!(doc.decode_tps(), None);
        assert!(doc.active_requests().is_empty());
        assert!(doc.input_modalities().is_empty());
    }

    #[test]
    fn test_invalid_json_throws() {
        assert!(StatusDoc::parse(b"not json").is_err());
    }

    /// Schema 9 (splash 1.9.2) dropped the current batch objects but
    /// kept the cumulative counters beside them, including their GPU
    /// wall-time totals: the counters read back and the batch speeds
    /// read None.
    #[test]
    fn test_schema_9_counters_without_batches() {
        let doc = StatusDoc::parse(
            br#"{
                "schema_version": 9,
                "metrics": {
                    "decode_output_tokens": 1854, "decode_wall_ms": 27500.5,
                    "prefill_input_tokens": 9216, "prefill_wall_ms": 30.25
                }
            }"#,
        )
        .unwrap();
        assert_eq!(doc.schema_version(), Some(9));
        assert_eq!(doc.decode_output_tokens(), Some(1854.0));
        assert_eq!(doc.decode_wall_ms(), Some(27500.5));
        assert_eq!(doc.prefill_input_tokens(), Some(9216.0));
        assert_eq!(doc.prefill_wall_ms(), Some(30.25));
        assert_eq!(doc.current_decode_tps(), None);
        assert_eq!(doc.current_prefill_tps(), None);
        assert_eq!(doc.current_decode_width(), None);
    }
}
