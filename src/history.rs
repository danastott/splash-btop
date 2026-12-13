//! The ring behind the HISTORY bars: six hours of samples at the
//! current interval (capped so memory stays sane), the window slicing
//! the chart zooms through, and a best-effort persistence to
//! `~/.config/splash-btop/history.json` so the chart survives
//! restarts. One sample is one tick of the event loop.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::procutil;

#[derive(Debug, Default, Clone, Copy)]
pub struct Sample {
    pub decode_tps: Option<f64>,
    pub prefill_tps: Option<f64>,
    pub cache_hit: Option<f64>,
    pub gpu: Option<f64>,
    pub cpu: Option<f64>,
    pub ram: Option<f64>,
    pub ttft_ms: Option<f64>,
    pub itl_ms: Option<f64>,
    pub queue: Option<f64>,
    pub mem_frac: Option<f64>,
    /// Completed requests per second — the lifetime counter's rate.
    pub req_rate: Option<f64>,
    /// SSD writes in megabytes per second.
    pub ssd_write_mbs: Option<f64>,
    /// KV pages in use as a fraction of those allocated.
    pub kv_frac: Option<f64>,
}

/// The ring's hard cap: six hours at a 0.1 s interval would be 216k
/// samples, so the cap keeps the ring near 8 MB of memory — at 0.1 s it
/// covers ~83 minutes instead of six hours.
pub const MAX_SAMPLES: usize = 50_000;

/// Six hours in seconds — the longest history window and the ring's
/// default span at any interval.
const SIX_HOURS: f64 = 6.0 * 3600.0;

/// The ring holds six hours of samples at `interval` (already screened
/// into 0.1...86400 by [crate::sanitize_interval]), capped at
/// [MAX_SAMPLES], with the old fixed 120-sample ring as the floor so
/// slow intervals still have something to draw.
pub fn ring_capacity(interval: f64) -> usize {
    ((SIX_HOURS / interval).ceil() as usize).clamp(120, MAX_SAMPLES)
}

pub struct History {
    samples: Vec<Sample>,
    capacity: usize,
}

impl History {
    pub fn new(capacity: usize) -> Self {
        History {
            samples: Vec::with_capacity(capacity),
            capacity,
        }
    }

    /// Grow the ring so it can hold at least `min` samples, keeping the
    /// existing ones. The event loop sizes this to the terminal width so
    /// the bars span the chart pane on wide terminals; the ring never
    /// shrinks.
    pub fn grow(&mut self, min: usize) {
        if min > self.capacity {
            self.capacity = min;
            self.samples.reserve(min - self.samples.len());
        }
    }

    pub fn push(&mut self, sample: Sample) {
        self.samples.push(sample);
        if self.samples.len() > self.capacity {
            let excess = self.samples.len() - self.capacity;
            self.samples.drain(..excess);
        }
    }

    /// The buffered samples, oldest first.
    pub fn samples(&self) -> &[Sample] {
        &self.samples
    }

    /// Insert `n` all-None gap samples at the old end — the honest gap
    /// between a persisted save and now. Capped at the ring capacity:
    /// only the newest `capacity` samples survive a gap anyway, and the
    /// cap keeps a save from weeks ago from looping for minutes.
    pub fn pad(&mut self, n: usize) {
        for _ in 0..n.min(self.capacity) {
            self.push(Sample::default());
        }
    }

    /// The newest `n` samples' values for one field, oldest first
    /// (missing values included as None, so the chart draws gaps) —
    /// the whole ring when `n` reaches past its length. This is the
    /// chart's zoom window: `n` samples is `window / interval`.
    pub fn values_tail(&self, field: fn(&Sample) -> Option<f64>, n: usize) -> Vec<Option<f64>> {
        let start = self.samples.len().saturating_sub(n);
        self.samples[start..].iter().map(field).collect()
    }
}

// MARK: - Persistence

/// The persisted file's schema version. Files at any other version read
/// as empty rather than guessing at a format they were not written for.
const VERSION: u32 = 1;

