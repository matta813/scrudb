//! Memory budget tracking ([`scrudb_common::MemoryTracker`]) and external temp-file spill
//! support for large sorts.

use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use scrudb_common::{DbError, MemoryGuard, MemoryStats, MemoryTracker, Result};
use scrudb_planner::{BoundSortKey, OutputColumn};

use crate::batch::{DataChunk, ScalarValue, cmp_scalar};
use crate::expr::eval_scalar;

static SPILL_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Wrapper around [`MemoryTracker`] exposing operator-level budget helpers.
#[derive(Clone, Debug)]
pub struct MemoryBudget {
    tracker: MemoryTracker,
}

impl MemoryBudget {
    /// Creates a new memory budget limited to `limit_bytes`.
    pub fn new(limit_bytes: usize) -> Self {
        Self {
            tracker: MemoryTracker::new(limit_bytes),
        }
    }

    /// Wraps an existing [`MemoryTracker`].
    pub fn from_tracker(tracker: MemoryTracker) -> Self {
        Self { tracker }
    }

    /// Attempts to reserve `bytes` from the shared tracker.
    pub fn try_reserve(&self, bytes: usize) -> Result<MemoryGuard> {
        self.tracker.try_reserve(bytes)
    }

    /// Returns a point-in-time snapshot of budget usage.
    pub fn stats(&self) -> MemoryStats {
        self.tracker.stats()
    }

    /// Returns the underlying [`MemoryTracker`].
    pub fn tracker(&self) -> &MemoryTracker {
        &self.tracker
    }
}

/// A temporary sorted run stored on disk, automatically deleted on [`Drop`].
#[derive(Debug)]
pub struct SpillRun {
    path: PathBuf,
    bytes: u64,
    row_count: usize,
}

impl SpillRun {
    /// Writes `rows` to a newly allocated temp file in `std::env::temp_dir()`.
    pub fn write(rows: &[Vec<ScalarValue>]) -> Result<Self> {
        let id = SPILL_COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("scrudb_spill_{pid}_{id}.run"));
        let file = File::create(&path)
            .map_err(|e| DbError::io_error(format!("failed to create spill file: {e}")))?;
        let mut writer = BufWriter::new(file);
        let mut bytes: u64 = 0;

        for row in rows {
            bytes += write_row(&mut writer, row)?;
        }
        writer
            .flush()
            .map_err(|e| DbError::io_error(format!("failed to flush spill file: {e}")))?;

        Ok(Self {
            path,
            bytes,
            row_count: rows.len(),
        })
    }

    /// Total number of serialized bytes written to disk.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Number of rows stored in this run.
    pub fn row_count(&self) -> usize {
        self.row_count
    }

    fn open_reader(&self) -> Result<SpillRunReader> {
        let file = File::open(&self.path)
            .map_err(|e| DbError::io_error(format!("failed to open spill file: {e}")))?;
        Ok(SpillRunReader {
            reader: BufReader::new(file),
        })
    }
}

impl Drop for SpillRun {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

struct SpillRunReader {
    reader: BufReader<File>,
}

impl SpillRunReader {
    fn next_row(&mut self) -> Result<Option<Vec<ScalarValue>>> {
        read_row(&mut self.reader)
    }
}

fn write_row<W: Write>(w: &mut W, row: &[ScalarValue]) -> Result<u64> {
    let col_count = row.len() as u32;
    w.write_all(&col_count.to_le_bytes())
        .map_err(|e| DbError::io_error(format!("spill write failed: {e}")))?;
    let mut written: u64 = 4;
    for val in row {
        written += write_scalar(w, val)?;
    }
    Ok(written)
}

fn write_scalar<W: Write>(w: &mut W, val: &ScalarValue) -> Result<u64> {
    let mut write_all = |bytes: &[u8]| -> Result<u64> {
        w.write_all(bytes)
            .map_err(|e| DbError::io_error(format!("spill write failed: {e}")))?;
        Ok(bytes.len() as u64)
    };
    match val {
        ScalarValue::Null => write_all(&[0u8]),
        ScalarValue::Bool(b) => Ok(write_all(&[1u8])? + write_all(&[u8::from(*b)])?),
        ScalarValue::Int64(i) => Ok(write_all(&[2u8])? + write_all(&i.to_le_bytes())?),
        ScalarValue::Float64(f) => Ok(write_all(&[3u8])? + write_all(&f.to_le_bytes())?),
        ScalarValue::Text(s) => {
            let b = s.as_bytes();
            Ok(write_all(&[4u8])? + write_all(&(b.len() as u32).to_le_bytes())? + write_all(b)?)
        }
        ScalarValue::Bytes(b) => {
            Ok(write_all(&[5u8])? + write_all(&(b.len() as u32).to_le_bytes())? + write_all(b)?)
        }
    }
}

fn read_row<R: Read>(r: &mut R) -> Result<Option<Vec<ScalarValue>>> {
    let mut len_buf = [0u8; 4];
    match r.read_exact(&mut len_buf) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(DbError::io_error(format!("spill read failed: {e}"))),
    }
    let col_count = u32::from_le_bytes(len_buf) as usize;
    let mut row = Vec::with_capacity(col_count);
    for _ in 0..col_count {
        row.push(read_scalar(r)?);
    }
    Ok(Some(row))
}

