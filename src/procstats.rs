//! Server process-tree stats. splash is a python server that spawns an
//! engine child (`splash serve-native ...`), so the memory and CPU the
//! server really uses live in the pid's descendants. Sampling stays
//! cheap: one full-table walk discovers the tree, then every tick
//! refreshes only the tree's own pids — never the whole process table.

use std::collections::{HashMap, HashSet};

use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

/// One process of the server tree, as the Host pane and --json show it.
#[derive(Debug, Clone, PartialEq)]
pub struct ProcEntry {
    pub pid: u32,
    pub name: String,
    /// Resident set size in bytes.
    pub rss_bytes: u64,
    /// Share of one core in use (sysinfo's cpu_usage / 100); a
    /// multi-threaded engine can exceed 1.
    pub cpu: f64,
}

/// The server pid's whole tree: sums over every process in it, plus the
/// four biggest by RSS for the table.
#[derive(Debug, Clone, PartialEq)]
pub struct ProcStats {
    pub pid: u32,
    pub rss_bytes: u64,
    pub cpu: f64,
    /// The tree's biggest processes by RSS, most first, at most four.
    pub processes: Vec<ProcEntry>,
    /// Thread count when the platform reports it. sysinfo 0.33 does not
    /// expose one on macOS, and shelling out is off the table, so None.
    pub threads: Option<u64>,
}

/// The root and every pid below it, over a list of (pid, parent) pairs —
/// the tree walk as a pure function so tests can pin it: a cycle in the
/// links terminates with each pid taken once, and a pid the list does
/// not know has no tree.
pub fn descendant_tree(relations: &[(u32, Option<u32>)], root: u32) -> Vec<u32> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut known = false;
    for &(pid, parent) in relations {
        if pid == root {
            known = true;
        }
        if let Some(parent) = parent {
            children.entry(parent).or_default().push(pid);
        }
    }
    if !known {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut stack = vec![root];
    while let Some(pid) = stack.pop() {
        // A cycle (a stale or spoofed ppid) revisits a pid: take it once
        // and move on.
        if !seen.insert(pid) {
            continue;
        }
        out.push(pid);
        if let Some(kids) = children.get(&pid) {
            stack.extend(kids.iter().copied());
        }
    }
    out
}

/// The table's four biggest processes, most RSS first; ties break by pid
/// so the order never depends on hash-map iteration order.
fn top_by_rss(mut entries: Vec<ProcEntry>) -> Vec<ProcEntry> {
    entries.sort_by(|a, b| b.rss_bytes.cmp(&a.rss_bytes).then(a.pid.cmp(&b.pid)));
    entries.truncate(4);
    entries
}

/// Samples the server's process tree. Owns the process-table System and
/// the pids of the last known tree, so steady-state ticks refresh only
/// those processes.
#[derive(Default)]
pub struct ProcSampler {
    system: System,
    /// The server pid the tracked tree belongs to.
    tree_pid: Option<u32>,
    /// The tree's pids: the server plus every descendant.
    tracked: Vec<u32>,
}

impl ProcSampler {
    pub fn new() -> Self {
        Self::default()
    }

