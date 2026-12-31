//! Integration tests for Milestone M8: Vectorized Execution Engine.

use scrudb_common::MemoryTracker;
use scrudb_exec::{
    ColumnVector, CteExec, DataChunk, ExternalSorter, HashAggregateExec, HashJoinExec,
    InMemoryTableStore, MergeJoinExec, NestedLoopJoinExec, ScalarValue, SelectionVector,
    SeqScanExec, SortExec, TopNExec, ValidityMask, WindowExec, collect_all, eval_binary, eval_expr,
    eval_predicate, eval_unary, execute_plan, execute_plan_profiled, parallel_morsel_filter_count,
    parallel_morsel_sum, vector_cosine_distance, vector_dot_product, vector_l2_distance,
};
use scrudb_planner::{
    BoundAssignment, BoundExpr, BoundJoinType, BoundSetOp, BoundSortKey, ColumnRef, ColumnType,
    LogicalPlan, OutputColumn,
};
use scrudb_sql::Span;
use scrudb_sql::ast::{BinaryOp, LiteralValue, UnaryOp};

fn span() -> Span {
    Span::new(0, 0)
}

fn col_expr(rel: Option<&str>, name: &str, data_type: ColumnType) -> BoundExpr {
    BoundExpr::Column {
        col: ColumnRef::new(rel, name),
        data_type,
        span: span(),
    }
}

fn int_lit(n: i64) -> BoundExpr {
    BoundExpr::Literal {
        value: LiteralValue::Int(n.to_string()),
        data_type: ColumnType::BigInt,
        span: span(),
    }
}

fn str_lit(s: &str) -> BoundExpr {
    BoundExpr::Literal {
        value: LiteralValue::String(s.to_string()),
        data_type: ColumnType::Text,
        span: span(),
    }
}

fn bin(left: BoundExpr, op: BinaryOp, right: BoundExpr, data_type: ColumnType) -> BoundExpr {
    BoundExpr::Binary {
        left: Box::new(left),
        op,
        right: Box::new(right),
        data_type,
        span: span(),
    }
}

fn agg_fn(name: &str, arg: BoundExpr, data_type: ColumnType) -> BoundExpr {
    BoundExpr::Function {
        name: name.to_string(),
        distinct: false,
        args: vec![arg],
        filter: None,
        is_aggregate: true,
        data_type,
        span: span(),
    }
}

fn make_users_and_orders() -> (Vec<OutputColumn>, DataChunk, Vec<OutputColumn>, DataChunk) {
    let users_schema = vec![
        OutputColumn::new(Some("u"), "id", ColumnType::BigInt, false),
        OutputColumn::new(Some("u"), "name", ColumnType::Text, false),
    ];
    let users = DataChunk::from_rows(
        &users_schema,
        &[
            vec![ScalarValue::Int64(1), ScalarValue::Text("Alice".into())],
            vec![ScalarValue::Int64(2), ScalarValue::Text("Bob".into())],
            vec![ScalarValue::Int64(3), ScalarValue::Text("Carol".into())],
        ],
    )
    .unwrap();

    let orders_schema = vec![
        OutputColumn::new(Some("o"), "oid", ColumnType::BigInt, false),
        OutputColumn::new(Some("o"), "user_id", ColumnType::BigInt, false),
        OutputColumn::new(Some("o"), "amount", ColumnType::BigInt, false),
    ];
    let orders = DataChunk::from_rows(
        &orders_schema,
        &[
            vec![
                ScalarValue::Int64(10),
                ScalarValue::Int64(1),
                ScalarValue::Int64(100),
            ],
            vec![
                ScalarValue::Int64(11),
                ScalarValue::Int64(1),
                ScalarValue::Int64(50),
            ],
            vec![
                ScalarValue::Int64(12),
                ScalarValue::Int64(2),
                ScalarValue::Int64(75),
            ],
            vec![
                ScalarValue::Int64(13),
                ScalarValue::Int64(99),
                ScalarValue::Int64(200),
            ],
        ],
    )
    .unwrap();

    (users_schema, users, orders_schema, orders)
}

