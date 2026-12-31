//! Heap table combining [`BufferPoolManager`], [`FreeSpaceMap`], and [`SlottedPage`].

use std::sync::{Arc, RwLock};

use scrudb_common::{DbError, Result};

use crate::buffer_pool::BufferPoolManager;
use crate::fsm::FreeSpaceMap;
use crate::page::{PageType, RowId, SLOT_SIZE, SlottedPage};

/// Durable unordered heap table supporting insert, get, update, delete, and scan.
pub struct HeapTable {
    pool: Arc<BufferPoolManager>,
    fsm: RwLock<FreeSpaceMap>,
}

impl HeapTable {
    /// Creates a new [`HeapTable`] backed by `pool` with an empty [`FreeSpaceMap`].
    pub fn new(pool: Arc<BufferPoolManager>) -> Self {
        Self {
            pool,
            fsm: RwLock::new(FreeSpaceMap::new()),
        }
    }

    /// Creates a [`HeapTable`] initialized with a previously loaded [`FreeSpaceMap`].
    pub fn with_fsm(pool: Arc<BufferPoolManager>, fsm: FreeSpaceMap) -> Self {
        Self {
            pool,
            fsm: RwLock::new(fsm),
        }
    }

    /// Returns a reference to the backing [`BufferPoolManager`].
    pub fn pool(&self) -> &Arc<BufferPoolManager> {
        &self.pool
    }

