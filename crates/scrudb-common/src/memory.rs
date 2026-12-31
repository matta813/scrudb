//! Thread-safe memory budget tracking with RAII reservation guards.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use crate::error::{DbError, Result};

/// Point-in-time snapshot of [`MemoryTracker`] usage.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MemoryStats {
    /// Currently reserved bytes.
    pub current_bytes: usize,
    /// High-water mark of reserved bytes since tracker creation.
    pub peak_bytes: usize,
    /// Configured maximum budget in bytes.
    pub limit_bytes: usize,
    /// Number of reservation attempts rejected due to budget exhaustion.
    pub rejections: u64,
}

#[derive(Debug)]
struct MemoryInner {
    current_bytes: AtomicUsize,
    peak_bytes: AtomicUsize,
    limit_bytes: usize,
    rejections: AtomicU64,
}

impl MemoryInner {
    fn record_peak(&self, observed: usize) {
        let mut peak = self.peak_bytes.load(Ordering::Relaxed);
        while observed > peak {
            match self.peak_bytes.compare_exchange_weak(
                peak,
                observed,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => peak = actual,
            }
        }
    }
}

/// Thread-safe memory budget tracker shared across subsystems.
#[derive(Clone, Debug)]
pub struct MemoryTracker {
    inner: Arc<MemoryInner>,
}

impl MemoryTracker {
    /// Creates a new tracker enforcing a budget of `limit_bytes`.
    pub fn new(limit_bytes: usize) -> Self {
        Self {
            inner: Arc::new(MemoryInner {
                current_bytes: AtomicUsize::new(0),
                peak_bytes: AtomicUsize::new(0),
                limit_bytes,
                rejections: AtomicU64::new(0),
            }),
        }
    }

    /// Attempts to reserve `bytes` from the budget.
    ///
    /// Returns an RAII [`MemoryGuard`] that automatically releases the
    /// reservation when dropped. Returns [`DbError::out_of_memory`] if the
    /// reservation would exceed `limit_bytes`.
    pub fn try_reserve(&self, bytes: usize) -> Result<MemoryGuard> {
        let mut current = self.inner.current_bytes.load(Ordering::Acquire);
        loop {
            let next = match current.checked_add(bytes) {
                Some(sum) if sum <= self.inner.limit_bytes => sum,
                _ => {
                    self.inner.rejections.fetch_add(1, Ordering::Relaxed);
                    return Err(DbError::out_of_memory(format!(
                        "memory budget exceeded: requested {bytes} bytes, used {current} / {} bytes",
                        self.inner.limit_bytes
                    )));
                }
            };

            match self.inner.current_bytes.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    self.inner.record_peak(next);
                    return Ok(MemoryGuard {
                        inner: Arc::clone(&self.inner),
                        bytes,
                    });
                }
                Err(actual) => current = actual,
            }
        }
    }

    /// Returns a point-in-time [`MemoryStats`] snapshot.
    pub fn stats(&self) -> MemoryStats {
        MemoryStats {
            current_bytes: self.inner.current_bytes.load(Ordering::Acquire),
            peak_bytes: self.inner.peak_bytes.load(Ordering::Acquire),
            limit_bytes: self.inner.limit_bytes,
            rejections: self.inner.rejections.load(Ordering::Relaxed),
        }
    }

    /// Returns the number of currently reserved bytes.
    pub fn current_bytes(&self) -> usize {
        self.inner.current_bytes.load(Ordering::Acquire)
    }

    /// Returns the high-water mark of reserved bytes.
    pub fn peak_bytes(&self) -> usize {
        self.inner.peak_bytes.load(Ordering::Acquire)
    }

    /// Returns the configured memory budget limit in bytes.
    pub fn limit_bytes(&self) -> usize {
        self.inner.limit_bytes
    }

    /// Returns the total number of rejected reservations.
    pub fn rejections(&self) -> u64 {
        self.inner.rejections.load(Ordering::Relaxed)
    }
}

/// RAII lease representing a reserved slice of a [`MemoryTracker`] budget.
#[derive(Debug)]
pub struct MemoryGuard {
    inner: Arc<MemoryInner>,
    bytes: usize,
}

impl MemoryGuard {
    /// Returns the number of bytes currently held by this guard.
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Releases the excess bytes down to `new_bytes`.
    ///
    /// Returns an error if `new_bytes` is greater than the currently held reservation.
    pub fn shrink(&mut self, new_bytes: usize) -> Result<()> {
        if new_bytes > self.bytes {
            return Err(DbError::invalid_input(format!(
                "cannot shrink reservation from {} to {new_bytes} bytes",
                self.bytes
            )));
        }
        let released = self.bytes - new_bytes;
        if released > 0 {
            self.inner
                .current_bytes
                .fetch_sub(released, Ordering::AcqRel);
            self.bytes = new_bytes;
        }
        Ok(())
    }
}

impl Drop for MemoryGuard {
    fn drop(&mut self) {
        if self.bytes > 0 {
            self.inner
                .current_bytes
                .fetch_sub(self.bytes, Ordering::AcqRel);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::*;
    use crate::error::ErrorKind;

    #[test]
    fn reserve_and_drop_updates_stats() {
        let tracker = MemoryTracker::new(1024);
        let g1 = tracker.try_reserve(600).unwrap();
        assert_eq!(tracker.current_bytes(), 600);
        assert_eq!(tracker.peak_bytes(), 600);

        let err = tracker.try_reserve(500).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::OutOfMemory);
        assert_eq!(tracker.rejections(), 1);

        let g2 = tracker.try_reserve(424).unwrap();
        assert_eq!(tracker.current_bytes(), 1024);
        assert_eq!(tracker.peak_bytes(), 1024);

        drop(g1);
        assert_eq!(tracker.current_bytes(), 424);
        assert_eq!(tracker.peak_bytes(), 1024);

        drop(g2);
        let stats = tracker.stats();
        assert_eq!(stats.current_bytes, 0);
        assert_eq!(stats.peak_bytes, 1024);
        assert_eq!(stats.limit_bytes, 1024);
        assert_eq!(stats.rejections, 1);
    }

    #[test]
    fn shrink_releases_difference() {
        let tracker = MemoryTracker::new(100);
        let mut guard = tracker.try_reserve(80).unwrap();
        guard.shrink(30).unwrap();
        assert_eq!(guard.bytes(), 30);
        assert_eq!(tracker.current_bytes(), 30);
        assert!(guard.shrink(50).is_err());
        drop(guard);
        assert_eq!(tracker.current_bytes(), 0);
    }

    #[test]
    fn multithreaded_reservations_never_exceed_limit() {
        let limit = 4096;
        let tracker = MemoryTracker::new(limit);
        let mut handles = Vec::new();

        for _ in 0..8 {
            let t = tracker.clone();
            handles.push(thread::spawn(move || {
                for _ in 0..200 {
                    if let Ok(guard) = t.try_reserve(512) {
                        assert!(t.current_bytes() <= limit);
                        thread::yield_now();
                        drop(guard);
                    }
                }
            }));
        }

        for h in handles {
            h.join().unwrap();
        }

        let stats = tracker.stats();
        assert_eq!(stats.current_bytes, 0);
        assert!(stats.peak_bytes <= limit);
    }
}
