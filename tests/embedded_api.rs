//! Integration tests for the embedded `scrudb` public API.

use std::path::Path;
use std::thread;

use scrudb::{ApiError, Database, OpenOptions};

fn assert_clone_send_sync<T: Clone + Send + Sync>() {}

#[test]
fn database_is_clone_send_sync() {
    assert_clone_send_sync::<Database>();
}

#[test]
fn open_in_memory_and_share_across_threads() {
    let db = Database::open_in_memory().expect("open_in_memory should succeed");
    assert!(db.is_in_memory());
    assert!(db.path().is_none());

    let worker_db = db.clone();
    let handle = thread::spawn(move || worker_db.execute("SELECT 1"));
    let output = handle
        .join()
        .expect("thread should not panic")
        .expect("execute should succeed");
    assert_eq!(output.affected_rows, 0);
    assert!(
        output
            .message
            .as_deref()
            .unwrap_or_default()
            .contains("SELECT 1")
    );
}

#[test]
fn open_with_validates_options() {
    let missing_path = Database::open_with(None, OpenOptions::new());
    assert!(matches!(missing_path, Err(ApiError::InvalidOptions(_))));

    let memory_with_path = Database::open_with(
        Some(Path::new("/tmp/should-not-exist.scrudb")),
        OpenOptions::new().memory(true),
    );
    assert!(matches!(memory_with_path, Err(ApiError::InvalidOptions(_))));

    let missing_file = Database::open_with(
        Some(Path::new("/tmp/definitely-missing-scrudb-file-xyz.db")),
        OpenOptions::new().create_if_missing(false),
    );
    assert!(matches!(missing_file, Err(ApiError::NotFound(_))));
}

#[test]
fn execute_rejects_empty_sql() {
    let db = Database::open_in_memory().expect("open_in_memory should succeed");
    assert_eq!(db.execute(""), Err(ApiError::EmptySql));
    assert_eq!(db.execute("   \n\t  "), Err(ApiError::EmptySql));
}

#[test]
fn prepare_and_execute() {
    let db = Database::open_in_memory().expect("open_in_memory should succeed");
    assert!(matches!(db.prepare("   "), Err(ApiError::EmptySql)));

    let stmt = db.prepare("  SELECT 42  ").expect("prepare should succeed");
    assert_eq!(stmt.sql(), "SELECT 42");

    let first = stmt.execute().expect("first execute should succeed");
    let second = stmt.execute().expect("second execute should succeed");
    assert_eq!(first, second);
}

#[test]
fn transaction_commit_and_rollback_semantics() {
    let db = Database::open_in_memory().expect("open_in_memory should succeed");

    // Auto-commit when closure returns Ok.
    let val = db
        .transaction(|tx| {
            assert!(tx.is_active());
            let out = tx.execute("INSERT INTO t VALUES (1)")?;
            Ok(out.message.unwrap_or_default())
        })
        .expect("transaction should commit");
    assert!(val.contains("INSERT INTO t VALUES (1)"));

    // Explicit commit marks transaction inactive.
    db.transaction(|tx| {
        tx.commit()?;
        assert!(!tx.is_active());
        assert_eq!(tx.execute("SELECT 1"), Err(ApiError::TransactionInactive));
        assert_eq!(tx.rollback(), Err(ApiError::TransactionInactive));
        Ok(())
    })
    .expect("explicit commit should succeed");

    // Explicit rollback marks transaction inactive.
    db.transaction(|tx| {
        tx.rollback()?;
        assert!(!tx.is_active());
        assert_eq!(tx.execute("SELECT 1"), Err(ApiError::TransactionInactive));
        assert_eq!(tx.commit(), Err(ApiError::TransactionInactive));
        Ok(())
    })
    .expect("explicit rollback should succeed");

    // Returning Err auto-rolls back and releases the transaction slot.
    let err = db.transaction(|tx| {
        tx.execute("SELECT 1")?;
        tx.execute("")
    });
    assert_eq!(err, Err(ApiError::EmptySql));

    // A subsequent transaction can run cleanly after rollback.
    let after = db.transaction(|tx| tx.execute("SELECT 2"));
    assert!(after.is_ok());

    // Nested transaction on the same handle is rejected.
    let nested = db.transaction(|_tx| db.transaction(|_inner| Ok(())));
    assert_eq!(nested, Err(ApiError::TransactionActive));
}
