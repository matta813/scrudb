//! Concurrent B+Tree / B-Link-style ordered index with covering payloads,
//! uniqueness enforcement, integrity checking, and online rebuild.

use std::collections::HashSet;
use std::ops::Bound;
use std::sync::RwLock;

use scrudb_common::{DbError, Result};
use scrudb_storage::{Datum, RowId};

use crate::key::{EncodedKey, KeyEncoder};

/// Default maximum number of keys per B+Tree node.
pub const DEFAULT_BTREE_ORDER: usize = 32;

/// Minimum allowed B+Tree order.
const MIN_BTREE_ORDER: usize = 4;

type NodeId = usize;

/// Leaf payload stored alongside an indexed key.
#[derive(Clone, Debug, PartialEq)]
pub struct IndexEntry {
    /// Physical row locator in the heap table.
    pub row_id: RowId,
    /// Optional covering `INCLUDE` column values stored inline in the index leaf.
    pub include_cols: Vec<Datum>,
}

/// Configuration for a [`BTreeIndex`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BTreeConfig {
    /// Order-preserving encoder for indexed key columns.
    pub encoder: KeyEncoder,
    /// Enforce uniqueness across non-null keys (returns `SqlState::UNIQUE_VIOLATION`).
    pub unique: bool,
    /// Maximum number of distinct keys held per node before splitting.
    pub order: usize,
    /// Marks this index as a partial index filtered by a caller-supplied predicate.
    pub partial: bool,
    /// Expected number of covering `INCLUDE` columns per entry.
    pub include_col_count: usize,
}

impl BTreeConfig {
    /// Creates a standard non-unique ascending single-column configuration.
    pub fn single_asc() -> Self {
        Self {
            encoder: KeyEncoder::asc(1),
            unique: false,
            order: DEFAULT_BTREE_ORDER,
            partial: false,
            include_col_count: 0,
        }
    }

    /// Creates a configuration with the given encoder and uniqueness flag.
    pub fn new(encoder: KeyEncoder, unique: bool) -> Self {
        Self {
            encoder,
            unique,
            order: DEFAULT_BTREE_ORDER,
            partial: false,
            include_col_count: 0,
        }
    }
}

/// Summary produced by [`BTreeIndex::check_integrity`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IntegrityReport {
    /// Number of leaf nodes verified.
    pub leaf_count: usize,
    /// Number of internal nodes verified.
    pub internal_count: usize,
    /// Tree height (0 for a single-leaf root).
    pub height: usize,
    /// Total number of [`IndexEntry`] values across all leaves.
    pub entry_count: usize,
    /// Total number of distinct keys across all leaves.
    pub key_count: usize,
}

#[derive(Clone, Debug)]
struct KeySlot {
    key: EncodedKey,
    has_null: bool,
    entries: Vec<IndexEntry>,
}

#[derive(Clone, Debug)]
enum Node {
    Internal {
        keys: Vec<EncodedKey>,
        children: Vec<NodeId>,
        high_key: Option<EncodedKey>,
    },
    Leaf {
        slots: Vec<KeySlot>,
        next: Option<NodeId>,
        high_key: Option<EncodedKey>,
    },
}

struct SplitResult {
    separator: EncodedKey,
    right_id: NodeId,
}

struct BTreeInner {
    order: usize,
    nodes: Vec<Node>,
    root: NodeId,
    first_leaf: NodeId,
    height: usize,
    entry_count: usize,
}

impl BTreeInner {
    fn new(order: usize) -> Self {
        let clamped = order.max(MIN_BTREE_ORDER);
        let root_node = Node::Leaf {
            slots: Vec::new(),
            next: None,
            high_key: None,
        };
        Self {
            order: clamped,
            nodes: vec![root_node],
            root: 0,
            first_leaf: 0,
            height: 0,
            entry_count: 0,
        }
    }

    fn find_leaf(&self, key: &EncodedKey) -> NodeId {
        let mut curr = self.root;
        loop {
            match &self.nodes[curr] {
                Node::Leaf { .. } => return curr,
                Node::Internal { keys, children, .. } => {
                    let idx = match keys.binary_search(key) {
                        Ok(i) => i + 1,
                        Err(i) => i,
                    };
                    curr = children[idx];
                }
            }
        }
    }

