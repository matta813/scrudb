//! Integration tests for Milestone M11: Time-Travel, HTAP & Events.

use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use scrudb_common::ErrorKind;
use scrudb_exec::batch::ScalarValue;
use scrudb_exec::events::{
    CdcOp, CdcStream, NotifyBroker, SandboxLimits, SqlUdf, TriggerDef, TriggerEvent,
    TriggerRegistry, TriggerTiming, WasmOp, WasmUdfModule, WasmUdfSandbox,
};
use scrudb_exec::htap::{
    ColumnEncoding, ColumnarSegment, PartitionGranularity, TimePartitionPolicy, read_csv_file,
    read_json_file, unified_scan, write_csv_file,
};
use scrudb_exec::timetravel::{
    BranchManager, RowDiff, SnapshotHistory, diff_tables, three_way_merge,
};
use scrudb_planner::{ColumnType, OutputColumn};

fn sample_schema() -> Vec<OutputColumn> {
    vec![
        OutputColumn {
            relation: None,
            name: "id".to_string(),
            data_type: ColumnType::BigInt,
            nullable: false,
        },
        OutputColumn {
            relation: None,
            name: "name".to_string(),
            data_type: ColumnType::Text,
            nullable: true,
        },
    ]
}

fn unique_temp_path(name: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after epoch")
        .as_nanos();
    std::env::temp_dir().join(format!("scrudb_m11_{nanos}_{name}"))
}

#[test]
fn timetravel_as_of_timestamp_and_lsn() {
    let mut history = SnapshotHistory::new();
    let schema = sample_schema();

    history.record_snapshot(
        "users",
        1000,
        1,
        schema.clone(),
        vec![vec![
            ScalarValue::Int64(1),
            ScalarValue::Text("alice".into()),
        ]],
    );
    history.record_snapshot(
        "users",
        2000,
        5,
        schema.clone(),
        vec![
            vec![ScalarValue::Int64(1), ScalarValue::Text("alice".into())],
            vec![ScalarValue::Int64(2), ScalarValue::Text("bob".into())],
        ],
    );
    history.record_snapshot(
        "users",
        3000,
        10,
        schema,
        vec![
            vec![ScalarValue::Int64(1), ScalarValue::Text("alice_v2".into())],
            vec![ScalarValue::Int64(2), ScalarValue::Text("bob".into())],
            vec![ScalarValue::Int64(3), ScalarValue::Text("carol".into())],
        ],
    );

    assert!(history.as_of_timestamp("users", 500).is_none());
    assert_eq!(
        history.as_of_timestamp("users", 1500).unwrap().row_count(),
        1
    );
    assert_eq!(history.as_of_timestamp("users", 2000).unwrap().lsn, 5);
    assert_eq!(
        history.as_of_timestamp("users", 9999).unwrap().row_count(),
        3
    );

    assert!(history.as_of_lsn("users", 0).is_none());
    assert_eq!(history.as_of_lsn("users", 4).unwrap().row_count(), 1);
    assert_eq!(history.as_of_lsn("users", 5).unwrap().row_count(), 2);
    assert_eq!(history.as_of_lsn("users", 100).unwrap().lsn, 10);
    assert_eq!(history.len(), 3);
}

#[test]
fn branch_manager_zero_copy_cow() {
    let mut mgr = BranchManager::new();
    mgr.set_table(
        "items",
        sample_schema(),
        vec![vec![
            ScalarValue::Int64(1),
            ScalarValue::Text("orig".into()),
        ]],
    );

    mgr.create_branch("feature").unwrap();
    assert_eq!(mgr.list_branches(), vec!["feature", "main"]);

    // Before mutation, both branches share the exact same Arc row buffer.
    let main_arc = mgr.get_table_arc("main", "items").unwrap().clone();
    let feat_arc = mgr.get_table_arc("feature", "items").unwrap().clone();
    assert!(Arc::ptr_eq(&main_arc, &feat_arc));

    mgr.checkout("feature").unwrap();
    mgr.mutate_rows("items", |rows| {
        rows.push(vec![ScalarValue::Int64(2), ScalarValue::Text("new".into())]);
    })
    .unwrap();

    // After mutation, feature diverged (CoW) while main stayed untouched.
    let feat_after = mgr.get_table_arc("feature", "items").unwrap();
    assert!(!Arc::ptr_eq(&main_arc, feat_after));
    assert_eq!(mgr.branch_table_on("main", "items").unwrap().len(), 1);
    assert_eq!(mgr.branch_table_on("feature", "items").unwrap().len(), 2);
}

