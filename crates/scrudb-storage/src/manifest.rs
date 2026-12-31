//! Atomic database manifest storing format version, page size, and table registry.

use std::fs::File;
use std::io::Write;
use std::path::Path;

use scrudb_common::{DbError, Result, crc32c};

/// Magic signature identifying a `scrudb` manifest file.
pub const MANIFEST_MAGIC: [u8; 8] = *b"SCRUDBMN";

/// Current on-disk manifest format version.
pub const MANIFEST_FORMAT_VERSION: u32 = 1;

/// Metadata entry describing a single table registered in a [`DatabaseManifest`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TableManifestEntry {
    /// Logical table name.
    pub name: String,
    /// Stable numeric table identifier.
    pub table_id: u32,
    /// Relative path to the table's heap data file.
    pub data_file: String,
    /// Relative path to the table's persisted FSM file.
    pub fsm_file: String,
    /// LSN at which the table was created.
    pub created_lsn: u64,
}

/// Top-level database catalog manifest persisted atomically to disk.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DatabaseManifest {
    /// Format magic signature (`SCRUDBMN`).
    pub magic: [u8; 8],
    /// Schema/format version number.
    pub format_version: u32,
    /// Page size in bytes configured for this database.
    pub page_size: u32,
    /// Registered tables.
    pub tables: Vec<TableManifestEntry>,
}

impl DatabaseManifest {
    /// Creates a new empty [`DatabaseManifest`] for the given `page_size`.
    pub fn new(page_size: u32) -> Self {
        Self {
            magic: MANIFEST_MAGIC,
            format_version: MANIFEST_FORMAT_VERSION,
            page_size,
            tables: Vec::new(),
        }
    }

    /// Registers a table entry, returning an error if its name or ID is already present.
    pub fn register_table(&mut self, entry: TableManifestEntry) -> Result<()> {
        if self.tables.iter().any(|t| t.name == entry.name) {
            return Err(DbError::duplicate_table(format!(
                "table '{}' already exists in manifest",
                entry.name
            )));
        }
        if self.tables.iter().any(|t| t.table_id == entry.table_id) {
            return Err(DbError::duplicate_table(format!(
                "table_id {} already exists in manifest",
                entry.table_id
            )));
        }
        self.tables.push(entry);
        Ok(())
    }

    /// Looks up a registered table entry by name.
    pub fn get_table(&self, name: &str) -> Option<&TableManifestEntry> {
        self.tables.iter().find(|t| t.name == name)
    }

    /// Removes and returns a registered table entry by name.
    pub fn remove_table(&mut self, name: &str) -> Option<TableManifestEntry> {
        let pos = self.tables.iter().position(|t| t.name == name)?;
        Some(self.tables.remove(pos))
    }

    /// Serializes the manifest into a checksummed binary representation.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&self.magic);
        out.extend_from_slice(&self.format_version.to_le_bytes());
        out.extend_from_slice(&self.page_size.to_le_bytes());
        out.extend_from_slice(&(self.tables.len() as u32).to_le_bytes());

        for entry in &self.tables {
            write_str(&mut out, &entry.name);
            out.extend_from_slice(&entry.table_id.to_le_bytes());
            write_str(&mut out, &entry.data_file);
            write_str(&mut out, &entry.fsm_file);
            out.extend_from_slice(&entry.created_lsn.to_le_bytes());
        }

