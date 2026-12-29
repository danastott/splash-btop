//! Per-second rates from splash's lifetime counters, and the trend
//! classification the THROUGHPUT arrows read. A rate is a delta between
//! two observations of a monotonically growing counter divided by the
//! seconds between them — so the caller passes the elapsed seconds in
//! and nothing here reads a clock. The batch speeds are the exception:
//! they divide a token delta by the GPU wall time the batch consumed,
//! so they need no elapsed span. A counter that goes down (the server
//! restarted) or is missing yields None for that tick and re-baselines;
//! the first observation of any counter also yields None.

use crate::status::StatusDoc;

/// One tick's rates: every figure per second, except the two batch
/// speeds, which are tokens per GPU-second. None when the counter
/// behind it cannot yield one (first observation, restart, missing
/// field, no elapsed time for the wall-clock figures).
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Rates {
    /// Completed requests per second (`requests.completed`).
    pub requests_per_second: Option<f64>,
    /// Failed plus timed-out requests per second — the error rate
    /// (`requests.failed` + `requests.timed_out`).
    pub error_rate: Option<f64>,
    /// Output tokens per second (`metrics.decode_output_tokens`).
    pub output_tps: Option<f64>,
    /// Prompt tokens per second (`metrics.prefill_input_tokens`).
    pub prompt_tps: Option<f64>,
    /// Decode tokens per GPU-second between this tick and the previous one.
    pub decode_batch_tps: Option<f64>,
    /// Prefill tokens per GPU-second between this tick and the previous one.
    pub prefill_batch_tps: Option<f64>,
    /// SSD written megabytes per second (`disk.written_bytes`).
    pub ssd_write_mbs: Option<f64>,
    /// SSD read megabytes per second (`disk.read_bytes`).
    pub ssd_read_mbs: Option<f64>,
    /// Weight megabytes read per second (`disk.weights_read_bytes`).
    pub weights_read_mbs: Option<f64>,
    /// Prefix-cache reuse tokens per second (`cache.reused_tokens`).
    pub cache_reuse_tps: Option<f64>,
}

/// The previous tick's lifetime counters, one slot per rate. A slot is
/// None until first observed, and is cleared when its field goes
/// missing — a rate must never span a gap where the counter was not
/// seen.
#[derive(Debug, Default, Clone, Copy)]
struct Prev {
    completed: Option<i64>,
    errors: Option<i64>,
    out_tokens: Option<i64>,
    in_tokens: Option<i64>,
    decode_wall: Option<f64>,
    prefill_wall: Option<f64>,
    written: Option<i64>,
    read: Option<i64>,
    weights: Option<i64>,
    reused: Option<i64>,
}

/// The lifetime counters one /status document carries, read leniently:
/// a missing field is None, never a zero.
#[derive(Debug, Default, Clone, Copy)]
struct Counters {
    completed: Option<i64>,
    errors: Option<i64>,
    out_tokens: Option<i64>,
    in_tokens: Option<i64>,
    decode_wall: Option<f64>,
    prefill_wall: Option<f64>,
    written: Option<i64>,
    read: Option<i64>,
    weights: Option<i64>,
    reused: Option<i64>,
}

impl Counters {
    fn from(doc: &StatusDoc) -> Counters {
        // The error counter spans two fields: a rate over both needs
        // both — either missing reads as missing.
        let errors = match (doc.requests_failed(), doc.requests_timed_out()) {
            (Some(f), Some(t)) => Some(f + t),
            _ => None,
        };
        Counters {
            completed: doc.requests_completed(),
            errors,
            out_tokens: doc.decode_output_tokens().map(|v| v as i64),
            in_tokens: doc.prefill_input_tokens().map(|v| v as i64),
            decode_wall: doc.decode_wall_ms(),
            prefill_wall: doc.prefill_wall_ms(),
            written: doc.disk_written_bytes(),
            read: doc.disk_read_bytes(),
            weights: doc.weights_read_bytes().map(|v| v as i64),
            reused: doc.cache_reused_tokens().map(|v| v as i64),
        }
    }
}

/// The previous tick's counters: feed it each tick's document and the
/// seconds since the previous call, get per-second rates back (the two
/// batch speeds are tokens per GPU-second instead). The first
/// observation of a counter yields None (there is nothing to
/// difference against yet); a counter that goes down means the server
/// restarted — that tick yields None for it and the lower value becomes
/// the new baseline; a missing field yields None and clears the slot,
/// so a rate never spans a gap.
#[derive(Debug, Default, Clone, Copy)]
pub struct RateTracker {
    prev: Prev,
}

