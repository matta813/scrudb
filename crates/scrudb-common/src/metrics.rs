//! Metrics registry (Prometheus exposition), audit logging, and slow-query
//! tracking for `scrudb`.

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::telemetry::{LogFormat, LogLevel, TraceContext, format_event, redact_value};

/// Default latency histogram buckets in milliseconds.
pub const DEFAULT_LATENCY_BUCKETS_MS: &[u64] = &[1, 5, 10, 25, 50, 100, 250, 500, 1_000, 5_000];

/// Thread-safe monotonically increasing counter.
#[derive(Debug, Default)]
pub struct Counter {
    value: AtomicU64,
}

impl Counter {
    /// Creates a counter initialized to `0`.
    pub const fn new() -> Self {
        Self {
            value: AtomicU64::new(0),
        }
    }

    /// Increments the counter by `1`.
    pub fn inc(&self) {
        self.add(1);
    }

    /// Adds `delta` to the counter.
    pub fn add(&self, delta: u64) {
        self.value.fetch_add(delta, Ordering::Relaxed);
    }

    /// Returns the current value of the counter.
    pub fn get(&self) -> u64 {
        self.value.load(Ordering::Relaxed)
    }
}

/// Thread-safe signed gauge metric.
#[derive(Debug, Default)]
pub struct Gauge {
    value: AtomicI64,
}

impl Gauge {
    /// Creates a gauge initialized to `0`.
    pub const fn new() -> Self {
        Self {
            value: AtomicI64::new(0),
        }
    }

    /// Sets the gauge to `value`.
    pub fn set(&self, value: i64) {
        self.value.store(value, Ordering::Relaxed);
    }

    /// Increments the gauge by `1`.
    pub fn inc(&self) {
        self.add(1);
    }

    /// Decrements the gauge by `1`.
    pub fn dec(&self) {
        self.add(-1);
    }

    /// Adds `delta` to the gauge.
    pub fn add(&self, delta: i64) {
        self.value.fetch_add(delta, Ordering::Relaxed);
    }

    /// Returns the current value of the gauge.
    pub fn get(&self) -> i64 {
        self.value.load(Ordering::Relaxed)
    }
}

/// Thread-safe latency histogram with fixed upper-bound buckets.
#[derive(Debug)]
pub struct Histogram {
    bounds: Vec<u64>,
    buckets: Vec<AtomicU64>,
    count: AtomicU64,
    sum: AtomicU64,
}

impl Histogram {
    /// Creates a new histogram using sorted `bounds`.
    pub fn new(bounds: &[u64]) -> Self {
        let mut sorted = bounds.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        let buckets = (0..sorted.len()).map(|_| AtomicU64::new(0)).collect();
        Self {
            bounds: sorted,
            buckets,
            count: AtomicU64::new(0),
            sum: AtomicU64::new(0),
        }
    }

    /// Creates a histogram with [`DEFAULT_LATENCY_BUCKETS_MS`].
    pub fn default_latency() -> Self {
        Self::new(DEFAULT_LATENCY_BUCKETS_MS)
    }

    /// Records a single observation.
    pub fn observe(&self, value: u64) {
        for (bound, bucket) in self.bounds.iter().zip(self.buckets.iter()) {
            if value <= *bound {
                bucket.fetch_add(1, Ordering::Relaxed);
                break;
            }
        }
        self.count.fetch_add(1, Ordering::Relaxed);
        self.sum.fetch_add(value, Ordering::Relaxed);
    }

    /// Returns the total number of recorded observations.
    pub fn count(&self) -> u64 {
        self.count.load(Ordering::Relaxed)
    }

    /// Returns the cumulative sum of recorded observations.
    pub fn sum(&self) -> u64 {
        self.sum.load(Ordering::Relaxed)
    }

    /// Returns cumulative `(upper_bound, count)` pairs in ascending order.
    pub fn cumulative_buckets(&self) -> Vec<(u64, u64)> {
        let mut cumulative = 0u64;
        self.bounds
            .iter()
            .zip(self.buckets.iter())
            .map(|(bound, bucket)| {
                cumulative += bucket.load(Ordering::Relaxed);
                (*bound, cumulative)
            })
            .collect()
    }
}

#[derive(Debug)]
struct MetricEntry<T> {
    help: String,
    metric: Arc<T>,
}

