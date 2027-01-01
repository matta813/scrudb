//! Shared primitives for `scrudb`.

pub mod checksum;
pub mod config;
pub mod dst;
pub mod error;
pub mod memory;
pub mod metrics;
pub mod telemetry;

pub use checksum::{Crc32cHasher, crc32c, verify_crc32c};
pub use config::{
    CONFIG_PATH_ENV, CliConfigOverrides, Config, DEFAULT_CONFIG_FILENAME, ResolvedConfig,
    WalSyncMode, default_config_path, default_data_dir,
};
pub use dst::{
    DEFAULT_SEED, FaultKind, FaultSchedule, SEED_ENV_VAR, SimClock, SimEvent, SimOutcome, SimRng,
    SimWorld,
};
pub use error::{DbError, ErrorKind, Result, ResultContext, SqlState};
pub use memory::{MemoryGuard, MemoryStats, MemoryTracker};
pub use metrics::{
    AuditEntry, AuditLogger, Counter, DEFAULT_LATENCY_BUCKETS_MS, Gauge, Histogram,
    MetricsRegistry, SlowQueryRecord, SlowQueryTracker,
};
pub use telemetry::{LogFormat, LogLevel, Logger, TraceContext, format_event, log_event};
