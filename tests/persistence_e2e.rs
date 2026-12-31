//! End-to-end durability and WAL recovery tests across Database restarts.

use std::fs::OpenOptions as FsOpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use scrudb::Database;

fn temp_db_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("scrudb-persist-{label}-{nanos}"))
}

#[test]
fn data_survives_reopen_and_rolled_back_tx_does_not_persist() {
    let dir = temp_db_dir("reopen");
    let _ = std::fs::remove_dir_all(&dir);

    {
        let db = Database::open(&dir).unwrap();
        db.execute("CREATE TABLE items (id INT, name TEXT, qty INT)")
            .unwrap();
        db.execute("INSERT INTO items VALUES (1, 'Apple', 10), (2, 'Banana', 5)")
            .unwrap();
        db.execute("UPDATE items SET qty = 12 WHERE id = 1")
            .unwrap();

        // Rolled-back transaction must NOT be written to the WAL.
        let err = db.transaction(|tx| {
            tx.execute("DELETE FROM items WHERE id = 2")?;
            Err::<(), _>(scrudb::ApiError::EmptySql)
        });
        assert!(err.is_err());

        // Committed SQL remains intact before drop.
        let out = db
            .execute("SELECT id, qty FROM items ORDER BY id ASC")
            .unwrap();
        assert_eq!(
            out.rows,
            vec![
                vec!["1".to_string(), "12".to_string()],
                vec!["2".to_string(), "5".to_string()],
            ]
        );
    }

    // Reopen the database fresh from disk.
    {
        let db = Database::open(&dir).unwrap();
        let out = db
            .execute("SELECT id, name, qty FROM items ORDER BY id ASC")
            .unwrap();
        assert_eq!(
            out.rows,
            vec![
                vec!["1".to_string(), "Apple".to_string(), "12".to_string()],
                vec!["2".to_string(), "Banana".to_string(), "5".to_string()],
            ]
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn torn_wal_tail_is_truncated_without_losing_committed_rows() {
    let dir = temp_db_dir("torn-tail");
    let _ = std::fs::remove_dir_all(&dir);

    {
        let db = Database::open(&dir).unwrap();
        db.execute("CREATE TABLE notes (id INT, body TEXT)")
            .unwrap();
        db.execute("INSERT INTO notes VALUES (1, 'persisted')")
            .unwrap();
    }

    // Simulate power loss leaving corrupt garbage bytes at the tail of the WAL segment.
    let wal_dir = dir.join("wal");
    let mut segs: Vec<PathBuf> = std::fs::read_dir(&wal_dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|x| x.path()))
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("seg"))
        .collect();
    segs.sort();
    assert!(!segs.is_empty());

    let mut file = FsOpenOptions::new().append(true).open(&segs[0]).unwrap();
    file.write_all(b"\xde\xad\xbe\xefpartial-torn-record")
        .unwrap();
    file.sync_all().unwrap();

    // Reopen must recover cleanly and retain the committed row.
    let db = Database::open(&dir).unwrap();
    let out = db.execute("SELECT id, body FROM notes").unwrap();
    assert_eq!(
        out.rows,
        vec![vec!["1".to_string(), "persisted".to_string()]]
    );

    let _ = std::fs::remove_dir_all(&dir);
}