        let checksum = crc32c(&out);
        out.extend_from_slice(&checksum.to_le_bytes());
        out
    }

    /// Decodes and validates a [`DatabaseManifest`] from bytes produced by [`Self::encode`].
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 24 {
            return Err(DbError::data_corrupted("manifest file too short"));
        }
        let (payload, checksum_bytes) = bytes.split_at(bytes.len() - 4);
        let expected_crc = u32::from_le_bytes([
            checksum_bytes[0],
            checksum_bytes[1],
            checksum_bytes[2],
            checksum_bytes[3],
        ]);
        if crc32c(payload) != expected_crc {
            return Err(DbError::data_corrupted("manifest CRC32C checksum mismatch"));
        }

        let mut magic = [0u8; 8];
        magic.copy_from_slice(&payload[..8]);
        if magic != MANIFEST_MAGIC {
            return Err(DbError::data_corrupted("invalid manifest magic bytes"));
        }

        let format_version = read_u32(payload, 8)?;
        if format_version != MANIFEST_FORMAT_VERSION {
            return Err(DbError::config_error(format!(
                "unsupported manifest format version {format_version} (expected {MANIFEST_FORMAT_VERSION})"
            )));
        }

        let page_size = read_u32(payload, 12)?;
        let table_count = read_u32(payload, 16)? as usize;

        let mut cursor = 20;
        let mut tables = Vec::with_capacity(table_count);
        for _ in 0..table_count {
            let name = read_str(payload, &mut cursor)?;
            let table_id = read_u32(payload, cursor)?;
            cursor += 4;
            let data_file = read_str(payload, &mut cursor)?;
            let fsm_file = read_str(payload, &mut cursor)?;
            let created_lsn = read_u64(payload, cursor)?;
            cursor += 8;
            tables.push(TableManifestEntry {
                name,
                table_id,
                data_file,
                fsm_file,
                created_lsn,
            });
        }

        if cursor != payload.len() {
            return Err(DbError::data_corrupted("manifest contains trailing bytes"));
        }

        Ok(Self {
            magic,
            format_version,
            page_size,
            tables,
        })
    }

    /// Atomically writes the manifest using temp-file write + fsync + rename.
    pub fn save_atomic(&self, path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }

        let tmp_path = path.with_extension("manifest.tmp");
        let bytes = self.encode();
        {
            let mut file = File::create(&tmp_path)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
        }
        std::fs::rename(&tmp_path, path)?;

        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
            && let Ok(dir) = File::open(parent)
        {
            let _ = dir.sync_all();
        }
        Ok(())
    }

    /// Loads and validates a manifest from `path`.
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let bytes = std::fs::read(path)?;
        Self::decode(&bytes)
    }
}

fn write_str(out: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
}

fn read_str(buf: &[u8], cursor: &mut usize) -> Result<String> {
    let len = read_u32(buf, *cursor)? as usize;
    *cursor += 4;
    if *cursor + len > buf.len() {
        return Err(DbError::data_corrupted("truncated string in manifest"));
    }
    let s = String::from_utf8(buf[*cursor..*cursor + len].to_vec())
        .map_err(|_| DbError::data_corrupted("invalid UTF-8 string in manifest"))?;
    *cursor += len;
    Ok(s)
}

fn read_u32(buf: &[u8], offset: usize) -> Result<u32> {
    if offset + 4 > buf.len() {
        return Err(DbError::data_corrupted("truncated u32 in manifest"));
    }
    Ok(u32::from_le_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
    ]))
}

fn read_u64(buf: &[u8], offset: usize) -> Result<u64> {
    if offset + 8 > buf.len() {
        return Err(DbError::data_corrupted("truncated u64 in manifest"));
    }
    let mut arr = [0u8; 8];
    arr.copy_from_slice(&buf[offset..offset + 8]);
    Ok(u64::from_le_bytes(arr))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::page::PAGE_SIZE;

    #[test]
    fn manifest_atomic_save_load_and_validation() {
        let path = std::env::temp_dir().join(format!(
            "scrudb_manifest_test_{}.manifest",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);

        let mut manifest = DatabaseManifest::new(PAGE_SIZE as u32);
        manifest
            .register_table(TableManifestEntry {
                name: "users".to_string(),
                table_id: 1,
                data_file: "tables/users.tbl".to_string(),
                fsm_file: "tables/users.fsm".to_string(),
                created_lsn: 100,
            })
            .unwrap();
        assert!(
            manifest
                .register_table(TableManifestEntry {
                    name: "users".to_string(),
                    table_id: 2,
                    data_file: "dup.tbl".to_string(),
                    fsm_file: "dup.fsm".to_string(),
                    created_lsn: 101,
                })
                .is_err()
        );

        manifest.save_atomic(&path).unwrap();
        let loaded = DatabaseManifest::load(&path).unwrap();
        assert_eq!(loaded, manifest);

        // Corrupt a version byte and recompute CRC to verify version check.
        let mut raw = manifest.encode();
        raw[8] = 99;
        let payload_len = raw.len() - 4;
        let new_crc = crc32c(&raw[..payload_len]);
        raw[payload_len..].copy_from_slice(&new_crc.to_le_bytes());
        assert!(DatabaseManifest::decode(&raw).is_err());

        let _ = std::fs::remove_file(&path);
    }
}
