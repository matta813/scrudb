//! Shared primitives for `scrudb`.

pub mod checksum;
pub mod config;
pub mod error;
pub mod memory;
pub mod telemetry;

pub use checksum::{Crc32cHasher, crc32c, verify_crc32c};
pub use config::{Config, WalSyncMode};
pub use error::{DbError, ErrorKind, Result, ResultContext, SqlState};
pub use memory::{MemoryGuard, MemoryStats, MemoryTracker};
pub use telemetry::{LogFormat, LogLevel, Logger, TraceContext, format_event, log_event};
