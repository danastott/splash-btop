//! Prometheus-style latency histograms from `/status`: splash reports
//! each stage's cumulative bucket map (upper bounds in seconds), and
//! this module parses them, estimates percentiles by interpolation
//! within the holding bucket, and keeps a windowed ring so the pane's
//! figures reflect recent traffic instead of the server's whole
//! lifetime. A decrease between snapshots means the server restarted:
//! the window resets.

use std::collections::BTreeMap;
use std::collections::VecDeque;

use serde_json::Value;

use crate::status::StatusDoc;

/// One parsed histogram: bucket upper bounds in seconds (ascending,
/// `+Inf` last when the source carries it) with the cumulative count
/// at or below each, plus the observation count and the sum of the
/// observed values.
#[derive(Debug, Clone, PartialEq)]
pub struct Histogram {
    pub bounds: Vec<f64>,
    pub counts: Vec<i64>,
    pub count: i64,
    pub sum: f64,
}

/// Parse one `latency.<name>` value. Lenient throughout: a bucket key
/// that is not a number is skipped, a missing `count`/`sum` reads as
/// zero, and a document without the block yields nothing upstream.
pub fn parse(v: &Value) -> Histogram {
    let mut buckets: Vec<(f64, i64)> = Vec::new();
    if let Some(map) = v.get("buckets").and_then(Value::as_object) {
        for (key, val) in map {
            let bound = if key == "+Inf" {
                f64::INFINITY
            } else {
                key.parse::<f64>().unwrap_or(f64::NAN)
            };
            if !bound.is_finite() && bound != f64::INFINITY {
                continue; // unparseable key or NaN
            }
            let count = val.as_i64().or_else(|| val.as_f64().map(|f| f as i64));
            if let Some(count) = count {
                buckets.push((bound, count));
            }
        }
    }
    buckets.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let count = v
        .get("count")
        .and_then(|c| c.as_i64().or_else(|| c.as_f64().map(|f| f as i64)))
        .unwrap_or(0);
    let sum = v.get("sum").and_then(Value::as_f64).unwrap_or(0.0);
    Histogram {
        bounds: buckets.iter().map(|b| b.0).collect(),
        counts: buckets.iter().map(|b| b.1).collect(),
        count,
        sum,
    }
}

/// The p-th percentile (0...1) by linear interpolation within the
/// bucket that holds the target rank: the bucket's lower bound plus
/// the fraction of the way through it the rank falls. None when the
/// histogram carries no observations. A rank past every finite bucket
/// reads the largest bound (+Inf when the source carries one) — the
/// same answer Prometheus gives for the tail.
pub fn percentile(h: &Histogram, p: f64) -> Option<f64> {
    if h.count <= 0 || h.bounds.is_empty() {
        return None;
    }
    let rank = p * h.count as f64;
    if rank <= 0.0 {
        // The bottom of the first bucket: observations start at zero.
        return Some(0.0);
    }
    let mut prev_count = 0i64;
    for (i, &cum) in h.counts.iter().enumerate() {
        if (cum as f64) >= rank {
            let lo = if i == 0 { 0.0 } else { h.bounds[i - 1] };
            let hi = h.bounds[i];
            let span = (cum - prev_count) as f64;
            let frac = if span > 0.0 {
                (rank - prev_count as f64) / span
            } else {
                0.0
            };
            return Some(lo + frac * (hi - lo));
        }
        prev_count = cum;
    }
    // The rank outran every bucket's cumulative count: the tail.
    Some(*h.bounds.last().unwrap_or(&f64::INFINITY))
}

/// The per-bucket occupancy for the mini distribution bar: each
/// bucket's share of the observations it holds (the difference of the
/// cumulative counts), against the fullest bucket, 0...1. Finite
/// bounds only — the +Inf bucket has no upper end to draw. An empty
/// histogram yields an empty array.
pub fn occupancy(h: &Histogram) -> Vec<f64> {
    let mut occ: Vec<f64> = Vec::new();
    let mut prev = 0i64;
    for (i, &cum) in h.counts.iter().enumerate() {
        if h.bounds[i].is_infinite() {
            break;
        }
        occ.push((cum - prev).max(0) as f64);
        prev = cum;
    }
    let max = occ.iter().copied().fold(0.0f64, f64::max);
    if max > 0.0 {
        occ.iter_mut().for_each(|v| *v /= max);
    }
    occ
}

