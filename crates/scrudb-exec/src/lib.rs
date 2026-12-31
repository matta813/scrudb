//! Vectorized columnar execution engine crate for `scrudb`.

pub mod batch;
pub mod executor;
pub mod expr;
pub mod operators;
pub mod parallel;
pub mod profile;
pub mod spill;

pub use batch::{
    ColumnData, ColumnVector, DEFAULT_BATCH_SIZE, DataChunk, ScalarValue, SelectionVector,
    ValidityMask, ValueKey, batches_to_rows, cmp_scalar, rows_to_batches,
};
pub use executor::{execute_plan, execute_plan_profiled, execute_plan_with_budget};
pub use expr::{
    eval_binary, eval_expr, eval_expr_with_schema, eval_predicate, eval_predicate_with_schema,
    eval_scalar, eval_unary, like_match, parse_vector_text, vector_cosine_distance,
    vector_dot_product, vector_l2_distance,
};
pub use operators::{
    CteExec, FilterExec, HashAggregateExec, HashJoinExec, InMemoryTableStore, MergeJoinExec,
    NestedLoopJoinExec, Operator, ProjectExec, SeqScanExec, SortExec, TopNExec, WindowExec,
    collect_all, sort_chunk, split_join_condition,
};
pub use parallel::{parallel_morsel_filter_count, parallel_morsel_map_reduce, parallel_morsel_sum};
pub use profile::OperatorStats;
pub use spill::{ExternalSorter, MemoryBudget, SpillRun};