#[test]
fn hash_join_inner_left_semi_anti() {
    let (u_schema, u_chunk, o_schema, o_chunk) = make_users_and_orders();

    let run_join = |join_type: BoundJoinType| {
        let left = Box::new(SeqScanExec::new(
            u_schema.clone(),
            vec![u_chunk.clone()],
            None,
        ));
        let right = Box::new(SeqScanExec::new(
            o_schema.clone(),
            vec![o_chunk.clone()],
            None,
        ));
        let mut join = HashJoinExec::new(
            left,
            right,
            join_type,
            vec![col_expr(Some("u"), "id", ColumnType::BigInt)],
            vec![col_expr(Some("o"), "user_id", ColumnType::BigInt)],
            None,
        );
        collect_all(&mut join).unwrap()
    };

    let inner = run_join(BoundJoinType::Inner);
    assert_eq!(inner.active_row_count(), 3);

    let left = run_join(BoundJoinType::Left);
    assert_eq!(left.active_row_count(), 4);
    let rows = left.to_rows();
    assert_eq!(rows[3][1], ScalarValue::Text("Carol".into()));
    assert_eq!(rows[3][2], ScalarValue::Null);

    let semi = run_join(BoundJoinType::Semi);
    assert_eq!(semi.active_row_count(), 2);

    let anti = run_join(BoundJoinType::Anti);
    assert_eq!(anti.active_row_count(), 1);
    assert_eq!(anti.to_rows()[0][1], ScalarValue::Text("Carol".into()));
}

#[test]
fn merge_and_nested_loop_joins() {
    let (u_schema, u_chunk, o_schema, o_chunk) = make_users_and_orders();

    let left = Box::new(SeqScanExec::new(
        u_schema.clone(),
        vec![u_chunk.clone()],
        None,
    ));
    let right = Box::new(SeqScanExec::new(
        o_schema.clone(),
        vec![o_chunk.clone()],
        None,
    ));
    let mut mj = MergeJoinExec::new(left, right, BoundJoinType::Inner, 0, 1);
    assert_eq!(collect_all(&mut mj).unwrap().active_row_count(), 3);

    let left = Box::new(SeqScanExec::new(u_schema, vec![u_chunk], None));
    let right = Box::new(SeqScanExec::new(o_schema, vec![o_chunk], None));
    let cond = bin(
        col_expr(Some("u"), "id", ColumnType::BigInt),
        BinaryOp::Eq,
        col_expr(Some("o"), "user_id", ColumnType::BigInt),
        ColumnType::Boolean,
    );
    let mut nlj = NestedLoopJoinExec::new(left, right, BoundJoinType::Inner, Some(cond));
    assert_eq!(collect_all(&mut nlj).unwrap().active_row_count(), 3);
}

