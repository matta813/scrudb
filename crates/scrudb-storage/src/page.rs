//! Fixed-size 8 KiB slotted pages with CRC32C checksums and online compaction.

use scrudb_common::{DbError, Result, crc32c};

/// Fixed size of every database page in bytes (8 KiB).
pub const PAGE_SIZE: usize = 8192;

/// Size of the serialized [`PageHeader`] at the start of every page.
pub const PAGE_HEADER_SIZE: usize = 28;

/// Size of a single slot directory entry `(offset: u16, length: u16)`.
pub const SLOT_SIZE: usize = 4;

/// Sentinel offset marking a deleted (tombstone) slot.
const DELETED_SLOT_OFFSET: u16 = 0;

/// Byte offset of the CRC32C checksum field inside the page header.
const CHECKSUM_OFFSET: usize = 16;

/// Logical identifier of a page within a storage device.
pub type PageId = u32;

/// Slot index within a [`SlottedPage`].
pub type SlotId = u16;

/// Stable physical row locator combining a [`PageId`] and a [`SlotId`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct RowId {
    /// Page containing the row.
    pub page_id: PageId,
    /// Slot index within the page.
    pub slot_id: SlotId,
}

impl RowId {
    /// Creates a new [`RowId`].
    pub const fn new(page_id: PageId, slot_id: SlotId) -> Self {
        Self { page_id, slot_id }
    }
}

/// Discriminant identifying the role of a page.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum PageType {
    /// Unallocated or reclaimed free page.
    Free = 0,
    /// Heap table data page storing slotted records.
    Data = 1,
    /// Overflow / TOAST page storing chunks of oversized values.
    Overflow = 2,
    /// Persisted free-space map page.
    FreeSpaceMap = 3,
    /// Index page (e.g. B+tree node).
    Index = 4,
}

impl PageType {
    /// Converts a raw byte into a [`PageType`].
    pub fn try_from_u8(value: u8) -> Result<Self> {
        match value {
            0 => Ok(Self::Free),
            1 => Ok(Self::Data),
            2 => Ok(Self::Overflow),
            3 => Ok(Self::FreeSpaceMap),
            4 => Ok(Self::Index),
            other => Err(DbError::data_corrupted(format!(
                "invalid page type tag: {other}"
            ))),
        }
    }
}

/// Decoded header of a [`SlottedPage`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PageHeader {
    /// Logical identifier of this page.
    pub page_id: PageId,
    /// Role of this page.
    pub page_type: PageType,
    /// Log sequence number of the last modification to this page.
    pub lsn: u64,
    /// CRC32C checksum covering the page bytes excluding the checksum field.
    pub checksum: u32,
    /// Byte offset immediately after the slot directory array.
    pub free_start: u16,
    /// Byte offset of the lowest allocated record payload byte.
    pub free_end: u16,
    /// Total number of slot entries in the slot directory (including deleted slots).
    pub slot_count: u16,
}

/// Fixed-size 8 KiB slotted page storing variable-length byte records.
///
/// Layout:
/// - `[0..28]`: [`PageHeader`]
/// - `[28..free_start]`: slot directory (`slot_count * 4` bytes)
/// - `[free_start..free_end]`: contiguous free space
/// - `[free_end..PAGE_SIZE]`: record payloads growing downward
#[derive(Clone, Debug)]
pub struct SlottedPage {
    data: [u8; PAGE_SIZE],
}

impl SlottedPage {
    /// Returns the maximum payload length that can fit on an empty page.
    pub const fn max_record_size() -> usize {
        PAGE_SIZE - PAGE_HEADER_SIZE - SLOT_SIZE
    }

    /// Creates a new empty [`SlottedPage`] with the given `page_id` and `page_type`.
    pub fn new(page_id: PageId, page_type: PageType) -> Self {
        let mut page = Self {
            data: [0u8; PAGE_SIZE],
        };
        page.set_page_id(page_id);
        page.set_page_type(page_type);
        page.set_lsn(0);
        page.set_free_start(PAGE_HEADER_SIZE as u16);
        page.set_free_end(PAGE_SIZE as u16);
        page.set_slot_count(0);
        page.update_checksum();
        page
    }