impl RateTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Observe one tick. `doc` None (a failing fetch carries no fresh
    /// counters) leaves the tracker untouched and yields no rates —
    /// the stale document must not feed the deltas. `elapsed` None or
    /// not a positive finite number yields no wall-clock rates, but
    /// still baselines: the next tick differences against this
    /// observation rather than dividing by a broken span. The batch
    /// speeds divide by GPU wall time instead, so they are computed
    /// whether or not `elapsed` is usable.
    pub fn update(&mut self, doc: Option<&StatusDoc>, elapsed: Option<f64>) -> Rates {
        let Some(doc) = doc else {
            return Rates::default();
        };
        let counters = Counters::from(doc);
        let valid = elapsed.is_some_and(|e| e.is_finite() && e > 0.0);
        let elapsed = elapsed.unwrap_or(1.0);
        // Difference the batch counters against the previous baseline
        // before the wall-clock rates below overwrite `self.prev`
        // in place; reading them afterwards would difference a
        // counter against itself.
        let mut rates = Rates {
            decode_batch_tps: batch_rate(
                self.prev.out_tokens,
                self.prev.decode_wall,
                counters.out_tokens,
                counters.decode_wall,
            ),
            prefill_batch_tps: batch_rate(
                self.prev.in_tokens,
                self.prev.prefill_wall,
                counters.in_tokens,
                counters.prefill_wall,
            ),
            ..Default::default()
        };
        if valid {
            rates.requests_per_second = rate(&mut self.prev.completed, counters.completed, elapsed);
            rates.error_rate = rate(&mut self.prev.errors, counters.errors, elapsed);
            rates.output_tps = rate(&mut self.prev.out_tokens, counters.out_tokens, elapsed);
            rates.prompt_tps = rate(&mut self.prev.in_tokens, counters.in_tokens, elapsed);
            rates.ssd_write_mbs = mbs(&mut self.prev.written, counters.written, elapsed);
            rates.ssd_read_mbs = mbs(&mut self.prev.read, counters.read, elapsed);
            rates.weights_read_mbs = mbs(&mut self.prev.weights, counters.weights, elapsed);
            rates.cache_reuse_tps = rate(&mut self.prev.reused, counters.reused, elapsed);
        }
        self.prev = Prev {
            completed: counters.completed,
            errors: counters.errors,
            out_tokens: counters.out_tokens,
            in_tokens: counters.in_tokens,
            decode_wall: counters.decode_wall,
            prefill_wall: counters.prefill_wall,
            written: counters.written,
            read: counters.read,
            weights: counters.weights,
            reused: counters.reused,
        };
        rates
    }
}

/// The live decode speed: splash <= 1.9.1 reports the current batch's
/// `tokens_per_second` directly, and it wins unchanged. splash 1.9.2
/// dropped the batch objects, so the counter-derived GPU-second speed
/// from `rates` stands in instead.
pub fn live_decode_tps(doc: &StatusDoc, rates: &Rates) -> Option<f64> {
    doc.current_decode_tps().or(rates.decode_batch_tps)
}

/// The live prefill speed: splash <= 1.9.1 reports the current batch's
/// `tokens_per_second` directly, and it wins unchanged. splash 1.9.2
/// dropped the batch objects, so the counter-derived GPU-second speed
/// from `rates` stands in instead.
pub fn live_prefill_tps(doc: &StatusDoc, rates: &Rates) -> Option<f64> {
    doc.current_prefill_tps().or(rates.prefill_batch_tps)
}

/// One counter's per-second rate: None on a first observation, a
/// restart (the counter went down) or a missing reading; otherwise the
/// delta over the elapsed seconds. The previous slot is updated either
/// way — a missing field clears it, so no rate ever spans a gap.
fn rate(prev: &mut Option<i64>, cur: Option<i64>, elapsed: f64) -> Option<f64> {
    let out = match (*prev, cur) {
        (_, None) => None,
        (None, Some(_)) => None,
        (Some(p), Some(c)) if c < p => None,
        (Some(p), Some(c)) => Some((c - p) as f64 / elapsed),
    };
    *prev = cur;
    out
}