#[test]
fn hash_aggregate_group_by_and_filter() {
    let schema = vec![
        OutputColumn::new(Option::<String>::None, "dept", ColumnType::Text, false),
        OutputColumn::new(Option::<String>::None, "salary", ColumnType::BigInt, true),
    ];
    let chunk = DataChunk::from_rows(
        &schema,
        &[
            vec![ScalarValue::Text("eng".into()), ScalarValue::Int64(100)],
            vec![ScalarValue::Text("eng".into()), ScalarValue::Int64(200)],
            vec![ScalarValue::Text("eng".into()), ScalarValue::Null],
            vec![ScalarValue::Text("sales".into()), ScalarValue::Int64(80)],
        ],
    )
    .unwrap();

    let out_schema = vec![
        OutputColumn::new(Option::<String>::None, "dept", ColumnType::Text, false),
        OutputColumn::new(Option::<String>::None, "cnt", ColumnType::BigInt, false),
        OutputColumn::new(Option::<String>::None, "sum_sal", ColumnType::BigInt, true),
        OutputColumn::new(Option::<String>::None, "avg_sal", ColumnType::Float, true),
        OutputColumn::new(Option::<String>::None, "min_sal", ColumnType::BigInt, true),
        OutputColumn::new(Option::<String>::None, "max_sal", ColumnType::BigInt, true),
    ];

    let filtered_sum = BoundExpr::Function {
        name: "SUM".into(),
        distinct: false,
        args: vec![col_expr(None, "salary", ColumnType::BigInt)],
        filter: Some(Box::new(bin(
            col_expr(None, "salary", ColumnType::BigInt),
            BinaryOp::Gt,
            int_lit(100),
            ColumnType::Boolean,
        ))),
        is_aggregate: true,
        data_type: ColumnType::BigInt,
        span: span(),
    };

    let mut agg = HashAggregateExec::new(
        Box::new(SeqScanExec::new(schema, vec![chunk], None)),
        vec![col_expr(None, "dept", ColumnType::Text)],
        vec![
            (
                agg_fn(
                    "COUNT",
                    BoundExpr::Wildcard {
                        qualifier: None,
                        span: span(),
                    },
                    ColumnType::BigInt,
                ),
                out_schema[1].clone(),
            ),
            (filtered_sum, out_schema[2].clone()),
            (
                agg_fn(
                    "AVG",
                    col_expr(None, "salary", ColumnType::BigInt),
                    ColumnType::Float,
                ),
                out_schema[3].clone(),
            ),
            (
                agg_fn(
                    "MIN",
                    col_expr(None, "salary", ColumnType::BigInt),
                    ColumnType::BigInt,
                ),
                out_schema[4].clone(),
            ),
            (
                agg_fn(
                    "MAX",
                    col_expr(None, "salary", ColumnType::BigInt),
                    ColumnType::BigInt,
                ),
                out_schema[5].clone(),
            ),
        ],
        out_schema,
    );

    let result = collect_all(&mut agg).unwrap().to_rows();
    assert_eq!(result.len(), 2);
    assert_eq!(result[0][0], ScalarValue::Text("eng".into()));
    assert_eq!(result[0][1], ScalarValue::Int64(3));
    assert_eq!(result[0][2], ScalarValue::Int64(200)); // only > 100
    assert_eq!(result[0][3], ScalarValue::Float64(150.0));
    assert_eq!(result[0][4], ScalarValue::Int64(100));
    assert_eq!(result[0][5], ScalarValue::Int64(200));

    assert_eq!(result[1][0], ScalarValue::Text("sales".into()));
    assert_eq!(result[1][1], ScalarValue::Int64(1));
    assert_eq!(result[1][2], ScalarValue::Null);
    assert_eq!(result[1][3], ScalarValue::Float64(80.0));
}

#[test]
fn order_by_and_top_n_limit() {
    let schema = vec![OutputColumn::new(
        Option::<String>::None,
        "v",
        ColumnType::BigInt,
        true,
    )];
    let chunk = DataChunk::from_rows(
        &schema,
        &[
            vec![ScalarValue::Int64(42)],
            vec![ScalarValue::Null],
            vec![ScalarValue::Int64(7)],
            vec![ScalarValue::Int64(99)],
            vec![ScalarValue::Int64(13)],
        ],
    )
    .unwrap();

    let order_desc_nulls_last = vec![BoundSortKey {
        expr: col_expr(None, "v", ColumnType::BigInt),
        asc: false,
        nulls_first: false,
    }];

    let mut sort = SortExec::new(
        Box::new(SeqScanExec::new(schema.clone(), vec![chunk.clone()], None)),
        order_desc_nulls_last.clone(),
        None,
    );
    let sorted_rows = collect_all(&mut sort).unwrap().to_rows();
    assert_eq!(
        sorted_rows,
        vec![
            vec![ScalarValue::Int64(99)],
            vec![ScalarValue::Int64(42)],
            vec![ScalarValue::Int64(13)],
            vec![ScalarValue::Int64(7)],
            vec![ScalarValue::Null],
        ]
    );

    let mut topn = TopNExec::new(
        Box::new(SeqScanExec::new(schema, vec![chunk], None)),
        order_desc_nulls_last,
        2,
    );
    let top_rows = collect_all(&mut topn).unwrap().to_rows();
    assert_eq!(
        top_rows,
        vec![vec![ScalarValue::Int64(99)], vec![ScalarValue::Int64(42)]]
    );
}

