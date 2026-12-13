//! Whole-machine load sampling with the sysinfo crate (abtop's choice for
//! host metrics). The first refresh has no baseline to difference against,
//! so the first `sample()` reports no CPU figure — the same contract
//! splashmenubar's SystemMonitor keeps.

use sysinfo::System;

// Clone, not Copy: per_core_cpu carries a Vec, and a sample is handed
// around by value once per tick.
#[derive(Debug, Default, Clone)]
pub struct Usage {
    /// 0...1 fraction of all cores' time spent busy.
    pub cpu: Option<f64>,
    /// 0...1 fraction of GPU time busy, as Activity Monitor reports it.
    pub gpu: Option<f64>,
    pub memory_used: Option<u64>,
    pub memory_total: Option<u64>,
    /// Swap bytes in use and configured; a total of 0 reads as no swap.
    pub swap_used: Option<u64>,
    pub swap_total: Option<u64>,
    /// 1/5/15-minute load averages, as libc's getloadavg reports them.
    pub load_avg: Option<(f64, f64, f64)>,
    /// Per-core busy fractions (0...1 each), one entry per core; empty
    /// on the first sample, like `cpu` — there is no baseline yet.
    pub per_core_cpu: Vec<f64>,
}

pub struct SysMon {
    system: System,
    first: bool,
    /// GPU service handle from the startup walk; 0 until found.
    gpu_entry: IoHandle,
    gpu_walked: bool,
    /// Samples taken since the last walk while the handle stayed 0: the
    /// depth-capped walk or a transient IOKit failure must not pin GPU to
    /// None for the whole session, so it retries every 10 samples.
    gpu_misses: u32,
}

impl SysMon {
    pub fn new() -> Self {
        SysMon {
            system: System::new(),
            first: true,
            gpu_entry: 0,
            gpu_walked: false,
            gpu_misses: 0,
        }
    }

    pub fn sample(&mut self) -> Usage {
        self.system.refresh_cpu_usage();
        self.system.refresh_memory();
        // sysinfo's cpu_usage() is a 0...100 percentage per CPU; Usage
        // carries a 0...1 fraction. The first sample has no baseline to
        // difference against: no overall figure and no per-core ones.
        let first = self.first;
        self.first = false;
        let cpus = self.system.cpus();
        let no_baseline = first || cpus.is_empty();
        let cpu = if no_baseline {
            None
        } else {
            Some(cpus.iter().map(|c| c.cpu_usage() as f64).sum::<f64>() / cpus.len() as f64 / 100.0)
        };
        let per_core_cpu = if no_baseline {
            Vec::new()
        } else {
            cpus.iter()
                .map(|c| (c.cpu_usage() as f64 / 100.0).clamp(0.0, 1.0))
                .collect()
        };
        let load = System::load_average();
        Usage {
            cpu,
            gpu: {
                if self.gpu_entry == 0 {
                    if !self.gpu_walked || self.gpu_misses >= 10 {
                        self.gpu_walked = true;
                        self.gpu_misses = 0;
                        self.gpu_entry = find_gpu_entry();
                    } else {
                        self.gpu_misses += 1;
                    }
                }
                gpu_fraction(self.gpu_entry)
            },
            memory_used: Some(self.system.used_memory()),
            memory_total: Some(self.system.total_memory()),
            // refresh_memory() already ran with everything, swap included.
            swap_used: Some(self.system.used_swap()),
            swap_total: Some(self.system.total_swap()),
            load_avg: Some((load.one, load.five, load.fifteen)),
            per_core_cpu,
        }
    }
}

impl Usage {
    /// Fraction of physical memory in use (0...1), for the RAM series.
    pub fn ram(&self) -> Option<f64> {
        match (self.memory_used, self.memory_total) {
            (Some(used), Some(total)) if total > 0 => {
                Some((used as f64 / total as f64).clamp(0.0, 1.0))
            }
            _ => None,
        }
    }
}

// MARK: - GPU utilization

use std::ffi::CString;
use std::os::raw::c_char;
use std::ptr;

/// mach port handle: `io_iterator_t` / `io_object_t`.
type IoHandle = u32;