/// The bytes variant: megabytes per second (decimal MB, the unit the
/// SSD counters' size reads best in).
fn mbs(prev: &mut Option<i64>, cur: Option<i64>, elapsed: f64) -> Option<f64> {
    rate(prev, cur, elapsed).map(|v| v / 1_000_000.0)
}

/// A batch's tokens per GPU-second between two observations of its
/// token counter and its GPU wall-time counter: the token delta over
/// the wall milliseconds elapsed, in seconds. None when any reading
/// is missing (a rate never spans a gap), when the tokens did not
/// advance, or when the wall time did not advance — a counter that
/// went down is a server restart, whose new baseline yields no rate
/// this tick either.
fn batch_rate(
    prev_tokens: Option<i64>,
    prev_wall: Option<f64>,
    cur_tokens: Option<i64>,
    cur_wall: Option<f64>,
) -> Option<f64> {
    let (prev_tokens, prev_wall, cur_tokens, cur_wall) =
        (prev_tokens?, prev_wall?, cur_tokens?, cur_wall?);
    let d_tokens = cur_tokens - prev_tokens;
    let d_wall_ms = cur_wall - prev_wall;
    if d_tokens <= 0 || d_wall_ms <= 0.0 {
        return None;
    }
    let rate = d_tokens as f64 / (d_wall_ms / 1000.0);
    (rate.is_finite() && rate > 0.0).then_some(rate)
}

// MARK: - Trend

/// Which way a series is moving: rising, falling, or flat inside the
/// dead band. Direction only — the caller owns whether up is worse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trend {
    Up,
    Down,
    Flat,
}

/// The samples the trend compares: the newest `RECENT` against the
/// `PRIOR` before them.
const RECENT: usize = 10;
const PRIOR: usize = 30;

/// Inside this relative change the trend reads flat — a tenth of the
/// baseline absorbs the jitter of a live server.
const DEAD_BAND: f64 = 0.10;

/// The direction of the newest ~10 samples against the ~30 before
/// them, by their means: Up/Down past a 10% dead band, Flat inside.
/// None when there is too little data — fewer than one present sample
/// on either side of the split (a window of ten samples or less has
/// no prior to compare against). None readings are skipped: the means
/// are over the samples that exist.
pub fn trend(values: &[Option<f64>]) -> Option<Trend> {
    let n = values.len();
    if n <= RECENT {
        return None; // no prior window yet
    }
    let recent_start = n - RECENT;
    let prior_start = recent_start.saturating_sub(PRIOR);
    let recent = mean(&values[recent_start..]);
    let prior = mean(&values[prior_start..recent_start]);
    let (recent, prior) = (recent?, prior?);
    if prior > 0.0 {
        let rel = (recent - prior) / prior;
        Some(if rel > DEAD_BAND {
            Trend::Up
        } else if rel < -DEAD_BAND {
            Trend::Down
        } else {
            Trend::Flat
        })
    } else if prior == 0.0 {
        // A zero baseline has no relative change: any rise reads up,
        // anything else flat.
        Some(if recent > 0.0 { Trend::Up } else { Trend::Flat })
    } else {
        None // a negative mean is outside every series here — no call
    }
}

