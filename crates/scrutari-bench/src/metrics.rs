//! 基准度量：跟踪分配器（peak 分配内存）+ 百分位统计。

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

/// 跟踪分配器：进程级 current/peak 分配字节（RSS 的分配侧代理，
/// 不含 mmap 空闲页归还差异；方法论见 docs/bench 报告）。
///
/// 取消跟踪（`set_enabled(false)`）用于多线程基准：两枚全局原子计数会
/// 在每线程高频 alloc 时形成缓存行乒乓，压制并发扩展性测量。
pub struct TrackingAlloc {
    current: AtomicI64,
    peak: AtomicI64,
    enabled: AtomicBool,
}

impl TrackingAlloc {
    /// 历史峰值分配字节。
    pub fn peak(&self) -> i64 {
        self.peak.load(Ordering::Relaxed)
    }

    /// 重置峰值基线（阶段前调用）。
    pub fn reset_peak(&self) {
        self.peak
            .store(self.current.load(Ordering::Relaxed), Ordering::Relaxed);
    }

    /// 开关分配跟踪（多线程阶段可关闭以避免全局原子计数竞争）。
    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }
}

unsafe impl GlobalAlloc for TrackingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if !self.enabled.load(Ordering::Relaxed) {
            return System.alloc(layout);
        }
        let p = System.alloc(layout);
        if !p.is_null() {
            let cur = self
                .current
                .fetch_add(layout.size() as i64, Ordering::Relaxed)
                + layout.size() as i64;
            self.peak.fetch_max(cur, Ordering::Relaxed);
        }
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if !self.enabled.load(Ordering::Relaxed) {
            System.dealloc(ptr, layout);
            return;
        }
        self.current
            .fetch_sub(layout.size() as i64, Ordering::Relaxed);
        System.dealloc(ptr, layout)
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if !self.enabled.load(Ordering::Relaxed) {
            return System.realloc(ptr, layout, new_size);
        }
        let p = System.realloc(ptr, layout, new_size);
        if !p.is_null() {
            let delta = new_size as i64 - layout.size() as i64;
            let cur = self.current.fetch_add(delta, Ordering::Relaxed) + delta;
            self.peak.fetch_max(cur, Ordering::Relaxed);
        }
        p
    }
}

/// 全局分配器（bench 进程级）。
#[global_allocator]
pub static ALLOC: TrackingAlloc = TrackingAlloc {
    current: AtomicI64::new(0),
    peak: AtomicI64::new(0),
    enabled: AtomicBool::new(true),
};

/// 时延样本统计（ns）。
#[derive(Debug, Clone, Copy)]
pub struct LatencyStats {
    pub p50_ns: u64,
    pub p99_ns: u64,
    pub min_ns: u64,
    pub mean_ns: u64,
    pub iters: usize,
}

/// 采集一批耗时样本并统计 p50/p99（线性插值百分位）。
pub fn measure_iters<F: FnMut()>(warmup: usize, iters: usize, mut f: F) -> LatencyStats {
    for _ in 0..warmup {
        f();
    }
    let mut samples: Vec<u64> = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t = std::time::Instant::now();
        f();
        samples.push(t.elapsed().as_nanos() as u64);
    }
    samples.sort_unstable();
    let p = |q: f64| -> u64 {
        let idx = (q * (samples.len() - 1) as f64).round() as usize;
        samples[idx]
    };
    LatencyStats {
        p50_ns: p(0.50),
        p99_ns: p(0.99),
        min_ns: samples[0],
        mean_ns: samples.iter().sum::<u64>() / samples.len() as u64,
        iters,
    }
}

/// 目录字节总量（存储成本）。
pub fn dir_bytes(path: &std::path::Path) -> u64 {
    let mut total = 0u64;
    if let Ok(rd) = std::fs::read_dir(path) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                total += dir_bytes(&p);
            } else if let Ok(md) = e.metadata() {
                total += md.len();
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_percentile_stats() {
        let s = measure_iters(2, 50, || {
            std::thread::sleep(std::time::Duration::from_micros(10));
        });
        assert!(s.p50_ns >= 9_000, "p50 >= sleep 时长");
        assert!(s.p99_ns >= s.p50_ns);
        assert_eq!(s.iters, 50);
    }
}