const KERN_SUCCESS: i32 = 0;
/// `kIOMainPortDefault`.
const IO_MAIN_PORT: u32 = 0;
/// `kCFStringEncodingUTF8`.
const CF_UTF8: u32 = 0x0800_0100;
/// `kCFNumberDoubleType` — converts from any CFNumber numeric type.
const CF_DOUBLE: i32 = 13;

#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IOIteratorNext(iterator: IoHandle) -> IoHandle;
    fn IOObjectRelease(object: IoHandle) -> i32;
    fn IORegistryEntryCreateCFProperty(
        entry: IoHandle,
        key: *mut std::ffi::c_void,
        alloc: *mut std::ffi::c_void,
        options: u32,
    ) -> *mut std::ffi::c_void;
    fn IORegistryGetRootEntry(main_port: u32) -> IoHandle;
    fn IORegistryEntryGetChildIterator(
        entry: IoHandle,
        plane: *const c_char,
        iterator: *mut IoHandle,
    ) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFStringCreateWithCString(
        alloc: *mut std::ffi::c_void,
        c_str: *const c_char,
        encoding: u32,
    ) -> *mut std::ffi::c_void;
    fn CFDictionaryGetValue(
        dict: *mut std::ffi::c_void,
        key: *mut std::ffi::c_void,
    ) -> *mut std::ffi::c_void;
    fn CFNumberGetValue(
        number: *mut std::ffi::c_void,
        the_type: i32,
        value_ptr: *mut std::ffi::c_void,
    ) -> bool;
    fn CFRelease(cf: *mut std::ffi::c_void);
}

/// Owns a +1 CoreFoundation reference; released on drop.
struct CfOwned(*mut std::ffi::c_void);

impl Drop for CfOwned {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) };
        }
    }
}

/// Owns an IOKit object or iterator handle; released on drop.
struct IoOwned(IoHandle);

impl Drop for IoOwned {
    fn drop(&mut self) {
        if self.0 != 0 {
            unsafe { IOObjectRelease(self.0) };
        }
    }
}

/// The GPU service handle found by the startup walk; 0 until found.
fn find_gpu_entry() -> IoHandle {
    let Ok(stats_key) = CString::new("PerformanceStatistics") else {
        return 0;
    };
    let Ok(pct_key) = CString::new("Device Utilization %") else {
        return 0;
    };
    unsafe {
        let stats_key = CfOwned(CFStringCreateWithCString(
            ptr::null_mut(),
            stats_key.as_ptr(),
            CF_UTF8,
        ));
        let pct_key = CfOwned(CFStringCreateWithCString(
            ptr::null_mut(),
            pct_key.as_ptr(),
            CF_UTF8,
        ));
        if stats_key.0.is_null() || pct_key.0.is_null() {
            return 0;
        }
        // The root comes back directly (MACH_PORT_NULL on failure) and the
        // caller owns the reference.
        let root = IoOwned(IORegistryGetRootEntry(IO_MAIN_PORT));
        if root.0 == 0 {
            return 0;
        }
        match gpu_with_stats(root, 0, stats_key.0, pct_key.0) {
            Some(found) => {
                // The wrapper's Drop would release the cached reference.
                let handle = found.0;
                std::mem::forget(found);
                handle
            }
            None => 0,
        }
    }
}

/// Depth-first search for a service whose PerformanceStatistics carries
/// "Device Utilization %". On Apple Silicon that is the AGXAcceleratorGxx
/// driver node; IOServiceMatching("IOAccelerator") — splashmenubar's match
/// — misses it and enumerates only a bare compat node, so walk the
/// IOService plane and look for the stats directly.
fn gpu_with_stats(
    entry: IoOwned,
    depth: u32,
    stats_key: *mut std::ffi::c_void,
    pct_key: *mut std::ffi::c_void,
) -> Option<IoOwned> {
    if depth >= 16 {
        return None;
    }
    unsafe {
        let stats = CfOwned(IORegistryEntryCreateCFProperty(
            entry.0,
            stats_key,
            ptr::null_mut(),
            0,
        ));
        if !stats.0.is_null() && !CFDictionaryGetValue(stats.0, pct_key).is_null() {
            // The caller's reference transfers to the cache.
            return Some(entry);
        }
        let mut children = IoOwned(0);
        if IORegistryEntryGetChildIterator(
            entry.0,
            c"IOService".as_ptr() as *const c_char,
            &mut children.0,
        ) != KERN_SUCCESS
        {
            return None;
        }
        let mut child = IoOwned(IOIteratorNext(children.0));
        while child.0 != 0 {
            // The callee releases `child` on None; on Some the reference
            // transfers, so a hit handle is never released on the way out.
            if let Some(found) = gpu_with_stats(child, depth + 1, stats_key, pct_key) {
                return Some(found);
            }
            child = IoOwned(IOIteratorNext(children.0));
        }
        None
    }
}

