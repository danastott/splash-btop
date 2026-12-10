//! Whole-machine load sampling with the sysinfo crate (abtop's choice for
//! host metrics). The first refresh has no baseline to difference against,
//! so the first `sample()` reports no CPU figure — the same contract
//! splashmenubar's SystemMonitor keeps.

use sysinfo::System;

#[derive(Debug, Default, Clone, Copy)]
pub struct Usage {
    /// 0...1 fraction of all cores' time spent busy.
    pub cpu: Option<f64>,
    pub memory_used: Option<u64>,
    pub memory_total: Option<u64>,
}

pub struct SysMon {
    system: System,
    first: bool,
}

impl SysMon {
    pub fn new() -> Self {
        SysMon {
            system: System::new(),
            first: true,
        }
    }

    pub fn sample(&mut self) -> Usage {
        self.system.refresh_cpu_usage();
        self.system.refresh_memory();
        // sysinfo's cpu_usage() is a 0...100 percentage per CPU; Usage
        // carries a 0...1 fraction.
        let cpu = if self.first {
            self.first = false;
            None
        } else {
            let cpus = self.system.cpus();
            if cpus.is_empty() {
                None
            } else {
                Some(
                    cpus.iter()
                        .map(|c| c.cpu_usage() as f64)
                        .sum::<f64>()
                        / cpus.len() as f64
                        / 100.0,
                )
            }
        };
        Usage {
            cpu,
            memory_used: Some(self.system.used_memory()),
            memory_total: Some(self.system.total_memory()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_first_sample_has_no_cpu() {
        let mut m = SysMon::new();
        assert_eq!(m.sample().cpu, None); // no baseline yet
        std::thread::sleep(std::time::Duration::from_millis(200));
        let u = m.sample();
        let cpu = u.cpu.expect("the second sample has a CPU figure");
        assert!((0.0..=1.0).contains(&cpu), "cpu fraction out of range: {cpu}");
        assert!(u.memory_used.unwrap() > 0);
        assert!(u.memory_total.unwrap() > 0);
    }
}
