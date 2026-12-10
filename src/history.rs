//! A fixed-capacity ring of recent samples behind the HISTORY bars — 120
//! samples at a 1 s interval covers two minutes of history.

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
}