    fn insert(
        &mut self,
        key: EncodedKey,
        has_null: bool,
        entry: IndexEntry,
        unique: bool,
    ) -> Result<()> {
        let maybe_split = self.insert_recursive(self.root, key, has_null, entry, unique)?;
        if let Some(split) = maybe_split {
            let old_root = self.root;
            let new_root = Node::Internal {
                keys: vec![split.separator],
                children: vec![old_root, split.right_id],
                high_key: None,
            };
            let new_root_id = self.nodes.len();
            self.nodes.push(new_root);
            self.root = new_root_id;
            self.height += 1;
        }
        Ok(())
    }

    fn insert_recursive(
        &mut self,
        node_id: NodeId,
        key: EncodedKey,
        has_null: bool,
        entry: IndexEntry,
        unique: bool,
    ) -> Result<Option<SplitResult>> {
        let is_leaf = matches!(self.nodes[node_id], Node::Leaf { .. });
        if is_leaf {
            let needs_split = match &mut self.nodes[node_id] {
                Node::Leaf { slots, .. } => {
                    match slots.binary_search_by(|s| s.key.cmp(&key)) {
                        Ok(idx) => {
                            let slot = &mut slots[idx];
                            if unique && !has_null && !slot.has_null {
                                return Err(DbError::unique_violation(
                                    "duplicate key value violates unique index constraint",
                                ));
                            }
                            slot.entries.push(entry);
                            self.entry_count += 1;
                        }
                        Err(idx) => {
                            slots.insert(
                                idx,
                                KeySlot {
                                    key,
                                    has_null,
                                    entries: vec![entry],
                                },
                            );
                            self.entry_count += 1;
                        }
                    }
                    slots.len() > self.order
                }
                Node::Internal { .. } => unreachable!(),
            };

            if needs_split {
                return Ok(Some(self.split_leaf(node_id)));
            }
            return Ok(None);
        }

        let child_id = match &self.nodes[node_id] {
            Node::Internal { keys, children, .. } => {
                let idx = match keys.binary_search(&key) {
                    Ok(i) => i + 1,
                    Err(i) => i,
                };
                children[idx]
            }
            Node::Leaf { .. } => unreachable!(),
        };

        let maybe_split = self.insert_recursive(child_id, key, has_null, entry, unique)?;
        if let Some(split) = maybe_split {
            let needs_split = match &mut self.nodes[node_id] {
                Node::Internal { keys, children, .. } => {
                    let pos = match keys.binary_search(&split.separator) {
                        Ok(i) => i + 1,
                        Err(i) => i,
                    };
                    keys.insert(pos, split.separator);
                    children.insert(pos + 1, split.right_id);
                    keys.len() > self.order
                }
                Node::Leaf { .. } => unreachable!(),
            };
            if needs_split {
                return Ok(Some(self.split_internal(node_id)));
            }
        }
        Ok(None)
    }

    fn split_leaf(&mut self, leaf_id: NodeId) -> SplitResult {
        let right_id = self.nodes.len();
        let (right_slots, old_next, old_high, separator) = match &mut self.nodes[leaf_id] {
            Node::Leaf {
                slots,
                next,
                high_key,
            } => {
                let mid = slots.len() / 2;
                let right_slots = slots.split_off(mid);
                let separator = right_slots[0].key.clone();
                let old_next = *next;
                let old_high = high_key.clone();
                *next = Some(right_id);
                *high_key = Some(separator.clone());
                (right_slots, old_next, old_high, separator)
            }
            Node::Internal { .. } => unreachable!(),
        };

        self.nodes.push(Node::Leaf {
            slots: right_slots,
            next: old_next,
            high_key: old_high,
        });

        SplitResult {
            separator,
            right_id,
        }
    }

    fn split_internal(&mut self, internal_id: NodeId) -> SplitResult {
        let right_id = self.nodes.len();
        let (right_keys, right_children, old_high, separator) = match &mut self.nodes[internal_id] {
            Node::Internal {
                keys,
                children,
                high_key,
            } => {
                let mid = keys.len() / 2;
                let right_keys = keys.split_off(mid + 1);
                let separator = keys.pop().expect("internal node must have separator key");
                let right_children = children.split_off(mid + 1);
                let old_high = high_key.clone();
                *high_key = Some(separator.clone());
                (right_keys, right_children, old_high, separator)
            }
            Node::Leaf { .. } => unreachable!(),
        };

        self.nodes.push(Node::Internal {
            keys: right_keys,
            children: right_children,
            high_key: old_high,
        });

        SplitResult {
            separator,
            right_id,
        }
    }

