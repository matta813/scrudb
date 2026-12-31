//! Integration tests for Milestone M5: Type System & Catalog (Issues #50–#61).

use scrudb_common::{ErrorKind, SqlState};
use scrudb_planner::{
    AlterTableOp, Catalog, CatalogSnapshot, ColumnMeta, ColumnType, ConstraintDef, ConstraintKind,
    DefaultExpr, ForeignKeyAction, IndexKind, IndexMeta, JsonbValue, Numeric, SchemaVersion,
    TableMeta, TemporalValue, ThreeValuedBool, TypedValue, UuidValue, VectorValue, cast_value,
};

#[test]
fn numeric_exact_arithmetic_and_display() {
    let a = Numeric::parse("12.340").unwrap();
    let b = Numeric::parse("0.66").unwrap();
    assert_eq!(a.to_string(), "12.340");
    assert_eq!(a, Numeric::parse("12.34").unwrap());

    let sum = a.checked_add(b).unwrap();
    assert_eq!(sum, Numeric::parse("13").unwrap());
    assert_eq!(sum.to_string(), "13.000");

    let diff = Numeric::parse("0.1")
        .unwrap()
        .checked_add(Numeric::parse("0.2").unwrap())
        .unwrap()
        .checked_sub(Numeric::parse("0.3").unwrap())
        .unwrap();
    assert!(diff.is_zero());

    let prod = Numeric::parse("-1.5")
        .unwrap()
        .checked_mul(Numeric::parse("2.4").unwrap())
        .unwrap();
    assert_eq!(prod, Numeric::parse("-3.6").unwrap());

    let quot = Numeric::parse("1")
        .unwrap()
        .checked_div(Numeric::parse("3").unwrap(), 4)
        .unwrap();
    assert_eq!(quot.to_string(), "0.3333");

    let sci = Numeric::parse("1.25e2").unwrap();
    assert_eq!(sci.to_string(), "125");

    let err = Numeric::parse("10")
        .unwrap()
        .checked_div(Numeric::parse("0").unwrap(), 2)
        .unwrap_err();
    assert_eq!(err.sql_state(), SqlState::DIVISION_BY_ZERO);
}

#[test]
fn temporal_iso8601_roundtrip_and_offsets() {
    let d = TemporalValue::parse_date("2024-02-29").unwrap();
    assert_eq!(d.to_iso8601(), "2024-02-29");
    assert_eq!(d.to_ymd(), Some((2024, 2, 29)));
    assert!(TemporalValue::parse_date("2023-02-29").is_err());

    let t = TemporalValue::parse_time("14:30:05.125000").unwrap();
    assert_eq!(t.to_iso8601(), "14:30:05.125");

    let ts = TemporalValue::from_iso8601("2025-12-31T23:59:59.5").unwrap();
    assert_eq!(
        ts,
        TemporalValue::parse_timestamp("2025-12-31 23:59:59.5").unwrap()
    );
    assert_eq!(ts.to_iso8601(), "2025-12-31T23:59:59.5");

    let tz_utc = TemporalValue::parse_timestamptz("2025-06-01T12:00:00Z").unwrap();
    let tz_plus = TemporalValue::parse_timestamptz("2025-06-01T14:00:00+02:00").unwrap();
    assert_eq!(tz_utc, tz_plus);
    assert_eq!(tz_plus.to_iso8601(), "2025-06-01T12:00:00Z");

    let iv = TemporalValue::parse_interval("P2DT3H4M5.5S").unwrap();
    assert_eq!(iv.to_iso8601(), "P2DT3H4M5.5S");
    let neg_iv = TemporalValue::parse_interval("-PT15M").unwrap();
    assert_eq!(neg_iv.to_iso8601(), "-PT15M");
}