#[derive(Debug, Default)]
struct RegistryInner {
    counters: BTreeMap<String, MetricEntry<Counter>>,
    gauges: BTreeMap<String, MetricEntry<Gauge>>,
    histograms: BTreeMap<String, MetricEntry<Histogram>>,
}

/// Thread-safe registry for counters, gauges, and latency histograms with
/// Prometheus text exposition output.
#[derive(Clone, Debug, Default)]
pub struct MetricsRegistry {
    inner: Arc<Mutex<RegistryInner>>,
}

impl MetricsRegistry {
    /// Creates an empty [`MetricsRegistry`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers or retrieves a named [`Counter`].
    pub fn counter(&self, name: &str, help: &str) -> Arc<Counter> {
        let mut inner = self.inner.lock().expect("metrics registry poisoned");
        inner
            .counters
            .entry(name.to_string())
            .or_insert_with(|| MetricEntry {
                help: help.to_string(),
                metric: Arc::new(Counter::new()),
            })
            .metric
            .clone()
    }

    /// Registers or retrieves a named [`Gauge`].
    pub fn gauge(&self, name: &str, help: &str) -> Arc<Gauge> {
        let mut inner = self.inner.lock().expect("metrics registry poisoned");
        inner
            .gauges
            .entry(name.to_string())
            .or_insert_with(|| MetricEntry {
                help: help.to_string(),
                metric: Arc::new(Gauge::new()),
            })
            .metric
            .clone()
    }

    /// Registers or retrieves a named [`Histogram`] with custom bucket bounds.
    pub fn histogram(&self, name: &str, help: &str, bounds: &[u64]) -> Arc<Histogram> {
        let mut inner = self.inner.lock().expect("metrics registry poisoned");
        inner
            .histograms
            .entry(name.to_string())
            .or_insert_with(|| MetricEntry {
                help: help.to_string(),
                metric: Arc::new(Histogram::new(bounds)),
            })
            .metric
            .clone()
    }

    /// Renders all registered metrics in Prometheus text exposition format.
    pub fn render_prometheus(&self) -> String {
        let inner = self.inner.lock().expect("metrics registry poisoned");
        let mut out = String::new();

        for (name, entry) in &inner.counters {
            let _ = writeln!(out, "# HELP {name} {}", entry.help);
            let _ = writeln!(out, "# TYPE {name} counter");
            let _ = writeln!(out, "{name} {}", entry.metric.get());
        }

        for (name, entry) in &inner.gauges {
            let _ = writeln!(out, "# HELP {name} {}", entry.help);
            let _ = writeln!(out, "# TYPE {name} gauge");
            let _ = writeln!(out, "{name} {}", entry.metric.get());
        }

        for (name, entry) in &inner.histograms {
            let _ = writeln!(out, "# HELP {name} {}", entry.help);
            let _ = writeln!(out, "# TYPE {name} histogram");
            for (bound, count) in entry.metric.cumulative_buckets() {
                let _ = writeln!(out, "{name}_bucket{{le=\"{bound}\"}} {count}");
            }
            let total = entry.metric.count();
            let _ = writeln!(out, "{name}_bucket{{le=\"+Inf\"}} {total}");
            let _ = writeln!(out, "{name}_sum {}", entry.metric.sum());
            let _ = writeln!(out, "{name}_count {total}");
        }

        out
    }
}

/// A structured audit log entry with sensitive values already redacted.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AuditEntry {
    /// Action performed (e.g. `auth.login`, `ddl.drop_table`).
    pub action: String,
    /// Acting user or client identifier.
    pub actor: String,
    /// Affected database resource.
    pub resource: String,
    /// Outcome label (e.g. `allow`, `deny`, `ok`, `error`).
    pub outcome: String,
    /// Redacted key/value metadata fields.
    pub fields: Vec<(String, String)>,
}

/// Bounded in-memory audit logger that redacts sensitive fields via
/// [`redact_value`].
#[derive(Clone, Debug)]
pub struct AuditLogger {
    max_entries: usize,
    entries: Arc<Mutex<VecDeque<AuditEntry>>>,
}

impl Default for AuditLogger {
    fn default() -> Self {
        Self::new(1_024)
    }
}

impl AuditLogger {
    /// Creates an [`AuditLogger`] retaining up to `max_entries` recent entries.
    pub fn new(max_entries: usize) -> Self {
        Self {
            max_entries,
            entries: Arc::new(Mutex::new(VecDeque::new())),
        }
    }

