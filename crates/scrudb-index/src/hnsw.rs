//! Hierarchical Navigable Small World (HNSW) vector ANN index and RRF hybrid fusion.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::sync::RwLock;

use scrudb_common::{DbError, Result};
use scrudb_storage::RowId;

/// Distance metric used to compare vectors in [`HnswIndex`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum DistanceMetric {
    /// Euclidean (L2) distance.
    L2,
    /// Cosine distance (`1.0 - cosine_similarity`).
    Cosine,
    /// Negative inner product (`-dot(a, b)`), so smaller values are closer.
    InnerProduct,
}

impl DistanceMetric {
    /// Computes the distance between two equal-length vectors.
    pub fn distance(self, a: &[f32], b: &[f32]) -> f32 {
        match self {
            Self::L2 => {
                let mut sum = 0.0f32;
                for (x, y) in a.iter().zip(b.iter()) {
                    let d = x - y;
                    sum += d * d;
                }
                sum.sqrt()
            }
            Self::Cosine => {
                let mut dot = 0.0f32;
                let mut norm_a = 0.0f32;
                let mut norm_b = 0.0f32;
                for (x, y) in a.iter().zip(b.iter()) {
                    dot += x * y;
                    norm_a += x * x;
                    norm_b += y * y;
                }
                let denom = norm_a.sqrt() * norm_b.sqrt();
                if denom == 0.0 {
                    1.0
                } else {
                    1.0 - (dot / denom).clamp(-1.0, 1.0)
                }
            }
            Self::InnerProduct => {
                let mut dot = 0.0f32;
                for (x, y) in a.iter().zip(b.iter()) {
                    dot += x * y;
                }
                -dot
            }
        }
    }
}

/// Configuration parameters for [`HnswIndex`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HnswConfig {
    /// Maximum number of bidirectional links per node on layers `> 0`.
    /// Layer `0` permits up to `2 * m` links.
    pub m: usize,
    /// Candidate list size during graph construction.
    pub ef_construction: usize,
    /// Default candidate list size during query execution.
    pub ef_search: usize,
    /// Distance metric.
    pub metric: DistanceMetric,
    /// Deterministic seed for level assignment.
    pub seed: u64,
}

impl Default for HnswConfig {
    fn default() -> Self {
        Self {
            m: 16,
            ef_construction: 200,
            ef_search: 64,
            metric: DistanceMetric::L2,
            seed: 0x5EED_CAFE_BABE_1234,
        }
    }
}

/// Deterministic xorshift64* PRNG (zero external crates).
struct XorShift64 {
    state: u64,
}

