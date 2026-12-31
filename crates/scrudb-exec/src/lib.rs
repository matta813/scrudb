//! Vectorized columnar execution engine crate for `scrudb`.

pub mod batch;
pub mod events;
pub mod executor;
pub mod expr;
pub mod htap;
pub mod operators;
pub mod parallel;
pub mod profile;
pub mod spill;
pub mod timetravel;

pub use batch::{
    ColumnData, ColumnVector, DEFAULT_BATCH_SIZE, DataChunk, ScalarValue, SelectionVector,
    ValidityMask, ValueKey, batches_to_rows, cmp_scalar, rows_to_batches,
};
pub use events::{
    CdcEvent, CdcOp, CdcStream, Notification, NotifyBroker, SandboxLimits, SqlUdf, SqlUdfFn,
    TriggerContext, TriggerDef, TriggerEvent, TriggerFn, TriggerRegistry, TriggerTiming,
    WasmExecResult, WasmOp, WasmUdfModule, WasmUdfSandbox,
};
pub use executor::{execute_plan, execute_plan_profiled, execute_plan_with_budget};
pub use expr::{
    eval_binary, eval_expr, eval_expr_with_schema, eval_predicate, eval_predicate_with_schema,
    eval_scalar, eval_unary, like_match, parse_vector_text, vector_cosine_distance,
    vector_dot_product, vector_l2_distance,
};
pub use htap::{
    ColumnEncoding, ColumnSegment, ColumnSummary, ColumnarSegment, PartitionGranularity,
    TimePartitionPolicy, UnifiedScanResult, read_csv_file, read_json_file, unified_scan,
    write_csv_file,
};
pub use operators::{
    CteExec, FilterExec, HashAggregateExec, HashJoinExec, InMemoryTableStore, MergeJoinExec,
    NestedLoopJoinExec, Operator, ProjectExec, SeqScanExec, SortExec, TopNExec, WindowExec,
    collect_all, sort_chunk, split_join_condition,
};
pub use parallel::{parallel_morsel_filter_count, parallel_morsel_map_reduce, parallel_morsel_sum};
pub use profile::OperatorStats;
pub use spill::{ExternalSorter, MemoryBudget, SpillRun};
pub use timetravel::{
    BranchManager, MergeConflict, MergeResult, RowDiff, SnapshotHistory, TableSnapshot,
    diff_tables, diff_tables_by_key, three_way_merge, three_way_merge_by_key,
};