/// The persisted ring: versioned, human-debuggable JSON. Series are
/// stored BY NAME so a later release that adds or removes a series
/// still loads the file — missing series read as all-None, unknown keys
/// are ignored. Values are f32 rounded to two decimals (the file is for
/// eyeballing across restarts, not lossless storage); None is null.
#[derive(Debug, Serialize, Deserialize)]
struct File {
    version: u32,
    /// The sample interval the ring was recorded at. A mismatch with
    /// the current interval DROPS the file instead of resampling it:
    /// resampling would either stretch or squeeze the time axis (the
    /// saved samples' spacing is the only spacing the file knows), and
    /// an honest empty chart that refills within one window beats a
    /// distorted one.
    interval: f64,
    /// When the ring was saved (RFC 3339, UTC). The elapsed time since
    /// then becomes None gap samples before the first saved one.
    saved_at: String,
    /// Series name → samples, oldest first.
    series: BTreeMap<String, Vec<Option<f32>>>,
}

/// The series names in [Sample] field order — the file's keys.
const FIELD_NAMES: [&str; 13] = [
    "decode_tps",
    "prefill_tps",
    "cache_hit",
    "gpu",
    "cpu",
    "ram",
    "ttft_ms",
    "itl_ms",
    "queue",
    "mem_frac",
    "req_rate",
    "ssd_write_mbs",
    "kv_frac",
];

/// The [Sample] accessor for each name in [FIELD_NAMES].
const FIELD_GETTERS: [fn(&Sample) -> Option<f64>; 13] = [
    |s| s.decode_tps,
    |s| s.prefill_tps,
    |s| s.cache_hit,
    |s| s.gpu,
    |s| s.cpu,
    |s| s.ram,
    |s| s.ttft_ms,
    |s| s.itl_ms,
    |s| s.queue,
    |s| s.mem_frac,
    |s| s.req_rate,
    |s| s.ssd_write_mbs,
    |s| s.kv_frac,
];

pub fn path() -> Option<PathBuf> {
    procutil::home().map(|h| h.join(".config/splash-btop/history.json"))
}

/// What a loaded file yields: `gap` None samples to insert before the
/// saved ones (the honest elapsed time since the save, capped at
/// [MAX_SAMPLES]), and the samples themselves, oldest first. A missing,
/// corrupt, foreign, version-mismatched or interval-mismatched file
/// yields nothing.
#[derive(Debug, Default)]
pub struct Loaded {
    pub gap: usize,
    pub samples: Vec<Sample>,
}

/// Load the ring persisted at this run's sample interval.
pub fn load(interval: f64) -> Loaded {
    match path() {
        Some(path) => load_from(&path, interval),
        None => Loaded::default(),
    }
}

/// Reads a persisted ring for `interval`'s sample spacing.
pub fn load_from(path: &Path, interval: f64) -> Loaded {
    load_at(path, interval, chrono::Utc::now())
}

fn load_at(path: &Path, interval: f64, now: chrono::DateTime<chrono::Utc>) -> Loaded {
    let empty = || Loaded::default();
    let Ok(text) = std::fs::read_to_string(path) else {
        return empty();
    };
    let Ok(file) = serde_json::from_str::<File>(&text) else {
        return empty();
    };
    if file.version != VERSION || file.interval != interval {
        return empty();
    }
    let Ok(saved_at) = chrono::DateTime::parse_from_rfc3339(&file.saved_at) else {
        return empty();
    };
    let saved_at = saved_at.with_timezone(&chrono::Utc);
    // The honest gap: elapsed seconds at the current interval, capped so
    // a save from long ago cannot flood the loader (the ring would drop
    // the saved samples behind it anyway). A future saved_at — clock
    // skew — reads as no gap: the negative delta fails to_std and the
    // zero default stands.
    let elapsed = (now - saved_at).to_std().unwrap_or_default();
    let gap = ((elapsed.as_secs_f64() / interval) as usize).min(MAX_SAMPLES);
    // Series by name: each array holds samples oldest-first. A series
    // missing from the file reads as None for every sample; unknown
    // keys are ignored; arrays shorter than the longest read as None
    // past their end.
    let columns: Vec<Vec<Option<f64>>> = FIELD_NAMES
        .iter()
        .map(|name| {
            file.series
                .get(*name)
                .map(|v| v.iter().map(|o| o.map(f64::from)).collect())
                .unwrap_or_default()
        })
        .collect();
    let len = columns.iter().map(|v| v.len()).max().unwrap_or(0);
    let col = |i: usize, c: usize| -> Option<f64> { columns[c].get(i).copied().flatten() };
    let samples = (0..len)
        .map(|i| Sample {
            decode_tps: col(i, 0),
            prefill_tps: col(i, 1),
            cache_hit: col(i, 2),
            gpu: col(i, 3),
            cpu: col(i, 4),
            ram: col(i, 5),
            ttft_ms: col(i, 6),
            itl_ms: col(i, 7),
            queue: col(i, 8),
            mem_frac: col(i, 9),
            req_rate: col(i, 10),
            ssd_write_mbs: col(i, 11),
            kv_frac: col(i, 12),
        })
        .collect();
    Loaded { gap, samples }
}

