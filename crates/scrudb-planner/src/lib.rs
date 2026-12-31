//! Binder, logical IR, statistics, type system, constraints, and cost-based optimizer crate for `scrudb`.

pub mod binder;
pub mod catalog;
pub mod constraints;
pub mod explain;
pub mod logical;
pub mod optimizer;
pub mod stats;
pub mod types;

pub use binder::Binder;
pub use catalog::{
    Catalog, ColumnMeta, ColumnType, InMemoryCatalog, IndexKind, IndexMeta, PartitionMeta,
    TableMeta, ViewDef, default_resolve_function,
};
pub use constraints::{
    AlterTableOp, CatalogSnapshot, ConstraintDef, ConstraintKind, DefaultExpr, ForeignKeyAction,
    SchemaVersion,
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
pub use types::{
    JsonbValue, MAX_NUMERIC_SCALE, Numeric, TemporalValue, ThreeValuedBool, TypedValue, UuidValue,
    VectorValue, cast_value,
};
