//! Storage engine crate for `scrudb` (slotted pages, buffer pool, heap files, TOAST, manifest).

pub mod buffer_pool;
pub mod compression;
pub mod disk;
pub mod eviction;
pub mod fsm;
pub mod heap;
pub mod manifest;
pub mod metrics;
pub mod page;
pub mod toast;
pub mod tuple;

pub use buffer_pool::{BufferPoolManager, PageReadGuard, PageWriteGuard};
pub use compression::{CompressionAlgo, compress, compression_ratio, decompress};
pub use disk::{FileDiskManager, MemoryDisk, StorageDevice};
pub use eviction::{EvictionPolicy, FrameId, SieveReplacer};
pub use fsm::{FSM_BUCKET_BYTES, FreeSpaceMap};
pub use heap::HeapTable;
pub use manifest::{DatabaseManifest, MANIFEST_FORMAT_VERSION, MANIFEST_MAGIC, TableManifestEntry};
pub use metrics::{MetricsSnapshot, StorageMetrics};
pub use page::{
    PAGE_HEADER_SIZE, PAGE_SIZE, PageHeader, PageId, PageType, RowId, SLOT_SIZE, SlottedPage,
};
pub use toast::{
    DEFAULT_TOAST_THRESHOLD, MAX_TOAST_CHUNK_SIZE, TOAST_POINTER_SIZE, ToastManager, ToastPointer,
};
pub use tuple::{Datum, Tuple};
