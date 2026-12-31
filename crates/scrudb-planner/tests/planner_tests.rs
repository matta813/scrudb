//! End-to-end integration tests for `scrudb-planner` (parse -> bind -> optimize -> explain).

use scrudb_common::SqlState;
use scrudb_planner::{
    Binder, ColumnMeta, ColumnStats, ColumnType, ExplainFormat, InMemoryCatalog, IndexKind,
    IndexMeta, LogicalPlan, Optimizer, PartitionMeta, StatValue, TableMeta, TableStats, ViewDef,
    explain_plan,
};
use scrudb_sql::{Statement, parse_sql};

fn sample_catalog() -> InMemoryCatalog {
    let mut catalog = InMemoryCatalog::new();

    let mut users_stats = TableStats::new(10_000.0);
    users_stats.insert_column(
        "id",
        ColumnStats::new(0.0, 10_000.0).with_bounds(StatValue::Int(1), StatValue::Int(10_000)),
    );
    users_stats.insert_column("email", ColumnStats::new(0.0, 10_000.0));
    users_stats.insert_column(
        "age",
        ColumnStats::new(0.05, 80.0).with_bounds(StatValue::Int(18), StatValue::Int(97)),
    );

    let users = TableMeta::new(
        "public",
        "users",
        vec![
            ColumnMeta::new("id", ColumnType::Int).primary_key(),
            ColumnMeta::new("name", ColumnType::Text).not_null(),
            ColumnMeta::new("email", ColumnType::Text).unique(),
            ColumnMeta::new("age", ColumnType::Int),
        ],
        10_000.0,
    )
    .with_stats(users_stats)
    .with_index(
        IndexMeta::new("idx_users_id", "users", IndexKind::BTree, vec!["id".into()])
            .with_unique(true)
            .with_include_cols(vec!["name".into()]),
    )
    .with_index(IndexMeta::new(
        "idx_users_email",
        "users",
        IndexKind::Hash,
        vec!["email".into()],
    ));

    let mut orders_stats = TableStats::new(100_000.0);
    orders_stats.insert_column(
        "user_id",
        ColumnStats::new(0.0, 10_000.0).with_bounds(StatValue::Int(1), StatValue::Int(10_000)),
    );
    orders_stats.insert_column(
        "year",
        ColumnStats::new(0.0, 4.0).with_bounds(StatValue::Int(2022), StatValue::Int(2025)),
    );

    let orders = TableMeta::new(
        "public",
        "orders",
        vec![
            ColumnMeta::new("id", ColumnType::Int).primary_key(),
            ColumnMeta::new("user_id", ColumnType::Int).not_null(),
            ColumnMeta::new("amount", ColumnType::Float).not_null(),
            ColumnMeta::new("year", ColumnType::Int).not_null(),
        ],
        100_000.0,
    )
    .with_stats(orders_stats)
    .with_index(IndexMeta::new(
        "idx_orders_user_id",
        "orders",
        IndexKind::BTree,
        vec!["user_id".into()],
    ))
    .with_partition(PartitionMeta::new(
        "orders_2022",
        "year",
        Some(StatValue::Int(2022)),
        Some(StatValue::Int(2022)),
        25_000.0,
    ))
    .with_partition(PartitionMeta::new(
        "orders_2023",
        "year",
        Some(StatValue::Int(2023)),
        Some(StatValue::Int(2023)),
        25_000.0,
    ))
    .with_partition(PartitionMeta::new(
        "orders_2024",
        "year",
        Some(StatValue::Int(2024)),
        Some(StatValue::Int(2024)),
        25_000.0,
    ))
    .with_partition(PartitionMeta::new(
        "orders_2025",
        "year",
        Some(StatValue::Int(2025)),
        Some(StatValue::Int(2025)),
        25_000.0,
    ));

    let items = TableMeta::new(
        "public",
        "items",
        vec![
            ColumnMeta::new("id", ColumnType::Int).primary_key(),
            ColumnMeta::new("order_id", ColumnType::Int).not_null(),
            ColumnMeta::new("sku", ColumnType::Text).not_null(),
        ],
        500_000.0,
    );

    catalog.register_table(users);
    catalog.register_table(orders);
    catalog.register_table(items);
    catalog
}