/// The ring of the last snapshots of one histogram: the window the
/// figures difference against. A snapshot whose count sits below the
/// oldest in the ring means the server restarted — the ring resets.
#[derive(Debug, Clone)]
pub struct Window {
    ring: VecDeque<Histogram>,
    cap: usize,
}

impl Window {
    pub fn new(cap: usize) -> Self {
        Window {
            ring: VecDeque::new(),
            cap: cap.max(2),
        }
    }

    pub fn push(&mut self, h: Histogram) {
        if self.ring.front().is_some_and(|front| h.count < front.count) {
            self.ring.clear(); // a restart: the window starts over
        }
        self.ring.push_back(h);
        while self.ring.len() > self.cap {
            self.ring.pop_front();
        }
    }

    /// The basis the pane's figures read: the delta between the newest
    /// and the oldest snapshot — recent traffic, not lifetime — while
    /// the window spans a delta, and the newest snapshot itself (the
    /// lifetime) while it does not: a window that has not filled yet,
    /// one whose counters held steady, or one a restart just reset.
    pub fn basis(&self) -> Option<Histogram> {
        let first = self.ring.front()?;
        let last = self.ring.back()?;
        if self.ring.len() < 2 || last.count <= first.count || first.bounds != last.bounds {
            return Some(last.clone());
        }
        let counts: Vec<i64> = last
            .counts
            .iter()
            .zip(first.counts.iter())
            .map(|(new, old)| (*new - *old).max(0))
            .collect();
        Some(Histogram {
            bounds: last.bounds.clone(),
            counts,
            count: last.count - first.count,
            sum: (last.sum - first.sum).max(0.0),
        })
    }
}

/// One histogram's rendered row: the window's observation count, the
/// mean, the percentiles, and the occupancy bar's data.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LatencyRow {
    pub name: String,
    /// Observations the figures cover: the window's delta when it has
    /// one, the lifetime count otherwise.
    pub count: i64,
    /// Mean observed value in seconds; None with no observations.
    pub mean: Option<f64>,
    pub p50: Option<f64>,
    pub p95: Option<f64>,
    pub p99: Option<f64>,
    /// Per-bucket occupancy, 0...1 against the fullest bucket.
    pub occupancy: Vec<f64>,
}

/// The histograms the pane leads with, in order; any other the server
/// reports follows, alphabetically.
pub const PRIMARY: [&str; 6] = [
    "http_request",
    "http_ttft",
    "native_queue",
    "output_interval",
    "grammar",
    "images",
];

/// Every histogram's window, keyed by name: the state the LATENCY pane
/// reads. One tick records every histogram the document carries; the
/// rows difference each against its own ring.
#[derive(Debug, Default)]
pub struct LatencyWindows {
    windows: BTreeMap<String, Window>,
}

impl LatencyWindows {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record one tick's histograms. `capacity` is the ring size in
    /// snapshots — about 60 s of ticks at the run's interval. A
    /// failing fetch (doc None) records nothing: the rings keep the
    /// last good snapshots.
    pub fn record(&mut self, doc: Option<&StatusDoc>, capacity: usize) {
        let Some(doc) = doc else { return };
        let Some(lat) = doc.raw.get("latency").and_then(Value::as_object) else {
            return;
        };
        for (name, value) in lat {
            let h = parse(value);
            self.windows
                .entry(name.clone())
                .or_insert_with(|| Window::new(capacity))
                .push(h);
        }
    }

    /// The pane's rows: the primary names first (in [PRIMARY] order),
    /// then any other histogram the document carries, alphabetically.
    /// Each row's figures read the windowed delta when it exists, the
    /// lifetime otherwise.
    pub fn rows(&self, doc: Option<&StatusDoc>) -> Vec<LatencyRow> {
        let Some(doc) = doc else { return Vec::new() };
        let Some(lat) = doc.raw.get("latency").and_then(Value::as_object) else {
            return Vec::new();
        };
        let mut entries: Vec<(&str, &Value)> = PRIMARY
            .iter()
            .filter_map(|name| lat.get(*name).map(|value| (*name, value)))
            .collect();
        let mut extra: Vec<(&str, &Value)> = lat
            .iter()
            .filter(|(name, _)| !PRIMARY.contains(&name.as_str()))
            .map(|(name, value)| (name.as_str(), value))
            .collect();
        extra.sort_unstable_by_key(|(name, _)| *name);
        entries.extend(extra);
        entries
            .into_iter()
            .map(|(name, value)| self.row(name, value))
            .collect()
    }

