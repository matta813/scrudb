//! Minimal `.slt` (sqllogictest-style) parser and runner for `scrudb`.
//!
//! Executes `statement ok`, `statement error`, and `query <types> [nosort|rowsort]`
//! blocks directly against `scrudb::Database::open_in_memory()`.

use scrudb::Database;

/// Sorting mode for `query` expectations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SortMode {
    NoSort,
    RowSort,
}

/// Parsed `.slt` record.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SltRecord {
    StatementOk {
        line: usize,
        sql: String,
    },
    StatementError {
        line: usize,
        sql: String,
    },
    Query {
        line: usize,
        types: String,
        sort: SortMode,
        sql: String,
        expected: Vec<String>,
    },
}

fn parse_slt(input: &str) -> Result<Vec<SltRecord>, String> {
    let lines: Vec<&str> = input.lines().collect();
    let mut records = Vec::new();
    let mut i = 0usize;

    while i < lines.len() {
        let trimmed = lines[i].trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            i += 1;
            continue;
        }

        let start_line = i + 1;
        if trimmed == "statement ok" {
            i += 1;
            let mut sql_lines = Vec::new();
            while i < lines.len() && !lines[i].trim().is_empty() {
                sql_lines.push(lines[i]);
                i += 1;
            }
            let sql = sql_lines.join("\n").trim().to_string();
            if sql.is_empty() {
                return Err(format!("line {start_line}: empty `statement ok` block"));
            }
            records.push(SltRecord::StatementOk {
                line: start_line,
                sql,
            });
        } else if trimmed == "statement error" {
            i += 1;
            let mut sql_lines = Vec::new();
            while i < lines.len() && !lines[i].trim().is_empty() {
                sql_lines.push(lines[i]);
                i += 1;
            }
            let sql = sql_lines.join("\n").trim().to_string();
            if sql.is_empty() {
                return Err(format!("line {start_line}: empty `statement error` block"));
            }
            records.push(SltRecord::StatementError {
                line: start_line,
                sql,
            });
        } else if let Some(rest) = trimmed.strip_prefix("query ") {
            let mut parts = rest.split_whitespace();
            let types = parts
                .next()
                .ok_or_else(|| format!("line {start_line}: missing column type string in query"))?
                .to_string();
            let sort = match parts.next() {
                None | Some("nosort") => SortMode::NoSort,
                Some("rowsort") => SortMode::RowSort,
                Some(other) => {
                    return Err(format!(
                        "line {start_line}: unsupported query sort mode '{other}'"
                    ));
                }
            };

            i += 1;
            let mut sql_lines = Vec::new();
            while i < lines.len() && lines[i].trim() != "----" {
                sql_lines.push(lines[i]);
                i += 1;
            }
            if i >= lines.len() || lines[i].trim() != "----" {
                return Err(format!("line {start_line}: missing '----' separator"));
            }
            i += 1; // skip ----

            let mut expected = Vec::new();
            while i < lines.len() && !lines[i].trim().is_empty() {
                expected.push(lines[i].trim().to_string());
                i += 1;
            }

            let sql = sql_lines.join("\n").trim().to_string();
            records.push(SltRecord::Query {
                line: start_line,
                types,
                sort,
                sql,
                expected,
            });
        } else {
            return Err(format!(
                "line {start_line}: unsupported .slt directive '{trimmed}'"
            ));
        }
    }

    Ok(records)
}

fn run_slt(db: &Database, script: &str) -> Result<usize, String> {
    let records = parse_slt(script)?;
    let count = records.len();

    for record in records {
        match record {
            SltRecord::StatementOk { line, sql } => {
                if let Err(err) = db.execute(&sql) {
                    return Err(format!(
                        "line {line}: expected `statement ok`, got error: {err}\nSQL: {sql}"
                    ));
                }
            }
            SltRecord::StatementError { line, sql } => {
                if let Ok(out) = db.execute(&sql) {
                    return Err(format!(
                        "line {line}: expected `statement error`, got Ok({out:?})\nSQL: {sql}"
                    ));
                }
            }
            SltRecord::Query {
                line,
                types,
                sort,
                sql,
                expected,
            } => {
                let out = db
                    .execute(&sql)
                    .map_err(|err| format!("line {line}: query failed: {err}\nSQL: {sql}"))?;

                let mut actual_rows: Vec<String> = if expected.iter().any(|l| l.contains('\t')) {
                    // Tab-separated row mode (one expected line per result row).
                    out.rows.iter().map(|r| r.join("\t")).collect()
                } else if types.len() == 1 || out.columns.len() == 1 {
                    out.rows.iter().map(|r| r.join(" ")).collect()
                } else {
                    // Space-separated row mode for readability.
                    out.rows.iter().map(|r| r.join(" ")).collect()
                };

                let mut expected_rows = expected;
                if sort == SortMode::RowSort {
                    actual_rows.sort();
                    expected_rows.sort();
                }

                if actual_rows != expected_rows {
                    return Err(format!(
                        "line {line}: query result mismatch\nSQL: {sql}\nexpected: {expected_rows:?}\nactual:   {actual_rows:?}"
                    ));
                }
            }
        }
    }

    Ok(count)
}

#[test]
fn sqllogictest_core_crud_and_aggregates() {
    let script = r#"
# Core DDL & DML
statement ok
CREATE TABLE items (id INT, name TEXT, price INT)

statement error
CREATE TABLE items (id INT)

statement ok
INSERT INTO items VALUES (1, 'alpha', 10), (2, 'beta', 25), (3, 'gamma', 15)

# Basic ordered projection
query IT nosort
SELECT id, name FROM items WHERE price >= 15 ORDER BY price DESC
----
2	beta
3	gamma

# RowSort comparison independent of output order
query T rowsort
SELECT name FROM items
----
gamma
alpha
beta

# Aggregates
query II nosort
SELECT COUNT(*), SUM(price) FROM items
----
3 50

# Update & Delete
statement ok
UPDATE items SET price = 30 WHERE id = 1

statement ok
DELETE FROM items WHERE id = 3

query ITI nosort
SELECT id, name, price FROM items ORDER BY id ASC
----
1 alpha 30
2 beta 25

# Transactions & rollback
statement ok
BEGIN; DELETE FROM items; ROLLBACK;

query I nosort
SELECT COUNT(*) FROM items
----
2

# Expected syntax / missing-table errors
statement error
SELECT * FROM does_not_exist

statement ok
DROP TABLE items
"#;

    let db = Database::open_in_memory().expect("open_in_memory");
    let executed = run_slt(&db, script).expect("sqllogictest suite should pass");
    assert_eq!(executed, 13);
}

#[test]
fn sqllogictest_parser_rejects_invalid_directive() {
    let bad = "unknown directive\nSELECT 1\n";
    let err = parse_slt(bad).expect_err("invalid directive must error");
    assert!(err.contains("unsupported .slt directive"));
}
