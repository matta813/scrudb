//! Comprehensive golden and adversarial test suite for `scrudb-sql` (Milestone M6, #76).

use scrudb_sql::{
    AlterTableOp, BinaryOp, Expr, GroupByItem, InsertSource, JoinKind, LiteralValue,
    OnConflictAction, QueryBody, SavepointStmt, SetOp, Statement, TransactionStmt, parse_sql,
    parse_sql_with_metadata, parse_statement, split_statements,
};

const REALISTIC_QUERIES: &[&str] = &[
    // 1-10: Basic SELECTs, expressions, casts, literals
    "SELECT 1",
    "SELECT 1 + 2 * 3, (1 + 2) * 3, 2 ^ 3 ^ 2",
    "SELECT 'hello ''world''', $$dollar; quoted$$, $tag$tagged string$tag$",
    "SELECT 0xDEAD_BEEF, X'0AFF', B'101010', 3.14, 1.5e-10",
    "SELECT TRUE, FALSE, NULL, NOT FALSE, ~42",
    "SELECT CAST(a AS INTEGER), b::VARCHAR(255), c::NUMERIC(10, 2), d::TEXT[] FROM t",
    "SELECT \"Übung\".\"Straße\", \"col\"\"quoted\" FROM \"my_schema\".\"tbl\"",
    "SELECT DISTINCT a, b AS alias_b, c alias_c FROM users WHERE active = TRUE",
    "SELECT a || ' ' || b AS full_name, payload -> 'k', payload ->> 'k' FROM docs",
    "SELECT vec <-> '[1,2,3]', vec <=> target, vec <#> target FROM embeddings",
    // 11-20: Predicates, CASE, subqueries, arrays
    "SELECT * FROM orders WHERE status IN ('open', 'pending') AND total BETWEEN 10 AND 500",
    "SELECT * FROM users WHERE name ILIKE 'a%' AND email NOT LIKE '%@spam.test' ESCAPE '\\'",
    "SELECT * FROM items WHERE deleted_at IS NULL AND verified IS NOT FALSE AND flag IS TRUE",
    "SELECT * FROM a WHERE EXISTS (SELECT 1 FROM b WHERE b.a_id = a.id)",
    "SELECT * FROM a WHERE NOT EXISTS (SELECT 1 FROM b WHERE b.a_id = a.id)",
    "SELECT * FROM a WHERE id IN (SELECT a_id FROM b WHERE score > 90)",
    "SELECT CASE WHEN x > 0 THEN 'pos' WHEN x < 0 THEN 'neg' ELSE 'zero' END FROM nums",
    "SELECT CASE status WHEN 1 THEN 'ok' WHEN 2 THEN 'warn' END FROM jobs",
    "SELECT (SELECT max(price) FROM products) AS max_price, ARRAY[1, 2, 3] AS nums",
    "SELECT * FROM t WHERE tags @> ARRAY['rust'] AND ARRAY['a'] <@ tags",
    // 21-30: JOINs, GROUP BY, ROLLUP, CUBE, GROUPING SETS, ORDER BY, LIMIT/OFFSET
    "SELECT u.id, o.total FROM users u INNER JOIN orders o ON u.id = o.user_id",
    "SELECT * FROM a LEFT OUTER JOIN b ON a.id = b.a_id RIGHT JOIN c USING (c_id)",
    "SELECT * FROM a FULL OUTER JOIN b ON a.id = b.a_id CROSS JOIN c NATURAL JOIN d",
    "SELECT a, b, COUNT(*) FROM t GROUP BY a, b HAVING COUNT(*) > 5",
    "SELECT region, product, SUM(sales) FROM s GROUP BY ROLLUP (region, product)",
    "SELECT region, product, SUM(sales) FROM s GROUP BY CUBE (region, product)",
    "SELECT a, b, SUM(x) FROM s GROUP BY GROUPING SETS ((a, b), (a), ())",
    "SELECT * FROM events ORDER BY created_at DESC NULLS LAST, id ASC NULLS FIRST LIMIT 50 OFFSET 100",
    "SELECT * FROM (SELECT id, name FROM users WHERE active = TRUE) sub ORDER BY id LIMIT 10",
    "SELECT * FROM t LIMIT 10 ROWS OFFSET 5 ROWS",
    // 31-38: CTEs, RECURSIVE, Set Operations, Window Functions, FILTER
    "WITH active AS (SELECT id FROM users WHERE active = TRUE) SELECT * FROM active",
    "WITH RECURSIVE nums(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM nums WHERE n < 10) SELECT n FROM nums",
    "SELECT id FROM a UNION SELECT id FROM b UNION ALL SELECT id FROM c",
    "SELECT id FROM a UNION SELECT id FROM b INTERSECT SELECT id FROM c EXCEPT SELECT id FROM d",
    "SELECT id, ROW_NUMBER() OVER (PARTITION BY dept ORDER BY salary DESC) FROM emp",
    "SELECT id, SUM(amount) OVER (ORDER BY dt ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) FROM tx",
    "SELECT COUNT(*) FILTER (WHERE status = 'paid') AS paid_count FROM orders",
    "SELECT AVG(x) OVER (PARTITION BY g ORDER BY t RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM m",
    // 39-46: DML (INSERT, UPDATE, DELETE, MERGE)
    "INSERT INTO users (id, name) VALUES (1, 'Alice'), (2, 'Bob')",
    "INSERT INTO users (name) SELECT name FROM staging",
    "INSERT INTO kv (k, v) VALUES ('a', 1) ON CONFLICT (k) DO NOTHING",
    "INSERT INTO kv (k, v) VALUES ('a', 1) ON CONFLICT (k) DO UPDATE SET v = 2 WHERE kv.v < 2 RETURNING k, v",
    "INSERT INTO audit DEFAULT VALUES",
    "UPDATE users u SET name = 'Charlie', age = age + 1 WHERE u.id = $1 RETURNING u.id, u.name",
    "DELETE FROM sessions WHERE expires_at < $1 RETURNING id",
    "MERGE INTO target t USING source s ON t.id = s.id WHEN MATCHED AND s.deleted = TRUE THEN DELETE WHEN MATCHED THEN UPDATE SET val = s.val WHEN NOT MATCHED THEN INSERT (id, val) VALUES (s.id, s.val)",
    // 47-55: DDL
    "CREATE TABLE IF NOT EXISTS users (id BIGINT PRIMARY KEY, email VARCHAR(255) NOT NULL UNIQUE, age INT DEFAULT 0 CHECK (age >= 0), org_id INT REFERENCES orgs(id))",
    "CREATE TEMPORARY TABLE tmp_ids (id INT, CONSTRAINT pk_tmp PRIMARY KEY (id))",
    "CREATE TABLE items (id INT, code TEXT, UNIQUE (code), FOREIGN KEY (id) REFERENCES users (id))",
    "DROP TABLE IF EXISTS old_a, old_b CASCADE",
    "ALTER TABLE users ADD COLUMN bio TEXT",
    "ALTER TABLE users DROP COLUMN IF EXISTS legacy_col CASCADE",
    "ALTER TABLE users RENAME COLUMN bio TO biography",
    "ALTER TABLE users RENAME TO members",
    "TRUNCATE TABLE logs, events CASCADE",
    "CREATE UNIQUE INDEX CONCURRENTLY IF NOT EXISTS idx_users_email ON users USING btree (email) WHERE email IS NOT NULL",
    "CREATE MATERIALIZED VIEW IF NOT EXISTS mv_stats (id, cnt) AS SELECT user_id, COUNT(*) FROM orders GROUP BY user_id",
    // 58-66: Transactions, Savepoints, Session, Admin, EXPLAIN
    "BEGIN",
    "START TRANSACTION ISOLATION LEVEL SERIALIZABLE, READ ONLY",
    "COMMIT WORK",
    "ROLLBACK TRANSACTION",
    "SAVEPOINT sp1",
    "ROLLBACK TO SAVEPOINT sp1",
    "RELEASE SAVEPOINT sp1",
    "SET search_path TO public",
    "SET work_mem = 65536",
    "SHOW ALL",
    "RESET work_mem",
    "VACUUM users",
    "ANALYZE orders",
    "CHECKPOINT",
    "REINDEX TABLE users",
    "EXPLAIN ANALYZE FORMAT JSON SELECT * FROM users WHERE id = $1",
    "EXPLAIN (ANALYZE, FORMAT TEXT) SELECT 1",
    "SELECT a, b FROM t WHERE a = ? AND b = ? AND c = $3",
];

