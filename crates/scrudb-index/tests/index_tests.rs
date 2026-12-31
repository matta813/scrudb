//! Integration tests for `scrudb-index` (Milestone M9: Issues #107–#118).

use std::ops::Bound;
use std::sync::Arc;
use std::thread;

use scrudb_common::SqlState;
use scrudb_index::{
    BTreeConfig, BTreeIndex, Bm25Index, BrinIndex, DistanceMetric, GinIndex, HashIndex, HnswConfig,
    HnswIndex, JsonValue, KeyColumnSpec, KeyEncoder, NullsOrder, SortOrder, deterministic_hash,
    reciprocal_rank_fusion,
};
use scrudb_storage::{Datum, RowId};

#[test]
fn composite_key_ordering_all_types_and_directions() {
    let enc = KeyEncoder::new(vec![
        KeyColumnSpec::new(SortOrder::Asc, NullsOrder::NullsFirst),
        KeyColumnSpec::new(SortOrder::Desc, NullsOrder::NullsLast),
    ]);

    let rows = [
        vec![Datum::Null, Datum::Int64(1)],
        vec![Datum::Null, Datum::Null],
        vec![Datum::Int64(-10), Datum::Int64(5)],
        vec![Datum::Int64(-10), Datum::Int64(1)],
        vec![Datum::Int64(-10), Datum::Null],
        vec![Datum::Int64(0), Datum::Int64(100)],
        vec![Datum::Int64(i64::MAX), Datum::Int64(i64::MIN)],
    ];

    let encoded: Vec<_> = rows.iter().map(|r| enc.encode(r).unwrap()).collect();
    for pair in encoded.windows(2) {
        assert!(pair[0] < pair[1], "expected {:?} < {:?}", pair[0], pair[1]);
    }

    // Float64 ordering including negative zero normalization and infinities.
    let f_enc = KeyEncoder::asc(1);
    let neg_inf = f_enc
        .encode_single(&Datum::Float64(f64::NEG_INFINITY))
        .unwrap();
    let neg_one = f_enc.encode_single(&Datum::Float64(-1.0)).unwrap();
    let neg_zero = f_enc.encode_single(&Datum::Float64(-0.0)).unwrap();
    let pos_zero = f_enc.encode_single(&Datum::Float64(0.0)).unwrap();
    let pos_one = f_enc.encode_single(&Datum::Float64(1.0)).unwrap();
    let pos_inf = f_enc.encode_single(&Datum::Float64(f64::INFINITY)).unwrap();
    let nan = f_enc.encode_single(&Datum::Float64(f64::NAN)).unwrap();

    assert!(neg_inf < neg_one);
    assert!(neg_one < neg_zero);
    assert_eq!(neg_zero, pos_zero);
    assert!(pos_zero < pos_one);
    assert!(pos_one < pos_inf);
    assert!(pos_inf < nan);

    // Bool ordering.
    assert!(
        f_enc.encode_single(&Datum::Bool(false)).unwrap()
            < f_enc.encode_single(&Datum::Bool(true)).unwrap()
    );

    // Text ordering including empty string, embedded NUL, and prefixes.
    let t_empty = f_enc.encode_single(&Datum::Text("".into())).unwrap();
    let t_nul = f_enc.encode_single(&Datum::Text("\0".into())).unwrap();
    let t_a = f_enc.encode_single(&Datum::Text("a".into())).unwrap();
    let t_ab = f_enc.encode_single(&Datum::Text("ab".into())).unwrap();
    let t_b = f_enc.encode_single(&Datum::Text("b".into())).unwrap();
    assert!(t_empty < t_nul);
    assert!(t_nul < t_a);
    assert!(t_a < t_ab);
    assert!(t_ab < t_b);

    // Arity mismatch is rejected.
    assert!(enc.encode(&[Datum::Int64(1)]).is_err());
}