fn read_scalar<R: Read>(r: &mut R) -> Result<ScalarValue> {
    let mut tag = [0u8; 1];
    r.read_exact(&mut tag)
        .map_err(|e| DbError::io_error(format!("spill read tag failed: {e}")))?;
    match tag[0] {
        0 => Ok(ScalarValue::Null),
        1 => {
            let mut b = [0u8; 1];
            r.read_exact(&mut b)
                .map_err(|e| DbError::io_error(format!("spill read bool failed: {e}")))?;
            Ok(ScalarValue::Bool(b[0] != 0))
        }
        2 => {
            let mut b = [0u8; 8];
            r.read_exact(&mut b)
                .map_err(|e| DbError::io_error(format!("spill read i64 failed: {e}")))?;
            Ok(ScalarValue::Int64(i64::from_le_bytes(b)))
        }
        3 => {
            let mut b = [0u8; 8];
            r.read_exact(&mut b)
                .map_err(|e| DbError::io_error(format!("spill read f64 failed: {e}")))?;
            Ok(ScalarValue::Float64(f64::from_le_bytes(b)))
        }
        4 => {
            let mut len_buf = [0u8; 4];
            r.read_exact(&mut len_buf)
                .map_err(|e| DbError::io_error(format!("spill read str len failed: {e}")))?;
            let len = u32::from_le_bytes(len_buf) as usize;
            let mut buf = vec![0u8; len];
            r.read_exact(&mut buf)
                .map_err(|e| DbError::io_error(format!("spill read str failed: {e}")))?;
            let s = String::from_utf8(buf)
                .map_err(|e| DbError::data_corrupted(format!("invalid UTF-8 in spill: {e}")))?;
            Ok(ScalarValue::Text(s))
        }
        5 => {
            let mut len_buf = [0u8; 4];
            r.read_exact(&mut len_buf)
                .map_err(|e| DbError::io_error(format!("spill read bytes len failed: {e}")))?;
            let len = u32::from_le_bytes(len_buf) as usize;
            let mut buf = vec![0u8; len];
            r.read_exact(&mut buf)
                .map_err(|e| DbError::io_error(format!("spill read bytes failed: {e}")))?;
            Ok(ScalarValue::Bytes(buf))
        }
        other => Err(DbError::data_corrupted(format!(
            "unknown spill scalar tag {other}"
        ))),
    }
}

/// Evaluates sort keys for a single row.
pub(crate) fn compute_sort_keys(
    schema: &[OutputColumn],
    order_by: &[BoundSortKey],
    row: &[ScalarValue],
) -> Result<Vec<ScalarValue>> {
    let mut keys = Vec::with_capacity(order_by.len());
    for key in order_by {
        keys.push(eval_scalar(&key.expr, schema, row)?);
    }
    Ok(keys)
}