    /// Wraps an existing raw 8 KiB page buffer without modifying its contents.
    pub fn from_bytes(data: [u8; PAGE_SIZE]) -> Self {
        Self { data }
    }

    /// Copies a slice of exactly [`PAGE_SIZE`] bytes into a new [`SlottedPage`].
    pub fn from_slice(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != PAGE_SIZE {
            return Err(DbError::invalid_input(format!(
                "expected page slice of {PAGE_SIZE} bytes, got {}",
                bytes.len()
            )));
        }
        let mut data = [0u8; PAGE_SIZE];
        data.copy_from_slice(bytes);
        Ok(Self { data })
    }

    /// Returns a shared reference to the raw page buffer.
    pub fn as_bytes(&self) -> &[u8; PAGE_SIZE] {
        &self.data
    }

    /// Returns a mutable reference to the raw page buffer.
    pub fn as_bytes_mut(&mut self) -> &mut [u8; PAGE_SIZE] {
        &mut self.data
    }

    /// Consumes the page and returns its raw 8 KiB buffer.
    pub fn into_bytes(self) -> [u8; PAGE_SIZE] {
        self.data
    }

    /// Decodes and returns the [`PageHeader`].
    pub fn header(&self) -> Result<PageHeader> {
        Ok(PageHeader {
            page_id: self.page_id(),
            page_type: self.page_type()?,
            lsn: self.lsn(),
            checksum: self.checksum(),
            free_start: self.free_start(),
            free_end: self.free_end(),
            slot_count: self.slot_count(),
        })
    }

    /// Returns the page's logical identifier.
    pub fn page_id(&self) -> PageId {
        read_u32(&self.data, 0)
    }

    /// Sets the page's logical identifier.
    pub fn set_page_id(&mut self, page_id: PageId) {
        write_u32(&mut self.data, 0, page_id);
    }

    /// Returns the decoded [`PageType`].
    pub fn page_type(&self) -> Result<PageType> {
        PageType::try_from_u8(self.data[4])
    }

    /// Sets the page's [`PageType`].
    pub fn set_page_type(&mut self, page_type: PageType) {
        self.data[4] = page_type as u8;
    }

    /// Returns the page's log sequence number (LSN).
    pub fn lsn(&self) -> u64 {
        read_u64(&self.data, 8)
    }

    /// Sets the page's log sequence number (LSN).
    pub fn set_lsn(&mut self, lsn: u64) {
        write_u64(&mut self.data, 8, lsn);
    }

    /// Returns the stored CRC32C checksum.
    pub fn checksum(&self) -> u32 {
        read_u32(&self.data, CHECKSUM_OFFSET)
    }

    /// Returns the end offset of the slot directory.
    pub fn free_start(&self) -> u16 {
        read_u16(&self.data, 20)
    }

    fn set_free_start(&mut self, val: u16) {
        write_u16(&mut self.data, 20, val);
    }

    /// Returns the start offset of the record payload area.
    pub fn free_end(&self) -> u16 {
        read_u16(&self.data, 22)
    }

    fn set_free_end(&mut self, val: u16) {
        write_u16(&mut self.data, 22, val);
    }

    /// Returns the number of slots in the slot directory (including tombstones).
    pub fn slot_count(&self) -> u16 {
        read_u16(&self.data, 24)
    }

    fn set_slot_count(&mut self, val: u16) {
        write_u16(&mut self.data, 24, val);
    }

    /// Computes the CRC32C checksum over the page contents, skipping the checksum field itself.
    pub fn compute_checksum(&self) -> u32 {
        let mut hasher = scrudb_common::Crc32cHasher::new();
        hasher.update(&self.data[..CHECKSUM_OFFSET]);
        hasher.update(&self.data[CHECKSUM_OFFSET + 4..]);
        hasher.finalize()
    }