#[test]
fn window_functions_row_number_rank_lag_lead_running_sum() {
    let schema = vec![
        OutputColumn::new(Option::<String>::None, "grp", ColumnType::Text, false),
        OutputColumn::new(Option::<String>::None, "val", ColumnType::BigInt, false),
    ];
    let chunk = DataChunk::from_rows(
        &schema,
        &[
            vec![ScalarValue::Text("a".into()), ScalarValue::Int64(10)],
            vec![ScalarValue::Text("a".into()), ScalarValue::Int64(10)],
            vec![ScalarValue::Text("a".into()), ScalarValue::Int64(30)],
            vec![ScalarValue::Text("b".into()), ScalarValue::Int64(5)],
        ],
    )
    .unwrap();

    let part = vec![col_expr(None, "grp", ColumnType::Text)];
    let order = vec![BoundSortKey {
        expr: col_expr(None, "val", ColumnType::BigInt),
        asc: true,
        nulls_first: false,
    }];

    let mk_win = |name: &str, args: Vec<BoundExpr>, dt: ColumnType| BoundExpr::Window {
        function: Box::new(BoundExpr::Function {
            name: name.to_string(),
            distinct: false,
            args,
            filter: None,
            is_aggregate: false,
            data_type: dt.clone(),
            span: span(),
        }),
        partition_by: part.clone(),
        order_by: order.clone(),
        data_type: dt,
        span: span(),
    };

    let mut out_schema = schema.clone();
    out_schema.push(OutputColumn::new(
        Option::<String>::None,
        "rn",
        ColumnType::BigInt,
        false,
    ));
    out_schema.push(OutputColumn::new(
        Option::<String>::None,
        "rk",
        ColumnType::BigInt,
        false,
    ));
    out_schema.push(OutputColumn::new(
        Option::<String>::None,
        "drk",
        ColumnType::BigInt,
        false,
    ));
    out_schema.push(OutputColumn::new(
        Option::<String>::None,
        "prev",
        ColumnType::BigInt,
        true,
    ));
    out_schema.push(OutputColumn::new(
        Option::<String>::None,
        "next",
        ColumnType::BigInt,
        true,
    ));
    out_schema.push(OutputColumn::new(
        Option::<String>::None,
        "rsum",
        ColumnType::BigInt,
        false,
    ));
    out_schema.push(OutputColumn::new(
        Option::<String>::None,
        "rcnt",
        ColumnType::BigInt,
        false,
    ));

    let window_exprs = vec![
        (
            mk_win("ROW_NUMBER", vec![], ColumnType::BigInt),
            out_schema[2].clone(),
        ),
        (
            mk_win("RANK", vec![], ColumnType::BigInt),
            out_schema[3].clone(),
        ),
        (
            mk_win("DENSE_RANK", vec![], ColumnType::BigInt),
            out_schema[4].clone(),
        ),
        (
            mk_win(
                "LAG",
                vec![col_expr(None, "val", ColumnType::BigInt)],
                ColumnType::BigInt,
            ),
            out_schema[5].clone(),
        ),
        (
            mk_win(
                "LEAD",
                vec![col_expr(None, "val", ColumnType::BigInt)],
                ColumnType::BigInt,
            ),
            out_schema[6].clone(),
        ),
        (
            mk_win(
                "SUM",
                vec![col_expr(None, "val", ColumnType::BigInt)],
                ColumnType::BigInt,
            ),
            out_schema[7].clone(),
        ),
        (
            mk_win(
                "COUNT",
                vec![BoundExpr::Wildcard {
                    qualifier: None,
                    span: span(),
                }],
                ColumnType::BigInt,
            ),
            out_schema[8].clone(),
        ),
    ];

    let mut win = WindowExec::new(
        Box::new(SeqScanExec::new(schema, vec![chunk], None)),
        window_exprs,
        out_schema,
    );
    let rows = collect_all(&mut win).unwrap().to_rows();

    // Row 2 is ('a', 30): rn=3, rk=3, drk=2, lag=10, lead=NULL, rsum=50, rcnt=3
    assert_eq!(rows[2][2], ScalarValue::Int64(3));
    assert_eq!(rows[2][3], ScalarValue::Int64(3));
    assert_eq!(rows[2][4], ScalarValue::Int64(2));
    assert_eq!(rows[2][5], ScalarValue::Int64(10));
    assert_eq!(rows[2][6], ScalarValue::Null);
    assert_eq!(rows[2][7], ScalarValue::Int64(50));
    assert_eq!(rows[2][8], ScalarValue::Int64(3));

    // Row 3 is ('b', 5): rn=1, rsum=5
    assert_eq!(rows[3][2], ScalarValue::Int64(1));
    assert_eq!(rows[3][7], ScalarValue::Int64(5));
}