    fn get(&self, key: &EncodedKey) -> Vec<IndexEntry> {
        let leaf_id = self.find_leaf(key);
        match &self.nodes[leaf_id] {
            Node::Leaf { slots, .. } => slots
                .binary_search_by(|s| s.key.cmp(key))
                .map(|idx| slots[idx].entries.clone())
                .unwrap_or_default(),
            Node::Internal { .. } => unreachable!(),
        }
    }

    fn delete(&mut self, key: &EncodedKey, row_id: RowId) -> bool {
        let leaf_id = self.find_leaf(key);
        match &mut self.nodes[leaf_id] {
            Node::Leaf { slots, .. } => {
                if let Ok(idx) = slots.binary_search_by(|s| s.key.cmp(key)) {
                    let entries = &mut slots[idx].entries;
                    if let Some(pos) = entries.iter().position(|e| e.row_id == row_id) {
                        entries.remove(pos);
                        self.entry_count -= 1;
                        if entries.is_empty() {
                            slots.remove(idx);
                        }
                        return true;
                    }
                }
                false
            }
            Node::Internal { .. } => unreachable!(),
        }
    }

    fn range_scan(
        &self,
        start: Bound<&EncodedKey>,
        end: Bound<&EncodedKey>,
    ) -> Vec<(EncodedKey, IndexEntry)> {
        let mut leaf_id = match start {
            Bound::Unbounded => self.first_leaf,
            Bound::Included(k) | Bound::Excluded(k) => self.find_leaf(k),
        };

        let mut results = Vec::new();
        loop {
            let (slots, next) = match &self.nodes[leaf_id] {
                Node::Leaf { slots, next, .. } => (slots, *next),
                Node::Internal { .. } => unreachable!(),
            };

            for slot in slots {
                let after_start = match start {
                    Bound::Unbounded => true,
                    Bound::Included(s) => slot.key >= *s,
                    Bound::Excluded(s) => slot.key > *s,
                };
                if !after_start {
                    continue;
                }
                let before_end = match end {
                    Bound::Unbounded => true,
                    Bound::Included(e) => slot.key <= *e,
                    Bound::Excluded(e) => slot.key < *e,
                };
                if !before_end {
                    return results;
                }
                for entry in &slot.entries {
                    results.push((slot.key.clone(), entry.clone()));
                }
            }

            match next {
                Some(n) => leaf_id = n,
                None => return results,
            }
        }
    }

    fn collect_all_slots(&self) -> Vec<KeySlot> {
        let mut out = Vec::new();
        let mut curr = Some(self.first_leaf);
        while let Some(leaf_id) = curr {
            match &self.nodes[leaf_id] {
                Node::Leaf { slots, next, .. } => {
                    out.extend(slots.iter().cloned());
                    curr = *next;
                }
                Node::Internal { .. } => break,
            }
        }
        out
    }

