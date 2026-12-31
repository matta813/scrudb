//! Binder, logical IR, statistics, and cost-based optimizer crate for `scrudb`.

pub mod binder;
pub mod catalog;
pub mod explain;
pub mod logical;
pub mod optimizer;
pub mod stats;

pub use binder::Binder;
pub use catalog::{
    Catalog, ColumnMeta, ColumnType, InMemoryCatalog, IndexKind, IndexMeta, PartitionMeta,
    TableMeta, ViewDef, default_resolve_function,
};
pub use explain::{ExplainFormat, explain_plan};
pub use logical::{
    BoundAssignment, BoundExpr, BoundJoinType, BoundSetOp, BoundSortKey, ColumnRef, IndexChoice,
    LogicalPlan, OutputColumn,
};
pub use optimizer::{Cost, CostModel, Optimizer, fold_expr};
pub use stats::{
    ColumnStats, HistogramBucket, StatValue, TableStats, estimate_join_cardinality,
    estimate_predicate_selectivity, estimate_selectivity,
};