#[test]
fn with_recursive_cte_and_cycle_guard() {
    let schema = vec![OutputColumn::new(
        Option::<String>::None,
        "n",
        ColumnType::BigInt,
        false,
    )];
    let anchor = DataChunk::from_rows(&schema, &[vec![ScalarValue::Int64(1)]]).unwrap();

    // Generate 1..=5
    let mut cte = CteExec::recursive(schema.clone(), anchor.clone(), true, 16, |working| {
        let mut next = Vec::new();
        for row in working.to_rows() {
            if let ScalarValue::Int64(n) = row[0]
                && n < 5
            {
                next.push(vec![ScalarValue::Int64(n + 1)]);
            }
        }
        DataChunk::from_rows(&schema, &next)
    })
    .unwrap();

    let rows = collect_all(&mut cte).unwrap().to_rows();
    assert_eq!(rows.len(), 5);
    assert_eq!(rows[4][0], ScalarValue::Int64(5));

    // Cycle detection when union_all = false
    let mut cyclic = CteExec::recursive(schema.clone(), anchor.clone(), false, 10, |working| {
        let mut next = Vec::new();
        for row in working.to_rows() {
            if let ScalarValue::Int64(n) = row[0] {
                next.push(vec![ScalarValue::Int64((n % 3) + 1)]);
            }
        }
        DataChunk::from_rows(&schema, &next)
    })
    .unwrap();
    assert_eq!(collect_all(&mut cyclic).unwrap().active_row_count(), 3);

    // Depth guard when union_all = true
    let err = CteExec::recursive(schema.clone(), anchor, true, 3, |working| {
        let next: Vec<Vec<ScalarValue>> = working
            .to_rows()
            .into_iter()
            .map(|r| vec![ScalarValue::Int64(r[0].as_i64().unwrap() + 1)])
            .collect();
        DataChunk::from_rows(&schema, &next)
    });
    assert!(err.is_err());
}

#[test]
fn null_three_valued_logic_and_selection_vector() {
    assert_eq!(
        eval_binary(BinaryOp::And, ScalarValue::Bool(false), ScalarValue::Null).unwrap(),
        ScalarValue::Bool(false)
    );
    assert_eq!(
        eval_binary(BinaryOp::And, ScalarValue::Bool(true), ScalarValue::Null).unwrap(),
        ScalarValue::Null
    );
    assert_eq!(
        eval_binary(BinaryOp::Or, ScalarValue::Bool(true), ScalarValue::Null).unwrap(),
        ScalarValue::Bool(true)
    );
    assert_eq!(
        eval_binary(BinaryOp::Or, ScalarValue::Bool(false), ScalarValue::Null).unwrap(),
        ScalarValue::Null
    );
    assert_eq!(
        eval_unary(UnaryOp::Not, ScalarValue::Null).unwrap(),
        ScalarValue::Null
    );

    let chunk = DataChunk::new(vec![ColumnVector::new_int64(
        "x",
        vec![1, 0, 10],
        ValidityMask::from_slice_test(&[true, false, true]),
    )])
    .unwrap();
    let pred = bin(
        col_expr(None, "x", ColumnType::BigInt),
        BinaryOp::Gt,
        int_lit(0),
        ColumnType::Boolean,
    );
    let sel = eval_predicate(&pred, &chunk).unwrap();
    assert_eq!(sel, SelectionVector::new(vec![0, 2]));
}

trait MaskExt {
    fn from_slice_test(flags: &[bool]) -> ValidityMask {
        let mut m = ValidityMask::new_empty();
        for &f in flags {
            m.push(f);
        }
        m
    }
}
impl MaskExt for ValidityMask {}