#[test]
fn diff_and_three_way_merge_with_conflicts() {
    let base = vec![
        vec![ScalarValue::Int64(1), ScalarValue::Text("a".into())],
        vec![ScalarValue::Int64(2), ScalarValue::Text("b".into())],
        vec![ScalarValue::Int64(3), ScalarValue::Text("c".into())],
    ];
    let ours = vec![
        vec![ScalarValue::Int64(1), ScalarValue::Text("a_ours".into())],
        vec![
            ScalarValue::Int64(2),
            ScalarValue::Text("b_conflict_o".into()),
        ],
        vec![ScalarValue::Int64(4), ScalarValue::Text("d_ours".into())],
    ];
    let theirs = vec![
        vec![ScalarValue::Int64(1), ScalarValue::Text("a".into())],
        vec![
            ScalarValue::Int64(2),
            ScalarValue::Text("b_conflict_t".into()),
        ],
        vec![ScalarValue::Int64(3), ScalarValue::Text("c".into())],
        vec![ScalarValue::Int64(5), ScalarValue::Text("e_theirs".into())],
    ];

    let diffs = diff_tables(&base, &ours).unwrap();
    assert!(diffs.iter().any(|d| matches!(d, RowDiff::Modified { .. })));
    assert!(diffs.iter().any(|d| matches!(d, RowDiff::Deleted { .. })));
    assert!(diffs.iter().any(|d| matches!(d, RowDiff::Added { .. })));

    let merge = three_way_merge(&base, &ours, &theirs).unwrap();
    assert!(!merge.is_clean());
    assert_eq!(merge.conflicts.len(), 1);
    assert_eq!(
        merge.conflicts[0].ours,
        Some(vec![
            ScalarValue::Int64(2),
            ScalarValue::Text("b_conflict_o".into())
        ])
    );
    assert_eq!(
        merge.conflicts[0].theirs,
        Some(vec![
            ScalarValue::Int64(2),
            ScalarValue::Text("b_conflict_t".into())
        ])
    );
    // Row 1 keeps ours, row 3 deleted by ours, row 4 added by ours, row 5 added by theirs.
    assert_eq!(merge.merged.len(), 3);
}

#[test]
fn csv_and_jsonl_roundtrip() {
    let csv_path = unique_temp_path("data.csv");
    let headers = vec!["id".to_string(), "note".to_string(), "score".to_string()];
    let rows = vec![
        vec![
            ScalarValue::Int64(1),
            ScalarValue::Text("hello, \"world\"".into()),
            ScalarValue::Float64(9.5),
        ],
        vec![
            ScalarValue::Int64(2),
            ScalarValue::Null,
            ScalarValue::Float64(4.0),
        ],
    ];

    write_csv_file(&csv_path, &headers, &rows).unwrap();
    let (read_headers, read_rows) = read_csv_file(&csv_path).unwrap();
    assert_eq!(read_headers, headers);
    assert_eq!(read_rows.len(), 2);
    assert_eq!(read_rows[0][0], ScalarValue::Int64(1));
    assert_eq!(
        read_rows[0][1],
        ScalarValue::Text("hello, \"world\"".into())
    );
    assert_eq!(read_rows[1][1], ScalarValue::Null);
    let _ = fs::remove_file(&csv_path);

    let json_path = unique_temp_path("data.jsonl");
    fs::write(
        &json_path,
        "{\"id\":1,\"tag\":\"alpha\",\"ok\":true}\n{\"id\":2,\"tag\":\"beta\",\"extra\":42}\n",
    )
    .unwrap();
    let (j_headers, j_rows) = read_json_file(&json_path).unwrap();
    assert_eq!(j_headers, vec!["id", "tag", "ok", "extra"]);
    assert_eq!(j_rows.len(), 2);
    assert_eq!(j_rows[0][2], ScalarValue::Bool(true));
    assert_eq!(j_rows[0][3], ScalarValue::Null);
    assert_eq!(j_rows[1][2], ScalarValue::Null);
    assert_eq!(j_rows[1][3], ScalarValue::Int64(42));
    let _ = fs::remove_file(&json_path);
}

