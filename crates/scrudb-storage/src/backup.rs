//! WAL archiving hooks (S3/Garage-ready interface) and checksummed base backups.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use scrudb_common::{Crc32cHasher, DbError, Result, crc32c};

use crate::wal::Lsn;

/// Filename of the checksummed manifest stored inside a backup directory.
pub const BACKUP_MANIFEST_FILENAME: &str = "backup_manifest.bin";

/// Magic signature identifying a serialized [`BackupManifest`].
pub const BACKUP_MANIFEST_MAGIC: [u8; 8] = *b"SCRUDBBK";

/// On-disk format version for [`BackupManifest`].
pub const BACKUP_MANIFEST_VERSION: u32 = 1;

/// Metadata recorded for each archived WAL segment.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArchivedSegmentMeta {
    /// Segment filename (e.g. `wal_0000000000000001.seg`).
    pub segment_name: String,
    /// Size of the archived segment file in bytes.
    pub size_bytes: u64,
    /// CRC32C checksum computed over the archived segment bytes.
    pub checksum: u32,
    /// Lowest LSN contained in the segment.
    pub first_lsn: Lsn,
    /// Highest LSN contained in the segment.
    pub last_lsn: Lsn,
}

/// Pluggable WAL archiving interface (local disk, S3, or Garage object storage).
pub trait WalArchiver {
    /// Archives the given WAL segment file and returns its recorded checksum metadata.
    fn archive_segment(
        &mut self,
        segment_path: &Path,
        first_lsn: Lsn,
        last_lsn: Lsn,
    ) -> Result<ArchivedSegmentMeta>;

    /// Returns the total number of archived segments.
    fn archived_count(&self) -> usize;

    /// Returns the highest LSN known to be durably archived.
    fn last_archived_lsn(&self) -> Lsn;

    /// Returns the LSN lag between `current_flushed_lsn` and the last archived LSN.
    fn archive_lag(&self, current_flushed_lsn: Lsn) -> u64 {
        current_flushed_lsn.saturating_sub(self.last_archived_lsn())
    }

    /// Returns metadata for all archived segments in archival order.
    fn list_archived(&self) -> &[ArchivedSegmentMeta];
}

/// Local filesystem [`WalArchiver`] hook suitable as a staging target for S3/Garage sync.
#[derive(Clone, Debug)]
pub struct LocalArchiveHook {
    archive_dir: PathBuf,
    archived: Vec<ArchivedSegmentMeta>,
    last_lsn: Lsn,
}

impl LocalArchiveHook {
    /// Creates a new [`LocalArchiveHook`] targeting `archive_dir`.
    pub fn new(archive_dir: impl Into<PathBuf>) -> Result<Self> {
        let dir = archive_dir.into();
        fs::create_dir_all(&dir)?;
        Ok(Self {
            archive_dir: dir,
            archived: Vec::new(),
            last_lsn: 0,
        })
    }

    /// Returns the directory where archived segments and metadata are written.
    pub fn archive_dir(&self) -> &Path {
        &self.archive_dir
    }
}

impl WalArchiver for LocalArchiveHook {
    fn archive_segment(
        &mut self,
        segment_path: &Path,
        first_lsn: Lsn,
        last_lsn: Lsn,
    ) -> Result<ArchivedSegmentMeta> {
        let segment_name = segment_path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| DbError::invalid_input("invalid WAL segment filename"))?
            .to_string();

        let mut bytes = Vec::new();
        File::open(segment_path)?.read_to_end(&mut bytes)?;
        let checksum = crc32c(&bytes);
        let size_bytes = bytes.len() as u64;

        let dest = self.archive_dir.join(&segment_name);
        let mut out = File::create(&dest)?;
        out.write_all(&bytes)?;
        out.flush()?;
        out.sync_all()?;

        let meta_path = self.archive_dir.join(format!("{segment_name}.meta"));
        let meta_text = format!(
            "segment={segment_name}\nsize={size_bytes}\ncrc32c={checksum:#010x}\nfirst_lsn={first_lsn}\nlast_lsn={last_lsn}\n"
        );
        let mut meta_file = File::create(&meta_path)?;
        meta_file.write_all(meta_text.as_bytes())?;
        meta_file.flush()?;
        meta_file.sync_all()?;

        let meta = ArchivedSegmentMeta {
            segment_name,
            size_bytes,
            checksum,
            first_lsn,
            last_lsn,
        };
        self.last_lsn = self.last_lsn.max(last_lsn);
        self.archived.push(meta.clone());
        Ok(meta)
    }

    fn archived_count(&self) -> usize {
        self.archived.len()
    }

    fn last_archived_lsn(&self) -> Lsn {
        self.last_lsn
    }

    fn list_archived(&self) -> &[ArchivedSegmentMeta] {
        &self.archived
    }
}

/// Entry describing a single file captured in a [`BackupManifest`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BackupFileEntry {
    /// Path relative to the data/backup directory using forward slashes.
    pub relative_path: String,
    /// Exact file size in bytes.
    pub size_bytes: u64,
    /// CRC32C checksum over the file contents.
    pub checksum: u32,
}