/// The mean of the present samples, None when there are none.
fn mean(values: &[Option<f64>]) -> Option<f64> {
    let mut sum = 0.0f64;
    let mut count = 0usize;
    for v in values.iter().filter_map(|v| *v) {
        sum += v;
        count += 1;
    }
    (count > 0).then_some(sum / count as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A document with the counter fields the rates read.
    fn doc(json: &str) -> StatusDoc {
        StatusDoc::parse(json.as_bytes()).unwrap()
    }

    /// A full-counter document at one completed value: the fixture
    /// builder for the counter-only cases.
    fn completed_doc(completed: i64) -> String {
        format!(
            r#"{{"requests": {{"completed": {completed}, "failed": 0, "timed_out": 0}},
                "metrics": {{"decode_output_tokens": 0, "prefill_input_tokens": 0}},
                "disk": {{"written_bytes": 0, "read_bytes": 0,
                          "weights_read_bytes": 0}},
                "cache": {{"reused_tokens": 0}}}}"#
        )
    }

    const BASE: &str = r#"{
        "requests": {"completed": 100, "failed": 2, "timed_out": 1},
        "metrics": {"decode_output_tokens": 1000, "prefill_input_tokens": 500},
        "disk": {"written_bytes": 2000000, "read_bytes": 1000000,
                 "weights_read_bytes": 500000},
        "cache": {"reused_tokens": 300}
    }"#;

    /// The first observation baselines and yields nothing: a rate needs
    /// two observations to difference. The second differences against
    /// the first — a counter that held reads 0/s, not None.
    #[test]
    fn test_first_observation_yields_none() {
        let mut t = RateTracker::new();
        let d = doc(BASE);
        let r = t.update(Some(&d), None);
        assert_eq!(r, Rates::default());
        let r = t.update(Some(&d), Some(1.0));
        assert_eq!(r.requests_per_second, Some(0.0));
        assert_eq!(r.output_tps, Some(0.0));
    }

    /// The happy path: every delta over the elapsed seconds, hand
    /// computed.
    #[test]
    fn test_rates_delta_over_elapsed() {
        let mut t = RateTracker::new();
        let d0 = doc(BASE);
        t.update(Some(&d0), None);
        let d1 = doc(r#"{
            "requests": {"completed": 150, "failed": 3, "timed_out": 2},
            "metrics": {"decode_output_tokens": 2500, "prefill_input_tokens": 1500},
            "disk": {"written_bytes": 12000000, "read_bytes": 3000000,
                     "weights_read_bytes": 1500000},
            "cache": {"reused_tokens": 1300}
        }"#);
        let r = t.update(Some(&d1), Some(2.0));
        assert_eq!(r.requests_per_second, Some(25.0));
        assert_eq!(r.error_rate, Some(1.0)); // (3-2)+(2-1) over 2 s
        assert_eq!(r.output_tps, Some(750.0));
        assert_eq!(r.prompt_tps, Some(500.0));
        assert_eq!(r.ssd_write_mbs, Some(5.0)); // 10 MB over 2 s
        assert_eq!(r.ssd_read_mbs, Some(1.0));
        assert_eq!(r.weights_read_mbs, Some(0.5));
        assert_eq!(r.cache_reuse_tps, Some(500.0));
    }

    /// A counter that goes down is a server restart: that tick yields
    /// None for it, the lower value re-baselines, and the next delta
    /// measures against the new baseline.
    #[test]
    fn test_restart_rebases() {
        let mut t = RateTracker::new();
        let d0 = doc(BASE); // completed 100
        t.update(Some(&d0), None);
        let restart = doc(r#"{
            "requests": {"completed": 40, "failed": 0, "timed_out": 0},
            "metrics": {"decode_output_tokens": 10, "prefill_input_tokens": 5},
            "disk": {"written_bytes": 100, "read_bytes": 0,
                     "weights_read_bytes": 0},
            "cache": {"reused_tokens": 1}
        }"#);
        let r = t.update(Some(&restart), Some(1.0));
        assert_eq!(r.requests_per_second, None, "the counter went down");
        assert_eq!(r.output_tps, None);
        assert_eq!(r.ssd_write_mbs, None);
        // Re-baselined at 40: 55 one second later reads 15/s.
        let after = doc(r#"{
            "requests": {"completed": 55, "failed": 0, "timed_out": 0},
            "metrics": {"decode_output_tokens": 25, "prefill_input_tokens": 10},
            "disk": {"written_bytes": 200, "read_bytes": 0,
                     "weights_read_bytes": 0},
            "cache": {"reused_tokens": 4}
        }"#);
        let r = t.update(Some(&after), Some(1.0));
        assert_eq!(r.requests_per_second, Some(15.0));
        assert_eq!(r.output_tps, Some(15.0));
    }

    /// A missing field yields None for that tick and clears the slot:
    /// when the field returns, the observation re-baselines instead of
    /// differencing across the gap the counter was unseen in.
    #[test]
    fn test_missing_field_none_and_rebases() {
        let mut t = RateTracker::new();
        let d0 = doc(BASE); // completed 100
        t.update(Some(&d0), None);
        // completed missing: no rate for it, and the slot clears. The
        // error fields are present and held (BASE counted 3), so the
        // error rate still reads — 0/s.
        let gone = doc(r#"{"requests": {"failed": 3, "timed_out": 0}}"#);
        let r = t.update(Some(&gone), Some(1.0));
        assert_eq!(r.requests_per_second, None, "counter missing");
        assert_eq!(r.error_rate, Some(0.0), "present fields still rate");
        // The field returns at 150: the slot was cleared, so this tick
        // baselines rather than reading a bogus 50/s.
        let back = doc(&completed_doc(150));
        let r = t.update(Some(&back), Some(1.0));
        assert_eq!(r.requests_per_second, None, "re-baselined, not 50/s");
        let next = doc(&completed_doc(160));
        let r = t.update(Some(&next), Some(1.0));
        assert_eq!(r.requests_per_second, Some(10.0));
    }

    /// A failing fetch carries no fresh counters: no rates, and the
    /// tracker keeps its baseline so recovery differences against the
    /// last good observation.
    #[test]
    fn test_no_doc_keeps_baseline() {
        let mut t = RateTracker::new();
        let d0 = doc(BASE);
        t.update(Some(&d0), None);
        assert_eq!(t.update(None, Some(1.0)), Rates::default());
        let d1 = doc(&completed_doc(140));
        let r = t.update(Some(&d1), Some(2.0));
        assert_eq!(r.requests_per_second, Some(20.0));
    }

    /// A broken elapsed span (zero, negative, non-finite) yields no
    /// rates but still baselines, so the next tick's rate is correct
    /// for its own span.
    #[test]
    fn test_bad_elapsed_baselines() {
        let mut t = RateTracker::new();
        let d0 = doc(BASE);
        t.update(Some(&d0), Some(0.0)); // first tick anyway
        let d1 = doc(&completed_doc(130));
        let r = t.update(Some(&d1), Some(-1.0));
        assert_eq!(r, Rates::default(), "a negative span yields nothing");
        let d2 = doc(&completed_doc(130));
        let r = t.update(Some(&d2), Some(1.0));
        assert_eq!(r.requests_per_second, Some(0.0), "counter held steady");
    }

    /// The batch speeds difference the token counters against the GPU
    /// wall-time counters, in tokens per GPU-second — and need no
    /// elapsed span, so a second `update` with `elapsed` None rates
    /// them just as a timed one would.
    #[test]
    fn test_batch_rates_from_counters() {
        let mut t = RateTracker::new();
        let d0 = doc(r#"{
            "metrics": {"decode_output_tokens": 500, "decode_wall_ms": 4000,
                        "prefill_input_tokens": 1000, "prefill_wall_ms": 200}
        }"#);
        let r = t.update(Some(&d0), None);
        assert_eq!(r.decode_batch_tps, None, "first observation");
        assert_eq!(r.prefill_batch_tps, None, "first observation");
        let d1 = doc(r#"{
            "metrics": {"decode_output_tokens": 700, "decode_wall_ms": 5000,
                        "prefill_input_tokens": 4000, "prefill_wall_ms": 700}
        }"#);
        let r = t.update(Some(&d1), None);
        assert_eq!(r.decode_batch_tps, Some(200.0)); // 200 tokens / 1.0 GPU-s
        assert_eq!(r.prefill_batch_tps, Some(6000.0)); // 3000 tokens / 0.5 GPU-s
    }

    /// A counter that goes down — tokens or wall time — is a restart:
    /// that tick yields None, the lower value re-baselines, and the
    /// next tick advancing from the new baseline rates again.
    #[test]
    fn test_batch_rates_restart_rebases() {
        let mut t = RateTracker::new();
        let d0 = doc(r#"{
            "metrics": {"decode_output_tokens": 500, "decode_wall_ms": 4000,
                        "prefill_input_tokens": 1000, "prefill_wall_ms": 200}
        }"#);
        t.update(Some(&d0), None);
        let down = doc(r#"{
            "metrics": {"decode_output_tokens": 100, "decode_wall_ms": 1000,
                        "prefill_input_tokens": 500, "prefill_wall_ms": 100}
        }"#);
        let r = t.update(Some(&down), Some(1.0));
        assert_eq!(r.decode_batch_tps, None, "counters went down");
        assert_eq!(r.prefill_batch_tps, None, "counters went down");
        let after = doc(r#"{
            "metrics": {"decode_output_tokens": 300, "decode_wall_ms": 2000,
                        "prefill_input_tokens": 2000, "prefill_wall_ms": 600}
        }"#);
        let r = t.update(Some(&after), Some(1.0));
        assert_eq!(r.decode_batch_tps, Some(200.0));
        assert_eq!(r.prefill_batch_tps, Some(3000.0));
        // Wall time alone going down is a restart too, even while the
        // token counter advances.
        let wall_down = doc(r#"{
            "metrics": {"decode_output_tokens": 500, "decode_wall_ms": 1500,
                        "prefill_input_tokens": 3500, "prefill_wall_ms": 1100}
        }"#);
        let r = t.update(Some(&wall_down), Some(1.0));
        assert_eq!(r.decode_batch_tps, None, "wall counter went down");
        assert_eq!(r.prefill_batch_tps, Some(3000.0));
        let next = doc(r#"{
            "metrics": {"decode_output_tokens": 700, "decode_wall_ms": 2500,
                        "prefill_input_tokens": 5000, "prefill_wall_ms": 1600}
        }"#);
        let r = t.update(Some(&next), Some(1.0));
        assert_eq!(r.decode_batch_tps, Some(200.0));
        assert_eq!(r.prefill_batch_tps, Some(3000.0));
    }

    /// Idle tokens rate None, and a missing wall field clears the
    /// baseline: the first document carrying it again re-baselines
    /// rather than differencing across the gap.
    #[test]
    fn test_batch_rates_idle_and_missing_wall() {
        let mut t = RateTracker::new();
        let d0 = doc(r#"{
            "metrics": {"decode_output_tokens": 500, "decode_wall_ms": 4000,
                        "prefill_input_tokens": 1000, "prefill_wall_ms": 200}
        }"#);
        t.update(Some(&d0), None);
        let idle = doc(r#"{
            "metrics": {"decode_output_tokens": 500, "decode_wall_ms": 5000,
                        "prefill_input_tokens": 1000, "prefill_wall_ms": 200}
        }"#);
        let r = t.update(Some(&idle), Some(1.0));
        assert_eq!(r.decode_batch_tps, None, "no tokens advanced");
        assert_eq!(r.prefill_batch_tps, None, "no tokens advanced");
        let gone =
            doc(r#"{"metrics": {"decode_output_tokens": 700, "prefill_input_tokens": 2000}}"#);
        let r = t.update(Some(&gone), Some(1.0));
        assert_eq!(r.decode_batch_tps, None, "wall field missing");
        assert_eq!(r.prefill_batch_tps, None, "wall field missing");
        let back = doc(r#"{
            "metrics": {"decode_output_tokens": 900, "decode_wall_ms": 6000,
                        "prefill_input_tokens": 3000, "prefill_wall_ms": 700}
        }"#);
        let r = t.update(Some(&back), Some(1.0));
        assert_eq!(r.decode_batch_tps, None, "first since the gap");
        assert_eq!(r.prefill_batch_tps, None, "first since the gap");
        let next = doc(r#"{
            "metrics": {"decode_output_tokens": 1100, "decode_wall_ms": 7000,
                        "prefill_input_tokens": 6000, "prefill_wall_ms": 1200}
        }"#);
        let r = t.update(Some(&next), Some(1.0));
        assert_eq!(r.decode_batch_tps, Some(200.0));
        assert_eq!(r.prefill_batch_tps, Some(6000.0));
    }

    /// A failing fetch leaves the batch baselines untouched, so the
    /// next good poll still differences against the last good one.
    #[test]
    fn test_batch_rates_no_doc_keeps_baseline() {
        let mut t = RateTracker::new();
        let d0 = doc(r#"{
            "metrics": {"decode_output_tokens": 500, "decode_wall_ms": 4000,
                        "prefill_input_tokens": 1000, "prefill_wall_ms": 200}
        }"#);
        t.update(Some(&d0), None);
        assert_eq!(t.update(None, Some(1.0)), Rates::default());
        let d1 = doc(r#"{
            "metrics": {"decode_output_tokens": 700, "decode_wall_ms": 5000,
                        "prefill_input_tokens": 4000, "prefill_wall_ms": 700}
        }"#);
        let r = t.update(Some(&d1), Some(1.0));
        assert_eq!(r.decode_batch_tps, Some(200.0));
        assert_eq!(r.prefill_batch_tps, Some(6000.0));
    }

    /// The legacy batch speed wins when a document carries one;
    /// without it the counter-derived speed stands in, and with
    /// neither there is no speed.
    #[test]
    fn test_live_tps_prefers_legacy_batch() {
        let rates = Rates {
            decode_batch_tps: Some(200.0),
            prefill_batch_tps: Some(6000.0),
            ..Default::default()
        };
        let legacy = doc(r#"{
            "metrics": {
                "current_decode_batch": {"width": 1, "tokens_per_second": 66.4},
                "current_prefill_batch": {"width": 2, "tokens_per_second": 931.8}
            }
        }"#);
        assert_eq!(live_decode_tps(&legacy, &rates), Some(66.4));
        assert_eq!(live_prefill_tps(&legacy, &rates), Some(931.8));
        let no_batch = doc(r#"{"metrics": {}}"#);
        assert_eq!(live_decode_tps(&no_batch, &rates), Some(200.0));
        assert_eq!(live_prefill_tps(&no_batch, &rates), Some(6000.0));
        assert_eq!(live_decode_tps(&no_batch, &Rates::default()), None);
        assert_eq!(live_prefill_tps(&no_batch, &Rates::default()), None);
    }

    /// The trend compares the newest ten against the thirty before:
    /// up, down, and flat inside the 10% dead band.
    #[test]
    fn test_trend_classification() {
        let rising: Vec<Option<f64>> = (0..40)
            .map(|i| Some(if i < 30 { 1.0 } else { 2.0 }))
            .collect();
        assert_eq!(trend(&rising), Some(Trend::Up));
        let falling: Vec<Option<f64>> = rising.iter().rev().copied().collect();
        assert_eq!(trend(&falling), Some(Trend::Down));
        let steady: Vec<Option<f64>> = std::iter::repeat_n(Some(5.0), 40).collect();
        assert_eq!(trend(&steady), Some(Trend::Flat));
    }

    /// The dead band: a 5% rise reads flat, a 15% rise reads up; the
    /// band is relative to the prior mean.
    #[test]
    fn test_trend_dead_band() {
        let mut vals: Vec<Option<f64>> = std::iter::repeat_n(Some(1.0), 40).collect();
        for v in vals.iter_mut().skip(30) {
            *v = Some(1.05);
        }
        assert_eq!(trend(&vals), Some(Trend::Flat), "5% is inside the band");
        for v in vals.iter_mut().skip(30) {
            *v = Some(1.15);
        }
        assert_eq!(trend(&vals), Some(Trend::Up), "15% is past it");
        for v in vals.iter_mut().skip(30) {
            *v = Some(0.85);
        }
        assert_eq!(trend(&vals), Some(Trend::Down));
    }

    /// Too little data reads None: ten samples or fewer have no prior
    /// window, and all-None windows have no means.
    #[test]
    fn test_trend_too_little_data() {
        assert_eq!(trend(&[]), None);
        assert_eq!(trend(&[Some(1.0); 10]), None);
        let mut vals: Vec<Option<f64>> = std::iter::repeat_n(None, 40).collect();
        assert_eq!(trend(&vals), None, "no present samples");
        // A present prior against a few present recent samples still
        // reads a direction.
        for v in vals.iter_mut().take(30) {
            *v = Some(1.0);
        }
        for v in vals.iter_mut().skip(35) {
            *v = Some(2.0);
        }
        assert_eq!(trend(&vals), Some(Trend::Up));
    }

    /// None readings are skipped, and a zero baseline with a rise reads
    /// up rather than dividing by zero.
    #[test]
    fn test_trend_gaps_and_zero_baseline() {
        // Prior window all None, recent present: no prior mean → None.
        let mut vals: Vec<Option<f64>> = std::iter::repeat_n(None, 40).collect();
        for v in vals.iter_mut().skip(30) {
            *v = Some(1.0);
        }
        assert_eq!(trend(&vals), None);
        // Zero baseline, recent rises: up.
        let mut vals: Vec<Option<f64>> = std::iter::repeat_n(Some(0.0), 40).collect();
        for v in vals.iter_mut().skip(30) {
            *v = Some(0.5);
        }
        assert_eq!(trend(&vals), Some(Trend::Up));
        // Zero baseline, still zero: flat.
        let vals: Vec<Option<f64>> = std::iter::repeat_n(Some(0.0), 40).collect();
        assert_eq!(trend(&vals), Some(Trend::Flat));
    }
}