#[test]
fn columnar_segment_compression_and_pruning() {
    let cols = vec!["ts".to_string(), "region".to_string()];
    let seg1_rows: Vec<Vec<ScalarValue>> = (0..10)
        .map(|i| vec![ScalarValue::Int64(i), ScalarValue::Text("eu".into())])
        .collect();
    let seg2_rows: Vec<Vec<ScalarValue>> = (100..110)
        .map(|i| vec![ScalarValue::Int64(i), ScalarValue::Text("us".into())])
        .collect();

    let seg1 = ColumnarSegment::from_rows(&cols, &seg1_rows).unwrap();
    let seg2 = ColumnarSegment::from_rows(&cols, &seg2_rows).unwrap();

    // Repeated region column selects RLE encoding.
    assert!(matches!(
        seg1.columns()[1].encoding,
        ColumnEncoding::Rle { .. }
    ));
    assert_eq!(seg1.decode_rows().unwrap(), seg1_rows);
    assert!(seg1.can_prune_eq("region", &ScalarValue::Text("ap".into())));
    assert!(!seg1.can_prune_eq("region", &ScalarValue::Text("eu".into())));

    let hot = vec![vec![
        ScalarValue::Int64(105),
        ScalarValue::Text("us".into()),
    ]];
    let res = unified_scan(
        &hot,
        &[seg1, seg2],
        "ts",
        0,
        Some(&ScalarValue::Int64(100)),
        Some(&ScalarValue::Int64(102)),
    )
    .unwrap();
    assert_eq!(res.segments_pruned, 1);
    assert_eq!(res.segments_scanned, 1);
    assert_eq!(res.rows.len(), 3);
}

#[test]
fn time_partition_policy_bucket_and_retention() {
    let policy = TimePartitionPolicy::new("events", PartitionGranularity::Daily);
    let ms_per_day = 86_400_000u64;
    // 1970-01-01, 1970-01-02, 1970-01-10
    let b1 = policy.bucket_name(0);
    let b2 = policy.bucket_name(ms_per_day);
    let b10 = policy.bucket_name(9 * ms_per_day);
    assert_eq!(b1, "events_1970_01_01");
    assert_eq!(b2, "events_1970_01_02");
    assert_eq!(b10, "events_1970_01_10");

    let expired = policy.expired_partitions(
        &[b1.clone(), b2.clone(), b10],
        10 * ms_per_day,
        5 * ms_per_day,
    );
    assert_eq!(expired, vec![b1, b2]);
}

#[test]
fn cdc_stream_filter_and_consumer_offset() {
    let mut stream = CdcStream::new();
    let l1 = stream.emit("orders", CdcOp::Insert, "{\"id\":1}");
    let _l2 = stream.emit("users", CdcOp::Update, "{\"id\":7}");
    let l3 = stream.emit("orders", CdcOp::Delete, "{\"id\":1}");

    assert_eq!(stream.latest_lsn(), l3);
    stream.register_consumer("billing", Some("orders".into()), 0);

    let first = stream.poll_consumer("billing", 1).unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].lsn, l1);
    assert_eq!(stream.consumer_offset("billing"), Some(l1));

    let second = stream.poll_consumer("billing", 10).unwrap();
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].lsn, l3);
    assert_eq!(stream.consumer_offset("billing"), Some(l3));

    assert!(stream.poll_consumer("billing", 10).unwrap().is_empty());
}

