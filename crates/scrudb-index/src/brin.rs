//! Block Range Index (BRIN) storing per-range min/max/null summaries.

use std::collections::BTreeMap;
use std::ops::Bound;

use scrudb_common::{DbError, Result};
use scrudb_storage::{Datum, PageId};

use crate::key::{EncodedKey, KeyEncoder};

/// Summary metadata covering a contiguous range of heap pages.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BrinSummary {
    /// First page identifier in this range (inclusive).
    pub start_page: PageId,
    /// Last page identifier in this range (inclusive).
    pub end_page: PageId,
    /// Minimum non-null encoded key observed in this range.
    pub min_key: Option<EncodedKey>,
    /// Maximum non-null encoded key observed in this range.
    pub max_key: Option<EncodedKey>,
    /// Whether at least one `NULL` value exists in this range.
    pub has_nulls: bool,
    /// Whether every observed value in this range is `NULL`.
    pub all_nulls: bool,
    /// Total number of tuples summarized in this range.
    pub tuple_count: u64,
}

impl BrinSummary {
    fn new(start_page: PageId, end_page: PageId) -> Self {
        Self {
            start_page,
            end_page,
            min_key: None,
            max_key: None,
            has_nulls: false,
            all_nulls: true,
            tuple_count: 0,
        }
    }

    fn record_null(&mut self) {
        self.has_nulls = true;
        self.tuple_count += 1;
    }

    fn record_key(&mut self, key: EncodedKey) {
        self.all_nulls = false;
        self.tuple_count += 1;
        match &self.min_key {
            Some(cur) if key >= *cur => {}
            _ => self.min_key = Some(key.clone()),
        }
        match &self.max_key {
            Some(cur) if key <= *cur => {}
            _ => self.max_key = Some(key),
        }
    }

    /// Returns `true` if this range's `[min_key, max_key]` overlaps `[start, end]`.
    fn overlaps(&self, start: &Bound<EncodedKey>, end: &Bound<EncodedKey>) -> bool {
        let (Some(min_k), Some(max_k)) = (&self.min_key, &self.max_key) else {
            return false;
        };

        let left_ok = match start {
            Bound::Unbounded => true,
            Bound::Included(s) => max_k >= s,
            Bound::Excluded(s) => max_k > s,
        };
        let right_ok = match end {
            Bound::Unbounded => true,
            Bound::Included(e) => min_k <= e,
            Bound::Excluded(e) => min_k < e,
        };
        left_ok && right_ok
    }
}

/// Block-range index summarizing min/max keys and null presence per page block.
///
/// Designed for large append-mostly or physically correlated tables where a tiny
/// summary lets scans skip irrelevant page ranges entirely.
#[derive(Clone, Debug)]
pub struct BrinIndex {
    encoder: KeyEncoder,
    pages_per_range: u32,
    ranges: BTreeMap<u32, BrinSummary>,
}

impl BrinIndex {
    /// Creates a new [`BrinIndex`] summarizing blocks of `pages_per_range` pages.
    pub fn new(encoder: KeyEncoder, pages_per_range: u32) -> Result<Self> {
        if pages_per_range == 0 {
            return Err(DbError::config_error("BRIN pages_per_range must be >= 1"));
        }
        Ok(Self {
            encoder,
            pages_per_range,
            ranges: BTreeMap::new(),
        })
    }

    /// Returns the number of pages covered by each summary block.
    pub fn pages_per_range(&self) -> u32 {
        self.pages_per_range
    }

    /// Returns the number of initialized summary ranges.
    pub fn range_count(&self) -> usize {
        self.ranges.len()
    }

    /// Updates the summary for `page_id` with a single-column value.
    pub fn update(&mut self, page_id: PageId, value: &Datum) -> Result<()> {
        self.update_composite(page_id, std::slice::from_ref(value))
    }

    /// Updates the summary for `page_id` with a composite key value.
    pub fn update_composite(&mut self, page_id: PageId, values: &[Datum]) -> Result<()> {
        let range_id = page_id / self.pages_per_range;
        let start_page = range_id * self.pages_per_range;
        let end_page = start_page.saturating_add(self.pages_per_range - 1);
        let summary = self
            .ranges
            .entry(range_id)
            .or_insert_with(|| BrinSummary::new(start_page, end_page));

        if KeyEncoder::has_null(values) && values.iter().all(|v| matches!(v, Datum::Null)) {
            summary.record_null();
        } else {
            if KeyEncoder::has_null(values) {
                summary.has_nulls = true;
            }
            let encoded = self.encoder.encode(values)?;
            summary.record_key(encoded);
        }
        Ok(())
    }

    /// Returns all `(start_page, end_page)` ranges that may contain values matching `value`.
    pub fn candidate_ranges_eq(&self, value: &[Datum]) -> Result<Vec<(PageId, PageId)>> {
        if values_all_null(value) {
            return Ok(self.candidate_ranges_null());
        }
        self.candidate_ranges(Bound::Included(value), Bound::Included(value))
    }

    /// Returns all `(start_page, end_page)` ranges that may contain values in `[start, end]`.
    pub fn candidate_ranges(
        &self,
        start: Bound<&[Datum]>,
        end: Bound<&[Datum]>,
    ) -> Result<Vec<(PageId, PageId)>> {
        let start_enc = encode_bound(&self.encoder, start)?;
        let end_enc = encode_bound(&self.encoder, end)?;
        Ok(self
            .ranges
            .values()
            .filter(|s| s.overlaps(&start_enc, &end_enc))
            .map(|s| (s.start_page, s.end_page))
            .collect())
    }

    /// Returns all `(start_page, end_page)` ranges that contain at least one `NULL`.
    pub fn candidate_ranges_null(&self) -> Vec<(PageId, PageId)> {
        self.ranges
            .values()
            .filter(|s| s.has_nulls)
            .map(|s| (s.start_page, s.end_page))
            .collect()
    }

    /// Returns references to all summaries in ascending page-range order.
    pub fn summaries(&self) -> Vec<&BrinSummary> {
        self.ranges.values().collect()
    }
}

fn values_all_null(values: &[Datum]) -> bool {
    !values.is_empty() && values.iter().all(|v| matches!(v, Datum::Null))
}

fn encode_bound(encoder: &KeyEncoder, bound: Bound<&[Datum]>) -> Result<Bound<EncodedKey>> {
    match bound {
        Bound::Unbounded => Ok(Bound::Unbounded),
        Bound::Included(v) => Ok(Bound::Included(encoder.encode(v)?)),
        Bound::Excluded(v) => Ok(Bound::Excluded(encoder.encode(v)?)),
    }
}
