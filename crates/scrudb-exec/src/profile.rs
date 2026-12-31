//! Operator execution statistics and profiling support for `EXPLAIN ANALYZE`.

use std::fmt::Write;
use std::time::Duration;

/// Per-operator execution telemetry collected during query execution.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OperatorStats {
    /// Human-readable physical operator name (e.g. `SeqScanExec`, `HashJoinExec`).
    pub operator: String,
    /// Total wall-clock time spent in this operator in nanoseconds.
    pub elapsed_ns: u64,
    /// Number of input rows consumed from children or storage.
    pub rows_in: usize,
    /// Number of output rows emitted by this operator.
    pub rows_out: usize,
    /// Number of columnar batches emitted by this operator.
    pub batches: usize,
    /// Total bytes spilled to temporary files during execution.
    pub spill_bytes: u64,
    /// Profiling statistics for child operators.
    pub children: Vec<OperatorStats>,
}

impl OperatorStats {
    /// Creates a new zeroed [`OperatorStats`] entry for `operator`.
    pub fn new(operator: impl Into<String>) -> Self {
        Self {
            operator: operator.into(),
            ..Self::default()
        }
    }

    /// Adds `rows` to the input row counter.
    pub fn record_input(&mut self, rows: usize) {
        self.rows_in += rows;
    }

    /// Adds `rows` and `batch_count` to the output counters.
    pub fn record_output(&mut self, rows: usize, batch_count: usize) {
        self.rows_out += rows;
        self.batches += batch_count;
    }

    /// Adds `bytes` to the disk spill counter.
    pub fn record_spill(&mut self, bytes: u64) {
        self.spill_bytes += bytes;
    }

    /// Accumulates elapsed wall-clock duration.
    pub fn record_elapsed(&mut self, elapsed: Duration) {
        self.elapsed_ns += elapsed.as_nanos() as u64;
    }

    /// Appends child operator statistics.
    pub fn add_child(&mut self, child: OperatorStats) {
        self.children.push(child);
    }

    /// Formats the stats tree as a human-readable `EXPLAIN ANALYZE` report.
    pub fn format_explain_analyze(&self) -> String {
        let mut out = String::new();
        self.format_node(&mut out, 0);
        out
    }

    fn format_node(&self, out: &mut String, depth: usize) {
        let indent = "  ".repeat(depth);
        let ms = self.elapsed_ns as f64 / 1_000_000.0;
        let _ = writeln!(
            out,
            "{indent}{} (time={ms:.3}ms, rows_in={}, rows_out={}, batches={}, spill_bytes={})",
            self.operator, self.rows_in, self.rows_out, self.batches, self.spill_bytes
        );
        for child in &self.children {
            child.format_node(out, depth + 1);
        }
    }
}
