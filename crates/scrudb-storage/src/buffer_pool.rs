//! Fixed-size buffer pool manager with RAII page guards and per-page latching.

use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard};

use scrudb_common::{DbError, Result};

use crate::disk::StorageDevice;
use crate::eviction::{EvictionPolicy, FrameId, SieveReplacer};
use crate::metrics::StorageMetrics;
use crate::page::{PAGE_SIZE, PageId, PageType, SlottedPage};

struct FrameMeta {
    page_id: Option<PageId>,
    pin_count: usize,
    dirty: bool,
}

struct PoolState {
    page_table: HashMap<PageId, FrameId>,
    free_list: Vec<FrameId>,
    replacer: Box<dyn EvictionPolicy>,
    frames: Vec<FrameMeta>,
    next_page_id: PageId,
}

/// Manages a fixed-size pool of in-memory 8 KiB [`SlottedPage`] frames backed by a
/// [`StorageDevice`].
///
/// Uses per-page `RwLock` latching wrapped in RAII guards ([`PageReadGuard`] and
/// [`PageWriteGuard`]) to ensure safe pinning, unpinning, and dirty-page tracking.
pub struct BufferPoolManager {
    device: Arc<dyn StorageDevice>,
    frame_data: Box<[RwLock<SlottedPage>]>,
    state: Mutex<PoolState>,
    metrics: StorageMetrics,
}

impl BufferPoolManager {
    /// Creates a new [`BufferPoolManager`] with `pool_size` frames using [`SieveReplacer`].
    pub fn new(device: Arc<dyn StorageDevice>, pool_size: usize) -> Result<Self> {
        Self::with_replacer(device, pool_size, Box::new(SieveReplacer::new()))
    }

    /// Creates a new [`BufferPoolManager`] with a custom [`EvictionPolicy`].
    pub fn with_replacer(
        device: Arc<dyn StorageDevice>,
        pool_size: usize,
        replacer: Box<dyn EvictionPolicy>,
    ) -> Result<Self> {
        if pool_size == 0 {
            return Err(DbError::config_error("buffer pool size must be >= 1"));
        }

        let initial_pages = device.page_count()?;
        let frame_data: Box<[RwLock<SlottedPage>]> = (0..pool_size)
            .map(|_| RwLock::new(SlottedPage::new(0, PageType::Free)))
            .collect();

        let frames = (0..pool_size)
            .map(|_| FrameMeta {
                page_id: None,
                pin_count: 0,
                dirty: false,
            })
            .collect();

        let free_list: Vec<FrameId> = (0..pool_size).rev().collect();

        Ok(Self {
            device,
            frame_data,
            state: Mutex::new(PoolState {
                page_table: HashMap::with_capacity(pool_size),
                free_list,
                replacer,
                frames,
                next_page_id: initial_pages,
            }),
            metrics: StorageMetrics::new(),
        })
    }

    /// Returns the total number of frames in the buffer pool.
    pub fn capacity(&self) -> usize {
        self.frame_data.len()
    }

    /// Returns the next page ID that will be assigned by [`Self::new_page`].
    pub fn page_count(&self) -> PageId {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.next_page_id
    }

    /// Returns a reference to the underlying [`StorageMetrics`].
    pub fn metrics(&self) -> &StorageMetrics {
        &self.metrics
    }

    /// Allocates a new page of `page_type`, pins it for writing, and returns its ID and guard.
    pub fn new_page(&self, page_type: PageType) -> Result<(PageId, PageWriteGuard<'_>)> {
        let (frame_id, page_id) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let frame_id = self.acquire_empty_frame(&mut state)?;
            let page_id = state.next_page_id;
            state.next_page_id = state
                .next_page_id
                .checked_add(1)
                .ok_or_else(|| DbError::internal("page_id space exhausted"))?;

            state.frames[frame_id] = FrameMeta {
                page_id: Some(page_id),
                pin_count: 1,
                dirty: true,
            };
            state.page_table.insert(page_id, frame_id);
            state.replacer.record_access(frame_id);
            state.replacer.set_evictable(frame_id, false);

            (frame_id, page_id)
        };