    /// Recomputes and stores the page's CRC32C checksum in the header.
    pub fn update_checksum(&mut self) {
        let csum = self.compute_checksum();
        write_u32(&mut self.data, CHECKSUM_OFFSET, csum);
    }

    /// Returns `true` if the stored checksum matches the recomputed CRC32C checksum.
    pub fn verify_checksum(&self) -> bool {
        self.checksum() == self.compute_checksum()
    }

    /// Computes the CRC32C checksum of a raw byte buffer using [`crc32c`].
    pub fn checksum_raw(bytes: &[u8; PAGE_SIZE]) -> u32 {
        let mut hasher = scrudb_common::Crc32cHasher::new();
        hasher.update(&bytes[..CHECKSUM_OFFSET]);
        hasher.update(&bytes[CHECKSUM_OFFSET + 4..]);
        let _ = crc32c;
        hasher.finalize()
    }

    /// Returns the contiguous free space between the slot directory and record payloads.
    pub fn free_space(&self) -> usize {
        let start = self.free_start() as usize;
        let end = self.free_end() as usize;
        end.saturating_sub(start)
    }

    /// Returns the total free space available after compaction (contiguous + fragmented holes).
    pub fn total_free_space(&self) -> usize {
        let mut live_bytes = 0usize;
        let count = self.slot_count();
        for slot_id in 0..count {
            if let Some((_, len)) = self.read_slot(slot_id) {
                live_bytes += len as usize;
            }
        }
        let used = PAGE_HEADER_SIZE + (count as usize) * SLOT_SIZE + live_bytes;
        PAGE_SIZE.saturating_sub(used)
    }

    /// Returns the number of live (non-deleted) slots on this page.
    pub fn live_slot_count(&self) -> usize {
        let mut live = 0usize;
        for slot_id in 0..self.slot_count() {
            if self.read_slot(slot_id).is_some() {
                live += 1;
            }
        }
        live
    }

    /// Inserts `record` into the page, returning its assigned [`SlotId`] if it fits.
    ///
    /// Reuses deleted slots when available and automatically compacts fragmented space
    /// if contiguous space is insufficient.
    pub fn insert(&mut self, record: &[u8]) -> Option<SlotId> {
        let reusable_slot = self.find_deleted_slot();
        let slot_overhead = if reusable_slot.is_some() {
            0
        } else {
            SLOT_SIZE
        };
        let needed = record.len() + slot_overhead;

        if self.free_space() < needed {
            if self.total_free_space() < needed {
                return None;
            }
            self.compact();
            if self.free_space() < needed {
                return None;
            }
        }

        let new_end = (self.free_end() as usize) - record.len();
        self.data[new_end..new_end + record.len()].copy_from_slice(record);
        self.set_free_end(new_end as u16);

        let slot_id = if let Some(slot) = reusable_slot {
            slot
        } else {
            let slot = self.slot_count();
            self.set_slot_count(slot + 1);
            self.set_free_start(self.free_start() + SLOT_SIZE as u16);
            slot
        };

        self.write_slot(slot_id, new_end as u16, record.len() as u16);
        Some(slot_id)
    }

    /// Returns the payload stored in `slot_id`, or `None` if out of bounds or deleted.
    pub fn get(&self, slot_id: SlotId) -> Option<&[u8]> {
        let (offset, len) = self.read_slot(slot_id)?;
        let start = offset as usize;
        let end = start + len as usize;
        if end > PAGE_SIZE || start < PAGE_HEADER_SIZE {
            return None;
        }
        Some(&self.data[start..end])
    }