fn plan_sql(catalog: &InMemoryCatalog, sql: &str) -> LogicalPlan {
    let stmts = parse_sql(sql).expect("SQL should parse");
    let mut binder = Binder::new(catalog);
    let logical = binder
        .bind_statement(&stmts[0])
        .expect("SQL should bind cleanly");
    let optimizer = Optimizer::new(catalog);
    optimizer.optimize(logical)
}

#[test]
fn wildcard_and_qualified_wildcard_expansion() {
    let cat = sample_catalog();
    let plan = plan_sql(&cat, "SELECT u.* FROM users AS u");
    let out = plan.output_schema();
    assert_eq!(out.len(), 4);
    assert_eq!(out[0].name, "id");
    assert_eq!(out[1].name, "name");
    assert_eq!(out[2].name, "email");
    assert_eq!(out[3].name, "age");
}

#[test]
fn ambiguous_column_error_sqlstate() {
    let cat = sample_catalog();
    let stmts =
        parse_sql("SELECT id FROM users JOIN orders ON users.id = orders.user_id").expect("parse");
    let mut binder = Binder::new(&cat);
    let err = binder.bind_statement(&stmts[0]).unwrap_err();
    assert_eq!(err.sql_state(), SqlState::AMBIGUOUS_COLUMN);
}

#[test]
fn undefined_table_and_column_errors() {
    let cat = sample_catalog();
    let stmts = parse_sql("SELECT x FROM missing_table").expect("parse");
    let mut binder = Binder::new(&cat);
    assert_eq!(
        binder.bind_statement(&stmts[0]).unwrap_err().sql_state(),
        SqlState::UNDEFINED_TABLE
    );

    let stmts = parse_sql("SELECT nonexistent FROM users").expect("parse");
    let mut binder = Binder::new(&cat);
    assert_eq!(
        binder.bind_statement(&stmts[0]).unwrap_err().sql_state(),
        SqlState::UNDEFINED_COLUMN
    );
}

#[test]
fn circular_view_detection() {
    let mut cat = sample_catalog();
    let v1_query = match parse_sql("SELECT * FROM v2").unwrap().pop().unwrap() {
        Statement::Query(q) => q,
        _ => unreachable!(),
    };
    let v2_query = match parse_sql("SELECT * FROM v1").unwrap().pop().unwrap() {
        Statement::Query(q) => q,
        _ => unreachable!(),
    };
    cat.register_view(ViewDef::new("public", "v1", Vec::new(), v1_query));
    cat.register_view(ViewDef::new("public", "v2", Vec::new(), v2_query));

    let stmts = parse_sql("SELECT * FROM v1").unwrap();
    let mut binder = Binder::new(&cat);
    let err = binder.bind_statement(&stmts[0]).unwrap_err();
    assert!(
        err.message().contains("circular view"),
        "unexpected error: {err}"
    );
}

#[test]
fn constant_folding_eliminates_dead_branch() {
    let cat = sample_catalog();
    let plan = plan_sql(&cat, "SELECT id, name FROM users WHERE 1 = 0");
    match plan {
        LogicalPlan::Project { input, .. } => {
            assert!(matches!(*input, LogicalPlan::Empty { .. }));
        }
        LogicalPlan::Empty { .. } => {}
        other => panic!("expected Empty under Project, got {other:?}"),
    }
}

#[test]
fn covering_index_selection_and_projection_pruning() {
    let cat = sample_catalog();
    let plan = plan_sql(&cat, "SELECT id, name FROM users WHERE id = 42 AND true");
    let LogicalPlan::Project { input, .. } = &plan else {
        panic!("expected Project, got {plan:?}");
    };
    let LogicalPlan::Scan {
        index_choice,
        projected_columns,
        ..
    } = input.as_ref()
    else {
        panic!("expected Scan under Project, got {input:?}");
    };
    let choice = index_choice.as_ref().expect("should pick covering index");
    assert_eq!(choice.index_name, "idx_users_id");
    assert!(choice.covering);
    assert_eq!(
        projected_columns.as_deref(),
        Some(&["id".to_string(), "name".to_string()][..])
    );
}