        let mut guard = self.frame_data[frame_id]
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *guard = SlottedPage::new(page_id, page_type);

        Ok((
            page_id,
            PageWriteGuard {
                guard: Some(guard),
                pool: self,
                frame_id,
                page_id,
                dirty: true,
            },
        ))
    }

    /// Fetches `page_id` and returns a pinned RAII read guard.
    pub fn fetch_page_read(&self, page_id: PageId) -> Result<PageReadGuard<'_>> {
        let frame_id = self.pin_page(page_id)?;
        let guard = self.frame_data[frame_id]
            .read()
            .unwrap_or_else(|e| e.into_inner());
        Ok(PageReadGuard {
            guard: Some(guard),
            pool: self,
            frame_id,
            page_id,
        })
    }

    /// Fetches `page_id` and returns a pinned RAII write guard.
    pub fn fetch_page_write(&self, page_id: PageId) -> Result<PageWriteGuard<'_>> {
        let frame_id = self.pin_page(page_id)?;
        let guard = self.frame_data[frame_id]
            .write()
            .unwrap_or_else(|e| e.into_inner());
        Ok(PageWriteGuard {
            guard: Some(guard),
            pool: self,
            frame_id,
            page_id,
            dirty: false,
        })
    }

    /// Flushes `page_id` to the backing storage device if it is resident and dirty.
    pub fn flush_page(&self, page_id: PageId) -> Result<()> {
        let frame_id = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(&frame_id) = state.page_table.get(&page_id) else {
                return Ok(());
            };
            if !state.frames[frame_id].dirty {
                return Ok(());
            }
            frame_id
        };

        let bytes = self.prepare_frame_bytes(frame_id);
        self.device.write_page(page_id, &bytes)?;
        self.metrics.inc_page_writes();

        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.frames[frame_id].page_id == Some(page_id) {
            state.frames[frame_id].dirty = false;
        }
        Ok(())
    }

    /// Flushes every dirty resident page to disk and invokes [`StorageDevice::sync`].
    pub fn flush_all(&self) -> Result<()> {
        let dirty_targets: Vec<(FrameId, PageId)> = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state
                .frames
                .iter()
                .enumerate()
                .filter_map(|(frame_id, meta)| {
                    if meta.dirty {
                        meta.page_id.map(|pid| (frame_id, pid))
                    } else {
                        None
                    }
                })
                .collect()
        };

        for (frame_id, page_id) in dirty_targets {
            let bytes = self.prepare_frame_bytes(frame_id);
            self.device.write_page(page_id, &bytes)?;
            self.metrics.inc_page_writes();

            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.frames[frame_id].page_id == Some(page_id) {
                state.frames[frame_id].dirty = false;
            }
        }

        self.device.sync()?;
        self.metrics.inc_fsyncs();
        Ok(())
    }

    /// Pins `page_id` in memory, loading it from disk on a cache miss.
    fn pin_page(&self, page_id: PageId) -> Result<FrameId> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());

        if let Some(&frame_id) = state.page_table.get(&page_id) {
            self.metrics.inc_buffer_hits();
            state.frames[frame_id].pin_count += 1;
            state.replacer.record_access(frame_id);
            state.replacer.set_evictable(frame_id, false);
            return Ok(frame_id);
        }

        self.metrics.inc_buffer_misses();
        let frame_id = self.acquire_empty_frame(&mut state)?;

        let mut buf = [0u8; PAGE_SIZE];
        if let Err(err) = self.device.read_page(page_id, &mut buf) {
            // Return unused frame back to free list on read failure.
            state.free_list.push(frame_id);
            return Err(err);
        }
        self.metrics.inc_page_reads();

        let page = SlottedPage::from_bytes(buf);
        if !page.verify_checksum() {
            state.free_list.push(frame_id);
            return Err(DbError::data_corrupted(format!(
                "CRC32C checksum mismatch while reading page {page_id}"
            )));
        }

        {
            let mut data = self.frame_data[frame_id]
                .write()
                .unwrap_or_else(|e| e.into_inner());
            *data = page;
        }

        state.frames[frame_id] = FrameMeta {
            page_id: Some(page_id),
            pin_count: 1,
            dirty: false,
        };
        state.page_table.insert(page_id, frame_id);
        state.replacer.record_access(frame_id);
        state.replacer.set_evictable(frame_id, false);
        Ok(frame_id)
    }

    /// Obtains a free frame, evicting a victim (and flushing if dirty) when necessary.
    ///
    /// On eviction write failure, the victim remains intact, resident, and evictable.
    fn acquire_empty_frame(&self, state: &mut PoolState) -> Result<FrameId> {
        if let Some(frame_id) = state.free_list.pop() {
            return Ok(frame_id);
        }

        let victim_frame = state
            .replacer
            .evict()
            .ok_or_else(|| DbError::out_of_memory("buffer pool full: all frames are pinned"))?;

        let victim_page_id = state.frames[victim_frame].page_id;
        let victim_dirty = state.frames[victim_frame].dirty;

        if victim_dirty && let Some(pid) = victim_page_id {
            let bytes = self.prepare_frame_bytes(victim_frame);
            if let Err(err) = self.device.write_page(pid, &bytes) {
                // Keep the victim frame intact and evictable so no dirty data is lost.
                state.replacer.record_access(victim_frame);
                state.replacer.set_evictable(victim_frame, true);
                return Err(err);
            }
            self.metrics.inc_page_writes();
        }

        if let Some(pid) = victim_page_id {
            state.page_table.remove(&pid);
        }
        state.frames[victim_frame] = FrameMeta {
            page_id: None,
            pin_count: 0,
            dirty: false,
        };
        self.metrics.inc_evictions();
        Ok(victim_frame)
    }

    /// Updates the frame's CRC32C checksum and returns a copy of its raw bytes.
    fn prepare_frame_bytes(&self, frame_id: FrameId) -> [u8; PAGE_SIZE] {
        let mut guard = self.frame_data[frame_id]
            .write()
            .unwrap_or_else(|e| e.into_inner());
        guard.update_checksum();
        *guard.as_bytes()
    }

    fn unpin(&self, frame_id: FrameId, is_dirty: bool) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let meta = &mut state.frames[frame_id];
        if is_dirty {
            meta.dirty = true;
        }
        if meta.pin_count > 0 {
            meta.pin_count -= 1;
            if meta.pin_count == 0 {
                state.replacer.set_evictable(frame_id, true);
            }
        }
    }
}

