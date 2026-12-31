//! Deterministic hash index for O(1) equality point lookups.

use std::sync::RwLock;

use scrudb_common::{DbError, Result};
use scrudb_storage::{Datum, RowId};

use crate::key::{EncodedKey, KeyEncoder};

/// FNV-1a 64-bit offset basis.
const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
/// FNV-1a 64-bit prime.
const FNV_PRIME: u64 = 0x0100_0000_01b3;
/// Default initial number of hash buckets (must be a power of two).
const DEFAULT_INITIAL_BUCKETS: usize = 64;
/// Load factor threshold triggering bucket doubling.
const MAX_LOAD_FACTOR_NUM: usize = 3;
const MAX_LOAD_FACTOR_DEN: usize = 4;

/// Computes a deterministic 64-bit FNV-1a hash of `bytes`.
pub fn deterministic_hash(bytes: &[u8]) -> u64 {
    let mut hash = FNV_OFFSET_BASIS;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

type Bucket = Vec<(EncodedKey, Vec<RowId>)>;

struct HashInner {
    buckets: Vec<Bucket>,
    key_count: usize,
    entry_count: usize,
}

impl HashInner {
    fn new(bucket_count: usize) -> Self {
        let cap = bucket_count.max(8).next_power_of_two();
        Self {
            buckets: (0..cap).map(|_| Vec::new()).collect(),
            key_count: 0,
            entry_count: 0,
        }
    }

    fn bucket_index(&self, key: &EncodedKey) -> usize {
        let h = deterministic_hash(key.as_bytes());
        (h as usize) & (self.buckets.len() - 1)
    }

    fn maybe_rehash(&mut self) {
        if self.key_count * MAX_LOAD_FACTOR_DEN <= self.buckets.len() * MAX_LOAD_FACTOR_NUM {
            return;
        }
        let new_len = self.buckets.len() * 2;
        let mut new_buckets: Vec<Bucket> = (0..new_len).map(|_| Vec::new()).collect();
        let mask = new_len - 1;
        for bucket in self.buckets.drain(..) {
            for (k, v) in bucket {
                let idx = (deterministic_hash(k.as_bytes()) as usize) & mask;
                new_buckets[idx].push((k, v));
            }
        }
        self.buckets = new_buckets;
    }
}

/// Thread-safe hash index providing O(1) average-case equality lookups.
///
/// Uses deterministic FNV-1a hashing and separate chaining with automatic
/// power-of-two bucket resizing.
pub struct HashIndex {
    encoder: KeyEncoder,
    unique: bool,
    inner: RwLock<HashInner>,
}

impl HashIndex {
    /// Creates a new [`HashIndex`] with default initial capacity.
    pub fn new(encoder: KeyEncoder, unique: bool) -> Self {
        Self::with_capacity(encoder, unique, DEFAULT_INITIAL_BUCKETS)
    }

    /// Creates a new [`HashIndex`] with at least `initial_buckets` buckets.
    pub fn with_capacity(encoder: KeyEncoder, unique: bool, initial_buckets: usize) -> Self {
        Self {
            encoder,
            unique,
            inner: RwLock::new(HashInner::new(initial_buckets)),
        }
    }

    /// Returns whether this index enforces uniqueness on non-null keys.
    pub fn is_unique(&self) -> bool {
        self.unique
    }

    /// Inserts a `(key_values, row_id)` mapping into the index.
    ///
    /// Returns [`scrudb_common::SqlState::UNIQUE_VIOLATION`] if `unique` is set
    /// and an identical non-null key already exists.
    pub fn insert(&self, key_values: &[Datum], row_id: RowId) -> Result<()> {
        let encoded = self.encoder.encode(key_values)?;
        let has_null = KeyEncoder::has_null(key_values);

        let mut inner = self
            .inner
            .write()
            .map_err(|_| DbError::internal("hash index lock poisoned"))?;
        inner.maybe_rehash();
        let idx = inner.bucket_index(&encoded);

        if let Some((_, rows)) = inner.buckets[idx].iter_mut().find(|(k, _)| *k == encoded) {
            if self.unique && !has_null {
                return Err(DbError::unique_violation(
                    "duplicate key value violates unique hash index constraint",
                ));
            }
            rows.push(row_id);
            inner.entry_count += 1;
        } else {
            inner.buckets[idx].push((encoded, vec![row_id]));
            inner.key_count += 1;
            inner.entry_count += 1;
        }
        Ok(())
    }

    /// Looks up all [`RowId`]s matching `key_values` exactly.
    pub fn get(&self, key_values: &[Datum]) -> Result<Vec<RowId>> {
        let encoded = self.encoder.encode(key_values)?;
        let inner = self
            .inner
            .read()
            .map_err(|_| DbError::internal("hash index lock poisoned"))?;
        let idx = inner.bucket_index(&encoded);
        Ok(inner.buckets[idx]
            .iter()
            .find(|(k, _)| *k == encoded)
            .map(|(_, rows)| rows.clone())
            .unwrap_or_default())
    }

    /// Removes the `(key_values, row_id)` mapping from the index.
    ///
    /// Returns `true` if the entry was found and removed.
    pub fn delete(&self, key_values: &[Datum], row_id: RowId) -> Result<bool> {
        let encoded = self.encoder.encode(key_values)?;
        let mut inner = self
            .inner
            .write()
            .map_err(|_| DbError::internal("hash index lock poisoned"))?;
        let idx = inner.bucket_index(&encoded);
        let mut removed = false;
        let mut removed_key = false;
        {
            let bucket = &mut inner.buckets[idx];
            if let Some(pos) = bucket.iter().position(|(k, _)| *k == encoded) {
                let rows = &mut bucket[pos].1;
                if let Some(rpos) = rows.iter().position(|r| *r == row_id) {
                    rows.swap_remove(rpos);
                    removed = true;
                    if rows.is_empty() {
                        bucket.swap_remove(pos);
                        removed_key = true;
                    }
                }
            }
        }
        if removed {
            inner.entry_count -= 1;
            if removed_key {
                inner.key_count -= 1;
            }
        }
        Ok(removed)
    }

    /// Returns the total number of `(key, row_id)` entries stored.
    pub fn len(&self) -> usize {
        self.inner.read().map(|i| i.entry_count).unwrap_or(0)
    }

    /// Returns `true` if the index contains no entries.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the current number of hash buckets.
    pub fn bucket_count(&self) -> usize {
        self.inner.read().map(|i| i.buckets.len()).unwrap_or(0)
    }
}