/// Checksummed manifest describing all files in a backup directory.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BackupManifest {
    /// Format version of this backup manifest.
    pub format_version: u32,
    /// Files included in this backup.
    pub files: Vec<BackupFileEntry>,
}

impl BackupManifest {
    /// Encodes the backup manifest into a CRC32C-protected byte vector.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&BACKUP_MANIFEST_MAGIC);
        out.extend_from_slice(&self.format_version.to_le_bytes());
        out.extend_from_slice(&(self.files.len() as u32).to_le_bytes());

        for entry in &self.files {
            let path_bytes = entry.relative_path.as_bytes();
            out.extend_from_slice(&(path_bytes.len() as u32).to_le_bytes());
            out.extend_from_slice(path_bytes);
            out.extend_from_slice(&entry.size_bytes.to_le_bytes());
            out.extend_from_slice(&entry.checksum.to_le_bytes());
        }

        let mut hasher = Crc32cHasher::new();
        hasher.update(&out);
        out.extend_from_slice(&hasher.finalize().to_le_bytes());
        out
    }

    /// Decodes and validates a [`BackupManifest`] produced by [`Self::encode`].
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 20 {
            return Err(DbError::data_corrupted("backup manifest too short"));
        }
        let body_len = bytes.len() - 4;
        let (body, crc_bytes) = bytes.split_at(body_len);
        let expected_crc = read_u32_le(crc_bytes, 0)?;
        let mut hasher = Crc32cHasher::new();
        hasher.update(body);
        if hasher.finalize() != expected_crc {
            return Err(DbError::data_corrupted("backup manifest CRC32C mismatch"));
        }

        if &body[0..8] != BACKUP_MANIFEST_MAGIC.as_slice() {
            return Err(DbError::data_corrupted("backup manifest magic mismatch"));
        }
        let format_version = read_u32_le(body, 8)?;
        if format_version != BACKUP_MANIFEST_VERSION {
            return Err(DbError::data_corrupted(format!(
                "unsupported backup manifest version: {format_version}"
            )));
        }
        let count = read_u32_le(body, 12)? as usize;

        let mut offset = 16usize;
        let mut files = Vec::with_capacity(count);
        for _ in 0..count {
            let path_len = read_u32_le(body, offset)? as usize;
            offset += 4;
            let path_slice = body
                .get(offset..offset + path_len)
                .ok_or_else(|| DbError::data_corrupted("backup entry path truncated"))?;
            let relative_path = String::from_utf8(path_slice.to_vec())
                .map_err(|_| DbError::data_corrupted("backup entry path is not valid UTF-8"))?;
            offset += path_len;
            let size_bytes = read_u64_le(body, offset)?;
            let checksum = read_u32_le(body, offset + 8)?;
            offset += 12;
            files.push(BackupFileEntry {
                relative_path,
                size_bytes,
                checksum,
            });
        }

        if offset != body.len() {
            return Err(DbError::data_corrupted(
                "backup manifest has unexpected trailing bytes",
            ));
        }

        Ok(Self {
            format_version,
            files,
        })
    }
}

/// Creates a checksummed backup of `data_dir` into `dest_dir` and writes `backup_manifest.bin`.
pub fn create_backup(data_dir: &Path, dest_dir: &Path) -> Result<BackupManifest> {
    if !data_dir.is_dir() {
        return Err(DbError::invalid_input(format!(
            "backup source '{}' is not a directory",
            data_dir.display()
        )));
    }
    fs::create_dir_all(dest_dir)?;

    let mut rel_files = Vec::new();
    collect_files_recursive(data_dir, data_dir, &mut rel_files)?;
    rel_files.sort();

    let mut entries = Vec::with_capacity(rel_files.len());
    for rel in rel_files {
        if rel == BACKUP_MANIFEST_FILENAME {
            continue;
        }
        let src_path = data_dir.join(&rel);
        let dst_path = dest_dir.join(&rel);
        if let Some(parent) = dst_path.parent() {
            fs::create_dir_all(parent)?;
        }

        let mut bytes = Vec::new();
        File::open(&src_path)?.read_to_end(&mut bytes)?;
        let checksum = crc32c(&bytes);
        let size_bytes = bytes.len() as u64;

        let mut out = File::create(&dst_path)?;
        out.write_all(&bytes)?;
        out.flush()?;
        out.sync_all()?;

        entries.push(BackupFileEntry {
            relative_path: rel,
            size_bytes,
            checksum,
        });
    }

    let manifest = BackupManifest {
        format_version: BACKUP_MANIFEST_VERSION,
        files: entries,
    };
    let manifest_path = dest_dir.join(BACKUP_MANIFEST_FILENAME);
    let tmp_path = dest_dir.join(format!("{BACKUP_MANIFEST_FILENAME}.tmp"));
    let mut mf = File::create(&tmp_path)?;
    mf.write_all(&manifest.encode())?;
    mf.flush()?;
    mf.sync_all()?;
    drop(mf);
    fs::rename(&tmp_path, &manifest_path)?;

    Ok(manifest)
}