/// RAII read latch guard over a pinned [`SlottedPage`] in a [`BufferPoolManager`].
pub struct PageReadGuard<'a> {
    guard: Option<RwLockReadGuard<'a, SlottedPage>>,
    pool: &'a BufferPoolManager,
    frame_id: FrameId,
    page_id: PageId,
}

impl PageReadGuard<'_> {
    /// Returns the logical [`PageId`] of the guarded page.
    pub fn page_id(&self) -> PageId {
        self.page_id
    }
}

impl std::fmt::Debug for PageReadGuard<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PageReadGuard")
            .field("frame_id", &self.frame_id)
            .field("page_id", &self.page_id)
            .finish()
    }
}

impl Deref for PageReadGuard<'_> {
    type Target = SlottedPage;

    fn deref(&self) -> &Self::Target {
        self.guard.as_ref().expect("guard dropped")
    }
}

impl Drop for PageReadGuard<'_> {
    fn drop(&mut self) {
        drop(self.guard.take());
        self.pool.unpin(self.frame_id, false);
    }
}

/// RAII write latch guard over a pinned [`SlottedPage`] in a [`BufferPoolManager`].
///
/// Automatically marks the frame dirty whenever accessed mutably via [`DerefMut`].
pub struct PageWriteGuard<'a> {
    guard: Option<RwLockWriteGuard<'a, SlottedPage>>,
    pool: &'a BufferPoolManager,
    frame_id: FrameId,
    page_id: PageId,
    dirty: bool,
}