#[test]
fn vector_distance_helpers_and_exprs() {
    let a = [1.0, 0.0, 0.0];
    let b = [0.0, 1.0, 0.0];
    let l2 = vector_l2_distance(&a, &b).unwrap();
    assert!((l2 - 2.0_f64.sqrt()).abs() < 1e-9);
    let cos = vector_cosine_distance(&a, &b).unwrap();
    assert!((cos - 1.0).abs() < 1e-9);
    let dot = vector_dot_product(&a, &b).unwrap();
    assert!(dot.abs() < 1e-9);

    let schema = vec![OutputColumn::new(
        Option::<String>::None,
        "vec",
        ColumnType::Text,
        false,
    )];
    let chunk = DataChunk::from_rows(
        &schema,
        &[vec![ScalarValue::Text("[1.0, 0.0, 0.0]".into())]],
    )
    .unwrap();
    let expr = bin(
        col_expr(None, "vec", ColumnType::Text),
        BinaryOp::DistanceL2,
        str_lit("[4.0, 0.0, 0.0]"),
        ColumnType::Float,
    );
    let out = eval_expr(&expr, &chunk).unwrap();
    assert!((out.get(0).as_f64().unwrap() - 3.0).abs() < 1e-9);
}

#[test]
fn parallel_morsel_sum_and_filter_count() {
    let n = 5000_i64;
    let vals: Vec<i64> = (1..=n).collect();
    let chunk = DataChunk::new(vec![ColumnVector::new_int64(
        "n",
        vals,
        ValidityMask::all_valid(n as usize),
    )])
    .unwrap();

    let sum = parallel_morsel_sum(&chunk, 0, 4, 512).unwrap();
    assert_eq!(sum, n * (n + 1) / 2);

    let pred = bin(
        col_expr(None, "n", ColumnType::BigInt),
        BinaryOp::Gt,
        int_lit(2500),
        ColumnType::Boolean,
    );
    let cnt = parallel_morsel_filter_count(&chunk, &pred, 4, 512).unwrap();
    assert_eq!(cnt, 2500);
}

#[test]
fn memory_budget_and_external_spill_sort() {
    let schema = vec![
        OutputColumn::new(Option::<String>::None, "k", ColumnType::BigInt, false),
        OutputColumn::new(Option::<String>::None, "payload", ColumnType::Text, false),
    ];
    let tracker = MemoryTracker::new(512);
    let order_by = vec![BoundSortKey {
        expr: col_expr(None, "k", ColumnType::BigInt),
        asc: true,
        nulls_first: false,
    }];

    let mut sorter = ExternalSorter::new(schema.clone(), order_by, Some(tracker.clone()));
    for i in (0..40_i64).rev() {
        sorter
            .push_row(vec![
                ScalarValue::Int64(i),
                ScalarValue::Text(format!("row-{i:04}-payload-data")),
            ])
            .unwrap();
    }

    let (sorted, spill_bytes) = sorter.finish().unwrap();
    assert!(
        spill_bytes > 0,
        "expected external sort to spill to temp files"
    );
    assert_eq!(tracker.current_bytes(), 0, "all guards must be released");
    assert!(tracker.peak_bytes() <= 512);
    let rows = sorted.to_rows();
    assert_eq!(rows.len(), 40);
    assert_eq!(rows[0][0], ScalarValue::Int64(0));
    assert_eq!(rows[39][0], ScalarValue::Int64(39));
}

