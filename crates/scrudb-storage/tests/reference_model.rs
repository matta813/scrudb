//! Fault-injection and reference-model tests for `HeapTable` (Issue #25).

use std::collections::HashMap;
use std::sync::Arc;

use scrudb_storage::{BufferPoolManager, HeapTable, MemoryDisk, RowId, SlottedPage};

/// Simple deterministic xorshift64 PRNG (zero external dependencies).
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn next_range(&mut self, max: usize) -> usize {
        (self.next_u64() as usize) % max
    }

    fn next_bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| (self.next_u64() & 0xFF) as u8).collect()
    }
}

#[test]
fn heap_table_matches_reference_model_under_random_workload_and_io_faults() {
    let disk = Arc::new(MemoryDisk::new());
    // Small pool (6 frames) forces frequent eviction & disk round-trips.
    let pool = Arc::new(BufferPoolManager::new(disk.clone(), 6).unwrap());
    let table = HeapTable::new(pool.clone());

    let mut reference: HashMap<RowId, Vec<u8>> = HashMap::new();
    let mut keys: Vec<RowId> = Vec::new();
    let mut rng = Rng(0xCAFE_BABE_1234_5678);

    for step in 0..400 {
        // Periodically inject transient write failures to verify recovery and non-corruption.
        if step % 60 == 25 {
            disk.inject_write_failures(1);
        }

        let op = rng.next_range(100);
        if op < 45 || keys.is_empty() {
            // Insert
            let len = match rng.next_range(10) {
                0..=5 => rng.next_range(120),
                6..=8 => 200 + rng.next_range(1200),
                _ => 2000 + rng.next_range(2500),
            };
            assert!(len <= SlottedPage::max_record_size());
            let payload = rng.next_bytes(len);
            if let Ok(rid) = table.insert(&payload) {
                reference.insert(rid, payload);
                keys.push(rid);
            }
        } else if op < 75 {
            // Update
            let idx = rng.next_range(keys.len());
            let rid = keys[idx];
            let new_len = match rng.next_range(4) {
                0 => rng.next_range(64),
                1 => 100 + rng.next_range(500),
                _ => 800 + rng.next_range(2000),
            };
            let payload = rng.next_bytes(new_len);
            if let Ok(Some(new_rid)) = table.update(rid, &payload) {
                if new_rid != rid {
                    reference.remove(&rid);
                    keys[idx] = new_rid;
                }
                reference.insert(new_rid, payload);
            }
        } else if op < 90 {
            // Delete
            let idx = rng.next_range(keys.len());
            let rid = keys[idx];
            if let Ok(deleted) = table.delete(rid) {
                let expected_existed = reference.remove(&rid).is_some();
                assert_eq!(deleted, expected_existed, "delete mismatch at step {step}");
                keys.swap_remove(idx);
            }
        } else {
            // Point read verification
            let idx = rng.next_range(keys.len());
            let rid = keys[idx];
            let got = table.get(rid).unwrap();
            assert_eq!(
                got.as_ref(),
                reference.get(&rid),
                "point read mismatch for {rid:?} at step {step}"
            );
        }

        // Periodic full-scan cross-check against the reference HashMap.
        if step % 50 == 49 {
            let scanned: HashMap<RowId, Vec<u8>> = table.scan().unwrap().into_iter().collect();
            assert_eq!(scanned, reference, "scan diverged at step {step}");
        }
    }

    // Flush everything and verify persistence after reopening a fresh buffer pool.
    table.flush().unwrap();

    let reopened_pool = Arc::new(BufferPoolManager::new(disk, 4).unwrap());
    let reopened = HeapTable::new(reopened_pool);
    let scanned_after_reopen: HashMap<RowId, Vec<u8>> =
        reopened.scan().unwrap().into_iter().collect();
    assert_eq!(scanned_after_reopen, reference);
}