#[test]
fn notify_broker_delivers_only_on_commit() {
    let mut broker = NotifyBroker::new();
    broker.listen("sub_a", "jobs");

    broker.notify(1, "jobs", "should_rollback");
    assert_eq!(broker.pending_count(1), 1);
    assert!(broker.drain_notifications("sub_a").is_empty());

    assert_eq!(broker.rollback_txn(1), 1);
    assert_eq!(broker.commit_txn(1), 0);
    assert!(broker.drain_notifications("sub_a").is_empty());

    broker.notify(2, "jobs", "committed_msg");
    assert!(broker.drain_notifications("sub_a").is_empty());
    assert_eq!(broker.commit_txn(2), 1);

    let delivered = broker.drain_notifications("sub_a");
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].payload, "committed_msg");
    assert_eq!(delivered[0].txn_id, 2);
}

#[test]
fn triggers_udf_and_wasm_sandbox_limits() {
    let fired = Arc::new(AtomicUsize::new(0));
    let fired_clone = Arc::clone(&fired);
    let mut triggers = TriggerRegistry::new();
    triggers
        .register(TriggerDef {
            name: "audit_ins".into(),
            table: "Orders".into(),
            timing: TriggerTiming::After,
            event: TriggerEvent::Insert,
            handler: Arc::new(move |_ctx| {
                fired_clone.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }),
        })
        .unwrap();

    let count = triggers
        .fire(
            "orders",
            TriggerTiming::After,
            TriggerEvent::Insert,
            None,
            None,
        )
        .unwrap();
    assert_eq!(count, 1);
    assert_eq!(fired.load(Ordering::SeqCst), 1);

    let udf = SqlUdf::new("double", 1, |args| {
        Ok(ScalarValue::Int64(args[0].as_i64().unwrap() * 2))
    });
    assert_eq!(
        udf.call(&[ScalarValue::Int64(21)]).unwrap(),
        ScalarValue::Int64(42)
    );

    let sandbox = WasmUdfSandbox::new(SandboxLimits {
        max_fuel: 4,
        max_memory_bytes: 1024,
    });

    // Valid module fits within fuel & memory limits.
    let add_mod = WasmUdfModule {
        name: "add_one".into(),
        instructions: vec![
            WasmOp::LoadArg(0),
            WasmOp::PushConst(1),
            WasmOp::Add,
            WasmOp::Return,
        ],
        memory_required_bytes: 64,
    };
    let ok = sandbox.execute(&add_mod, &[ScalarValue::Int64(9)]).unwrap();
    assert_eq!(ok.value, ScalarValue::Int64(10));
    assert_eq!(ok.fuel_used, 4);

    // Fuel overflow is rejected.
    let slow_mod = WasmUdfModule {
        name: "too_much_fuel".into(),
        instructions: vec![
            WasmOp::PushConst(1),
            WasmOp::PushConst(1),
            WasmOp::Add,
            WasmOp::PushConst(1),
            WasmOp::Add,
            WasmOp::Return,
        ],
        memory_required_bytes: 64,
    };
    let err = sandbox.execute(&slow_mod, &[]).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::QueryCanceled);

    // IO attempt is denied.
    let io_mod = WasmUdfModule {
        name: "bad_io".into(),
        instructions: vec![WasmOp::HostIoAttempt("/etc/passwd")],
        memory_required_bytes: 0,
    };
    assert_eq!(
        sandbox.execute(&io_mod, &[]).unwrap_err().kind(),
        ErrorKind::NotSupported
    );
}