/// Restores a backup from `src_dir` into `dest_dir`, verifying CRC32C checksums for every file.
pub fn restore_backup(src_dir: &Path, dest_dir: &Path) -> Result<BackupManifest> {
    let manifest_path = src_dir.join(BACKUP_MANIFEST_FILENAME);
    let mut manifest_bytes = Vec::new();
    File::open(&manifest_path)?.read_to_end(&mut manifest_bytes)?;
    let manifest = BackupManifest::decode(&manifest_bytes)?;

    // Verify every file's integrity before writing to dest_dir.
    let mut verified_payloads = Vec::with_capacity(manifest.files.len());
    for entry in &manifest.files {
        let src_path = src_dir.join(&entry.relative_path);
        let mut bytes = Vec::new();
        File::open(&src_path)?.read_to_end(&mut bytes)?;
        if bytes.len() as u64 != entry.size_bytes {
            return Err(DbError::data_corrupted(format!(
                "backup file '{}' size mismatch: expected {}, got {}",
                entry.relative_path,
                entry.size_bytes,
                bytes.len()
            )));
        }
        let actual_crc = crc32c(&bytes);
        if actual_crc != entry.checksum {
            return Err(DbError::data_corrupted(format!(
                "backup file '{}' CRC32C mismatch: expected {:#010x}, got {:#010x}",
                entry.relative_path, entry.checksum, actual_crc
            )));
        }
        verified_payloads.push((entry.relative_path.clone(), bytes));
    }

    fs::create_dir_all(dest_dir)?;
    for (rel, bytes) in verified_payloads {
        let dst_path = dest_dir.join(&rel);
        if let Some(parent) = dst_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut out = File::create(&dst_path)?;
        out.write_all(&bytes)?;
        out.flush()?;
        out.sync_all()?;
    }

    Ok(manifest)
}

fn collect_files_recursive(root: &Path, current: &Path, out: &mut Vec<String>) -> Result<()> {
    for entry in fs::read_dir(current)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_files_recursive(root, &path, out)?;
        } else if path.is_file() {
            let rel = path
                .strip_prefix(root)
                .map_err(|_| DbError::internal("failed to compute relative backup path"))?;
            let rel_str = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            out.push(rel_str);
        }
    }
    Ok(())
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Result<u32> {
    let slice = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| DbError::data_corrupted("unexpected EOF reading u32"))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_u64_le(bytes: &[u8], offset: usize) -> Result<u64> {
    let slice = bytes
        .get(offset..offset + 8)
        .ok_or_else(|| DbError::data_corrupted("unexpected EOF reading u64"))?;
    Ok(u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "scrudb_backup_test_{tag}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn local_archive_hook_tracks_checksum_and_lag() {
        let src = temp_dir("arch_src");
        let dst = temp_dir("arch_dst");
        let seg = src.join("wal_0000000000000001.seg");
        fs::write(&seg, b"segment-data").unwrap();

        let mut hook = LocalArchiveHook::new(&dst).unwrap();
        let meta = hook.archive_segment(&seg, 1, 10).unwrap();
        assert_eq!(meta.checksum, crc32c(b"segment-data"));
        assert_eq!(hook.archived_count(), 1);
        assert_eq!(hook.last_archived_lsn(), 10);
        assert_eq!(hook.archive_lag(15), 5);
        assert!(dst.join("wal_0000000000000001.seg.meta").exists());

        let _ = fs::remove_dir_all(&src);
        let _ = fs::remove_dir_all(&dst);
    }

    #[test]
    fn backup_restore_and_corruption_detection() {
        let data = temp_dir("data");
        let backup = temp_dir("backup");
        let restored = temp_dir("restored");

        fs::create_dir_all(data.join("wal")).unwrap();
        fs::write(data.join("manifest.bin"), b"manifest-bytes").unwrap();
        fs::write(data.join("wal/wal_0000000000000001.seg"), b"wal-bytes").unwrap();

        let manifest = create_backup(&data, &backup).unwrap();
        assert_eq!(manifest.files.len(), 2);

        let restored_manifest = restore_backup(&backup, &restored).unwrap();
        assert_eq!(restored_manifest, manifest);
        assert_eq!(
            fs::read(restored.join("manifest.bin")).unwrap(),
            b"manifest-bytes"
        );

        // Corrupt a backed-up file and verify restore refuses it.
        fs::write(backup.join("manifest.bin"), b"TAMPERED-bytes").unwrap();
        let bad_restore = temp_dir("bad_restore");
        assert!(restore_backup(&backup, &bad_restore).is_err());

        let _ = fs::remove_dir_all(&data);
        let _ = fs::remove_dir_all(&backup);
        let _ = fs::remove_dir_all(&restored);
        let _ = fs::remove_dir_all(&bad_restore);
    }
}