#[test]
fn uuid_parse_display_and_deterministic_v7() {
    let parsed = UuidValue::parse("550E8400-E29B-41D4-A716-446655440000").unwrap();
    assert_eq!(parsed.to_string(), "550e8400-e29b-41d4-a716-446655440000");

    let compact = UuidValue::parse("550e8400e29b41d4a716446655440000").unwrap();
    assert_eq!(parsed, compact);
    assert_eq!(parsed.version(), 4);

    let ts = 1_767_189_600_000_u64;
    let u1 = UuidValue::new_v7_from_seed(ts, 42, 0);
    let u2 = UuidValue::new_v7_from_seed(ts, 42, 0);
    let u3 = UuidValue::new_v7_from_seed(ts + 10, 42, 0);
    assert_eq!(u1, u2);
    assert_eq!(u1.version(), 7);
    assert_eq!(u1.variant(), 0b10);
    assert_eq!(u1.timestamp_ms(), Some(ts));
    assert!(u3 > u1);
}

#[test]
fn jsonb_canonical_binary_lookup_containment_and_key_exists() {
    let a = JsonbValue::parse(r#"{"z":1,"a":{"b":[10,20,"ok"]},"tags":["rust","sql"]}"#).unwrap();
    let b = JsonbValue::parse(r#"{"tags":["rust","sql"],"a":{"b":[10,20,"ok"]},"z":1}"#).unwrap();

    // Canonical sorted-key JSON & binary representation match regardless of input order.
    assert_eq!(a.to_bytes(), b.to_bytes());
    assert_eq!(
        a.to_json_string(),
        r#"{"a":{"b":[10,20,"ok"]},"tags":["rust","sql"],"z":1}"#
    );
    assert_eq!(JsonbValue::from_bytes(&a.to_bytes()).unwrap(), a);

    // Path lookup: ->, ->>, #>
    assert_eq!(a.get_key("z"), Some(&JsonbValue::Int(1)));
    assert_eq!(a.get_key_text("z").as_deref(), Some("1"));
    assert_eq!(a.get_path_text(&["a", "b", "2"]).as_deref(), Some("ok"));
    assert_eq!(a.get_key("missing"), None);

    // Containment @>
    let sub = JsonbValue::parse(r#"{"a":{"b":[20]},"tags":["sql"]}"#).unwrap();
    assert!(a.contains(&sub));
    let non_sub = JsonbValue::parse(r#"{"a":{"b":[999]}}"#).unwrap();
    assert!(!a.contains(&non_sub));

    // Key existence ?, ?|, ?&
    assert!(a.has_key("tags"));
    assert!(!a.has_key("missing"));
    assert!(a.has_any_key(&["nope", "z"]));
    assert!(a.has_all_keys(&["a", "z", "tags"]));
    assert!(!a.has_all_keys(&["a", "missing"]));
    assert!(a.get_key("tags").unwrap().has_key("rust"));
}

#[test]
fn vector_metrics_and_dimension_validation() {
    let v1 = VectorValue::with_dim(3, vec![1.0, 0.0, 0.0]).unwrap();
    let v2 = VectorValue::with_dim(3, vec![0.0, 3.0, 4.0]).unwrap();
    let wrong_dim = VectorValue::new(vec![1.0, 2.0]).unwrap();

    assert!((v2.norm() - 5.0).abs() < 1e-6);
    assert!((v1.inner_product(&v2).unwrap() - 0.0).abs() < 1e-6);
    assert!((v1.cosine_distance(&v2).unwrap() - 1.0).abs() < 1e-6);
    assert!(
        (v1.l2_distance(&VectorValue::parse("[4.0, 4.0, 0.0]").unwrap())
            .unwrap()
            - 5.0)
            .abs()
            < 1e-6
    );

    assert!(VectorValue::with_dim(3, vec![1.0, 2.0]).is_err());
    assert!(v1.validate_dim(4).is_err());
    assert!(v1.l2_distance(&wrong_dim).is_err());
    assert!(v1.cosine_distance(&wrong_dim).is_err());
    assert!(VectorValue::new(vec![f32::NAN, 1.0]).is_err());
    assert!(
        v1.cosine_distance(&VectorValue::new(vec![0.0, 0.0, 0.0]).unwrap())
            .is_err()
    );
}

#[test]
fn three_valued_bool_complete_truth_tables() {
    use ThreeValuedBool::{False, True, Unknown};

    // AND truth table
    assert_eq!(True.sql_and(True), True);
    assert_eq!(True.sql_and(False), False);
    assert_eq!(True.sql_and(Unknown), Unknown);
    assert_eq!(False.sql_and(True), False);
    assert_eq!(False.sql_and(False), False);
    assert_eq!(False.sql_and(Unknown), False);
    assert_eq!(Unknown.sql_and(True), Unknown);
    assert_eq!(Unknown.sql_and(False), False);
    assert_eq!(Unknown.sql_and(Unknown), Unknown);

    // OR truth table
    assert_eq!(True.sql_or(True), True);
    assert_eq!(True.sql_or(False), True);
    assert_eq!(True.sql_or(Unknown), True);
    assert_eq!(False.sql_or(True), True);
    assert_eq!(False.sql_or(False), False);
    assert_eq!(False.sql_or(Unknown), Unknown);
    assert_eq!(Unknown.sql_or(True), True);
    assert_eq!(Unknown.sql_or(False), Unknown);
    assert_eq!(Unknown.sql_or(Unknown), Unknown);

    // NOT truth table
    assert_eq!(True.sql_not(), False);
    assert_eq!(False.sql_not(), True);
    assert_eq!(Unknown.sql_not(), Unknown);

    assert!(Unknown.is_unknown());
    assert!(Unknown.is_not_true());
    assert!(Unknown.is_not_false());
    assert_eq!(ThreeValuedBool::from_option(None), Unknown);
    assert_eq!(True.to_option(), Some(true));
}

#[test]
fn cast_value_conversions_and_validation() {
    assert_eq!(
        cast_value(&TypedValue::Null, &ColumnType::Int).unwrap(),
        TypedValue::Null
    );
    assert_eq!(
        cast_value(&TypedValue::Text("42".into()), &ColumnType::BigInt).unwrap(),
        TypedValue::BigInt(42)
    );
    assert_eq!(
        cast_value(&TypedValue::Text("yes".into()), &ColumnType::Boolean).unwrap(),
        TypedValue::Boolean(true)
    );
    assert_eq!(
        cast_value(&TypedValue::Text("99.95".into()), &ColumnType::Numeric).unwrap(),
        TypedValue::Numeric(Numeric::parse("99.95").unwrap())
    );
    assert!(
        cast_value(
            &TypedValue::Text("[1,2]".into()),
            &ColumnType::Vector(Some(3))
        )
        .is_err()
    );
    assert!(
        cast_value(
            &TypedValue::Text("[1,2,3]".into()),
            &ColumnType::Vector(Some(3))
        )
        .is_ok()
    );
    assert!(cast_value(&TypedValue::BigInt(i64::MAX), &ColumnType::Int).is_err());
}

#[test]
fn constraints_defaults_and_alter_table_evolution() {
    let mut snap = CatalogSnapshot::new();
    assert_eq!(snap.version(), SchemaVersion::INITIAL);

    let users = TableMeta::new(
        "public",
        "users",
        vec![
            ColumnMeta::new("id", ColumnType::BigInt),
            ColumnMeta::new("email", ColumnType::Text),
        ],
        10.0,
    )
    .with_index(IndexMeta::new(
        "idx_users_email",
        "users",
        IndexKind::BTree,
        vec!["email".into()],
    ));
    let v2 = snap
        .register_table(
            users,
            vec![
                ConstraintDef::primary_key("pk_users", vec!["id".into()]),
                ConstraintDef::unique("uq_users_email", vec!["email".into()]),
            ],
            vec![("id".into(), DefaultExpr::identity(1, 1))],
        )
        .unwrap();
    assert_eq!(v2, SchemaVersion(2));

    let orders = TableMeta::new(
        "public",
        "orders",
        vec![
            ColumnMeta::new("id", ColumnType::Uuid),
            ColumnMeta::new("user_id", ColumnType::BigInt),
            ColumnMeta::new("amount", ColumnType::Numeric),
        ],
        20.0,
    );
    snap.register_table(
        orders,
        vec![
            ConstraintDef::primary_key("pk_orders", vec!["id".into()]),
            ConstraintDef::foreign_key(
                "fk_orders_user",
                vec!["user_id".into()],
                "users",
                vec!["id".into()],
                ForeignKeyAction::Cascade,
            ),
            ConstraintDef::check("chk_amount_pos", vec!["amount".into()], "amount > 0"),
        ],
        vec![("id".into(), DefaultExpr::UuidV7)],
    )
    .unwrap();

    // Verify default evaluation
    let mut id_def = snap.column_default(None, "users", "id").unwrap().clone();
    assert_eq!(id_def.evaluate(0, 0), TypedValue::BigInt(1));
    assert_eq!(id_def.evaluate(0, 0), TypedValue::BigInt(2));

    let mut uuid_def = snap.column_default(None, "orders", "id").unwrap().clone();
    match uuid_def.evaluate(1_767_189_600_000, 7) {
        TypedValue::Uuid(u) => assert_eq!(u.version(), 7),
        other => panic!("expected UUID, got {other:?}"),
    }

    // Transactional DDL: ADD COLUMN, RENAME COLUMN, DROP/ADD CONSTRAINT, RENAME TABLE
    let mut tx = snap.begin_ddl();
    tx.apply_alter_table(
        None,
        "users",
        AlterTableOp::AddColumn {
            column: ColumnMeta::new("age", ColumnType::Int),
            default: Some(DefaultExpr::Literal(TypedValue::Int(0))),
            constraints: vec![ConstraintDef::check(
                "chk_age",
                vec!["age".into()],
                "age >= 0",
            )],
        },
    )
    .unwrap();
    tx.apply_alter_table(
        None,
        "users",
        AlterTableOp::RenameColumn {
            old_name: "email".into(),
            new_name: "email_addr".into(),
        },
    )
    .unwrap();
    tx.apply_alter_table(
        None,
        "users",
        AlterTableOp::DropConstraint {
            name: "chk_age".into(),
            if_exists: false,
        },
    )
    .unwrap();
    tx.apply_alter_table(
        None,
        "users",
        AlterTableOp::AddConstraint {
            constraint: ConstraintDef::new("nn_age", vec!["age".into()], ConstraintKind::NotNull),
        },
    )
    .unwrap();
    tx.apply_alter_table(
        None,
        "users",
        AlterTableOp::RenameTable {
            new_name: "accounts".into(),
        },
    )
    .unwrap();

    // Before commit, original snapshot is unchanged.
    assert!(snap.get_table(None, "users").is_some());
    assert!(snap.get_table(None, "accounts").is_none());

    snap.commit_ddl(tx).unwrap();
    assert!(snap.get_table(None, "users").is_none());
    let accounts = snap.get_table(None, "accounts").unwrap();
    assert!(accounts.column("email_addr").is_some());
    assert!(!accounts.column("age").unwrap().nullable);
    assert_eq!(accounts.indexes[0].table, "accounts");
    assert_eq!(accounts.indexes[0].columns, vec!["email_addr".to_string()]);

    // Conflict detection when base version has moved forward.
    let stale_tx = snap.begin_ddl();
    snap.apply_alter_table(
        None,
        "accounts",
        AlterTableOp::DropColumn {
            name: "age".into(),
            if_exists: false,
        },
    )
    .unwrap();
    let err = snap.commit_ddl(stale_tx).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::SerializationFailure);
}