#[test]
fn btree_range_covering_partial_unique_integrity_and_rebuild() {
    let mut cfg = BTreeConfig::new(KeyEncoder::asc(1), true);
    cfg.order = 6;
    cfg.partial = true;
    cfg.include_col_count = 1;
    let tree = BTreeIndex::new(cfg);

    // Insert 200 rows in scrambled order using deterministic stride.
    for i in 0i64..200 {
        let key = (i * 37) % 200;
        let rid = RowId::new((key / 10) as u32, (key % 10) as u16);
        let inserted = tree
            .insert_if(
                &[Datum::Int64(key)],
                rid,
                vec![Datum::Text(format!("val-{key}"))],
                key % 2 == 0,
            )
            .unwrap();
        assert_eq!(inserted, key % 2 == 0);
    }

    assert_eq!(tree.len(), 100);
    assert!(tree.height() >= 1);

    // Unique enforcement on non-null key returns SqlState::UNIQUE_VIOLATION.
    let err = tree
        .insert(
            &[Datum::Int64(42)],
            RowId::new(99, 1),
            vec![Datum::Text("dup".into())],
        )
        .unwrap_err();
    assert_eq!(err.sql_state(), SqlState::UNIQUE_VIOLATION);

    // Multiple NULLs are permitted in unique index (SQL semantics).
    tree.insert(&[Datum::Null], RowId::new(50, 0), vec![Datum::Null])
        .unwrap();
    tree.insert(&[Datum::Null], RowId::new(50, 1), vec![Datum::Null])
        .unwrap();
    assert_eq!(tree.get(&[Datum::Null]).unwrap().len(), 2);

    // Covering payload returned by point lookup.
    let hits = tree.get(&[Datum::Int64(42)]).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].include_cols, vec![Datum::Text("val-42".into())]);

    // Range scan [20, 30) matches even keys 20, 22, 24, 26, 28.
    let lo = [Datum::Int64(20)];
    let hi = [Datum::Int64(30)];
    let range = tree
        .range_scan(Bound::Included(&lo), Bound::Excluded(&hi))
        .unwrap();
    assert_eq!(range.len(), 5);
    assert_eq!(range[0].1.include_cols, vec![Datum::Text("val-20".into())]);
    assert_eq!(range[4].1.include_cols, vec![Datum::Text("val-28".into())]);

    // Integrity check before deletes.
    let report = tree.check_integrity().unwrap();
    assert_eq!(report.entry_count, tree.len());

    // Delete half the keys and rebuild.
    for key in (0i64..200).step_by(4) {
        let rid = RowId::new((key / 10) as u32, (key % 10) as u16);
        assert!(tree.delete(&[Datum::Int64(key)], rid).unwrap());
    }
    assert!(tree.check_integrity().is_ok());

    tree.rebuild().unwrap();
    let rebuilt_report = tree.check_integrity().unwrap();
    assert_eq!(rebuilt_report.entry_count, 52); // 50 remaining evens + 2 NULLs
    assert_eq!(tree.get(&[Datum::Int64(42)]).unwrap().len(), 1);
    assert!(tree.get(&[Datum::Int64(40)]).unwrap().is_empty());
}