    /// Samples the tree under `server_pid`; None when the pid is missing,
    /// negative, or gone from the process table.
    pub fn sample(&mut self, server_pid: Option<i64>) -> Option<ProcStats> {
        let Some(pid) = server_pid.and_then(|p| u32::try_from(p).ok()) else {
            self.tree_pid = None;
            self.tracked.clear();
            return None;
        };
        if self.tree_pid != Some(pid) {
            // Discovery: descendants cannot be enumerated without knowing
            // every process's parent, so this is the one full-table walk —
            // from here on only the tree's own pids get refreshed.
            self.system.refresh_processes_specifics(
                ProcessesToUpdate::All,
                false,
                ProcessRefreshKind::nothing().with_memory().with_cpu(),
            );
            let relations: Vec<(u32, Option<u32>)> = self
                .system
                .processes()
                .values()
                .map(|p| (p.pid().as_u32(), p.parent().map(|x| x.as_u32())))
                .collect();
            let tree = descendant_tree(&relations, pid);
            if tree.is_empty() {
                // The server is not running: nothing to track; the next
                // tick walks the table again.
                self.tree_pid = None;
                self.tracked.clear();
                return None;
            }
            self.tree_pid = Some(pid);
            self.tracked = tree;
        } else if !self.tracked.is_empty() {
            // Steady state: refresh only the tree's pids; dead ones drop
            // out of the list.
            let pids: Vec<Pid> = self.tracked.iter().map(|p| Pid::from_u32(*p)).collect();
            self.system.refresh_processes_specifics(
                ProcessesToUpdate::Some(&pids),
                true,
                ProcessRefreshKind::nothing().with_memory().with_cpu(),
            );
        }
        // The server process itself gone means the tree is gone.
        if !self.system.processes().contains_key(&Pid::from_u32(pid)) {
            self.tree_pid = None;
            self.tracked.clear();
            return None;
        }
        let mut entries = Vec::new();
        let mut rss_bytes = 0u64;
        let mut cpu = 0.0;
        for &p in &self.tracked {
            let Some(proc) = self.system.process(Pid::from_u32(p)) else {
                continue; // died between the refresh and the read
            };
            let entry = ProcEntry {
                pid: p,
                name: proc.name().to_string_lossy().into_owned(),
                rss_bytes: proc.memory(),
                cpu: f64::from(proc.cpu_usage()) / 100.0,
            };
            rss_bytes = rss_bytes.saturating_add(entry.rss_bytes);
            cpu += entry.cpu;
            entries.push(entry);
        }
        Some(ProcStats {
            pid,
            rss_bytes,
            cpu,
            processes: top_by_rss(entries),
            threads: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(pid: u32, rss_bytes: u64) -> ProcEntry {
        ProcEntry {
            pid,
            name: format!("proc{pid}"),
            rss_bytes,
            cpu: 0.0,
        }
    }

    /// The walk collects the root and every pid below it, however deep,
    /// and leaves other trees alone.
    #[test]
    fn test_descendant_tree_collects_branches() {
        let relations = [
            (10, Some(1)),
            (20, Some(10)),
            (30, Some(20)),
            (40, None),
            (41, Some(40)),
        ];
        assert_eq!(descendant_tree(&relations, 10), vec![10, 20, 30]);
        assert_eq!(descendant_tree(&relations, 40), vec![40, 41]);
    }

    /// A cycle in the parent links terminates with every pid taken
    /// exactly once.
    #[test]
    fn test_descendant_tree_survives_cycles() {
        let relations = [(1, Some(2)), (2, Some(1)), (3, Some(2))];
        let mut tree = descendant_tree(&relations, 1);
        tree.sort();
        assert_eq!(tree, vec![1, 2, 3]);
    }

    /// A pid the relation list does not know is gone: no tree.
    #[test]
    fn test_descendant_tree_missing_pid() {
        assert!(descendant_tree(&[(1, None), (2, Some(1))], 99).is_empty());
    }

    /// The table keeps the four biggest by RSS, most first; a tie breaks
    /// by pid so sampling order never leaks into the display.
    #[test]
    fn test_top_by_rss_caps_and_orders() {
        // RSS: p1 50, p2 100, p3 150, p4 100, p5 250, p6 300.
        let entries = vec![
            entry(1, 50),
            entry(2, 100),
            entry(3, 150),
            entry(4, 100),
            entry(5, 250),
            entry(6, 300),
        ];
        let pids: Vec<u32> = top_by_rss(entries).iter().map(|e| e.pid).collect();
        assert_eq!(pids, vec![6, 5, 3, 2]);
    }

    /// Sampling a live pid reports at least that process; a missing or
    /// negative pid reports None and clears the tracked tree.
    #[test]
    fn test_sample_live_and_missing_pids() {
        let mut s = ProcSampler::new();
        let pid = std::process::id();
        let Some(stats) = s.sample(Some(i64::from(pid))) else {
            // A host where the process table is unreadable has nothing to
            // check; the pure tree tests above cover the logic.
            eprintln!("process table unreadable — skipped");
            return;
        };
        assert_eq!(stats.pid, pid);
        assert!(stats.processes.iter().any(|e| e.pid == pid));
        assert!(stats.rss_bytes > 0);
        assert!(s.sample(None).is_none());
        assert!(s.sample(Some(-1)).is_none());
    }
}
