//! WAL-backed persistence layer for file-backed [`crate::Database`] instances.
//!
//! Stores a CRC32C-verified [`DatabaseManifest`] alongside durable CRC32C-framed
//! [`WalWriter`] segments in `<data_dir>/wal/`. Mutating SQL statements are
//! appended and `fsync`ed on commit; torn tail bytes from an abrupt power loss
//! are cleanly truncated on reopen.

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use scrudb_common::Result;
use scrudb_storage::manifest::DatabaseManifest;
use scrudb_storage::page::PAGE_SIZE;
use scrudb_storage::wal::{
    Lsn, WalConfig, WalRecordType, WalSyncMode, WalWriter, truncate_corrupt_tail,
};

/// File name of the database manifest inside `data_dir`.
pub const MANIFEST_FILE: &str = "manifest.scrudb";

/// Subdirectory holding WAL segment files inside `data_dir`.
pub const WAL_DIR: &str = "wal";

/// Durable manifest + write-ahead log handle for a file-backed database.
pub struct WalLogStore {
    manifest_path: PathBuf,
    wal: WalWriter,
    last_lsn: Lsn,
    next_txn_id: u64,
}

impl fmt::Debug for WalLogStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WalLogStore")
            .field("manifest_path", &self.manifest_path)
            .field("wal_dir", &self.wal.dir())
            .field("last_lsn", &self.last_lsn)
            .field("next_txn_id", &self.next_txn_id)
            .finish()
    }
}

impl WalLogStore {
    /// Opens (or initializes) a database directory, validates the manifest,
    /// truncates any corrupted WAL tail bytes, and returns all valid committed
    /// SQL statements in LSN order for replay.
    pub fn open_and_load(data_dir: &Path, read_only: bool) -> Result<(Self, Vec<String>)> {
        let wal_dir = data_dir.join(WAL_DIR);
        let manifest_path = data_dir.join(MANIFEST_FILE);

        if !read_only {
            std::fs::create_dir_all(&wal_dir)?;
            if !manifest_path.exists() {
                let manifest = DatabaseManifest::new(PAGE_SIZE as u32);
                manifest.save_atomic(&manifest_path)?;
            }
        }

        // Validate manifest magic, format version, and CRC32C checksum.
        if manifest_path.exists() {
            let _manifest = DatabaseManifest::load(&manifest_path)?;
        }

        // Truncate any torn/corrupted tail on existing WAL segments before opening.
        if wal_dir.exists() && !read_only {
            let mut entries: Vec<PathBuf> = std::fs::read_dir(&wal_dir)?
                .filter_map(|e| e.ok().map(|entry| entry.path()))
                .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("seg"))
                .collect();
            entries.sort();
            for seg in entries {
                let _ = truncate_corrupt_tail(&seg)?;
            }
        }

        let cfg = WalConfig::new(&wal_dir).with_sync_mode(WalSyncMode::Strict);
        let wal = WalWriter::open(cfg)?;
        let records = wal.read_all_records()?;

        let mut statements = Vec::new();
        let mut last_lsn = 0;
        let mut max_txn = 0;
        for rec in records {
            last_lsn = last_lsn.max(rec.lsn);
            max_txn = max_txn.max(rec.txn_id);
            if rec.record_type == WalRecordType::Insert
                && let Ok(sql) = String::from_utf8(rec.payload)
            {
                statements.push(sql);
            }
        }

        Ok((
            Self {
                manifest_path,
                wal,
                last_lsn,
                next_txn_id: max_txn.saturating_add(1).max(1),
            },
            statements,
        ))
    }

    /// Appends and durably syncs a mutating SQL statement to the WAL.
    pub fn append_statement(&mut self, sql: &str) -> Result<Lsn> {
        let txn_id = self.next_txn_id;
        self.next_txn_id = self.next_txn_id.saturating_add(1);
        let ts = now_ms();
        let lsn = self.wal.append(
            WalRecordType::Insert,
            txn_id,
            self.last_lsn,
            0,
            ts,
            sql.as_bytes().to_vec(),
        )?;
        self.last_lsn = lsn;
        Ok(lsn)
    }

    /// Returns the path to the database manifest file.
    pub fn manifest_path(&self) -> &Path {
        &self.manifest_path
    }

    /// Returns the directory containing WAL segments.
    pub fn wal_dir(&self) -> &Path {
        self.wal.dir()
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
