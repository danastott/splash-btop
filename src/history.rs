//! A ring of recent samples behind the HISTORY bars. It holds 120 by
//! default — two minutes at a 1 s interval — and grows to the terminal
//! width so the bars span the chart pane on wide terminals. One sample
//! maps to one chart column, newest at the right edge.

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
    /// shrinks, so the 120-sample default stays the floor. One sample
    /// still maps to one chart column.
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

    /// The samples' values for one field, oldest first (missing values
    /// included as None, so the bars can draw gaps).
    pub fn values(&self, field: fn(&Sample) -> Option<f64>) -> Vec<Option<f64>> {
        self.samples.iter().map(field).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ring_capacity() {
        let mut history = History::new(3);
        for i in 0..5 {
            history.push(Sample {
                decode_tps: Some(i as f64),
                ..Default::default()
            });
        }
        let values = history.values(|s| s.decode_tps);
        assert_eq!(values.len(), 3);
        assert_eq!(values, vec![Some(2.0), Some(3.0), Some(4.0)]);
    }

    #[test]
    fn test_grow_covers_wider_chart_columns() {
        let mut history = History::new(120);
        for i in 0..120 {
            history.push(Sample {
                decode_tps: Some(i as f64),
                ..Default::default()
            });
        }
        // Grow to a 200-column chart pane, keeping the buffered samples.
        history.grow(200);
        for i in 120..200 {
            history.push(Sample {
                decode_tps: Some(i as f64),
                ..Default::default()
            });
        }
        let values = history.values(|s| s.decode_tps);
        assert_eq!(values.len(), 200, "the ring now spans 200 columns");
        // Right-edge "now" with 1:1 columns: the oldest sample survives
        // the growth and the newest sits last.
        assert_eq!(values.first(), Some(&Some(0.0)));
        assert_eq!(values.last(), Some(&Some(199.0)));
    }
}
