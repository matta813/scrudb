//! End-to-end SQL integration tests wiring parser -> binder -> optimizer -> executor.

use scrudb::Database;

#[test]
fn full_sql_crud_explain_and_rollback() {
    let db = Database::open_in_memory().unwrap();

    db.execute("CREATE TABLE users (id INT, name TEXT, score INT)")
        .unwrap();
    assert_eq!(db.list_tables().unwrap(), vec!["users".to_string()]);

    let ins = db
        .execute("INSERT INTO users VALUES (1, 'Alice', 90), (2, 'Bob', 75), (3, 'Charlie', 95)")
        .unwrap();
    assert_eq!(ins.affected_rows, 3);

    // Hidden ORDER BY column outside SELECT projection.
    let sel = db
        .execute("SELECT id, name FROM users WHERE score >= 90 ORDER BY score DESC")
        .unwrap();
    assert_eq!(sel.columns, vec!["id", "name"]);
    assert_eq!(
        sel.rows,
        vec![
            vec!["3".to_string(), "Charlie".to_string()],
            vec!["1".to_string(), "Alice".to_string()],
        ]
    );

    // Unqualified aggregate query.
    let agg = db
        .execute("SELECT COUNT(*), SUM(score) FROM users")
        .unwrap();
    assert_eq!(agg.rows, vec![vec!["3".to_string(), "260".to_string()]]);

    let upd = db
        .execute("UPDATE users SET score = 100 WHERE name = 'Bob'")
        .unwrap();
    assert_eq!(upd.affected_rows, 1);

    let top = db
        .execute("SELECT name, score FROM users ORDER BY score DESC LIMIT 1")
        .unwrap();
    assert_eq!(top.rows, vec![vec!["Bob".to_string(), "100".to_string()]]);

    let del = db.execute("DELETE FROM users WHERE id = 1").unwrap();
    assert_eq!(del.affected_rows, 1);

    let explain = db
        .execute("EXPLAIN SELECT name FROM users WHERE score > 80")
        .unwrap();
    assert_eq!(explain.columns, vec!["QUERY PLAN"]);
    assert!(!explain.rows.is_empty());

    // SQL BEGIN / ROLLBACK restores state.
    db.execute("BEGIN; DELETE FROM users; ROLLBACK;").unwrap();
    let remaining = db.execute("SELECT id FROM users ORDER BY id").unwrap();
    assert_eq!(
        remaining.rows,
        vec![vec!["2".to_string()], vec!["3".to_string()]]
    );

    db.execute("DROP TABLE users").unwrap();
    assert!(db.list_tables().unwrap().is_empty());
}
