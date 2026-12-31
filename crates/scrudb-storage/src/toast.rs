//! Oversized-value overflow (TOAST) storage using chained [`SlottedPage`] pages.

use scrudb_common::{DbError, Result, crc32c};

use crate::disk::StorageDevice;
use crate::page::{PAGE_HEADER_SIZE, PAGE_SIZE, PageId, PageType, SLOT_SIZE, SlottedPage};

/// Default threshold in bytes above which values are moved to overflow storage.
pub const DEFAULT_TOAST_THRESHOLD: usize = 2048;

/// Serialized size of a [`ToastPointer`] in bytes.
pub const TOAST_POINTER_SIZE: usize = 16;

/// Maximum payload chunk bytes stored per overflow page.
///
/// Each overflow page uses slot 0 for the 4-byte `next_page_id` link and slot 1
/// for the raw chunk payload.
pub const MAX_TOAST_CHUNK_SIZE: usize = PAGE_SIZE - PAGE_HEADER_SIZE - (2 * SLOT_SIZE) - 4;

/// Sentinel `next_page_id` marking the end of an overflow page chain.
const NO_NEXT_PAGE: PageId = u32::MAX;

/// Compact on-page pointer referencing an out-of-line oversized value.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ToastPointer {
    /// First overflow page in the linked chain.
    pub first_page_id: PageId,
    /// Total byte length of the reassembled value.
    pub total_len: u32,
    /// Number of overflow pages in the chain.
    pub chunk_count: u32,
    /// CRC32C checksum over the complete reassembled payload.
    pub checksum: u32,
}

impl ToastPointer {
    /// Serializes the pointer into a fixed 16-byte array.
    pub fn to_bytes(&self) -> [u8; TOAST_POINTER_SIZE] {
        let mut out = [0u8; TOAST_POINTER_SIZE];
        out[0..4].copy_from_slice(&self.first_page_id.to_le_bytes());
        out[4..8].copy_from_slice(&self.total_len.to_le_bytes());
        out[8..12].copy_from_slice(&self.chunk_count.to_le_bytes());
        out[12..16].copy_from_slice(&self.checksum.to_le_bytes());
        out
    }

    /// Deserializes a [`ToastPointer`] from a 16-byte slice.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != TOAST_POINTER_SIZE {
            return Err(DbError::data_corrupted(format!(
                "expected {TOAST_POINTER_SIZE}-byte toast pointer, got {}",
                bytes.len()
            )));
        }
        Ok(Self {
            first_page_id: u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            total_len: u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
            chunk_count: u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
            checksum: u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]),
        })
    }
}

/// Manages storing, loading, and deleting oversized values across chained overflow pages.
#[derive(Clone, Debug)]
pub struct ToastManager {
    threshold: usize,
}

impl Default for ToastManager {
    fn default() -> Self {
        Self::new(DEFAULT_TOAST_THRESHOLD)
    }
}

impl ToastManager {
    /// Creates a new [`ToastManager`] with the given inline threshold in bytes.
    pub fn new(threshold: usize) -> Self {
        Self { threshold }
    }

    /// Returns the configured inline threshold in bytes.
    pub fn threshold(&self) -> usize {
        self.threshold
    }

    /// Returns `true` if a value of `len` bytes should be stored out-of-line.
    pub fn needs_toast(&self, len: usize) -> bool {
        len > self.threshold
    }

    /// Stores `data` across one or more chained [`PageType::Overflow`] pages.
    pub fn store(
        &self,
        device: &dyn StorageDevice,
        next_page_id: &mut PageId,
        data: &[u8],
    ) -> Result<ToastPointer> {
        let total_len = u32::try_from(data.len())
            .map_err(|_| DbError::invalid_input("TOAST value exceeds u32 length limit"))?;
        let chunks: Vec<&[u8]> = if data.is_empty() {
            vec![b""]
        } else {
            data.chunks(MAX_TOAST_CHUNK_SIZE).collect()
        };

        let chunk_count = chunks.len();
        let page_ids: Vec<PageId> = (0..chunk_count)
            .map(|_| {
                let id = *next_page_id;
                *next_page_id += 1;
                id
            })
            .collect();

        for (idx, chunk) in chunks.iter().enumerate() {
            let page_id = page_ids[idx];
            let link = page_ids.get(idx + 1).copied().unwrap_or(NO_NEXT_PAGE);

            let mut page = SlottedPage::new(page_id, PageType::Overflow);
            page.insert(&link.to_le_bytes())
                .ok_or_else(|| DbError::internal("failed to write overflow link slot"))?;
            page.insert(chunk)
                .ok_or_else(|| DbError::internal("failed to write overflow chunk slot"))?;
            page.update_checksum();

            device.write_page(page_id, page.as_bytes())?;
        }

        Ok(ToastPointer {
            first_page_id: page_ids[0],
            total_len,
            chunk_count: chunk_count as u32,
            checksum: crc32c(data),
        })
    }