#[test]
fn parses_all_realistic_queries() {
    assert!(REALISTIC_QUERIES.len() >= 55);
    for (idx, sql) in REALISTIC_QUERIES.iter().enumerate() {
        let res = parse_sql(sql);
        assert!(
            res.is_ok(),
            "query #{idx} failed to parse:\n  SQL: {sql}\n  ERR: {:?}",
            res.unwrap_err()
        );
        let stmts = res.unwrap();
        assert_eq!(
            stmts.len(),
            1,
            "query #{idx} produced {} statements: {sql}",
            stmts.len()
        );
    }
}

#[test]
fn multi_statement_batch_and_comments() {
    let sql = r#"
        -- Create table
        CREATE TABLE users (id INT PRIMARY KEY, name TEXT);
        /* nested /* block */ comment */
        INSERT INTO users (id, name) VALUES (1, 'Alice; Bob');
        SELECT * FROM users WHERE id = $1;
    "#;
    let split = split_statements(sql).unwrap();
    assert_eq!(split.len(), 3);

    let batch = parse_sql_with_metadata(sql).unwrap();
    assert_eq!(batch.statements.len(), 3);
    assert_eq!(batch.placeholder_count, 1);
    assert!(matches!(batch.statements[0], Statement::CreateTable(_)));
    assert!(matches!(batch.statements[1], Statement::Insert(_)));
    assert!(matches!(batch.statements[2], Statement::Query(_)));
}

