//! Zero-dependency deterministic fuzzing smoke test for untrusted-input parsers.
//!
//! Exercises `scrudb_sql` (lexer/parser) and `scrudb_protocol::pgwire`
//! (startup, frontend, and backend frame decoders) with mutated, truncated,
//! and adversarial byte sequences. Any panic fails the run.
//!
//! Tune duration/seed via environment variables:
//! - `SCRUDB_FUZZ_ITERS` (default: `5_000`)
//! - `SCRUDB_FUZZ_SEED`  (default: `0x5C80_DB00_F022_2027`)

use scrudb_protocol::pgwire::{decode_backend, decode_frontend, decode_startup};
use scrudb_sql::{Lexer, parse_sql};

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

    fn next_usize(&mut self, max_exclusive: usize) -> usize {
        if max_exclusive == 0 {
            0
        } else {
            (self.next_u64() as usize) % max_exclusive
        }
    }

    fn next_byte(&mut self) -> u8 {
        (self.next_u64() & 0xFF) as u8
    }
}

fn fuzz_iters() -> usize {
    std::env::var("SCRUDB_FUZZ_ITERS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(5_000)
}

fn fuzz_seed() -> u64 {
    std::env::var("SCRUDB_FUZZ_SEED")
        .ok()
        .and_then(|v| {
            let trimmed = v.trim();
            if let Some(hex) = trimmed
                .strip_prefix("0x")
                .or_else(|| trimmed.strip_prefix("0X"))
            {
                u64::from_str_radix(hex, 16).ok()
            } else {
                trimmed.parse::<u64>().ok()
            }
        })
        .filter(|&s| s != 0)
        .unwrap_or(0x5C80_DB00_F022_2027)
}

const SQL_SEEDS: &[&str] = &[
    "SELECT 1;",
    "SELECT a, b FROM t WHERE a = 1 AND b LIKE '%x%' ORDER BY a DESC LIMIT 10;",
    "CREATE TABLE t (id BIGINT PRIMARY KEY, name TEXT NOT NULL, val DOUBLE PRECISION);",
    "INSERT INTO t (id, name) VALUES (1, 'hello'), (2, $$dollar $$) RETURNING id;",
    "UPDATE t SET name = 'a''b' WHERE id IN (SELECT id FROM t2);",
    "DELETE FROM t WHERE EXISTS (SELECT 1 FROM t2 WHERE t2.id = t.id);",
    "WITH cte AS (SELECT 1 AS x) SELECT * FROM cte JOIN t ON cte.x = t.id;",
    "CREATE INDEX idx ON t (name); ALTER TABLE t ADD COLUMN c INT; DROP TABLE IF EXISTS t;",
    "BEGIN; SAVEPOINT s1; ROLLBACK TO SAVEPOINT s1; COMMIT;",
    "SELECT GREATEST(1, 2, 3), LEAST(1, 2, NULL), COALESCE(NULL, 'ok');",
    "/* unterminated comment",
    "SELECT 'unterminated string",
    "SELECT $$unterminated dollar",
    "((((((((((((((((((((((((((1))))))))))))))))))))))))))",
    ";;;;;;;;;;;",
];

const SQL_TOKENS: &[&str] = &[
    "SELECT",
    "FROM",
    "WHERE",
    "JOIN",
    "ON",
    "CREATE",
    "TABLE",
    "INDEX",
    "VIEW",
    "INSERT",
    "INTO",
    "VALUES",
    "UPDATE",
    "SET",
    "DELETE",
    "DROP",
    "ALTER",
    "WITH",
    "AS",
    "ORDER",
    "BY",
    "GROUP",
    "HAVING",
    "LIMIT",
    "OFFSET",
    "UNION",
    "ALL",
    "NULL",
    "TRUE",
    "FALSE",
    "AND",
    "OR",
    "NOT",
    "IN",
    "IS",
    "LIKE",
    "BETWEEN",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "BEGIN",
    "COMMIT",
    "ROLLBACK",
    "(",
    ")",
    ",",
    ";",
    ".",
    "=",
    "!=",
    "<>",
    "<=",
    ">=",
    "+",
    "-",
    "*",
    "/",
    "||",
    "::",
    "'str'",
    "$$tag$$",
    "\"ident\"",
    "0",
    "1",
    "-1",
    "99999999999999999999",
    "-- c\n",
    "/* c */",
];

fn generate_sql(rng: &mut Rng) -> String {
    match rng.next_usize(3) {
        0 => {
            // Mutate a seed SQL statement with random edits.
            let base = SQL_SEEDS[rng.next_usize(SQL_SEEDS.len())];
            let mut bytes = base.as_bytes().to_vec();
            let mutations = 1 + rng.next_usize(6);
            for _ in 0..mutations {
                if bytes.is_empty() {
                    bytes.push(rng.next_byte());
                    continue;
                }
                match rng.next_usize(4) {
                    0 => {
                        let idx = rng.next_usize(bytes.len());
                        bytes[idx] = b" ;(),'\"$/*-+=\n\t"[rng.next_usize(15)];
                    }
                    1 => {
                        let idx = rng.next_usize(bytes.len());
                        bytes.remove(idx);
                    }
                    2 => {
                        let idx = rng.next_usize(bytes.len() + 1);
                        bytes.insert(idx, rng.next_byte());
                    }
                    _ => {
                        let new_len = rng.next_usize(bytes.len() + 1);
                        bytes.truncate(new_len);
                    }
                }
            }
            String::from_utf8_lossy(&bytes).into_owned()
        }
        1 => {
            // Concatenate random SQL tokens.
            let count = 1 + rng.next_usize(24);
            let mut out = String::new();
            for _ in 0..count {
                out.push_str(SQL_TOKENS[rng.next_usize(SQL_TOKENS.len())]);
                out.push(' ');
            }
            out
        }
        _ => {
            // Arbitrary UTF-8 lossy byte noise.
            let len = rng.next_usize(192);
            let bytes: Vec<u8> = (0..len).map(|_| rng.next_byte()).collect();
            String::from_utf8_lossy(&bytes).into_owned()
        }
    }
}

fn generate_pgwire_frame(rng: &mut Rng) -> Vec<u8> {
    let mode = rng.next_usize(3);
    if mode == 0 {
        // Random raw bytes.
        let len = rng.next_usize(256);
        (0..len).map(|_| rng.next_byte()).collect()
    } else if mode == 1 {
        // Valid-looking message tag + controlled/edge length + payload.
        let tags = b"QPBDECSHXpc\x00\xff";
        let tag = tags[rng.next_usize(tags.len())];
        let payload_len = rng.next_usize(128);
        let declared_len: u32 = match rng.next_usize(4) {
            0 => (payload_len + 4) as u32,
            1 => rng.next_usize(8) as u32, // deliberately short / invalid
            2 => u32::MAX,                 // overflow check
            _ => (payload_len + rng.next_usize(32)) as u32,
        };
        let mut buf = Vec::with_capacity(5 + payload_len);
        buf.push(tag);
        buf.extend_from_slice(&declared_len.to_be_bytes());
        for _ in 0..payload_len {
            buf.push(rng.next_byte());
        }
        buf
    } else {
        // Startup-like frame with protocol version or SSLRequest magic bytes.
        let payload_len = rng.next_usize(128);
        let total_len = (payload_len + 8) as u32;
        let version: u32 = match rng.next_usize(4) {
            0 => 196_608,    // v3.0
            1 => 80_877_103, // SSLRequest
            2 => 80_877_102, // CancelRequest
            _ => rng.next_u64() as u32,
        };
        let mut buf = Vec::with_capacity(8 + payload_len);
        buf.extend_from_slice(&total_len.to_be_bytes());
        buf.extend_from_slice(&version.to_be_bytes());
        for _ in 0..payload_len {
            buf.push(rng.next_byte());
        }
        buf
    }
}

#[test]
fn fuzz_sql_lexer_and_parser_never_panic() {
    let iters = fuzz_iters();
    let seed = fuzz_seed();
    let mut rng = Rng(seed);

    for _ in 0..iters {
        let sql = generate_sql(&mut rng);
        let _ = Lexer::new(&sql).tokenize();
        let _ = parse_sql(&sql);
    }
}

#[test]
fn fuzz_pgwire_decoders_never_panic() {
    let iters = fuzz_iters();
    let seed = fuzz_seed() ^ 0xA5A5_5A5A_1234_5678;
    let mut rng = Rng(seed);

    for _ in 0..iters {
        let frame = generate_pgwire_frame(&mut rng);
        let _ = decode_startup(&frame);
        let _ = decode_frontend(&frame);
        let _ = decode_backend(&frame);
    }
}
