//! Scan-resistant buffer pool eviction policies including SIEVE.

use std::collections::{HashMap, VecDeque};

/// Index of a frame within the buffer pool.
pub type FrameId = usize;

/// Trait implemented by buffer pool page-replacement policies.
pub trait EvictionPolicy: Send {
    /// Records an access (cache hit or initial load) to `frame_id`.
    fn record_access(&mut self, frame_id: FrameId);

    /// Marks whether `frame_id` is currently eligible for eviction (i.e. unpinned).
    fn set_evictable(&mut self, frame_id: FrameId, evictable: bool);

    /// Selects and removes the next victim frame, or returns `None` if none are evictable.
    fn evict(&mut self) -> Option<FrameId>;

    /// Removes `frame_id` from the replacer without returning it as a victim.
    fn remove(&mut self, frame_id: FrameId);

    /// Returns the number of frames currently eligible for eviction.
    fn size(&self) -> usize;
}

#[derive(Clone, Copy, Debug)]
struct SieveEntry {
    visited: bool,
    evictable: bool,
}

/// SIEVE scan-resistant page replacement policy.
///
/// SIEVE keeps a FIFO queue of resident frames, a single `visited` bit per frame,
/// and a sweeping `hand` cursor. Hits simply set `visited = true` in O(1) time
/// without reordering the queue, while sequential scans with one-hit wonders are
/// evicted quickly ahead of frequently referenced hot frames.
pub struct SieveReplacer {
    /// Queue ordered from head (most recently inserted, back) to tail (oldest, front).
    queue: VecDeque<FrameId>,
    entries: HashMap<FrameId, SieveEntry>,
    /// Index into `queue` where the next eviction sweep begins (sweeping toward `back`).
    hand: usize,
    evictable_count: usize,
}

impl Default for SieveReplacer {
    fn default() -> Self {
        Self::new()
    }
}

impl SieveReplacer {
    /// Creates an empty [`SieveReplacer`].
    pub fn new() -> Self {
        Self {
            queue: VecDeque::new(),
            entries: HashMap::new(),
            hand: 0,
            evictable_count: 0,
        }
    }
}

impl EvictionPolicy for SieveReplacer {
    fn record_access(&mut self, frame_id: FrameId) {
        if let Some(entry) = self.entries.get_mut(&frame_id) {
            entry.visited = true;
        } else {
            self.queue.push_back(frame_id);
            self.entries.insert(
                frame_id,
                SieveEntry {
                    visited: false,
                    evictable: false,
                },
            );
        }
    }

    fn set_evictable(&mut self, frame_id: FrameId, evictable: bool) {
        if let Some(entry) = self.entries.get_mut(&frame_id) {
            if entry.evictable != evictable {
                entry.evictable = evictable;
                if evictable {
                    self.evictable_count += 1;
                } else {
                    self.evictable_count = self.evictable_count.saturating_sub(1);
                }
            }
        } else {
            self.queue.push_back(frame_id);
            self.entries.insert(
                frame_id,
                SieveEntry {
                    visited: false,
                    evictable,
                },
            );
            if evictable {
                self.evictable_count += 1;
            }
        }
    }

    fn evict(&mut self) -> Option<FrameId> {
        if self.evictable_count == 0 || self.queue.is_empty() {
            return None;
        }

        let len = self.queue.len();
        if self.hand >= len {
            self.hand = 0;
        }

        // At most two full sweeps are needed: the first clears `visited` bits,
        // the second is guaranteed to find an unvisited evictable frame.
        let max_steps = len * 2 + 1;
        for _ in 0..max_steps {
            let len = self.queue.len();
            if len == 0 {
                return None;
            }
            if self.hand >= len {
                self.hand = 0;
            }
            let frame_id = self.queue[self.hand];
            let entry = self.entries.get_mut(&frame_id)?;
            if !entry.evictable {
                self.hand = (self.hand + 1) % len;
                continue;
            }
            if entry.visited {
                entry.visited = false;
                self.hand = (self.hand + 1) % len;
                continue;
            }

            self.queue.remove(self.hand);
            self.entries.remove(&frame_id);
            self.evictable_count = self.evictable_count.saturating_sub(1);
            if !self.queue.is_empty() && self.hand >= self.queue.len() {
                self.hand = 0;
            }
            return Some(frame_id);
        }

        None
    }

    fn remove(&mut self, frame_id: FrameId) {
        if let Some(entry) = self.entries.remove(&frame_id) {
            if entry.evictable {
                self.evictable_count = self.evictable_count.saturating_sub(1);
            }
            if let Some(pos) = self.queue.iter().position(|&id| id == frame_id) {
                self.queue.remove(pos);
                if pos < self.hand {
                    self.hand = self.hand.saturating_sub(1);
                }
                if !self.queue.is_empty() && self.hand >= self.queue.len() {
                    self.hand = 0;
                }
            }
        }
    }

    fn size(&self) -> usize {
        self.evictable_count
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sieve_retains_hot_set_during_scan() {
        let mut replacer = SieveReplacer::new();

        // Populate 4 hot frames and mark them visited (accessed again) in a 5-frame pool.
        for f in 0..4 {
            replacer.record_access(f);
            replacer.set_evictable(f, true);
            replacer.record_access(f); // second hit sets visited = true
        }
        // 5th slot starts with the first cold frame (one-hit wonder).
        replacer.record_access(4);
        replacer.set_evictable(4, true);

        // Simulate a sequential scan of 20 cold one-hit frames entering the 5-frame pool.
        let mut evicted_hot = 0usize;
        let mut evicted_cold = 0usize;
        for cold in 5..25 {
            if let Some(victim) = replacer.evict() {
                if victim < 4 {
                    evicted_hot += 1;
                } else {
                    evicted_cold += 1;
                }
            }
            replacer.record_access(cold);
            replacer.set_evictable(cold, true);
            // Hot frames stay hot with periodic hits.
            for f in 0..4 {
                if replacer.entries.contains_key(&f) {
                    replacer.record_access(f);
                }
            }
        }

        assert_eq!(evicted_hot, 0, "SIEVE should retain visited hot frames");
        assert_eq!(evicted_cold, 20);
    }

    #[test]
    fn pinned_frames_are_never_evicted() {
        let mut replacer = SieveReplacer::new();
        replacer.record_access(0);
        replacer.set_evictable(0, false);
        replacer.record_access(1);
        replacer.set_evictable(1, true);

        assert_eq!(replacer.size(), 1);
        assert_eq!(replacer.evict(), Some(1));
        assert_eq!(replacer.evict(), None);
    }
}