impl XorShift64 {
    fn new(seed: u64) -> Self {
        Self {
            state: if seed == 0 {
                0x9E37_79B9_7F4A_7C15
            } else {
                seed
            },
        }
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Returns a uniform float in `(0.0, 1.0]`.
    fn next_unit_f64(&mut self) -> f64 {
        let v = (self.next_u64() >> 11) as f64;
        (v + 1.0) / ((1u64 << 53) as f64)
    }
}

#[derive(Clone, Copy, Debug)]
struct Candidate {
    dist: f32,
    node_id: usize,
}

impl PartialEq for Candidate {
    fn eq(&self, other: &Self) -> bool {
        self.node_id == other.node_id && self.dist.to_bits() == other.dist.to_bits()
    }
}

impl Eq for Candidate {}

impl Ord for Candidate {
    fn cmp(&self, other: &Self) -> Ordering {
        self.dist
            .total_cmp(&other.dist)
            .then_with(|| self.node_id.cmp(&other.node_id))
    }
}

impl PartialOrd for Candidate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Wrapper reversing [`Candidate`] ordering for min-heap use in [`BinaryHeap`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct MinCandidate(Candidate);

impl Ord for MinCandidate {
    fn cmp(&self, other: &Self) -> Ordering {
        other.0.cmp(&self.0)
    }
}

impl PartialOrd for MinCandidate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

struct HnswNode {
    row_id: RowId,
    vector: Vec<f32>,
    /// Adjacency lists indexed by layer (`0..=node_level`).
    neighbors: Vec<Vec<usize>>,
    deleted: bool,
}

struct HnswInner {
    config: HnswConfig,
    level_mult: f64,
    rng: XorShift64,
    nodes: Vec<HnswNode>,
    row_to_node: HashMap<RowId, usize>,
    entry_point: Option<usize>,
    max_level: usize,
    dim: Option<usize>,
    active_count: usize,
}

impl HnswInner {
    fn new(config: HnswConfig) -> Self {
        let m = config.m.max(2);
        let level_mult = 1.0 / (m as f64).ln();
        let normalized = HnswConfig { m, ..config };
        Self {
            config: normalized,
            level_mult,
            rng: XorShift64::new(config.seed),
            nodes: Vec::new(),
            row_to_node: HashMap::new(),
            entry_point: None,
            max_level: 0,
            dim: None,
            active_count: 0,
        }
    }

    fn max_neighbors(&self, level: usize) -> usize {
        if level == 0 {
            self.config.m * 2
        } else {
            self.config.m
        }
    }

    fn sample_level(&mut self) -> usize {
        let u = self.rng.next_unit_f64();
        let raw = (-u.ln() * self.level_mult).floor();
        if raw.is_finite() && raw >= 0.0 {
            raw as usize
        } else {
            0
        }
    }

    fn dist(&self, a: &[f32], b: &[f32]) -> f32 {
        self.config.metric.distance(a, b)
    }

    fn greedy_search_layer(&self, query: &[f32], mut entry: usize, level: usize) -> usize {
        let mut best_dist = self.dist(query, &self.nodes[entry].vector);
        loop {
            let mut improved = false;
            if let Some(nbrs) = self.nodes[entry].neighbors.get(level) {
                for &nbr in nbrs {
                    let d = self.dist(query, &self.nodes[nbr].vector);
                    if d < best_dist {
                        best_dist = d;
                        entry = nbr;
                        improved = true;
                    }
                }
            }
            if !improved {
                return entry;
            }
        }
    }

    fn search_layer(&self, query: &[f32], entry: usize, ef: usize, level: usize) -> Vec<Candidate> {
        let entry_dist = self.dist(query, &self.nodes[entry].vector);
        let mut visited = HashSet::new();
        visited.insert(entry);

        let mut candidates: BinaryHeap<MinCandidate> = BinaryHeap::new();
        candidates.push(MinCandidate(Candidate {
            dist: entry_dist,
            node_id: entry,
        }));

        let mut results: BinaryHeap<Candidate> = BinaryHeap::new();
        results.push(Candidate {
            dist: entry_dist,
            node_id: entry,
        });

        while let Some(MinCandidate(curr)) = candidates.pop() {
            let worst_dist = results.peek().map(|c| c.dist).unwrap_or(f32::INFINITY);
            if curr.dist > worst_dist && results.len() >= ef {
                break;
            }
            if let Some(nbrs) = self.nodes[curr.node_id].neighbors.get(level) {
                for &nbr in nbrs {
                    if !visited.insert(nbr) {
                        continue;
                    }
                    let d = self.dist(query, &self.nodes[nbr].vector);
                    let worst = results.peek().map(|c| c.dist).unwrap_or(f32::INFINITY);
                    if d < worst || results.len() < ef {
                        let cand = Candidate {
                            dist: d,
                            node_id: nbr,
                        };
                        candidates.push(MinCandidate(cand));
                        results.push(cand);
                        if results.len() > ef {
                            results.pop();
                        }
                    }
                }
            }
        }

        let mut out: Vec<Candidate> = results.into_vec();
        out.sort();
        out
    }

    fn prune_neighbors(&self, node_id: usize, level: usize, max_conn: usize) -> Vec<usize> {
        let mut scored: Vec<Candidate> = self.nodes[node_id].neighbors[level]
            .iter()
            .map(|&nbr| Candidate {
                dist: self.dist(&self.nodes[node_id].vector, &self.nodes[nbr].vector),
                node_id: nbr,
            })
            .collect();
        scored.sort();
        scored.dedup_by_key(|c| c.node_id);
        scored.truncate(max_conn);
        scored.into_iter().map(|c| c.node_id).collect()
    }

    fn insert(&mut self, row_id: RowId, vector: Vec<f32>) -> Result<()> {
        if vector.is_empty() {
            return Err(DbError::invalid_input("HNSW vector must be non-empty"));
        }
        match self.dim {
            None => self.dim = Some(vector.len()),
            Some(expected) if expected != vector.len() => {
                return Err(DbError::invalid_input(format!(
                    "HNSW vector dimension mismatch: expected {expected}, got {}",
                    vector.len()
                )));
            }
            Some(_) => {}
        }

        // Soft-delete existing entry if re-inserting same RowId.
        if let Some(old_id) = self.row_to_node.remove(&row_id)
            && !self.nodes[old_id].deleted
        {
            self.nodes[old_id].deleted = true;
            self.active_count = self.active_count.saturating_sub(1);
        }

        let level = self.sample_level();
        let node_id = self.nodes.len();
        self.nodes.push(HnswNode {
            row_id,
            vector,
            neighbors: vec![Vec::new(); level + 1],
            deleted: false,
        });
        self.row_to_node.insert(row_id, node_id);
        self.active_count += 1;

        let Some(mut curr_ep) = self.entry_point else {
            self.entry_point = Some(node_id);
            self.max_level = level;
            return Ok(());
        };

        let query = self.nodes[node_id].vector.clone();
        if self.max_level > level {
            for lvl in (level + 1..=self.max_level).rev() {
                curr_ep = self.greedy_search_layer(&query, curr_ep, lvl);
            }
        }

        let top_connect_level = level.min(self.max_level);
        for lvl in (0..=top_connect_level).rev() {
            let candidates = self.search_layer(&query, curr_ep, self.config.ef_construction, lvl);
            let max_conn = self.max_neighbors(lvl);
            let selected: Vec<usize> = candidates
                .iter()
                .filter(|c| c.node_id != node_id)
                .take(max_conn)
                .map(|c| c.node_id)
                .collect();

            self.nodes[node_id].neighbors[lvl].clone_from(&selected);

            for &nbr in &selected {
                if lvl < self.nodes[nbr].neighbors.len() {
                    self.nodes[nbr].neighbors[lvl].push(node_id);
                    if self.nodes[nbr].neighbors[lvl].len() > max_conn {
                        let pruned = self.prune_neighbors(nbr, lvl, max_conn);
                        self.nodes[nbr].neighbors[lvl] = pruned;
                    }
                }
            }

            if let Some(best) = candidates.first() {
                curr_ep = best.node_id;
            }
        }

        if level > self.max_level {
            self.max_level = level;
            self.entry_point = Some(node_id);
        }
        Ok(())
    }

    fn search_with_filter<F>(
        &self,
        query: &[f32],
        k: usize,
        ef_override: Option<usize>,
        predicate: F,
    ) -> Result<Vec<(RowId, f32)>>
    where
        F: Fn(RowId) -> bool,
    {
        if k == 0 {
            return Ok(Vec::new());
        }
        let Some(expected) = self.dim else {
            return Ok(Vec::new());
        };
        if query.len() != expected {
            return Err(DbError::invalid_input(format!(
                "HNSW query dimension mismatch: expected {expected}, got {}",
                query.len()
            )));
        }
        let Some(mut ep) = self.entry_point else {
            return Ok(Vec::new());
        };

        for lvl in (1..=self.max_level).rev() {
            ep = self.greedy_search_layer(query, ep, lvl);
        }

        let base_ef = ef_override.unwrap_or(self.config.ef_search).max(k);
        let candidates = self.search_layer(query, ep, base_ef, 0);
        let mut matches: Vec<(RowId, f32)> = candidates
            .into_iter()
            .filter_map(|c| {
                let node = &self.nodes[c.node_id];
                if !node.deleted && predicate(node.row_id) {
                    Some((node.row_id, c.dist))
                } else {
                    None
                }
            })
            .collect();

        // If a selective predicate filtered out too many ANN candidates, expand
        // the search to the full layer-0 graph so filtered recall remains accurate.
        if matches.len() < k && base_ef < self.nodes.len() {
            let expanded = self.search_layer(query, ep, self.nodes.len(), 0);
            matches = expanded
                .into_iter()
                .filter_map(|c| {
                    let node = &self.nodes[c.node_id];
                    if !node.deleted && predicate(node.row_id) {
                        Some((node.row_id, c.dist))
                    } else {
                        None
                    }
                })
                .collect();
        }

        matches.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        matches.truncate(k);
        Ok(matches)
    }
}

/// Thread-safe multi-layer HNSW approximate nearest-neighbor vector index.
pub struct HnswIndex {
    inner: RwLock<HnswInner>,
}

impl HnswIndex {
    /// Creates a new [`HnswIndex`] with the given configuration.
    pub fn new(config: HnswConfig) -> Self {
        Self {
            inner: RwLock::new(HnswInner::new(config)),
        }
    }

    /// Inserts a vector for `row_id`, validating dimension consistency.
    pub fn insert(&self, row_id: RowId, vector: Vec<f32>) -> Result<()> {
        let mut inner = self
            .inner
            .write()
            .map_err(|_| DbError::internal("HNSW index lock poisoned"))?;
        inner.insert(row_id, vector)
    }

    /// Marks `row_id` as deleted (tombstone) so it is excluded from searches.
    pub fn delete(&self, row_id: RowId) -> bool {
        let Ok(mut inner) = self.inner.write() else {
            return false;
        };
        if let Some(node_id) = inner.row_to_node.remove(&row_id)
            && !inner.nodes[node_id].deleted
        {
            inner.nodes[node_id].deleted = true;
            inner.active_count = inner.active_count.saturating_sub(1);
            return true;
        }
        false
    }

    /// Returns the `k` closest vectors to `query` as `(row_id, distance)` pairs.
    pub fn search(&self, query: &[f32], k: usize) -> Result<Vec<(RowId, f32)>> {
        self.search_with_filter(query, k, |_| true)
    }

    /// Returns the `k` closest vectors matching `predicate`.
    pub fn search_with_filter<F>(
        &self,
        query: &[f32],
        k: usize,
        predicate: F,
    ) -> Result<Vec<(RowId, f32)>>
    where
        F: Fn(RowId) -> bool,
    {
        let inner = self
            .inner
            .read()
            .map_err(|_| DbError::internal("HNSW index lock poisoned"))?;
        inner.search_with_filter(query, k, None, predicate)
    }

    /// Returns the number of active (non-deleted) vectors in the index.
    pub fn len(&self) -> usize {
        self.inner.read().map(|i| i.active_count).unwrap_or(0)
    }

    /// Returns `true` if there are no active vectors.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the vector dimensionality once at least one vector is inserted.
    pub fn dim(&self) -> Option<usize> {
        self.inner.read().ok().and_then(|i| i.dim)
    }

    /// Returns the configured [`HnswConfig`].
    pub fn config(&self) -> HnswConfig {
        self.inner
            .read()
            .map(|i| i.config)
            .unwrap_or_else(|_| HnswConfig::default())
    }
}

/// Combines multiple ranked [`RowId`] lists using Reciprocal Rank Fusion (RRF).
///
/// Each occurrence at 1-based rank `r` contributes `1.0 / (k_rrf + r)`.
/// The standard smoothing constant is `k_rrf = 60.0`.
/// Results are sorted by descending fused score (ties broken by ascending [`RowId`]).
pub fn reciprocal_rank_fusion(
    rankings: &[&[RowId]],
    k_rrf: f64,
    limit: usize,
) -> Vec<(RowId, f64)> {
    if limit == 0 || rankings.is_empty() {
        return Vec::new();
    }
    let mut scores: HashMap<RowId, f64> = HashMap::new();
    for list in rankings {
        for (rank_idx, &row_id) in list.iter().enumerate() {
            let contribution = 1.0 / (k_rrf + (rank_idx as f64) + 1.0);
            *scores.entry(row_id).or_insert(0.0) += contribution;
        }
    }
    let mut fused: Vec<(RowId, f64)> = scores.into_iter().collect();
    fused.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    fused.truncate(limit);
    fused
}