    /// Updates the record at `slot_id` in place while preserving its [`SlotId`].
    ///
    /// Returns `false` if the slot does not exist, is deleted, or the new payload does
    /// not fit on this page (even after compaction).
    pub fn update(&mut self, slot_id: SlotId, record: &[u8]) -> bool {
        let Some((old_offset, old_len)) = self.read_slot(slot_id) else {
            return false;
        };

        // Fast path: fits inside the existing allocation.
        if record.len() <= old_len as usize {
            let start = old_offset as usize;
            self.data[start..start + record.len()].copy_from_slice(record);
            self.write_slot(slot_id, old_offset, record.len() as u16);
            return true;
        }

        // Check whether there is enough room on this page after freeing the old bytes.
        let additional = record.len() - old_len as usize;
        if self.total_free_space() < additional {
            return false;
        }

        if self.free_space() < record.len() {
            // Temporarily clear the old slot so compaction reclaims its bytes.
            self.write_slot(slot_id, DELETED_SLOT_OFFSET, 0);
            self.compact();
            if self.free_space() < record.len() {
                return false;
            }
        }

        let new_end = (self.free_end() as usize) - record.len();
        self.data[new_end..new_end + record.len()].copy_from_slice(record);
        self.set_free_end(new_end as u16);
        self.write_slot(slot_id, new_end as u16, record.len() as u16);
        true
    }

    /// Marks `slot_id` as deleted (tombstone).
    ///
    /// Returns `true` if a live slot was deleted, or `false` if it was missing or already deleted.
    pub fn delete(&mut self, slot_id: SlotId) -> bool {
        if self.read_slot(slot_id).is_none() {
            return false;
        }
        self.write_slot(slot_id, DELETED_SLOT_OFFSET, 0);
        true
    }

    /// Performs online intra-page defragmentation, reclaiming fragmented free space
    /// while preserving all existing [`SlotId`] indices.
    pub fn compact(&mut self) {
        let count = self.slot_count();
        let mut live: Vec<(SlotId, Vec<u8>)> = Vec::with_capacity(count as usize);

        for slot_id in 0..count {
            if let Some((offset, len)) = self.read_slot(slot_id) {
                let start = offset as usize;
                let end = start + len as usize;
                if start >= PAGE_HEADER_SIZE && end <= PAGE_SIZE {
                    live.push((slot_id, self.data[start..end].to_vec()));
                }
            }
        }

        let mut cursor = PAGE_SIZE;
        for (slot_id, payload) in live {
            cursor -= payload.len();
            self.data[cursor..cursor + payload.len()].copy_from_slice(&payload);
            self.write_slot(slot_id, cursor as u16, payload.len() as u16);
        }

        let slot_dir_end = PAGE_HEADER_SIZE + (count as usize) * SLOT_SIZE;
        if slot_dir_end < cursor {
            self.data[slot_dir_end..cursor].fill(0);
        }
        self.set_free_start(slot_dir_end as u16);
        self.set_free_end(cursor as u16);
    }

    /// Iterates over all live `(SlotId, payload)` entries on this page.
    pub fn iter(&self) -> impl Iterator<Item = (SlotId, &[u8])> {
        (0..self.slot_count()).filter_map(|slot_id| self.get(slot_id).map(|bytes| (slot_id, bytes)))
    }

    /// Iterates over all live `(RowId, payload)` entries on this page.
    pub fn iter_rows(&self) -> impl Iterator<Item = (RowId, &[u8])> {
        let page_id = self.page_id();
        self.iter()
            .map(move |(slot_id, bytes)| (RowId::new(page_id, slot_id), bytes))
    }

    fn slot_offset(&self, slot_id: SlotId) -> usize {
        PAGE_HEADER_SIZE + (slot_id as usize) * SLOT_SIZE
    }

    fn read_slot(&self, slot_id: SlotId) -> Option<(u16, u16)> {
        if slot_id >= self.slot_count() {
            return None;
        }
        let pos = self.slot_offset(slot_id);
        let offset = read_u16(&self.data, pos);
        let len = read_u16(&self.data, pos + 2);
        if offset == DELETED_SLOT_OFFSET {
            return None;
        }
        Some((offset, len))
    }

    fn write_slot(&mut self, slot_id: SlotId, offset: u16, len: u16) {
        let pos = self.slot_offset(slot_id);
        write_u16(&mut self.data, pos, offset);
        write_u16(&mut self.data, pos + 2, len);
    }

    fn find_deleted_slot(&self) -> Option<SlotId> {
        (0..self.slot_count()).find(|&slot_id| self.read_slot(slot_id).is_none())
    }
}