/// "Device Utilization %" from the GPU driver's PerformanceStatistics —
/// the number Activity Monitor's GPU history uses — read through public
/// IOKit calls, no privileges. `entry` is the handle from
/// [`find_gpu_entry`]; 0 (not found) reads as None.
pub fn gpu_fraction(entry: IoHandle) -> Option<f64> {
    if entry == 0 {
        return None;
    }
    let stats_key = CString::new("PerformanceStatistics").ok()?;
    let pct_key = CString::new("Device Utilization %").ok()?;
    unsafe {
        let stats_cf = CfOwned(CFStringCreateWithCString(
            ptr::null_mut(),
            stats_key.as_ptr(),
            CF_UTF8,
        ));
        let pct_cf = CfOwned(CFStringCreateWithCString(
            ptr::null_mut(),
            pct_key.as_ptr(),
            CF_UTF8,
        ));
        if stats_cf.0.is_null() || pct_cf.0.is_null() {
            return None;
        }
        let stats = CfOwned(IORegistryEntryCreateCFProperty(
            entry,
            stats_cf.0,
            ptr::null_mut(),
            0,
        ));
        if stats.0.is_null() {
            return None;
        }
        let num = CFDictionaryGetValue(stats.0, pct_cf.0);
        if num.is_null() {
            return None;
        }
        let mut pct: f64 = 0.0;
        let ok = CFNumberGetValue(
            num,
            CF_DOUBLE,
            ptr::addr_of_mut!(pct).cast::<std::ffi::c_void>(),
        );
        if ok {
            Some((pct / 100.0).clamp(0.0, 1.0))
        } else {
            None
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
        assert!(
            (0.0..=1.0).contains(&cpu),
            "cpu fraction out of range: {cpu}"
        );
        assert!(u.memory_used.unwrap() > 0);
        assert!(u.memory_total.unwrap() > 0);
    }

    /// A fresh Usage is empty-safe: no readings at all, every field
    /// None or empty.
    #[test]
    fn test_usage_default_is_empty() {
        let u = Usage::default();
        assert!(u.cpu.is_none() && u.gpu.is_none());
        assert!(u.memory_used.is_none() && u.memory_total.is_none());
        assert!(u.swap_used.is_none() && u.swap_total.is_none());
        assert!(u.load_avg.is_none());
        assert!(u.per_core_cpu.is_empty());
    }

    /// The second sample fills the host extras: one per-core fraction
    /// per core, the swap totals, and finite load averages.
    #[test]
    fn test_sample_fills_host_extras() {
        let mut m = SysMon::new();
        let first = m.sample();
        assert!(first.per_core_cpu.is_empty());
        assert!(first.load_avg.is_some());
        std::thread::sleep(std::time::Duration::from_millis(200));
        let u = m.sample();
        assert_eq!(u.per_core_cpu.len(), m.system.cpus().len());
        for v in &u.per_core_cpu {
            assert!((0.0..=1.0).contains(v), "per-core out of range: {v}");
        }
        assert!(u.swap_used.is_some() && u.swap_total.is_some());
        let (one, five, fifteen) = u.load_avg.expect("load averages");
        assert!(one.is_finite() && five.is_finite() && fifteen.is_finite());
    }

    #[test]
    fn test_gpu_fraction_is_a_fraction() {
        // Apple Silicon Macs report GPU utilization through the AGX
        // driver node's PerformanceStatistics; a host without one (a CI
        // VM, say) has nothing to check and skips.
        let mut m = SysMon::new();
        let u = m.sample(); // the first sample performs the GPU walk
        if m.gpu_entry == 0 {
            eprintln!("no AGX PerformanceStatistics on this host — skipped");
            return;
        }
        let v = u.gpu.expect("a discovered GPU node must report a fraction");
        assert!((0.0..=1.0).contains(&v), "gpu fraction out of range: {v}");
    }
}