#[test]
fn expression_precedence_and_associativity() {
    let stmt = parse_statement("SELECT 1 + 2 * 3").unwrap();
    let Statement::Query(q) = stmt else {
        panic!("expected query");
    };
    let QueryBody::Select(sel) = q.body else {
        panic!("expected select");
    };
    let scrudb_sql::SelectItem::Expr { expr, .. } = &sel.projection[0] else {
        panic!("expected expr");
    };
    let Expr::Binary { op, right, .. } = expr else {
        panic!("expected binary");
    };
    assert_eq!(*op, BinaryOp::Plus);
    assert!(matches!(
        right.as_ref(),
        Expr::Binary {
            op: BinaryOp::Multiply,
            ..
        }
    ));

    // Power is right-associative: 2 ^ 3 ^ 2 == 2 ^ (3 ^ 2)
    let stmt = parse_statement("SELECT 2 ^ 3 ^ 2").unwrap();
    let Statement::Query(q) = stmt else {
        panic!("expected query");
    };
    let QueryBody::Select(sel) = q.body else {
        panic!("expected select");
    };
    let scrudb_sql::SelectItem::Expr { expr, .. } = &sel.projection[0] else {
        panic!("expected expr");
    };
    let Expr::Binary { op, right, .. } = expr else {
        panic!("expected binary");
    };
    assert_eq!(*op, BinaryOp::Power);
    assert!(matches!(
        right.as_ref(),
        Expr::Binary {
            op: BinaryOp::Power,
            ..
        }
    ));
}

#[test]
fn set_operation_precedence_intersect_binds_tighter() {
    let stmt = parse_statement("SELECT 1 UNION SELECT 2 INTERSECT SELECT 3").unwrap();
    let Statement::Query(q) = stmt else {
        panic!("expected query");
    };
    let QueryBody::SetOperation { op, right, .. } = q.body else {
        panic!("expected set operation");
    };
    assert_eq!(op, SetOp::Union);
    assert!(matches!(
        right.as_ref(),
        QueryBody::SetOperation {
            op: SetOp::Intersect,
            ..
        }
    ));
}

#[test]
fn placeholder_tracking_counts_dollar_and_question() {
    let batch = parse_sql_with_metadata("SELECT $2, $1, $4 FROM t").unwrap();
    assert_eq!(batch.placeholder_count, 4);

    let batch = parse_sql_with_metadata("SELECT ?, ?, ? FROM t").unwrap();
    assert_eq!(batch.placeholder_count, 3);
}

#[test]
fn friendly_error_suggests_closest_keyword() {
    let err = parse_sql("SELCT * FROM users").unwrap_err();
    let rendered = err.to_string();
    assert!(rendered.contains("input:1:1"));
    assert!(rendered.contains("did you mean `SELECT`?"));
}