    fn row(&self, name: &str, value: &Value) -> LatencyRow {
        let lifetime = parse(value);
        let basis = self
            .windows
            .get(name)
            .and_then(|w| w.basis())
            .unwrap_or(lifetime);
        LatencyRow {
            name: name.to_string(),
            count: basis.count,
            mean: (basis.count > 0).then_some(basis.sum / basis.count as f64),
            p50: percentile(&basis, 0.50),
            p95: percentile(&basis, 0.95),
            p99: percentile(&basis, 0.99),
            occupancy: occupancy(&basis),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parse a histogram from a literal bucket map.
    fn hist(buckets: &str, count: i64, sum: f64) -> Histogram {
        parse(&serde_json::json!({
            "buckets": serde_json::from_str::<serde_json::Value>(buckets).unwrap(),
            "count": count,
            "sum": sum,
        }))
    }

    /// Buckets sort by upper bound with +Inf last; a key that is not a
    /// number is skipped; missing count/sum read as zero.
    #[test]
    fn test_parse_sorts_and_tolerates() {
        let h = parse(&serde_json::json!({
            "buckets": {
                "2": 8, "+Inf": 10, "1": 3, "4": 10,
                "not-a-number": 99
            },
            "count": 10,
            "sum": 25.5
        }));
        assert_eq!(h.bounds, vec![1.0, 2.0, 4.0, f64::INFINITY]);
        assert_eq!(h.counts, vec![3, 8, 10, 10]);
        assert_eq!(h.count, 10);
        assert_eq!(h.sum, 25.5);
        let empty = parse(&serde_json::json!({}));
        assert!(empty.bounds.is_empty());
        assert_eq!(empty.count, 0);
        assert_eq!(empty.sum, 0.0);
    }

    /// Percentiles interpolate within the holding bucket, hand
    /// computed: cumulative [3, 8, 10] over bounds [1, 2, 4, +Inf] at
    /// count 10 — p50 lands a fifth of the way through [1, 2] at rank
    /// 5, p95 and p99 through [2, 4].
    #[test]
    fn test_percentile_interpolation() {
        let h = hist(r#"{"1": 3, "2": 8, "4": 10, "+Inf": 10}"#, 10, 25.0);
        let p50 = percentile(&h, 0.50).unwrap();
        assert!((p50 - 1.4).abs() < 1e-9, "p50 {p50}");
        let p95 = percentile(&h, 0.95).unwrap();
        assert!((p95 - 3.5).abs() < 1e-9, "p95 {p95}");
        let p99 = percentile(&h, 0.99).unwrap();
        assert!((p99 - 3.9).abs() < 1e-9, "p99 {p99}");
        // An empty histogram has no percentiles.
        let empty = hist(r#"{"1": 0, "+Inf": 0}"#, 0, 0.0);
        assert_eq!(percentile(&empty, 0.5), None);
        // A rank past every bucket's cumulative count reads the tail
        // bound: +Inf when the source carries one.
        let tail = hist(r#"{"1": 1, "+Inf": 1}"#, 10, 1.0);
        assert_eq!(percentile(&tail, 0.99), Some(f64::INFINITY));
    }

    /// The occupancy bar's data: per-bucket differences of the
    /// cumulative counts, against the fullest bucket, finite bounds
    /// only.
    #[test]
    fn test_occupancy_is_per_bucket_shares() {
        let h = hist(r#"{"0.1": 4, "1": 6, "10": 6, "+Inf": 6}"#, 6, 3.0);
        // Buckets hold 4, 2, 0 observations: shares 1.0, 0.5, 0.0 —
        // the +Inf bucket carries no bound to draw.
        assert_eq!(occupancy(&h), vec![1.0, 0.5, 0.0]);
        // A histogram with no observations reads all-zero shares; one
        // with no finite bound has no buckets to draw at all.
        assert_eq!(occupancy(&hist(r#"{"1": 0}"#, 0, 0.0)), vec![0.0]);
        assert!(occupancy(&hist(r#"{"+Inf": 0}"#, 0, 0.0)).is_empty());
    }

    /// The windowed basis differences the newest against the oldest
    /// snapshot — hand computed — so the figures reflect recent
    /// traffic, not the lifetime.
    #[test]
    fn test_window_delta_basis() {
        let mut w = Window::new(60);
        w.push(hist(r#"{"1": 0, "2": 5, "+Inf": 5}"#, 5, 10.0));
        w.push(hist(r#"{"1": 4, "2": 9, "+Inf": 12}"#, 12, 30.0));
        let basis = w.basis().unwrap();
        // The window gained 7 observations: 4 at ≤1 s, none more to
        // 2 s, 3 past it.
        assert_eq!(basis.count, 7);
        assert_eq!(basis.counts, vec![4, 4, 7]);
        assert!((basis.sum - 20.0).abs() < 1e-9);
        // Delta p50: rank 3.5 lands in the first bucket (cumulative
        // 4), seven eighths of the way through [0, 1] → 0.875 — while
        // the lifetime's p50 reads 1.4: the windowed figure differs.
        let p50 = percentile(&basis, 0.5).unwrap();
        assert!((p50 - 0.875).abs() < 1e-9, "p50 {p50}");
        let lifetime_p50 =
            percentile(&hist(r#"{"1": 4, "2": 9, "+Inf": 12}"#, 12, 30.0), 0.5).unwrap();
        assert!((lifetime_p50 - 1.4).abs() < 1e-9);
    }

    /// A single snapshot (the window has not filled) and a steady
    /// window (the counters held) both fall back to the lifetime; a
    /// count below the oldest means a restart and resets the ring.
    #[test]
    fn test_window_fallbacks_and_restart() {
        let mut w = Window::new(60);
        assert!(w.basis().is_none(), "empty window: nothing");
        w.push(hist(r#"{"1": 3, "+Inf": 3}"#, 3, 3.0));
        assert_eq!(w.basis().unwrap().count, 3, "one snapshot: lifetime");
        w.push(hist(r#"{"1": 3, "+Inf": 3}"#, 3, 3.0));
        assert_eq!(w.basis().unwrap().count, 3, "steady: lifetime");
        // A restart: the newest count sits below the oldest — the ring
        // resets and reads the small lifetime until it refills.
        w.push(hist(r#"{"1": 1, "+Inf": 1}"#, 1, 0.5));
        assert_eq!(w.basis().unwrap().count, 1, "the ring reset");
    }

    /// The ring evicts past its capacity, oldest first: the newest
    /// differences against the surviving oldest, not the evicted one.
    #[test]
    fn test_window_capacity_evicts_oldest() {
        let mut w = Window::new(3);
        for i in 1..=5 {
            w.push(hist(&format!(r#"{{"1": {i}}}"#), i, i as f64));
        }
        let basis = w.basis().unwrap();
        // Newest 5 against the surviving oldest 3 (1 and 2 evicted):
        // the delta holds 2 — an un-evicted ring would read 4.
        assert_eq!(basis.count, 2);
    }

    /// The rows lead with the primary names in order, then any other
    /// histogram the server reports, alphabetically.
    #[test]
    fn test_rows_order_and_fallback() {
        let doc = StatusDoc::parse(
            br#"{
              "latency": {
                "images": {"buckets": {"0.001": 5, "+Inf": 5}, "count": 5, "sum": 0.01},
                "http_request": {"buckets": {"1": 5, "+Inf": 5}, "count": 5, "sum": 10.0},
                "upload": {"buckets": {"0.1": 5, "+Inf": 5}, "count": 5, "sum": 1.0},
                "http_ttft": {"buckets": {"0.5": 5, "+Inf": 5}, "count": 5, "sum": 2.0}
              }
            }"#,
        )
        .unwrap();
        let mut lw = LatencyWindows::new();
        lw.record(Some(&doc), 60);
        let rows = lw.rows(Some(&doc));
        let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(
            names,
            ["http_request", "http_ttft", "images", "upload"],
            "primary names first, extras alphabetical"
        );
        // One snapshot in the ring: the figures read the lifetime.
        let req = &rows[0];
        assert_eq!(req.count, 5);
        assert!((req.mean.unwrap() - 2.0).abs() < 1e-9);
        // All five observations sit in the ≤1 s bucket: the rank 2.5
        // interpolates to the middle of [0, 1].
        assert_eq!(req.p50, Some(0.5));
        // A failing fetch yields no rows.
        assert!(lw.rows(None).is_empty());
    }
}
