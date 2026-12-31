//! Abstract storage devices for positional page I/O and fault injection.

use std::fs::{File, OpenOptions};
use std::path::Path;
use std::sync::RwLock;

use scrudb_common::{DbError, Result};

use crate::page::{PAGE_SIZE, PageId};

/// Positional page-oriented storage device abstraction.
pub trait StorageDevice: Send + Sync {
    /// Reads the full [`PAGE_SIZE`] bytes for `page_id` into `buf`.
    fn read_page(&self, page_id: PageId, buf: &mut [u8; PAGE_SIZE]) -> Result<()>;

    /// Writes the full [`PAGE_SIZE`] bytes from `buf` to `page_id`.
    fn write_page(&self, page_id: PageId, buf: &[u8; PAGE_SIZE]) -> Result<()>;

    /// Flushes OS buffers and guarantees durability on stable storage.
    fn sync(&self) -> Result<()>;

    /// Resizes the device to hold exactly `page_count` pages.
    fn truncate(&self, page_count: u32) -> Result<()>;

    /// Returns the total number of pages currently persisted in the device.
    fn page_count(&self) -> Result<u32>;
}

/// Filesystem-backed [`StorageDevice`] using positional I/O.
pub struct FileDiskManager {
    file: File,
}

impl FileDiskManager {
    /// Opens an existing database file or creates it if it does not exist.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        Ok(Self { file })
    }
}

#[cfg(unix)]
impl StorageDevice for FileDiskManager {
    fn read_page(&self, page_id: PageId, buf: &mut [u8; PAGE_SIZE]) -> Result<()> {
        use std::os::unix::fs::FileExt;
        let offset = (page_id as u64) * (PAGE_SIZE as u64);
        self.file.read_exact_at(buf, offset).map_err(|e| {
            DbError::io_error(format!("read_page({page_id}) failed: {e}")).with_source(e)
        })
    }

    fn write_page(&self, page_id: PageId, buf: &[u8; PAGE_SIZE]) -> Result<()> {
        use std::os::unix::fs::FileExt;
        let offset = (page_id as u64) * (PAGE_SIZE as u64);
        self.file.write_all_at(buf, offset).map_err(|e| {
            DbError::io_error(format!("write_page({page_id}) failed: {e}")).with_source(e)
        })
    }

    fn sync(&self) -> Result<()> {
        self.file.sync_all().map_err(DbError::from)
    }

    fn truncate(&self, page_count: u32) -> Result<()> {
        let len = (page_count as u64) * (PAGE_SIZE as u64);
        self.file.set_len(len).map_err(DbError::from)
    }

    fn page_count(&self) -> Result<u32> {
        let len = self.file.metadata()?.len();
        Ok((len / (PAGE_SIZE as u64)) as u32)
    }
}

#[cfg(not(unix))]
impl StorageDevice for FileDiskManager {
    fn read_page(&self, page_id: PageId, buf: &mut [u8; PAGE_SIZE]) -> Result<()> {
        use std::io::{Read, Seek, SeekFrom};
        let mut file = &self.file;
        let offset = (page_id as u64) * (PAGE_SIZE as u64);
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(buf)?;
        Ok(())
    }

    fn write_page(&self, page_id: PageId, buf: &[u8; PAGE_SIZE]) -> Result<()> {
        use std::io::{Seek, SeekFrom, Write};
        let mut file = &self.file;
        let offset = (page_id as u64) * (PAGE_SIZE as u64);
        file.seek(SeekFrom::Start(offset))?;
        file.write_all(buf)?;
        Ok(())
    }

    fn sync(&self) -> Result<()> {
        self.file.sync_all().map_err(DbError::from)
    }

    fn truncate(&self, page_count: u32) -> Result<()> {
        let len = (page_count as u64) * (PAGE_SIZE as u64);
        self.file.set_len(len).map_err(DbError::from)
    }

    fn page_count(&self) -> Result<u32> {
        let len = self.file.metadata()?.len();
        Ok((len / (PAGE_SIZE as u64)) as u32)
    }
}

#[derive(Default)]
struct MemoryDiskState {
    pages: Vec<[u8; PAGE_SIZE]>,
    fail_writes_remaining: usize,
    fail_all_writes: bool,
    fail_all_reads: bool,
    fail_all_syncs: bool,
    read_count: u64,
    write_count: u64,
    sync_count: u64,
}

/// In-memory [`StorageDevice`] with configurable fault injection for testing and DST.
#[derive(Default)]
pub struct MemoryDisk {
    state: RwLock<MemoryDiskState>,
}

