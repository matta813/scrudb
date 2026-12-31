//! Morsel-driven parallel scan and aggregation helpers using [`std::thread::scope`].

use scrudb_common::{DbError, Result};
use scrudb_planner::BoundExpr;

use crate::batch::{ColumnData, DataChunk};
use crate::expr::eval_predicate;

/// Executes a morsel-driven parallel `SUM` over an integer column in `chunk`.
///
/// Splits the materialized chunk into contiguous morsels of at most `morsel_size` rows and
/// processes them across up to `num_threads` scoped worker threads.
pub fn parallel_morsel_sum(
    chunk: &DataChunk,
    col_idx: usize,
    num_threads: usize,
    morsel_size: usize,
) -> Result<i64> {
    let dense = chunk.materialize();
    let col = dense.column(col_idx).ok_or_else(|| {
        DbError::undefined_column(format!("column index {col_idx} out of bounds"))
    })?;
    let total_rows = dense.num_rows();
    if total_rows == 0 {
        return Ok(0);
    }

    let values = match &col.data {
        ColumnData::Int64(v) => v,
        ColumnData::Null(_) => return Ok(0),
        other => {
            return Err(DbError::invalid_input(format!(
                "parallel_morsel_sum requires Int64 column, got {other:?}"
            )));
        }
    };

    let threads = num_threads.max(1);
    let step = morsel_size.max(1);
    let morsels: Vec<(usize, usize)> = (0..total_rows)
        .step_by(step)
        .map(|start| (start, (start + step).min(total_rows)))
        .collect();

    let chunk_size = morsels.len().div_ceil(threads).max(1);
    let validity = &col.validity;

    let partial_sums: Vec<i64> = std::thread::scope(|s| {
        let handles: Vec<_> = morsels
            .chunks(chunk_size)
            .map(|assigned| {
                s.spawn(move || {
                    let mut acc: i64 = 0;
                    for &(start, end) in assigned {
                        for (idx, &val) in values.iter().enumerate().take(end).skip(start) {
                            if validity.is_valid(idx) {
                                acc = acc.wrapping_add(val);
                            }
                        }
                    }
                    acc
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap_or(0)).collect()
    });

    Ok(partial_sums.into_iter().fold(0_i64, i64::wrapping_add))
}

/// Evaluates `predicate` across morsels of `chunk` in parallel and returns the total matching row
/// count.
pub fn parallel_morsel_filter_count(
    chunk: &DataChunk,
    predicate: &BoundExpr,
    num_threads: usize,
    morsel_size: usize,
) -> Result<usize> {
    let batches = chunk.split_batches(morsel_size.max(1));
    if batches.is_empty() {
        return Ok(0);
    }

    let threads = num_threads.max(1);
    let per_thread = batches.len().div_ceil(threads).max(1);

    let results: Vec<Result<usize>> = std::thread::scope(|s| {
        let handles: Vec<_> = batches
            .chunks(per_thread)
            .map(|assigned| {
                s.spawn(move || -> Result<usize> {
                    let mut count = 0;
                    for batch in assigned {
                        let sel = eval_predicate(predicate, batch)?;
                        count += sel.len();
                    }
                    Ok(count)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err(DbError::internal("parallel worker panicked")))
            })
            .collect()
    });

    let mut total = 0;
    for r in results {
        total += r?;
    }
    Ok(total)
}

/// Generic morsel-driven parallel map-reduce over `chunk` using [`std::thread::scope`].
pub fn parallel_morsel_map_reduce<T, F, R>(
    chunk: &DataChunk,
    num_threads: usize,
    morsel_size: usize,
    map: F,
    reduce: R,
) -> T
where
    T: Default + Send,
    F: Fn(&DataChunk) -> T + Sync,
    R: Fn(T, T) -> T + Sync,
{
    let batches = chunk.split_batches(morsel_size.max(1));
    if batches.is_empty() {
        return T::default();
    }

    let threads = num_threads.max(1);
    let per_thread = batches.len().div_ceil(threads).max(1);
    let map_ref = &map;
    let reduce_ref = &reduce;

    let partials: Vec<T> = std::thread::scope(|s| {
        let handles: Vec<_> = batches
            .chunks(per_thread)
            .map(|assigned| {
                s.spawn(move || {
                    let mut acc = T::default();
                    for batch in assigned {
                        let local = map_ref(batch);
                        acc = reduce_ref(acc, local);
                    }
                    acc
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or_default())
            .collect()
    });

    partials.into_iter().fold(T::default(), reduce)
}