/// Compares two precomputed sort key vectors according to `order_by`.
pub(crate) fn compare_sort_keys(
    a: &[ScalarValue],
    b: &[ScalarValue],
    order_by: &[BoundSortKey],
) -> Ordering {
    for (idx, spec) in order_by.iter().enumerate() {
        let ord = match (a[idx].is_null(), b[idx].is_null()) {
            (true, true) => Ordering::Equal,
            (true, false) => {
                if spec.nulls_first {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            }
            (false, true) => {
                if spec.nulls_first {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            }
            (false, false) => {
                let raw = cmp_scalar(&a[idx], &b[idx], spec.nulls_first);
                if spec.asc { raw } else { raw.reverse() }
            }
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    Ordering::Equal
}

struct HeapItem {
    keys: Vec<ScalarValue>,
    order_by: Vec<BoundSortKey>,
    run_idx: usize,
    row: Vec<ScalarValue>,
}

impl PartialEq for HeapItem {
    fn eq(&self, other: &Self) -> bool {
        compare_sort_keys(&self.keys, &other.keys, &self.order_by) == Ordering::Equal
    }
}

impl Eq for HeapItem {}

impl PartialOrd for HeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HeapItem {
    fn cmp(&self, other: &Self) -> Ordering {
        compare_sort_keys(&self.keys, &other.keys, &self.order_by)
    }
}

/// External merge sorter integrated with [`MemoryTracker`].
///
/// Tracks the estimated memory used by buffered rows; when the budget would be exceeded, the
/// current buffer is sorted and spilled to a temporary [`SpillRun`]. On [`Self::finish`], all
/// spilled runs and remaining in-memory rows are k-way merged into a sorted [`DataChunk`].
pub struct ExternalSorter {
    schema: Vec<OutputColumn>,
    order_by: Vec<BoundSortKey>,
    tracker: Option<MemoryTracker>,
    guards: Vec<MemoryGuard>,
    buffer: Vec<Vec<ScalarValue>>,
    runs: Vec<SpillRun>,
    spill_bytes: u64,
}

impl ExternalSorter {
    /// Creates a new [`ExternalSorter`].
    pub fn new(
        schema: Vec<OutputColumn>,
        order_by: Vec<BoundSortKey>,
        tracker: Option<MemoryTracker>,
    ) -> Self {
        Self {
            schema,
            order_by,
            tracker,
            guards: Vec::new(),
            buffer: Vec::new(),
            runs: Vec::new(),
            spill_bytes: 0,
        }
    }

    /// Pushes a single row into the sorter, spilling if the memory budget is exceeded.
    pub fn push_row(&mut self, row: Vec<ScalarValue>) -> Result<()> {
        let est: usize = row.iter().map(ScalarValue::estimated_bytes).sum::<usize>() + 24;
        if let Some(tracker) = self.tracker.clone() {
            match tracker.try_reserve(est) {
                Ok(guard) => self.guards.push(guard),
                Err(_) => {
                    if !self.buffer.is_empty() {
                        self.spill_buffer()?;
                    }
                    // Best-effort reservation after spilling; if a single row exceeds the whole
                    // budget we still allow it to proceed and spill immediately if needed.
                    if let Ok(guard) = tracker.try_reserve(est) {
                        self.guards.push(guard);
                    }
                }
            }
        }
        self.buffer.push(row);
        Ok(())
    }

    fn spill_buffer(&mut self) -> Result<()> {
        sort_rows_in_place(&mut self.buffer, &self.schema, &self.order_by)?;
        let run = SpillRun::write(&self.buffer)?;
        self.spill_bytes += run.bytes();
        self.runs.push(run);
        self.buffer.clear();
        self.guards.clear();
        Ok(())
    }

    /// Finishes sorting and returns the sorted [`DataChunk`] plus total bytes spilled to disk.
    pub fn finish(mut self) -> Result<(DataChunk, u64)> {
        if self.runs.is_empty() {
            sort_rows_in_place(&mut self.buffer, &self.schema, &self.order_by)?;
            let chunk = DataChunk::from_rows(&self.schema, &self.buffer)?;
            self.buffer.clear();
            self.guards.clear();
            return Ok((chunk, self.spill_bytes));
        }

        if !self.buffer.is_empty() {
            self.spill_buffer()?;
        }

        let mut readers = Vec::with_capacity(self.runs.len());
        let mut heap: BinaryHeap<Reverse<HeapItem>> = BinaryHeap::new();

        for (run_idx, run) in self.runs.iter().enumerate() {
            let mut reader = run.open_reader()?;
            if let Some(row) = reader.next_row()? {
                let keys = compute_sort_keys(&self.schema, &self.order_by, &row)?;
                heap.push(Reverse(HeapItem {
                    keys,
                    order_by: self.order_by.clone(),
                    run_idx,
                    row,
                }));
            }
            readers.push(reader);
        }

        let mut merged = Vec::new();
        while let Some(Reverse(item)) = heap.pop() {
            let run_idx = item.run_idx;
            merged.push(item.row);
            if let Some(next_row) = readers[run_idx].next_row()? {
                let keys = compute_sort_keys(&self.schema, &self.order_by, &next_row)?;
                heap.push(Reverse(HeapItem {
                    keys,
                    order_by: self.order_by.clone(),
                    run_idx,
                    row: next_row,
                }));
            }
        }

        let chunk = DataChunk::from_rows(&self.schema, &merged)?;
        Ok((chunk, self.spill_bytes))
    }
}

/// Sorts a row buffer in memory using `order_by` keys.
pub(crate) fn sort_rows_in_place(
    rows: &mut [Vec<ScalarValue>],
    schema: &[OutputColumn],
    order_by: &[BoundSortKey],
) -> Result<()> {
    if rows.len() <= 1 || order_by.is_empty() {
        return Ok(());
    }
    let mut keyed: Vec<(Vec<ScalarValue>, Vec<ScalarValue>)> = Vec::with_capacity(rows.len());
    for row in rows.iter() {
        let keys = compute_sort_keys(schema, order_by, row)?;
        keyed.push((keys, row.clone()));
    }
    keyed.sort_by(|a, b| compare_sort_keys(&a.0, &b.0, order_by));
    for (dst, (_, src)) in rows.iter_mut().zip(keyed) {
        *dst = src;
    }
    Ok(())
}
