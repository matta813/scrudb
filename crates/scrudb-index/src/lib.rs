//! Indexing crate for `scrudb` (B+Tree, Hash, GIN, BM25, HNSW, BRIN, and hybrid RRF).

pub mod bm25;
pub mod brin;
pub mod btree;
pub mod gin;
pub mod hash_index;
pub mod hnsw;
pub mod key;

pub use bm25::{Bm25Index, Bm25Params};
pub use brin::{BrinIndex, BrinSummary};
pub use btree::{BTreeConfig, BTreeIndex, DEFAULT_BTREE_ORDER, IndexEntry, IntegrityReport};
pub use gin::{GinIndex, JsonValue};
pub use hash_index::{HashIndex, deterministic_hash};
pub use hnsw::{DistanceMetric, HnswConfig, HnswIndex, reciprocal_rank_fusion};
pub use key::{EncodedKey, KeyColumnSpec, KeyEncoder, NullsOrder, SortOrder};