    fn rebuild(&mut self) {
        let all_slots = self.collect_all_slots();
        let order = self.order;
        if all_slots.is_empty() {
            *self = Self::new(order);
            return;
        }

        let total_entries: usize = all_slots.iter().map(|s| s.entries.len()).sum();
        let mut new_nodes: Vec<Node> = Vec::new();

        // Build packed leaves.
        let mut current_level: Vec<(NodeId, EncodedKey)> = Vec::new();
        let chunks: Vec<&[KeySlot]> = all_slots.chunks(order).collect();
        for (i, chunk) in chunks.iter().enumerate() {
            let id = new_nodes.len();
            let next = if i + 1 < chunks.len() {
                Some(id + 1)
            } else {
                None
            };
            let high_key = chunks.get(i + 1).map(|c| c[0].key.clone());
            let min_key = chunk[0].key.clone();
            new_nodes.push(Node::Leaf {
                slots: chunk.to_vec(),
                next,
                high_key,
            });
            current_level.push((id, min_key));
        }

        let first_leaf = current_level[0].0;
        let mut height = 0usize;

        // Build internal levels bottom-up until a single root remains.
        let fanout = order + 1;
        while current_level.len() > 1 {
            let mut next_level: Vec<(NodeId, EncodedKey)> = Vec::new();
            let groups: Vec<&[(NodeId, EncodedKey)]> = current_level.chunks(fanout).collect();
            for (g_idx, group) in groups.iter().enumerate() {
                let id = new_nodes.len();
                let children: Vec<NodeId> = group.iter().map(|(nid, _)| *nid).collect();
                let keys: Vec<EncodedKey> = group[1..].iter().map(|(_, k)| k.clone()).collect();
                let high_key = groups.get(g_idx + 1).map(|g| g[0].1.clone());
                let min_key = group[0].1.clone();
                new_nodes.push(Node::Internal {
                    keys,
                    children,
                    high_key,
                });
                next_level.push((id, min_key));
            }
            current_level = next_level;
            height += 1;
        }

        self.nodes = new_nodes;
        self.root = current_level[0].0;
        self.first_leaf = first_leaf;
        self.height = height;
        self.entry_count = total_entries;
    }