    /// Loads and verifies an oversized value referenced by `pointer`.
    pub fn load(&self, device: &dyn StorageDevice, pointer: &ToastPointer) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(pointer.total_len as usize);
        let mut current = pointer.first_page_id;
        let mut buf = [0u8; PAGE_SIZE];

        for step in 0..pointer.chunk_count {
            if current == NO_NEXT_PAGE {
                return Err(DbError::data_corrupted(format!(
                    "TOAST chain ended early at chunk {step}/{}",
                    pointer.chunk_count
                )));
            }
            device.read_page(current, &mut buf)?;
            let page = SlottedPage::from_bytes(buf);
            if !page.verify_checksum() {
                return Err(DbError::data_corrupted(format!(
                    "TOAST overflow page {current} failed CRC32C check"
                )));
            }
            if page.page_type()? != PageType::Overflow {
                return Err(DbError::data_corrupted(format!(
                    "expected Overflow page at {current}"
                )));
            }

            let link_bytes = page
                .get(0)
                .ok_or_else(|| DbError::data_corrupted("missing overflow link slot"))?;
            if link_bytes.len() != 4 {
                return Err(DbError::data_corrupted("invalid overflow link slot length"));
            }
            let next =
                u32::from_le_bytes([link_bytes[0], link_bytes[1], link_bytes[2], link_bytes[3]]);

            let chunk = page
                .get(1)
                .ok_or_else(|| DbError::data_corrupted("missing overflow chunk slot"))?;
            out.extend_from_slice(chunk);
            current = next;
        }

        if current != NO_NEXT_PAGE {
            return Err(DbError::data_corrupted(
                "TOAST chain longer than chunk_count",
            ));
        }
        if out.len() != pointer.total_len as usize {
            return Err(DbError::data_corrupted(format!(
                "TOAST length mismatch: expected {}, got {}",
                pointer.total_len,
                out.len()
            )));
        }
        if crc32c(&out) != pointer.checksum {
            return Err(DbError::data_corrupted("TOAST payload CRC32C mismatch"));
        }

        Ok(out)
    }

    /// Reclaims every overflow page belonging to `pointer` by resetting them to [`PageType::Free`].
    pub fn delete(&self, device: &dyn StorageDevice, pointer: &ToastPointer) -> Result<()> {
        let mut current = pointer.first_page_id;
        let mut buf = [0u8; PAGE_SIZE];

        for _ in 0..pointer.chunk_count {
            if current == NO_NEXT_PAGE {
                break;
            }
            device.read_page(current, &mut buf)?;
            let page = SlottedPage::from_bytes(buf);
            let next = page
                .get(0)
                .filter(|b| b.len() == 4)
                .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                .unwrap_or(NO_NEXT_PAGE);

            let free_page = SlottedPage::new(current, PageType::Free);
            device.write_page(current, free_page.as_bytes())?;
            current = next;
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::MemoryDisk;

    #[test]
    fn toast_store_load_delete_multi_page() {
        let disk = MemoryDisk::new();
        let mgr = ToastManager::default();
        let mut next_page_id = 0;

        // Spans 3 overflow pages.
        let payload: Vec<u8> = (0..MAX_TOAST_CHUNK_SIZE * 2 + 500)
            .map(|i| (i % 251) as u8)
            .collect();
        assert!(mgr.needs_toast(payload.len()));

        let ptr = mgr.store(&disk, &mut next_page_id, &payload).unwrap();
        assert_eq!(ptr.chunk_count, 3);
        assert_eq!(next_page_id, 3);

        let ptr_roundtrip = ToastPointer::from_bytes(&ptr.to_bytes()).unwrap();
        assert_eq!(ptr_roundtrip, ptr);

        let loaded = mgr.load(&disk, &ptr_roundtrip).unwrap();
        assert_eq!(loaded, payload);

        mgr.delete(&disk, &ptr).unwrap();
        assert!(mgr.load(&disk, &ptr).is_err());
    }
}