#[test]
fn btree_concurrent_access() {
    let tree = Arc::new(BTreeIndex::new(BTreeConfig::single_asc()));
    let mut handles = Vec::new();
    for t in 0u32..4 {
        let idx = Arc::clone(&tree);
        handles.push(thread::spawn(move || {
            for i in 0i64..100 {
                let k = i64::from(t) * 1000 + i;
                idx.insert(&[Datum::Int64(k)], RowId::new(t, i as u16), vec![])
                    .unwrap();
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(tree.len(), 400);
    assert_eq!(tree.check_integrity().unwrap().entry_count, 400);
}

#[test]
fn hash_index_deterministic_lookup_unique_and_delete() {
    assert_eq!(deterministic_hash(b"scrudb"), deterministic_hash(b"scrudb"));
    assert_ne!(deterministic_hash(b"scrudb"), deterministic_hash(b"scrudc"));

    let idx = HashIndex::with_capacity(KeyEncoder::asc(1), true, 8);
    for i in 0i64..100 {
        idx.insert(&[Datum::Int64(i)], RowId::new(1, i as u16))
            .unwrap();
    }
    assert_eq!(idx.len(), 100);
    assert!(idx.bucket_count() > 8); // resized

    assert_eq!(
        idx.get(&[Datum::Int64(77)]).unwrap(),
        vec![RowId::new(1, 77)]
    );
    assert!(idx.get(&[Datum::Int64(999)]).unwrap().is_empty());

    let err = idx
        .insert(&[Datum::Int64(77)], RowId::new(2, 0))
        .unwrap_err();
    assert_eq!(err.sql_state(), SqlState::UNIQUE_VIOLATION);

    assert!(idx.delete(&[Datum::Int64(77)], RowId::new(1, 77)).unwrap());
    assert!(idx.get(&[Datum::Int64(77)]).unwrap().is_empty());
    assert_eq!(idx.len(), 99);
}

#[test]
fn gin_json_and_array_queries() {
    let gin = GinIndex::new();
    let r1 = RowId::new(1, 0);
    let r2 = RowId::new(1, 1);
    let r3 = RowId::new(1, 2);

    gin.insert_json(
        r1,
        &JsonValue::object([
            ("role", JsonValue::String("admin".into())),
            (
                "meta",
                JsonValue::object([("region", JsonValue::String("ch".into()))]),
            ),
            ("active", JsonValue::Bool(true)),
        ]),
    );
    gin.insert_json(
        r2,
        &JsonValue::object([
            ("role", JsonValue::String("viewer".into())),
            (
                "meta",
                JsonValue::object([("region", JsonValue::String("ch".into()))]),
            ),
        ]),
    );

    let needle_admin_ch = JsonValue::object([
        ("role", JsonValue::String("admin".into())),
        (
            "meta",
            JsonValue::object([("region", JsonValue::String("ch".into()))]),
        ),
    ]);
    assert_eq!(gin.contains_json(&needle_admin_ch), vec![r1]);

    let needle_ch = JsonValue::object([(
        "meta",
        JsonValue::object([("region", JsonValue::String("ch".into()))]),
    )]);
    assert_eq!(gin.contains_json(&needle_ch), vec![r1, r2]);
    assert_eq!(gin.has_key("active"), vec![r1]);
    assert_eq!(gin.has_any_keys(&["active", "role"]), vec![r1, r2]);
    assert_eq!(gin.has_all_keys(&["active", "role"]), vec![r1]);

    // Array containment & overlap.
    let arr_gin = GinIndex::new();
    arr_gin.insert_array(r1, &["rust", "postgres", "vector"]);
    arr_gin.insert_array(r2, &["rust", "wasm"]);
    arr_gin.insert_array(r3, &["python", "ml"]);

    assert_eq!(arr_gin.array_contains(&["rust", "vector"]), vec![r1]);
    assert_eq!(arr_gin.array_overlaps(&["vector", "ml"]), vec![r1, r3]);
    assert!(arr_gin.delete(r1));
    assert_eq!(arr_gin.array_contains(&["rust"]), vec![r2]);
}

#[test]
fn bm25_tokenization_stopwords_and_ranking() {
    let bm25 = Bm25Index::new();
    let r1 = RowId::new(0, 1);
    let r2 = RowId::new(0, 2);
    let r3 = RowId::new(0, 3);

    bm25.index_document(r1, "The quick brown fox jumps over the lazy dog");
    bm25.index_document(r2, "Rust database engine with B-Tree and BM25 search");
    bm25.index_document(r3, "Hybrid vector search with HNSW and BM25 ranking");

    assert_eq!(bm25.doc_count(), 3);
    assert_eq!(
        bm25.tokenize("The Rust, and BM25!"),
        vec!["rust".to_string(), "bm25".to_string()]
    );

    let results = bm25.search("BM25 database engine", 3);
    assert!(!results.is_empty());
    assert_eq!(results[0].0, r2);
    assert!(results[0].1 > results[1].1);

    // Stopword-only query yields no hits.
    assert!(bm25.search("the and of", 5).is_empty());

    assert!(bm25.remove_document(r2));
    assert_eq!(bm25.doc_count(), 2);
    assert_eq!(bm25.search("BM25", 2)[0].0, r3);
}

#[test]
fn hnsw_recall_filtered_search_and_rrf_hybrid_fusion() {
    let cfg = HnswConfig {
        m: 8,
        ef_construction: 64,
        ef_search: 32,
        metric: DistanceMetric::L2,
        seed: 42,
    };
    let hnsw = HnswIndex::new(cfg);

    let mut vectors = Vec::new();
    for i in 0u16..60 {
        let angle = f32::from(i) * 0.1;
        let v = vec![angle.cos(), angle.sin(), f32::from(i % 5) * 0.05];
        let rid = RowId::new(0, i);
        hnsw.insert(rid, v.clone()).unwrap();
        vectors.push((rid, v));
    }
    assert_eq!(hnsw.len(), 60);
    assert_eq!(hnsw.dim(), Some(3));

    // Dimension mismatch fails cleanly.
    assert!(hnsw.insert(RowId::new(9, 9), vec![1.0, 2.0]).is_err());

    let query = vec![1.0f32, 0.0, 0.0];
    let top5 = hnsw.search(&query, 5).unwrap();
    assert_eq!(top5.len(), 5);

    // Verify top-5 recall against exact brute force.
    let mut brute: Vec<(RowId, f32)> = vectors
        .iter()
        .map(|(rid, v)| (*rid, DistanceMetric::L2.distance(&query, v)))
        .collect();
    brute.sort_by(|a, b| a.1.total_cmp(&b.1));
    let brute_top5: Vec<RowId> = brute.iter().take(5).map(|(r, _)| *r).collect();
    let hnsw_top5: Vec<RowId> = top5.iter().map(|(r, _)| *r).collect();
    let overlap = hnsw_top5.iter().filter(|r| brute_top5.contains(r)).count();
    assert!(
        overlap >= 4,
        "expected >= 4/5 recall, got {overlap}/5 ({hnsw_top5:?} vs {brute_top5:?})"
    );

    // Filtered search keeps only even slot_ids.
    let filtered = hnsw
        .search_with_filter(&query, 5, |rid| rid.slot_id % 2 == 0)
        .unwrap();
    assert_eq!(filtered.len(), 5);
    assert!(filtered.iter().all(|(rid, _)| rid.slot_id % 2 == 0));

    // Cosine & InnerProduct metrics sanity checks.
    let cos = HnswIndex::new(HnswConfig {
        metric: DistanceMetric::Cosine,
        ..cfg
    });
    cos.insert(RowId::new(1, 0), vec![1.0, 0.0]).unwrap();
    cos.insert(RowId::new(1, 1), vec![0.0, 1.0]).unwrap();
    assert_eq!(cos.search(&[0.9, 0.1], 1).unwrap()[0].0, RowId::new(1, 0));

    let ip = HnswIndex::new(HnswConfig {
        metric: DistanceMetric::InnerProduct,
        ..cfg
    });
    ip.insert(RowId::new(2, 0), vec![10.0, 0.0]).unwrap();
    ip.insert(RowId::new(2, 1), vec![1.0, 0.0]).unwrap();
    assert_eq!(ip.search(&[1.0, 0.0], 1).unwrap()[0].0, RowId::new(2, 0));

    // Hybrid RRF combining BM25 + HNSW rankings.
    let bm25_rank = [RowId::new(0, 2), RowId::new(0, 0), RowId::new(0, 5)];
    let vec_rank = [RowId::new(0, 0), RowId::new(0, 1), RowId::new(0, 2)];
    let fused = reciprocal_rank_fusion(&[&bm25_rank, &vec_rank], 60.0, 3);
    assert_eq!(fused.len(), 3);
    assert_eq!(fused[0].0, RowId::new(0, 0)); // ranked #2 + #1 -> highest score
    assert_eq!(fused[1].0, RowId::new(0, 2)); // ranked #1 + #3
}

#[test]
fn brin_range_pruning_and_null_tracking() {
    assert!(BrinIndex::new(KeyEncoder::asc(1), 0).is_err());

    let mut brin = BrinIndex::new(KeyEncoder::asc(1), 4).unwrap();
    // Range 0 (pages 0..=3): values 0..=39
    for page in 0u32..4 {
        brin.update(page, &Datum::Int64(i64::from(page) * 10))
            .unwrap();
        brin.update(page, &Datum::Int64(i64::from(page) * 10 + 9))
            .unwrap();
    }
    // Range 1 (pages 4..=7): values 100..=139 + a NULL
    for page in 4u32..8 {
        brin.update(page, &Datum::Int64(i64::from(page) * 10 + 60))
            .unwrap();
    }
    brin.update(5, &Datum::Null).unwrap();
    // Range 2 (pages 8..=11): all NULLs
    brin.update(9, &Datum::Null).unwrap();

    assert_eq!(brin.range_count(), 3);
    assert_eq!(
        brin.candidate_ranges_eq(&[Datum::Int64(25)]).unwrap(),
        vec![(0, 3)]
    );
    assert_eq!(
        brin.candidate_ranges_eq(&[Datum::Int64(115)]).unwrap(),
        vec![(4, 7)]
    );
    assert!(
        brin.candidate_ranges_eq(&[Datum::Int64(75)])
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        brin.candidate_ranges(
            Bound::Included(&[Datum::Int64(35)][..]),
            Bound::Included(&[Datum::Int64(105)][..]),
        )
        .unwrap(),
        vec![(0, 3), (4, 7)]
    );
    assert_eq!(brin.candidate_ranges_null(), vec![(4, 7), (8, 11)]);
}