fn read_u16(buf: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([buf[offset], buf[offset + 1]])
}

fn write_u16(buf: &mut [u8], offset: usize, value: u16) {
    buf[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

fn read_u32(buf: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
    ])
}

fn write_u32(buf: &mut [u8], offset: usize, value: u32) {
    buf[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn read_u64(buf: &[u8], offset: usize) -> u64 {
    let mut arr = [0u8; 8];
    arr.copy_from_slice(&buf[offset..offset + 8]);
    u64::from_le_bytes(arr)
}

fn write_u64(buf: &mut [u8], offset: usize, value: u64) {
    buf[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_and_checksum_round_trip() {
        let mut page = SlottedPage::new(7, PageType::Data);
        page.set_lsn(42);
        page.update_checksum();

        let header = page.header().unwrap();
        assert_eq!(header.page_id, 7);
        assert_eq!(header.page_type, PageType::Data);
        assert_eq!(header.lsn, 42);
        assert_eq!(header.free_start as usize, PAGE_HEADER_SIZE);
        assert_eq!(header.free_end as usize, PAGE_SIZE);
        assert_eq!(header.slot_count, 0);
        assert!(page.verify_checksum());

        // Flip a byte inside the payload area -> checksum must fail.
        page.as_bytes_mut()[100] ^= 0x01;
        assert!(!page.verify_checksum());
    }

    #[test]
    fn insert_get_update_delete_and_zero_length() {
        let mut page = SlottedPage::new(1, PageType::Data);

        let s0 = page.insert(b"hello").unwrap();
        let s1 = page.insert(b"").unwrap();
        let s2 = page.insert(b"world!").unwrap();

        assert_eq!(s0, 0);
        assert_eq!(s1, 1);
        assert_eq!(s2, 2);
        assert_eq!(page.get(s0), Some(b"hello".as_slice()));
        assert_eq!(page.get(s1), Some(b"".as_slice()));
        assert_eq!(page.get(s2), Some(b"world!".as_slice()));
        assert_eq!(page.live_slot_count(), 3);

        // Shrink in place.
        assert!(page.update(s0, b"hi"));
        assert_eq!(page.get(s0), Some(b"hi".as_slice()));

        // Grow (allocates new slice while preserving slot_id).
        assert!(page.update(s0, b"hello, slotted page world!"));
        assert_eq!(page.get(s0), Some(b"hello, slotted page world!".as_slice()));

        // Delete and verify slot reuse.
        assert!(page.delete(s1));
        assert!(!page.delete(s1));
        assert_eq!(page.get(s1), None);
        assert_eq!(page.live_slot_count(), 2);

        let s_reused = page.insert(b"reused").unwrap();
        assert_eq!(s_reused, s1);
        assert_eq!(page.get(s_reused), Some(b"reused".as_slice()));
    }

    #[test]
    fn compact_reclaims_space_preserving_slot_ids() {
        let mut page = SlottedPage::new(3, PageType::Data);
        let big = vec![0xABu8; 2000];
        let s0 = page.insert(&big).unwrap();
        let s1 = page.insert(&big).unwrap();
        let s2 = page.insert(&big).unwrap();

        assert!(page.delete(s1));
        let before_contiguous = page.free_space();
        let total = page.total_free_space();
        assert!(total > before_contiguous);

        page.compact();
        assert!(page.free_space() > before_contiguous);
        assert_eq!(page.get(s0), Some(big.as_slice()));
        assert_eq!(page.get(s1), None);
        assert_eq!(page.get(s2), Some(big.as_slice()));
    }

    #[test]
    fn insert_rejects_oversized_record() {
        let mut page = SlottedPage::new(0, PageType::Data);
        let too_big = vec![0u8; SlottedPage::max_record_size() + 1];
        assert!(page.insert(&too_big).is_none());

        let exact = vec![0x5Au8; SlottedPage::max_record_size()];
        let slot = page.insert(&exact).unwrap();
        assert_eq!(page.get(slot), Some(exact.as_slice()));
    }
}