#[test]
fn specific_ast_shapes_spot_checks() {
    // ON CONFLICT DO UPDATE
    let stmt = parse_statement(
        "INSERT INTO t (a, b) VALUES (1, 2) ON CONFLICT (a) DO UPDATE SET b = 3 RETURNING *",
    )
    .unwrap();
    let Statement::Insert(ins) = stmt else {
        panic!("expected insert");
    };
    assert!(matches!(ins.source, InsertSource::Values(_)));
    assert!(matches!(
        ins.on_conflict.unwrap().action,
        OnConflictAction::DoUpdate { .. }
    ));
    assert_eq!(ins.returning.len(), 1);

    // JOIN kinds
    let stmt = parse_statement("SELECT * FROM a LEFT JOIN b ON a.id = b.id").unwrap();
    let Statement::Query(q) = stmt else {
        panic!("expected query");
    };
    let QueryBody::Select(sel) = q.body else {
        panic!("expected select");
    };
    assert_eq!(sel.from[0].joins[0].kind, JoinKind::Left);

    // GROUP BY ROLLUP
    let stmt = parse_statement("SELECT a FROM t GROUP BY ROLLUP (a)").unwrap();
    let Statement::Query(q) = stmt else {
        panic!("expected query");
    };
    let QueryBody::Select(sel) = q.body else {
        panic!("expected select");
    };
    assert!(matches!(sel.group_by[0], GroupByItem::Rollup(_)));

    // ALTER TABLE DROP COLUMN
    let stmt = parse_statement("ALTER TABLE t DROP COLUMN IF EXISTS c").unwrap();
    let Statement::AlterTable(alter) = stmt else {
        panic!("expected alter");
    };
    assert!(matches!(
        alter.operation,
        AlterTableOp::DropColumn {
            if_exists: true,
            ..
        }
    ));

    // Transactions & savepoints
    assert!(matches!(
        parse_statement("BEGIN READ ONLY").unwrap(),
        Statement::Transaction(TransactionStmt::Begin {
            read_only: Some(true),
            ..
        })
    ));
    assert!(matches!(
        parse_statement("ROLLBACK TO sp").unwrap(),
        Statement::Savepoint(SavepointStmt::RollbackTo { .. })
    ));

    // Escaped string literal unescaping
    let stmt = parse_statement("SELECT 'it''s'").unwrap();
    let Statement::Query(q) = stmt else {
        panic!("expected query");
    };
    let QueryBody::Select(sel) = q.body else {
        panic!("expected select");
    };
    let scrudb_sql::SelectItem::Expr { expr, .. } = &sel.projection[0] else {
        panic!("expected expr");
    };
    assert!(matches!(
        expr,
        Expr::Literal {
            value: LiteralValue::String(s),
            ..
        } if s == "it's"
    ));
}

#[test]
fn adversarial_and_malformed_inputs_never_panic() {
    let bad_inputs = [
        "",
        "   ",
        ";;;;;",
        "SELECT",
        "SELECT FROM",
        "SELECT 1 +",
        "SELECT (((((",
        "SELECT )))))",
        "SELECT 'unterminated",
        "SELECT \"unterminated",
        "SELECT $$unterminated",
        "SELECT $tag$wrong$other$",
        "SELECT $1a",
        "SELECT $0",
        "SELECT $99999999999999999999999999999",
        "SELECT /* unclosed",
        "SELECT /* outer /* inner */",
        "SELECT 0x",
        "INSERT INTO",
        "INSERT INTO t VALUES (",
        "UPDATE t SET",
        "DELETE FROM",
        "MERGE INTO t",
        "CREATE",
        "CREATE TABLE",
        "CREATE TABLE t (",
        "CREATE TABLE t (a INT CHECK (",
        "CREATE INDEX ON",
        "DROP",
        "ALTER TABLE t",
        "ALTER TABLE t ADD",
        "CASE WHEN",
        "CASE END",
        "SELECT * FROM t WHERE a BETWEEN 1",
        "SELECT * FROM t WHERE a IN (",
        "SELECT * FROM t GROUP BY GROUPING SETS (",
        "SELECT OVER ()",
        "SELECT f() OVER (",
        "SELECT a::",
        "SELECT CAST(a AS",
        "EXPLAIN",
        "EXPLAIN () SELECT 1",
        "\u{0000}\u{0001}\u{0002}",
        "SELECT '\u{1F600}' FROM t",
        "SELECT äöü FROM ß",
        "SELCT * FROM t",
        "FRMO t",
        "UPDTE t SET a = 1",
        "DELET FROM t",
    ];

    for input in bad_inputs {
        let _ = parse_sql(input);
    }

    // Deeply nested parentheses must hit recursion limit cleanly instead of overflowing the stack.
    let deep_parens = format!("SELECT {}1{}", "(".repeat(300), ")".repeat(300));
    let err = parse_sql(&deep_parens).unwrap_err();
    assert!(err.message.contains("depth"));
}
