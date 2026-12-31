//! Storage engine crate for `scrudb` (slotted pages, buffer pool, heap files, TOAST, manifest, WAL & recovery).

pub mod backup;
pub mod buffer_pool;
pub mod checkpoint;
pub mod clog;
pub mod compression;
pub mod disk;
pub mod eviction;
pub mod fsm;
pub mod heap;
pub mod lock_manager;
pub mod manifest;
pub mod metrics;
pub mod mvcc;
pub mod page;
pub mod recovery;
pub mod toast;
pub mod tuple;
pub mod wal;

pub use backup::{
    ArchivedSegmentMeta, BACKUP_MANIFEST_FILENAME, BACKUP_MANIFEST_MAGIC, BACKUP_MANIFEST_VERSION,
    BackupFileEntry, BackupManifest, LocalArchiveHook, WalArchiver, create_backup, restore_backup,
};
pub use buffer_pool::{BufferPoolManager, PageReadGuard, PageWriteGuard};
pub use checkpoint::{
    ActiveTxnEntry, CHECKPOINT_MAGIC, CheckpointRecord, DirtyPageEntry, FuzzyCheckpointBuilder,
    MASTER_RECORD_FILENAME, MASTER_RECORD_MAGIC, MasterRecord, load_master_record,
    save_master_record,
};
pub use clog::{
    CLOG_ENTRIES_PER_PAGE, CLOG_ENTRY_SIZE, CLOG_PAGE_FILE_SIZE, CLOG_PAGE_MAGIC,
    CLOG_PAGE_PAYLOAD_SIZE, CommitLog, Timestamp, TxnState, clog_page_path,
};
pub use compression::{CompressionAlgo, compress, compression_ratio, decompress};
pub use disk::{FileDiskManager, MemoryDisk, StorageDevice};
pub use eviction::{EvictionPolicy, FrameId, SieveReplacer};
pub use fsm::{FSM_BUCKET_BYTES, FreeSpaceMap};
pub use heap::HeapTable;
pub use lock_manager::{
    LockManager, LockMode, LockOutcome, LockTarget, LockWaitPolicy, SQLSTATE_LOCK_NOT_AVAILABLE,
};
pub use manifest::{DatabaseManifest, MANIFEST_FORMAT_VERSION, MANIFEST_MAGIC, TableManifestEntry};
pub use metrics::{MetricsSnapshot, StorageMetrics};
pub use mvcc::{
    IsolationLevel, MvccStore, RowKey, Snapshot, SsiTracker, TransactionManager, TupleVersion,
    VacuumStats, VersionChain, VersionHeader, VersionId,
};
pub use page::{
    PAGE_HEADER_SIZE, PAGE_SIZE, PageHeader, PageId, PageType, RowId, SLOT_SIZE, SlottedPage,
};
pub use recovery::{
    AnalysisResult, FULL_PAGE_MAGIC, FullPageImage, RecoveryPlan, RedoAction, UndoClr,
    apply_full_page_writes, recover_from_wal,
};
pub use toast::{
    DEFAULT_TOAST_THRESHOLD, MAX_TOAST_CHUNK_SIZE, TOAST_POINTER_SIZE, ToastManager, ToastPointer,
};
pub use tuple::{Datum, Tuple};
pub use wal::{
    DEFAULT_GROUP_COMMIT_MAX_BYTES, DEFAULT_GROUP_COMMIT_MAX_RECORDS,
    DEFAULT_WAL_SEGMENT_SIZE_BYTES, Lsn, TolerantReadResult, TxnId, WAL_MAGIC, WAL_RECORD_CRC_SIZE,
    WAL_RECORD_HEADER_SIZE, WalConfig, WalRecord, WalRecordType, WalSyncMode, WalWriter,
    read_records_tolerant, segment_filename, segment_path, truncate_corrupt_tail,
};