    /// Records an audit event, redacting any sensitive field keys.
    ///
    /// Returns the formatted JSON log line for optional forwarding.
    pub fn record(
        &self,
        action: &str,
        actor: &str,
        resource: &str,
        outcome: &str,
        fields: &[(&str, &str)],
        ctx: &TraceContext,
    ) -> String {
        let redacted_fields: Vec<(String, String)> = fields
            .iter()
            .map(|&(k, v)| (k.to_string(), redact_value(k, v).to_string()))
            .collect();

        let entry = AuditEntry {
            action: action.to_string(),
            actor: actor.to_string(),
            resource: resource.to_string(),
            outcome: outcome.to_string(),
            fields: redacted_fields.clone(),
        };

        {
            let mut guard = self.entries.lock().expect("audit logger poisoned");
            if self.max_entries > 0 {
                while guard.len() >= self.max_entries {
                    guard.pop_front();
                }
                guard.push_back(entry);
            }
        }

        let mut log_fields = Vec::with_capacity(4 + fields.len());
        log_fields.push(("action", action));
        log_fields.push(("actor", actor));
        log_fields.push(("resource", resource));
        log_fields.push(("outcome", outcome));
        log_fields.extend_from_slice(fields);

        format_event(
            LogLevel::Info,
            "scrudb::audit",
            action,
            ctx,
            &log_fields,
            LogFormat::Json,
        )
    }

    /// Returns a snapshot of currently retained audit entries.
    pub fn entries(&self) -> Vec<AuditEntry> {
        self.entries
            .lock()
            .expect("audit logger poisoned")
            .iter()
            .cloned()
            .collect()
    }

    /// Clears all retained audit entries.
    pub fn clear(&self) {
        self.entries.lock().expect("audit logger poisoned").clear();
    }
}

/// Recorded execution details for a query that exceeded the slow-query threshold.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SlowQueryRecord {
    /// SQL text (truncated/sanitized as provided).
    pub sql: String,
    /// Execution duration.
    pub duration: Duration,
    /// Optional correlation context.
    pub ctx: TraceContext,
    /// Redacted parameter/diagnostic fields.
    pub fields: Vec<(String, String)>,
}

#[derive(Debug)]
struct SlowQueryState {
    total_recorded: u64,
    records: VecDeque<SlowQueryRecord>,
}

/// Tracks queries whose execution time meets or exceeds a configured threshold.
#[derive(Clone, Debug)]
pub struct SlowQueryTracker {
    threshold: Duration,
    max_entries: usize,
    state: Arc<Mutex<SlowQueryState>>,
}

impl SlowQueryTracker {
    /// Creates a new tracker for queries taking at least `threshold`.
    pub fn new(threshold: Duration, max_entries: usize) -> Self {
        Self {
            threshold,
            max_entries,
            state: Arc::new(Mutex::new(SlowQueryState {
                total_recorded: 0,
                records: VecDeque::new(),
            })),
        }
    }

    /// Returns the configured slow-query threshold.
    pub const fn threshold(&self) -> Duration {
        self.threshold
    }

    /// Records a query execution if `duration >= self.threshold()`.
    ///
    /// Sensitive keys in `fields` are redacted via [`redact_value`].
    /// Returns `true` if the query was recorded as slow.
    pub fn record(
        &self,
        sql: &str,
        duration: Duration,
        ctx: TraceContext,
        fields: &[(&str, &str)],
    ) -> bool {
        if duration < self.threshold {
            return false;
        }

        let redacted_fields = fields
            .iter()
            .map(|&(k, v)| (k.to_string(), redact_value(k, v).to_string()))
            .collect();

        let record = SlowQueryRecord {
            sql: sql.to_string(),
            duration,
            ctx,
            fields: redacted_fields,
        };

        let mut state = self.state.lock().expect("slow query tracker poisoned");
        state.total_recorded += 1;
        if self.max_entries > 0 {
            while state.records.len() >= self.max_entries {
                state.records.pop_front();
            }
            state.records.push_back(record);
        }
        true
    }

    /// Returns the total number of slow queries observed since creation/reset.
    pub fn total_recorded(&self) -> u64 {
        self.state
            .lock()
            .expect("slow query tracker poisoned")
            .total_recorded
    }