/// Best-effort save to the real path; a monitor never dies over a
/// history write.
pub fn save(history: &History, interval: f64) {
    if let Some(path) = path() {
        save_to(history, interval, &path);
    }
}

/// Writes the ring as JSON through a temp file and rename, so a crash
/// mid-write cannot truncate the file the next run loads — atomic like
/// the config save.
pub fn save_to(history: &History, interval: f64, path: &Path) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut series = BTreeMap::new();
    for (name, get) in FIELD_NAMES.iter().zip(FIELD_GETTERS) {
        series.insert(
            (*name).to_string(),
            history
                .samples()
                .iter()
                .map(|s| get(s).map(round2))
                .collect(),
        );
    }
    let file = File {
        version: VERSION,
        interval,
        saved_at: chrono::Utc::now().to_rfc3339(),
        series,
    };
    // Compact, not pretty: a six-hour ring is ~200k numbers and
    // one-per-line JSON would triple the file for no debuggability
    // gain a human scrolling a dump needs.
    let Ok(text) = serde_json::to_string(&file) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, text).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

/// Two decimals: enough for eyeballing a restart's chart, small enough
/// to keep the file compact.
fn round2(v: f64) -> f32 {
    let v = v as f32;
    (v * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(tps: Option<f64>) -> Sample {
        Sample {
            decode_tps: tps,
            ..Default::default()
        }
    }

    #[test]
    fn test_ring_capacity() {
        let mut history = History::new(3);
        for i in 0..5 {
            history.push(sample(Some(i as f64)));
        }
        let values = history.values_tail(|s| s.decode_tps, 10);
        assert_eq!(values, vec![Some(2.0), Some(3.0), Some(4.0)]);
    }

    #[test]
    fn test_grow_covers_wider_chart_columns() {
        let mut history = History::new(120);
        for i in 0..120 {
            history.push(sample(Some(i as f64)));
        }
        // Grow to a 200-column chart pane, keeping the buffered samples.
        history.grow(200);
        for i in 120..200 {
            history.push(sample(Some(i as f64)));
        }
        let values = history.values_tail(|s| s.decode_tps, 1000);
        assert_eq!(values.len(), 200, "the ring now spans 200 columns");
        // Right-edge "now" with 1:1 columns: the oldest sample survives
        // the growth and the newest sits last.
        assert_eq!(values.first(), Some(&Some(0.0)));
        assert_eq!(values.last(), Some(&Some(199.0)));
    }

    /// The chart's window slice: the newest n samples, the whole ring
    /// when n reaches past it, nothing when n is 0.
    #[test]
    fn test_values_tail_takes_newest() {
        let mut h = History::new(10);
        for i in 0..5 {
            h.push(sample(Some(i as f64)));
        }
        assert_eq!(
            h.values_tail(|s| s.decode_tps, 3),
            vec![Some(2.0), Some(3.0), Some(4.0)]
        );
        assert_eq!(h.values_tail(|s| s.decode_tps, 99).len(), 5);
        assert!(h.values_tail(|s| s.decode_tps, 0).is_empty());
    }

    /// Gap padding is capped at the ring capacity: a huge gap evicts
    /// everything older than the ring, and samples pushed after the
    /// gap still land newest.
    #[test]
    fn test_pad_inserts_capped_gaps() {
        let mut h = History::new(4);
        h.push(sample(Some(1.0)));
        h.pad(10);
        h.push(sample(Some(2.0)));
        assert_eq!(h.samples().len(), 4);
        assert_eq!(
            h.values_tail(|s| s.decode_tps, 99),
            vec![None, None, None, Some(2.0)]
        );
    }

    #[test]
    fn test_ring_capacity_six_hours_capped() {
        assert_eq!(ring_capacity(1.0), 21_600);
        assert_eq!(ring_capacity(0.5), 43_200);
        // 0.1 s would want 216k samples: the cap holds the line.
        assert_eq!(ring_capacity(0.1), MAX_SAMPLES);
        // A day between samples: the 120-sample floor stays.
        assert_eq!(ring_capacity(86_400.0), 120);
    }

    /// save_to/load_from round-trip through an explicit path — the seam
    /// the real history path delegates to. Values are binary-exact at
    /// two decimals so the comparison is exact.
    #[test]
    fn test_persistence_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.json");
        let mut h = History::new(10);
        h.push(Sample {
            decode_tps: Some(12.25),
            gpu: Some(0.5),
            ttft_ms: Some(123.5),
            cache_hit: None,
            ..Default::default()
        });
        h.push(Sample {
            decode_tps: Some(7.0),
            queue: Some(3.0),
            ..Default::default()
        });
        save_to(&h, 1.0, &path);
        let loaded = load_from(&path, 1.0);
        assert_eq!(loaded.gap, 0, "saved a moment ago: no gap");
        assert_eq!(loaded.samples.len(), 2);
        assert_eq!(loaded.samples[0].decode_tps, Some(12.25));
        assert_eq!(loaded.samples[0].gpu, Some(0.5));
        assert_eq!(loaded.samples[0].ttft_ms, Some(123.5));
        assert_eq!(loaded.samples[0].cache_hit, None);
        assert_eq!(loaded.samples[1].queue, Some(3.0));
        // The file is compact and human-debuggable: series by name,
        // null for a missing value.
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"decode_tps\""), "{text}");
        assert!(text.contains("null"), "{text}");
    }

    /// Rounding: two decimals, within float tolerance.
    #[test]
    fn test_persistence_rounds_to_two_decimals() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.json");
        let mut h = History::new(4);
        h.push(sample(Some(1.239)));
        save_to(&h, 1.0, &path);
        let loaded = load_from(&path, 1.0);
        let v = loaded.samples[0].decode_tps.unwrap();
        assert!((v - 1.24).abs() < 1e-4, "rounded to 1.24, got {v}");
    }

    /// A file written by the ten-series release still loads: the three
    /// series added since read as None everywhere, and the saved ones
    /// keep their values — persistence stays by name across versions.
    #[test]
    fn test_persistence_old_ten_series_file_loads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.json");
        let mut series = BTreeMap::new();
        for (name, vals) in [
            ("decode_tps", vec![Some(10.5), Some(11.5)]),
            ("prefill_tps", vec![Some(100.0), None]),
            ("cache_hit", vec![Some(0.9), Some(0.8)]),
            ("gpu", vec![Some(0.5), Some(0.6)]),
            ("cpu", vec![Some(0.2), Some(0.3)]),
            ("ram", vec![Some(0.7), Some(0.75)]),
            ("ttft_ms", vec![Some(120.0), Some(130.0)]),
            ("itl_ms", vec![Some(8.0), Some(9.0)]),
            ("queue", vec![Some(1.0), Some(2.0)]),
            ("mem_frac", vec![Some(0.6), Some(0.65)]),
        ] {
            series.insert(name.to_string(), vals);
        }
        let file = File {
            version: VERSION,
            interval: 1.0,
            saved_at: chrono::Utc::now().to_rfc3339(),
            series,
        };
        std::fs::write(&path, serde_json::to_string(&file).unwrap()).unwrap();
        let loaded = load_from(&path, 1.0);
        assert_eq!(loaded.samples.len(), 2);
        assert_eq!(loaded.samples[0].decode_tps, Some(10.5));
        assert_eq!(loaded.samples[1].ttft_ms, Some(130.0));
        assert_eq!(loaded.samples[0].req_rate, None, "series added since");
        assert_eq!(loaded.samples[0].ssd_write_mbs, None);
        assert_eq!(loaded.samples[0].kv_frac, None);
        // And the new series round-trip: saving the loaded ring keeps
        // their names in the file beside the old ones.
        let mut h = History::new(4);
        for s in &loaded.samples {
            h.push(*s);
        }
        h.push(Sample {
            req_rate: Some(1.5),
            ssd_write_mbs: Some(2.25),
            kv_frac: Some(0.25),
            ..Default::default()
        });
        save_to(&h, 1.0, &path);
        let text = std::fs::read_to_string(&path).unwrap();
        for name in ["req_rate", "ssd_write_mbs", "kv_frac"] {
            assert!(text.contains(name), "{name} missing: {text}");
        }
        let loaded = load_from(&path, 1.0);
        let last = loaded.samples.last().copied().unwrap();
        assert_eq!(last.req_rate, Some(1.5));
        assert_eq!(last.ssd_write_mbs, Some(2.25));
        assert_eq!(last.kv_frac, Some(0.25));
    }

    /// Schema tolerance: an unknown series key is ignored, a missing
    /// series reads as None, and an array shorter than the longest reads
    /// as None past its end.
    #[test]
    fn test_persistence_schema_tolerance() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.json");
        let mut series = BTreeMap::new();
        series.insert("decode_tps".to_string(), vec![Some(1.5), None]);
        series.insert("cpu".to_string(), vec![Some(0.25)]);
        series.insert("from_the_future".to_string(), vec![Some(9.0), Some(9.0)]);
        let file = File {
            version: VERSION,
            interval: 1.0,
            saved_at: chrono::Utc::now().to_rfc3339(),
            series,
        };
        std::fs::write(&path, serde_json::to_string(&file).unwrap()).unwrap();
        let loaded = load_from(&path, 1.0);
        assert_eq!(loaded.samples.len(), 2, "the longest array sets the length");
        assert_eq!(loaded.samples[0].decode_tps, Some(1.5));
        assert_eq!(loaded.samples[1].decode_tps, None);
        assert_eq!(loaded.samples[0].cpu, Some(0.25));
        assert_eq!(
            loaded.samples[1].cpu, None,
            "a short array gaps past its end"
        );
        assert_eq!(
            loaded.samples[0].gpu, None,
            "a missing series reads as None"
        );
    }

    /// An interval mismatch drops the file rather than resampling it —
    /// the saved samples' spacing is the only spacing the file knows.
    #[test]
    fn test_persistence_interval_mismatch_drops() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.json");
        let mut h = History::new(4);
        h.push(sample(Some(1.0)));
        save_to(&h, 1.0, &path);
        let loaded = load_from(&path, 0.5);
        assert!(loaded.samples.is_empty());
        assert_eq!(loaded.gap, 0);
    }

    /// The elapsed time since the save becomes None gap samples, capped
    /// at the ring cap; a future saved_at (clock skew) reads as no gap.
    #[test]
    fn test_persistence_gap_padded_and_capped() {
        let dir = tempfile::tempdir().unwrap();
        let now = chrono::Utc::now();
        let write = |name: &str, interval: f64, saved_at: chrono::DateTime<chrono::Utc>| {
            let path = dir.path().join(name);
            let mut series = BTreeMap::new();
            series.insert("decode_tps".to_string(), vec![Some(5.0)]);
            let file = File {
                version: VERSION,
                interval,
                saved_at: saved_at.to_rfc3339(),
                series,
            };
            std::fs::write(&path, serde_json::to_string(&file).unwrap()).unwrap();
            path
        };
        // Ten minutes old at 1 s: 600 gap samples before the saved one.
        let old = write("ten.json", 1.0, now - chrono::TimeDelta::seconds(600));
        let loaded = load_at(&old, 1.0, now);
        assert_eq!(loaded.gap, 600);
        assert_eq!(loaded.samples.len(), 1);
        assert_eq!(loaded.samples[0].decode_tps, Some(5.0));
        // A month old at 0.1 s: the gap is capped, not astronomical.
        let ancient = write(
            "old.json",
            0.1,
            now - chrono::TimeDelta::seconds(86_400 * 30),
        );
        let loaded = load_at(&ancient, 0.1, now);
        assert_eq!(loaded.gap, MAX_SAMPLES);
        // Saved "in the future": no gap, samples still load.
        let future = write("future.json", 1.0, now + chrono::TimeDelta::seconds(3600));
        let loaded = load_at(&future, 1.0, now);
        assert_eq!(loaded.gap, 0);
        assert_eq!(loaded.samples.len(), 1);
    }

    /// Corrupt, foreign, wrong-version and missing files all load as
    /// empty — a bad file never fails the run.
    #[test]
    fn test_persistence_corrupt_and_foreign() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope.json");
        assert!(load_from(&missing, 1.0).samples.is_empty());

        let corrupt = dir.path().join("corrupt.json");
        std::fs::write(&corrupt, "{not json").unwrap();
        assert!(load_from(&corrupt, 1.0).samples.is_empty());

        let foreign = dir.path().join("foreign.json");
        std::fs::write(&foreign, "{\"hello\": \"world\"}").unwrap();
        assert!(load_from(&foreign, 1.0).samples.is_empty());

        let future_version = dir.path().join("v2.json");
        let file = File {
            version: VERSION + 1,
            interval: 1.0,
            saved_at: chrono::Utc::now().to_rfc3339(),
            series: BTreeMap::new(),
        };
        std::fs::write(&future_version, serde_json::to_string(&file).unwrap()).unwrap();
        assert!(load_from(&future_version, 1.0).samples.is_empty());
    }
}