#[test]
fn partition_pruning_on_orders_year() {
    let cat = sample_catalog();
    let plan = plan_sql(&cat, "SELECT id, amount FROM orders WHERE year = 2025");
    let LogicalPlan::Project { input, .. } = &plan else {
        panic!("expected Project");
    };
    let LogicalPlan::Scan {
        pruned_partitions,
        total_partitions,
        ..
    } = input.as_ref()
    else {
        panic!("expected Scan");
    };
    assert_eq!(*total_partitions, 4);
    assert_eq!(pruned_partitions.len(), 3);
    assert!(pruned_partitions.contains(&"orders_2022".to_string()));
    assert!(pruned_partitions.contains(&"orders_2023".to_string()));
    assert!(pruned_partitions.contains(&"orders_2024".to_string()));
}

#[test]
fn join_pushdown_and_explain_formats() {
    let cat = sample_catalog();
    let plan = plan_sql(
        &cat,
        "SELECT u.name, o.amount FROM users u INNER JOIN orders o ON u.id = o.user_id WHERE o.year = 2024 ORDER BY o.amount DESC LIMIT 10",
    );

    let text = explain_plan(&plan, ExplainFormat::Text);
    assert!(text.contains("Limit (10)"));
    assert!(text.contains("Sort (Top-N: 10)"));
    assert!(text.contains("Hash Join (INNER)"));
    assert!(text.contains("Partitions Pruned: 3/4"));

    let tree = explain_plan(&plan, ExplainFormat::Tree);
    assert!(tree.contains("└──") || tree.contains("├──"));
    assert!(tree.contains("Hash Join (INNER)"));

    let json = explain_plan(&plan, ExplainFormat::Json);
    assert!(json.trim_start().starts_with('{'));
    assert!(json.trim_end().ends_with('}'));
    assert!(json.contains("\"node\": \"Limit (10)\""));
    assert!(json.contains("\"pruned_partitions\":"));
}

#[test]
fn three_way_join_dp_reorder() {
    let cat = sample_catalog();
    let plan = plan_sql(
        &cat,
        "SELECT u.name, o.id, i.sku FROM items i JOIN orders o ON i.order_id = o.id JOIN users u ON o.user_id = u.id",
    );
    assert!(plan.cost() > 0.0);
    assert!(plan.estimated_rows() >= 1.0);
    let text = explain_plan(&plan, ExplainFormat::Text);
    assert!(text.contains("Hash Join (INNER)"));
}

#[test]
fn exists_decorrelates_to_semi_join() {
    let cat = sample_catalog();
    let plan = plan_sql(
        &cat,
        "SELECT id FROM users WHERE EXISTS (SELECT 1 FROM orders WHERE year = 2025)",
    );
    let text = explain_plan(&plan, ExplainFormat::Text);
    assert!(text.contains("SEMI"), "expected SEMI join in plan:\n{text}");
}

#[test]
fn dml_and_explain_statement_binding() {
    let cat = sample_catalog();
    let ins = plan_sql(
        &cat,
        "INSERT INTO users (id, name, email) VALUES (1, 'Alice', 'a@example.com')",
    );
    assert!(matches!(ins, LogicalPlan::Insert { .. }));

    let upd = plan_sql(&cat, "UPDATE users SET name = 'Bob' WHERE id = 1");
    assert!(matches!(upd, LogicalPlan::Update { .. }));

    let del = plan_sql(&cat, "DELETE FROM users WHERE id = 1");
    assert!(matches!(del, LogicalPlan::Delete { .. }));

    let exp = plan_sql(&cat, "EXPLAIN SELECT id FROM users WHERE id = 1");
    assert!(matches!(exp, LogicalPlan::Explain { .. }));
}

#[test]
fn function_overload_error() {
    let cat = sample_catalog();
    let stmts = parse_sql("SELECT SUM(name) FROM users").expect("parse");
    let mut binder = Binder::new(&cat);
    assert!(binder.bind_statement(&stmts[0]).is_err());
}