    /// Returns a snapshot of retained slow-query records.
    pub fn records(&self) -> Vec<SlowQueryRecord> {
        self.state
            .lock()
            .expect("slow query tracker poisoned")
            .records
            .iter()
            .cloned()
            .collect()
    }

    /// Clears retained records and resets `total_recorded`.
    pub fn clear(&self) {
        let mut state = self.state.lock().expect("slow query tracker poisoned");
        state.total_recorded = 0;
        state.records.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::REDACTED;

    #[test]
    fn registry_renders_valid_prometheus_exposition() {
        let registry = MetricsRegistry::new();
        let queries = registry.counter("scrudb_queries_total", "Total SQL queries executed");
        let conns = registry.gauge("scrudb_active_connections", "Active pgwire connections");
        let latency = registry.histogram(
            "scrudb_query_duration_ms",
            "Query execution latency in ms",
            &[1, 10, 100],
        );

        queries.inc();
        queries.add(4);
        conns.set(3);
        conns.dec();
        latency.observe(1);
        latency.observe(7);
        latency.observe(250);

        let rendered = registry.render_prometheus();
        assert!(rendered.contains("# TYPE scrudb_queries_total counter\nscrudb_queries_total 5\n"));
        assert!(
            rendered
                .contains("# TYPE scrudb_active_connections gauge\nscrudb_active_connections 2\n")
        );
        assert!(rendered.contains("scrudb_query_duration_ms_bucket{le=\"1\"} 1\n"));
        assert!(rendered.contains("scrudb_query_duration_ms_bucket{le=\"10\"} 2\n"));
        assert!(rendered.contains("scrudb_query_duration_ms_bucket{le=\"100\"} 2\n"));
        assert!(rendered.contains("scrudb_query_duration_ms_bucket{le=\"+Inf\"} 3\n"));
        assert!(rendered.contains("scrudb_query_duration_ms_sum 258\n"));
        assert!(rendered.contains("scrudb_query_duration_ms_count 3\n"));
    }

    #[test]
    fn audit_logger_redacts_sensitive_fields_and_bounds_entries() {
        let logger = AuditLogger::new(2);
        let ctx = TraceContext::new().with_request_id(10);

        let line = logger.record(
            "auth.login",
            "alice",
            "pgwire",
            "ok",
            &[("password", "super-secret"), ("client_ip", "127.0.0.1")],
            &ctx,
        );
        assert!(line.contains(REDACTED));
        assert!(!line.contains("super-secret"));

        logger.record("ddl.create", "alice", "users", "ok", &[], &ctx);
        logger.record("ddl.drop", "alice", "old_users", "ok", &[], &ctx);

        let entries = logger.entries();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].action, "ddl.create");
        assert_eq!(entries[1].action, "ddl.drop");
    }

    #[test]
    fn slow_query_tracker_filters_and_redacts() {
        let tracker = SlowQueryTracker::new(Duration::from_millis(50), 2);
        let ctx = TraceContext::new().with_query_id(42);

        assert!(!tracker.record("SELECT 1", Duration::from_millis(10), ctx, &[]));
        assert!(tracker.record(
            "SELECT * FROM users WHERE token = $1",
            Duration::from_millis(80),
            ctx,
            &[("api_token", "tok_live_secret"), ("rows", "100")],
        ));
        assert!(tracker.record(
            "SELECT count(*) FROM orders",
            Duration::from_millis(120),
            ctx,
            &[],
        ));
        assert!(tracker.record(
            "SELECT count(*) FROM events",
            Duration::from_millis(200),
            ctx,
            &[],
        ));

        assert_eq!(tracker.total_recorded(), 3);
        let records = tracker.records();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].sql, "SELECT count(*) FROM orders");
        assert_eq!(records[1].sql, "SELECT count(*) FROM events");

        // Verify redaction works directly on recorded fields too.
        let single = SlowQueryTracker::new(Duration::from_millis(1), 4);
        single.record(
            "SELECT 1",
            Duration::from_millis(5),
            ctx,
            &[("password", "pw123"), ("user", "bob")],
        );
        assert_eq!(
            single.records()[0].fields,
            vec![
                ("password".to_string(), REDACTED.to_string()),
                ("user".to_string(), "bob".to_string()),
            ]
        );
    }
}