impl PageWriteGuard<'_> {
    /// Returns the logical [`PageId`] of the guarded page.
    pub fn page_id(&self) -> PageId {
        self.page_id
    }

    /// Explicitly marks the page as dirty.
    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }
}

impl std::fmt::Debug for PageWriteGuard<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PageWriteGuard")
            .field("frame_id", &self.frame_id)
            .field("page_id", &self.page_id)
            .field("dirty", &self.dirty)
            .finish()
    }
}

impl Deref for PageWriteGuard<'_> {
    type Target = SlottedPage;

    fn deref(&self) -> &Self::Target {
        self.guard.as_ref().expect("guard dropped")
    }
}

impl DerefMut for PageWriteGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.dirty = true;
        self.guard.as_mut().expect("guard dropped")
    }
}

impl Drop for PageWriteGuard<'_> {
    fn drop(&mut self) {
        drop(self.guard.take());
        self.pool.unpin(self.frame_id, self.dirty);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::MemoryDisk;

    #[test]
    fn buffer_pool_alloc_evict_reload_and_checksum() {
        let disk = Arc::new(MemoryDisk::new());
        let pool = BufferPoolManager::new(disk.clone(), 2).unwrap();

        let (p0, mut g0) = pool.new_page(PageType::Data).unwrap();
        let s0 = g0.insert(b"alpha").unwrap();
        drop(g0);

        let (p1, mut g1) = pool.new_page(PageType::Data).unwrap();
        let s1 = g1.insert(b"beta").unwrap();
        drop(g1);

        // Allocating a third page forces eviction of a dirty frame.
        let (p2, mut g2) = pool.new_page(PageType::Data).unwrap();
        let s2 = g2.insert(b"gamma").unwrap();
        drop(g2);

        assert!(pool.metrics().evictions() >= 1);
        assert!(pool.metrics().page_writes() >= 1);

        // Reload all pages and verify contents survived eviction.
        assert_eq!(
            pool.fetch_page_read(p0).unwrap().get(s0),
            Some(b"alpha".as_slice())
        );
        assert_eq!(
            pool.fetch_page_read(p1).unwrap().get(s1),
            Some(b"beta".as_slice())
        );
        assert_eq!(
            pool.fetch_page_read(p2).unwrap().get(s2),
            Some(b"gamma".as_slice())
        );

        pool.flush_all().unwrap();
        assert_eq!(pool.metrics().fsyncs(), 1);
        assert_eq!(disk.page_count().unwrap(), 3);
    }

    #[test]
    fn all_pinned_returns_oom() {
        let disk = Arc::new(MemoryDisk::new());
        let pool = BufferPoolManager::new(disk, 2).unwrap();

        let (_p0, _g0) = pool.new_page(PageType::Data).unwrap();
        let (_p1, _g1) = pool.new_page(PageType::Data).unwrap();
        let err = pool.new_page(PageType::Data).unwrap_err();
        assert_eq!(err.kind(), scrudb_common::ErrorKind::OutOfMemory);
    }

    #[test]
    fn eviction_write_failure_preserves_dirty_frame() {
        let disk = Arc::new(MemoryDisk::new());
        let pool = BufferPoolManager::new(disk.clone(), 1).unwrap();

        let (p0, mut g0) = pool.new_page(PageType::Data).unwrap();
        let s0 = g0.insert(b"precious").unwrap();
        drop(g0);

        disk.inject_write_failures(1);
        assert!(pool.new_page(PageType::Data).is_err());

        // p0 must still be readable and uncorrupted in the buffer pool!
        let g = pool.fetch_page_read(p0).unwrap();
        assert_eq!(g.get(s0), Some(b"precious".as_slice()));
    }
}