    fn check_integrity(&self, unique: bool) -> Result<IntegrityReport> {
        let mut visited_nodes = HashSet::new();
        let mut tree_leaves = Vec::new();
        let mut internal_count = 0usize;

        self.check_node(
            self.root,
            0,
            None,
            None,
            &mut visited_nodes,
            &mut tree_leaves,
            &mut internal_count,
        )?;

        // Verify linked leaf chain matches tree leaves in exact ascending order.
        let mut chain_leaves = Vec::new();
        let mut chain_visited = HashSet::new();
        let mut curr = Some(self.first_leaf);
        let mut prev_key: Option<&EncodedKey> = None;
        let mut entry_count = 0usize;
        let mut key_count = 0usize;

        while let Some(leaf_id) = curr {
            if !chain_visited.insert(leaf_id) {
                return Err(DbError::data_corrupted(
                    "B+Tree integrity error: cycle detected in leaf next pointers",
                ));
            }
            let Some(node) = self.nodes.get(leaf_id) else {
                return Err(DbError::data_corrupted(format!(
                    "B+Tree integrity error: dangling leaf pointer {leaf_id}"
                )));
            };
            match node {
                Node::Leaf {
                    slots,
                    next,
                    high_key,
                } => {
                    for slot in slots {
                        if slot.entries.is_empty() {
                            return Err(DbError::data_corrupted(
                                "B+Tree integrity error: empty entry list for key",
                            ));
                        }
                        if unique && !slot.has_null && slot.entries.len() > 1 {
                            return Err(DbError::data_corrupted(
                                "B+Tree integrity error: duplicate non-null entries in unique index",
                            ));
                        }
                        if let Some(prev) = prev_key
                            && slot.key <= *prev
                        {
                            return Err(DbError::data_corrupted(
                                "B+Tree integrity error: leaf keys not strictly ascending",
                            ));
                        }
                        if let Some(hk) = high_key
                            && slot.key >= *hk
                        {
                            return Err(DbError::data_corrupted(
                                "B+Tree integrity error: leaf key >= high_key",
                            ));
                        }
                        prev_key = Some(&slot.key);
                        entry_count += slot.entries.len();
                        key_count += 1;
                    }
                    chain_leaves.push(leaf_id);
                    curr = *next;
                }
                Node::Internal { .. } => {
                    return Err(DbError::data_corrupted(format!(
                        "B+Tree integrity error: leaf chain points to internal node {leaf_id}"
                    )));
                }
            }
        }

        if chain_leaves != tree_leaves {
            return Err(DbError::data_corrupted(
                "B+Tree integrity error: leaf chain does not match tree traversal order",
            ));
        }

        if entry_count != self.entry_count {
            return Err(DbError::data_corrupted(format!(
                "B+Tree integrity error: entry count mismatch (counted {entry_count}, tracked {})",
                self.entry_count
            )));
        }

        Ok(IntegrityReport {
            leaf_count: chain_leaves.len(),
            internal_count,
            height: self.height,
            entry_count,
            key_count,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn check_node(
        &self,
        node_id: NodeId,
        depth: usize,
        lower: Option<&EncodedKey>,
        upper: Option<&EncodedKey>,
        visited: &mut HashSet<NodeId>,
        leaves: &mut Vec<NodeId>,
        internal_count: &mut usize,
    ) -> Result<()> {
        if !visited.insert(node_id) {
            return Err(DbError::data_corrupted(format!(
                "B+Tree integrity error: node {node_id} reachable via multiple paths"
            )));
        }
        let Some(node) = self.nodes.get(node_id) else {
            return Err(DbError::data_corrupted(format!(
                "B+Tree integrity error: dangling child pointer {node_id}"
            )));
        };

        match node {
            Node::Leaf { slots, .. } => {
                if depth != self.height {
                    return Err(DbError::data_corrupted(format!(
                        "B+Tree integrity error: leaf at depth {depth}, expected {}",
                        self.height
                    )));
                }
                for slot in slots {
                    if let Some(lo) = lower
                        && slot.key < *lo
                    {
                        return Err(DbError::data_corrupted(
                            "B+Tree integrity error: leaf key below parent lower bound",
                        ));
                    }
                    if let Some(hi) = upper
                        && slot.key >= *hi
                    {
                        return Err(DbError::data_corrupted(
                            "B+Tree integrity error: leaf key >= parent upper bound",
                        ));
                    }
                }
                leaves.push(node_id);
            }
            Node::Internal { keys, children, .. } => {
                if depth >= self.height {
                    return Err(DbError::data_corrupted(format!(
                        "B+Tree integrity error: internal node at depth {depth} >= height {}",
                        self.height
                    )));
                }
                if children.len() != keys.len() + 1 {
                    return Err(DbError::data_corrupted(format!(
                        "B+Tree integrity error: internal node has {} keys and {} children",
                        keys.len(),
                        children.len()
                    )));
                }
                for pair in keys.windows(2) {
                    if pair[0] >= pair[1] {
                        return Err(DbError::data_corrupted(
                            "B+Tree integrity error: internal separator keys not strictly sorted",
                        ));
                    }
                }
                *internal_count += 1;
                for (i, &child) in children.iter().enumerate() {
                    let child_lower = if i == 0 { lower } else { Some(&keys[i - 1]) };
                    let child_upper = if i < keys.len() {
                        Some(&keys[i])
                    } else {
                        upper
                    };
                    self.check_node(
                        child,
                        depth + 1,
                        child_lower,
                        child_upper,
                        visited,
                        leaves,
                        internal_count,
                    )?;
                }
            }
        }
        Ok(())
    }
}

/// Thread-safe B+Tree / B-Link-style ordered index supporting point lookups,
/// range scans, covering `INCLUDE` payloads, partial-index gating, uniqueness
/// enforcement, structural integrity checks, and compaction rebuilds.
pub struct BTreeIndex {
    config: BTreeConfig,
    inner: RwLock<BTreeInner>,
}

impl BTreeIndex {
    /// Creates an empty [`BTreeIndex`] with the given [`BTreeConfig`].
    pub fn new(config: BTreeConfig) -> Self {
        let order = config.order;
        Self {
            config,
            inner: RwLock::new(BTreeInner::new(order)),
        }
    }

    /// Returns the index configuration.
    pub fn config(&self) -> &BTreeConfig {
        &self.config
    }

    /// Inserts a key and [`RowId`] with optional covering `include_cols`.
    ///
    /// Returns [`scrudb_common::SqlState::UNIQUE_VIOLATION`] if `config.unique`
    /// is `true` and an identical non-null key already exists.
    pub fn insert(
        &self,
        key_values: &[Datum],
        row_id: RowId,
        include_cols: Vec<Datum>,
    ) -> Result<()> {
        if self.config.include_col_count > 0 && include_cols.len() != self.config.include_col_count
        {
            return Err(DbError::invalid_input(format!(
                "covering payload arity mismatch: expected {}, got {}",
                self.config.include_col_count,
                include_cols.len()
            )));
        }
        let encoded = self.config.encoder.encode(key_values)?;
        let has_null = KeyEncoder::has_null(key_values);
        let entry = IndexEntry {
            row_id,
            include_cols,
        };
        let mut inner = self
            .inner
            .write()
            .map_err(|_| DbError::internal("B+Tree lock poisoned"))?;
        inner.insert(encoded, has_null, entry, self.config.unique)
    }

    /// Conditionally inserts an entry when `predicate_matches` is `true`
    /// (for partial indexes). Returns `Ok(true)` if inserted.
    pub fn insert_if(
        &self,
        key_values: &[Datum],
        row_id: RowId,
        include_cols: Vec<Datum>,
        predicate_matches: bool,
    ) -> Result<bool> {
        if !predicate_matches {
            return Ok(false);
        }
        self.insert(key_values, row_id, include_cols)?;
        Ok(true)
    }

    /// Looks up all [`IndexEntry`] values matching `key_values` exactly.
    pub fn get(&self, key_values: &[Datum]) -> Result<Vec<IndexEntry>> {
        let encoded = self.config.encoder.encode(key_values)?;
        let inner = self
            .inner
            .read()
            .map_err(|_| DbError::internal("B+Tree lock poisoned"))?;
        Ok(inner.get(&encoded))
    }

    /// Deletes the entry `(key_values, row_id)` from the index.
    pub fn delete(&self, key_values: &[Datum], row_id: RowId) -> Result<bool> {
        let encoded = self.config.encoder.encode(key_values)?;
        let mut inner = self
            .inner
            .write()
            .map_err(|_| DbError::internal("B+Tree lock poisoned"))?;
        Ok(inner.delete(&encoded, row_id))
    }

    /// Performs an ordered range scan over `[start, end]`.
    pub fn range_scan(
        &self,
        start: Bound<&[Datum]>,
        end: Bound<&[Datum]>,
    ) -> Result<Vec<(EncodedKey, IndexEntry)>> {
        let start_enc = encode_bound(&self.config.encoder, start)?;
        let end_enc = encode_bound(&self.config.encoder, end)?;
        let inner = self
            .inner
            .read()
            .map_err(|_| DbError::internal("B+Tree lock poisoned"))?;
        Ok(inner.range_scan(bound_as_ref(&start_enc), bound_as_ref(&end_enc)))
    }

    /// Returns all entries in index key order.
    pub fn scan_all(&self) -> Vec<(EncodedKey, IndexEntry)> {
        self.inner
            .read()
            .map(|i| i.range_scan(Bound::Unbounded, Bound::Unbounded))
            .unwrap_or_default()
    }

    /// Verifies all B+Tree structural invariants and returns an [`IntegrityReport`].
    pub fn check_integrity(&self) -> Result<IntegrityReport> {
        let inner = self
            .inner
            .read()
            .map_err(|_| DbError::internal("B+Tree lock poisoned"))?;
        inner.check_integrity(self.config.unique)
    }

    /// Rebuilds the index into a compacted, balanced B+Tree preserving all entries.
    pub fn rebuild(&self) -> Result<()> {
        let mut inner = self
            .inner
            .write()
            .map_err(|_| DbError::internal("B+Tree lock poisoned"))?;
        inner.rebuild();
        Ok(())
    }

    /// Returns the total number of indexed entries.
    pub fn len(&self) -> usize {
        self.inner.read().map(|i| i.entry_count).unwrap_or(0)
    }

    /// Returns `true` if the index contains no entries.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the current height of the B+Tree (`0` for a single-leaf root).
    pub fn height(&self) -> usize {
        self.inner.read().map(|i| i.height).unwrap_or(0)
    }
}

fn encode_bound(encoder: &KeyEncoder, bound: Bound<&[Datum]>) -> Result<Bound<EncodedKey>> {
    match bound {
        Bound::Unbounded => Ok(Bound::Unbounded),
        Bound::Included(v) => Ok(Bound::Included(encoder.encode(v)?)),
        Bound::Excluded(v) => Ok(Bound::Excluded(encoder.encode(v)?)),
    }
}

fn bound_as_ref(bound: &Bound<EncodedKey>) -> Bound<&EncodedKey> {
    match bound {
        Bound::Unbounded => Bound::Unbounded,
        Bound::Included(k) => Bound::Included(k),
        Bound::Excluded(k) => Bound::Excluded(k),
    }
}