#[test]
fn end_to_end_execute_plan_dml_setop_and_profiling() {
    let mut store = InMemoryTableStore::new();
    let schema = vec![
        OutputColumn::new(Option::<String>::None, "id", ColumnType::BigInt, false),
        OutputColumn::new(Option::<String>::None, "name", ColumnType::Text, false),
    ];
    store.create_table("items", schema.clone()).unwrap();

    // INSERT via LogicalPlan::Insert + Values
    let insert_plan = LogicalPlan::Insert {
        table: "items".into(),
        columns: vec!["id".into(), "name".into()],
        input: Box::new(LogicalPlan::Values {
            rows: vec![
                vec![int_lit(1), str_lit("a")],
                vec![int_lit(2), str_lit("b")],
                vec![int_lit(3), str_lit("c")],
            ],
            output: schema.clone(),
            estimated_rows: 3.0,
            cost: 0.0,
        }),
        returning: schema.clone(),
    };
    let ins_out = execute_plan(&insert_plan, &mut store).unwrap();
    assert_eq!(ins_out.active_row_count(), 3);

    // UPDATE id = 2 -> name = 'b2'
    let update_plan = LogicalPlan::Update {
        table: "items".into(),
        input: Box::new(LogicalPlan::Empty {
            output: schema.clone(),
            reason: None,
        }),
        assignments: vec![BoundAssignment {
            column: "name".into(),
            value: str_lit("b2"),
        }],
        filter: Some(bin(
            col_expr(None, "id", ColumnType::BigInt),
            BinaryOp::Eq,
            int_lit(2),
            ColumnType::Boolean,
        )),
        returning: schema.clone(),
    };
    let upd_out = execute_plan(&update_plan, &mut store).unwrap();
    assert_eq!(upd_out.to_rows()[0][1], ScalarValue::Text("b2".into()));

    // DELETE id = 1
    let delete_plan = LogicalPlan::Delete {
        table: "items".into(),
        input: Box::new(LogicalPlan::Empty {
            output: schema.clone(),
            reason: None,
        }),
        filter: Some(bin(
            col_expr(None, "id", ColumnType::BigInt),
            BinaryOp::Eq,
            int_lit(1),
            ColumnType::Boolean,
        )),
        returning: Vec::new(),
    };
    execute_plan(&delete_plan, &mut store).unwrap();
    assert_eq!(store.table_row_count("items").unwrap(), 2);

    // SELECT with OperatorStats profiling
    let select_plan = LogicalPlan::Limit {
        input: Box::new(LogicalPlan::Filter {
            input: Box::new(LogicalPlan::Scan {
                schema: "public".into(),
                table: "items".into(),
                alias: None,
                output: schema.clone(),
                projected_columns: None,
                filter: None,
                index_choice: None,
                pruned_partitions: Vec::new(),
                total_partitions: 0,
                estimated_rows: 2.0,
                cost: 1.0,
            }),
            predicate: bin(
                col_expr(None, "id", ColumnType::BigInt),
                BinaryOp::GtEq,
                int_lit(2),
                ColumnType::Boolean,
            ),
            estimated_rows: 2.0,
            cost: 1.0,
        }),
        limit: Some(1),
        offset: 0,
        estimated_rows: 1.0,
        cost: 1.0,
    };
    let (res, stats) = execute_plan_profiled(&select_plan, &mut store).unwrap();
    assert_eq!(res.active_row_count(), 1);
    assert_eq!(stats.operator, "LimitExec");
    assert_eq!(stats.rows_out, 1);
    assert!(stats.format_explain_analyze().contains("SeqScanExec"));

    // UNION set op
    let setop_plan = LogicalPlan::SetOp {
        op: BoundSetOp::Union,
        all: false,
        left: Box::new(LogicalPlan::Values {
            rows: vec![vec![int_lit(1)], vec![int_lit(2)]],
            output: vec![OutputColumn::new(
                Option::<String>::None,
                "x",
                ColumnType::BigInt,
                false,
            )],
            estimated_rows: 2.0,
            cost: 0.0,
        }),
        right: Box::new(LogicalPlan::Values {
            rows: vec![vec![int_lit(2)], vec![int_lit(3)]],
            output: vec![OutputColumn::new(
                Option::<String>::None,
                "x",
                ColumnType::BigInt,
                false,
            )],
            estimated_rows: 2.0,
            cost: 0.0,
        }),
        output: vec![OutputColumn::new(
            Option::<String>::None,
            "x",
            ColumnType::BigInt,
            false,
        )],
        estimated_rows: 3.0,
        cost: 0.0,
    };
    let union_res = execute_plan(&setop_plan, &mut store).unwrap();
    assert_eq!(union_res.active_row_count(), 3);
}
