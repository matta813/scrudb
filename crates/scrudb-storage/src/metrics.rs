//! Lock-free atomic metrics for storage engine and buffer pool observability.

use std::sync::atomic::{AtomicU64, Ordering};

/// Point-in-time snapshot of [`StorageMetrics`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MetricsSnapshot {
    /// Total pages read from the underlying [`crate::disk::StorageDevice`].
    pub page_reads: u64,
    /// Total pages written to the underlying [`crate::disk::StorageDevice`].
    pub page_writes: u64,
    /// Total buffer pool cache hits.
    pub buffer_hits: u64,
    /// Total buffer pool cache misses.
    pub buffer_misses: u64,
    /// Total frames evicted from the buffer pool.
    pub evictions: u64,
    /// Total `sync` / `fsync` calls issued to the device.
    pub fsyncs: u64,
}

impl MetricsSnapshot {
    /// Returns the buffer pool hit ratio in `[0.0, 1.0]`.
    ///
    /// Returns `0.0` if no lookups have occurred yet.
    pub fn hit_ratio(&self) -> f64 {
        let total = self.buffer_hits + self.buffer_misses;
        if total == 0 {
            0.0
        } else {
            self.buffer_hits as f64 / total as f64
        }
    }
}

/// Lock-free atomic counters tracking storage engine activity.
#[derive(Debug, Default)]
pub struct StorageMetrics {
    page_reads: AtomicU64,
    page_writes: AtomicU64,
    buffer_hits: AtomicU64,
    buffer_misses: AtomicU64,
    evictions: AtomicU64,
    fsyncs: AtomicU64,
}

impl StorageMetrics {
    /// Creates a new zero-initialized [`StorageMetrics`] collector.
    pub const fn new() -> Self {
        Self {
            page_reads: AtomicU64::new(0),
            page_writes: AtomicU64::new(0),
            buffer_hits: AtomicU64::new(0),
            buffer_misses: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
            fsyncs: AtomicU64::new(0),
        }
    }

    /// Increments the page read counter by 1.
    pub fn inc_page_reads(&self) {
        self.page_reads.fetch_add(1, Ordering::Relaxed);
    }

    /// Increments the page write counter by 1.
    pub fn inc_page_writes(&self) {
        self.page_writes.fetch_add(1, Ordering::Relaxed);
    }

    /// Increments the buffer hit counter by 1.
    pub fn inc_buffer_hits(&self) {
        self.buffer_hits.fetch_add(1, Ordering::Relaxed);
    }

    /// Increments the buffer miss counter by 1.
    pub fn inc_buffer_misses(&self) {
        self.buffer_misses.fetch_add(1, Ordering::Relaxed);
    }

    /// Increments the eviction counter by 1.
    pub fn inc_evictions(&self) {
        self.evictions.fetch_add(1, Ordering::Relaxed);
    }

    /// Increments the fsync counter by 1.
    pub fn inc_fsyncs(&self) {
        self.fsyncs.fetch_add(1, Ordering::Relaxed);
    }

    /// Returns the total number of page reads.
    pub fn page_reads(&self) -> u64 {
        self.page_reads.load(Ordering::Relaxed)
    }

    /// Returns the total number of page writes.
    pub fn page_writes(&self) -> u64 {
        self.page_writes.load(Ordering::Relaxed)
    }

    /// Returns the total number of buffer hits.
    pub fn buffer_hits(&self) -> u64 {
        self.buffer_hits.load(Ordering::Relaxed)
    }

    /// Returns the total number of buffer misses.
    pub fn buffer_misses(&self) -> u64 {
        self.buffer_misses.load(Ordering::Relaxed)
    }

    /// Returns the total number of evictions.
    pub fn evictions(&self) -> u64 {
        self.evictions.load(Ordering::Relaxed)
    }

    /// Returns the total number of fsyncs.
    pub fn fsyncs(&self) -> u64 {
        self.fsyncs.load(Ordering::Relaxed)
    }

    /// Computes the current buffer pool hit ratio in `[0.0, 1.0]`.
    pub fn hit_ratio(&self) -> f64 {
        let hits = self.buffer_hits();
        let misses = self.buffer_misses();
        let total = hits + misses;
        if total == 0 {
            0.0
        } else {
            hits as f64 / total as f64
        }
    }

    /// Returns a consistent-enough relaxed snapshot of all counters.
    pub fn snapshot(&self) -> MetricsSnapshot {
        MetricsSnapshot {
            page_reads: self.page_reads(),
            page_writes: self.page_writes(),
            buffer_hits: self.buffer_hits(),
            buffer_misses: self.buffer_misses(),
            evictions: self.evictions(),
            fsyncs: self.fsyncs(),
        }
    }

    /// Resets all counters to zero.
    pub fn reset(&self) {
        self.page_reads.store(0, Ordering::Relaxed);
        self.page_writes.store(0, Ordering::Relaxed);
        self.buffer_hits.store(0, Ordering::Relaxed);
        self.buffer_misses.store(0, Ordering::Relaxed);
        self.evictions.store(0, Ordering::Relaxed);
        self.fsyncs.store(0, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_counters_and_hit_ratio() {
        let m = StorageMetrics::new();
        assert_eq!(m.hit_ratio(), 0.0);

        m.inc_buffer_hits();
        m.inc_buffer_hits();
        m.inc_buffer_hits();
        m.inc_buffer_misses();
        m.inc_page_reads();
        m.inc_page_writes();
        m.inc_evictions();
        m.inc_fsyncs();

        assert!((m.hit_ratio() - 0.75).abs() < 1e-9);
        let snap = m.snapshot();
        assert_eq!(snap.page_reads, 1);
        assert_eq!(snap.page_writes, 1);
        assert_eq!(snap.evictions, 1);
        assert_eq!(snap.fsyncs, 1);

        m.reset();
        assert_eq!(m.snapshot(), MetricsSnapshot::default());
    }
}