    /// Returns a cloned snapshot of the current [`FreeSpaceMap`].
    pub fn fsm_snapshot(&self) -> FreeSpaceMap {
        self.fsm.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Inserts `record` into the heap table and returns its assigned [`RowId`].
    pub fn insert(&self, record: &[u8]) -> Result<RowId> {
        if record.len() > SlottedPage::max_record_size() {
            return Err(DbError::invalid_input(format!(
                "record length {} exceeds max slotted page record size {}",
                record.len(),
                SlottedPage::max_record_size()
            )));
        }

        let min_bytes = record.len() + SLOT_SIZE;
        let candidate = {
            let mut fsm = self.fsm.write().unwrap_or_else(|e| e.into_inner());
            fsm.find_page(min_bytes)
        };

        if let Some(page_id) = candidate
            && page_id < self.pool.page_count()
        {
            let mut guard = self.pool.fetch_page_write(page_id)?;
            if guard.page_type()? == PageType::Data
                && let Some(slot_id) = guard.insert(record)
            {
                let free = guard.total_free_space();
                drop(guard);
                self.fsm
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .update(page_id, free);
                return Ok(RowId::new(page_id, slot_id));
            }
            let free = guard.total_free_space();
            drop(guard);
            self.fsm
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .update(page_id, free);
        }

        let (page_id, mut guard) = self.pool.new_page(PageType::Data)?;
        let slot_id = guard
            .insert(record)
            .ok_or_else(|| DbError::internal("new page could not fit valid record"))?;
        let free = guard.total_free_space();
        drop(guard);
        self.fsm
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .update(page_id, free);
        Ok(RowId::new(page_id, slot_id))
    }

    /// Reads the record at `row_id`, returning `Ok(None)` if missing or deleted.
    pub fn get(&self, row_id: RowId) -> Result<Option<Vec<u8>>> {
        if row_id.page_id >= self.pool.page_count() {
            return Ok(None);
        }
        let guard = self.pool.fetch_page_read(row_id.page_id)?;
        if guard.page_type()? != PageType::Data {
            return Ok(None);
        }
        Ok(guard.get(row_id.slot_id).map(|b| b.to_vec()))
    }

    /// Updates the record at `row_id` with `record`.
    ///
    /// Updates in place (preserving [`RowId`]) when the record fits on the same page;
    /// otherwise deletes the old slot and inserts on another page, returning the new
    /// [`RowId`]. Returns `Ok(None)` if `row_id` does not currently refer to a live row.
    pub fn update(&self, row_id: RowId, record: &[u8]) -> Result<Option<RowId>> {
        if record.len() > SlottedPage::max_record_size() {
            return Err(DbError::invalid_input(format!(
                "record length {} exceeds max slotted page record size {}",
                record.len(),
                SlottedPage::max_record_size()
            )));
        }
        if row_id.page_id >= self.pool.page_count() {
            return Ok(None);
        }

        let needs_relocate = {
            let mut guard = self.pool.fetch_page_write(row_id.page_id)?;
            if guard.page_type()? != PageType::Data || guard.get(row_id.slot_id).is_none() {
                return Ok(None);
            }
            if guard.update(row_id.slot_id, record) {
                let free = guard.total_free_space();
                drop(guard);
                self.fsm
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .update(row_id.page_id, free);
                return Ok(Some(row_id));
            }
            // Could not fit on the current page: delete old slot and relocate.
            let _ = guard.delete(row_id.slot_id);
            let free = guard.total_free_space();
            drop(guard);
            self.fsm
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .update(row_id.page_id, free);
            true
        };

        if needs_relocate {
            let new_rid = self.insert(record)?;
            Ok(Some(new_rid))
        } else {
            Ok(None)
        }
    }

    /// Deletes the record at `row_id`.
    ///
    /// Returns `Ok(true)` if a live row was removed, or `Ok(false)` if not found.
    pub fn delete(&self, row_id: RowId) -> Result<bool> {
        if row_id.page_id >= self.pool.page_count() {
            return Ok(false);
        }
        let mut guard = self.pool.fetch_page_write(row_id.page_id)?;
        if guard.page_type()? != PageType::Data {
            return Ok(false);
        }
        let removed = guard.delete(row_id.slot_id);
        if removed {
            let free = guard.total_free_space();
            drop(guard);
            self.fsm
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .update(row_id.page_id, free);
        }
        Ok(removed)
    }

    /// Performs a full sequential scan over all data pages, returning every live record.
    pub fn scan(&self) -> Result<Vec<(RowId, Vec<u8>)>> {
        let mut rows = Vec::new();
        let count = self.pool.page_count();
        for page_id in 0..count {
            let guard = self.pool.fetch_page_read(page_id)?;
            if guard.page_type()? != PageType::Data {
                continue;
            }
            for (rid, bytes) in guard.iter_rows() {
                rows.push((rid, bytes.to_vec()));
            }
        }
        Ok(rows)
    }

    /// Flushes all dirty pages to stable storage and fsyncs the underlying device.
    pub fn flush(&self) -> Result<()> {
        self.pool.flush_all()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::MemoryDisk;

    #[test]
    fn heap_crud_relocation_and_scan() {
        let disk = Arc::new(MemoryDisk::new());
        let pool = Arc::new(BufferPoolManager::new(disk, 4).unwrap());
        let table = HeapTable::new(pool);

        let r1 = table.insert(b"first row").unwrap();
        let r2 = table.insert(b"second row").unwrap();
        let r3 = table.insert(&vec![0x42u8; 5000]).unwrap();

        assert_eq!(table.get(r1).unwrap(), Some(b"first row".to_vec()));
        assert_eq!(table.get(r2).unwrap(), Some(b"second row".to_vec()));
        assert_eq!(table.get(r3).unwrap().unwrap().len(), 5000);

        // In-place update preserves RowId.
        let r1_updated = table.update(r1, b"first!").unwrap().unwrap();
        assert_eq!(r1_updated, r1);
        assert_eq!(table.get(r1).unwrap(), Some(b"first!".to_vec()));

        // Large update forces relocation when page 0 is full.
        let r1_big = table.update(r1, &vec![0x99u8; 6000]).unwrap().unwrap();
        assert_ne!(r1_big, r1);
        assert_eq!(table.get(r1).unwrap(), None);
        assert_eq!(table.get(r1_big).unwrap().unwrap().len(), 6000);

        // Delete r2.
        assert!(table.delete(r2).unwrap());
        assert!(!table.delete(r2).unwrap());
        assert_eq!(table.get(r2).unwrap(), None);

        let scanned = table.scan().unwrap();
        assert_eq!(scanned.len(), 2);

        table.flush().unwrap();
    }
}