impl MemoryDisk {
    /// Creates an empty in-memory storage device.
    pub fn new() -> Self {
        Self::default()
    }

    /// Causes the next `count` calls to [`StorageDevice::write_page`] to return an I/O error.
    pub fn inject_write_failures(&self, count: usize) {
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        state.fail_writes_remaining = count;
    }

    /// Enables or disables persistent write failure injection.
    pub fn set_fail_writes(&self, fail: bool) {
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        state.fail_all_writes = fail;
    }

    /// Enables or disables persistent read failure injection.
    pub fn set_fail_reads(&self, fail: bool) {
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        state.fail_all_reads = fail;
    }

    /// Enables or disables persistent sync failure injection.
    pub fn set_fail_syncs(&self, fail: bool) {
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        state.fail_all_syncs = fail;
    }

    /// Returns the total number of successful read calls performed.
    pub fn read_count(&self) -> u64 {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .read_count
    }

    /// Returns the total number of successful write calls performed.
    pub fn write_count(&self) -> u64 {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .write_count
    }

    /// Returns the total number of successful sync calls performed.
    pub fn sync_count(&self) -> u64 {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .sync_count
    }
}

impl StorageDevice for MemoryDisk {
    fn read_page(&self, page_id: PageId, buf: &mut [u8; PAGE_SIZE]) -> Result<()> {
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        if state.fail_all_reads {
            return Err(DbError::io_error(format!(
                "injected read failure on page {page_id}"
            )));
        }
        let page = state
            .pages
            .get(page_id as usize)
            .ok_or_else(|| DbError::io_error(format!("read_page({page_id}) out of bounds")))?;
        buf.copy_from_slice(page);
        state.read_count += 1;
        Ok(())
    }

    fn write_page(&self, page_id: PageId, buf: &[u8; PAGE_SIZE]) -> Result<()> {
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        if state.fail_all_writes {
            return Err(DbError::io_error(format!(
                "injected write failure on page {page_id}"
            )));
        }
        if state.fail_writes_remaining > 0 {
            state.fail_writes_remaining -= 1;
            return Err(DbError::io_error(format!(
                "injected transient write failure on page {page_id}"
            )));
        }
        let idx = page_id as usize;
        if idx >= state.pages.len() {
            state.pages.resize(idx + 1, [0u8; PAGE_SIZE]);
        }
        state.pages[idx].copy_from_slice(buf);
        state.write_count += 1;
        Ok(())
    }

    fn sync(&self) -> Result<()> {
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        if state.fail_all_syncs {
            return Err(DbError::io_error("injected sync failure"));
        }
        state.sync_count += 1;
        Ok(())
    }

    fn truncate(&self, page_count: u32) -> Result<()> {
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        state.pages.truncate(page_count as usize);
        Ok(())
    }

    fn page_count(&self) -> Result<u32> {
        let state = self.state.read().unwrap_or_else(|e| e.into_inner());
        Ok(state.pages.len() as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_disk_read_write_truncate_and_faults() {
        let disk = MemoryDisk::new();
        assert_eq!(disk.page_count().unwrap(), 0);

        let mut buf = [0u8; PAGE_SIZE];
        buf[0] = 0xAA;
        buf[PAGE_SIZE - 1] = 0x55;
        disk.write_page(0, &buf).unwrap();
        assert_eq!(disk.page_count().unwrap(), 1);

        let mut out = [0u8; PAGE_SIZE];
        disk.read_page(0, &mut out).unwrap();
        assert_eq!(out, buf);

        disk.inject_write_failures(1);
        assert!(disk.write_page(1, &buf).is_err());
        assert!(disk.write_page(1, &buf).is_ok());
        assert_eq!(disk.page_count().unwrap(), 2);

        disk.truncate(1).unwrap();
        assert_eq!(disk.page_count().unwrap(), 1);
        assert!(disk.read_page(1, &mut out).is_err());
    }

    #[test]
    fn file_disk_manager_round_trip() {
        let path = std::env::temp_dir().join(format!("scrudb_disk_test_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);

        let disk = FileDiskManager::open(&path).unwrap();
        let mut page = [0u8; PAGE_SIZE];
        page[..4].copy_from_slice(b"TEST");
        disk.write_page(2, &page).unwrap();
        disk.sync().unwrap();
        assert_eq!(disk.page_count().unwrap(), 3);

        let mut read_back = [0u8; PAGE_SIZE];
        disk.read_page(2, &mut read_back).unwrap();
        assert_eq!(&read_back[..4], b"TEST");

        disk.truncate(1).unwrap();
        assert_eq!(disk.page_count().unwrap(), 1);

        let _ = std::fs::remove_file(&path);
    }
}
