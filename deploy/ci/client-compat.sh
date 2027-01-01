#!/usr/bin/env bash
set -euo pipefail

# Real PostgreSQL client compatibility test suite against a live `scrudb serve`.
# Uses `psql` and Python `psycopg` (v3) if installed.

BIN="${SCRUDB_BIN:-target/debug/scrudb}"
HOST="${SCRUDB_TEST_HOST:-127.0.0.1}"
PORT="${SCRUDB_TEST_PORT:-15432}"

if [ ! -x "$BIN" ]; then
  echo "error: scrudb binary not found or not executable: $BIN" >&2
  exit 1
fi

tmpdir=$(mktemp -d)
server_pid=""
cleanup() {
  rc=$?
  if [ "$rc" -ne 0 ] && [ -f "${tmpdir}/server.log" ]; then
    echo "==> scrudb server log:" >&2
    cat "${tmpdir}/server.log" >&2 || true
  fi
  if [ -n "$server_pid" ] && kill -0 "$server_pid" 2>/dev/null; then
    kill "$server_pid" 2>/dev/null || true
    wait "$server_pid" 2>/dev/null || true
  fi
  rm -rf "$tmpdir"
}
trap cleanup EXIT

SCRUDB_LOG_ERRORS=1 "$BIN" serve --listen "${HOST}:${PORT}" --data-dir "${tmpdir}/data" >"${tmpdir}/server.log" 2>&1 &
server_pid=$!

for _ in $(seq 1 50); do
  if python3 -c "import socket; s=socket.create_connection(('${HOST}', ${PORT}), 0.2); s.close()" 2>/dev/null; then
    break
  fi
  sleep 0.1
done

if ! kill -0 "$server_pid" 2>/dev/null; then
  echo "error: scrudb serve exited prematurely:" >&2
  cat "${tmpdir}/server.log" >&2
  exit 1
fi

if command -v psql >/dev/null 2>&1; then
  echo "==> Testing with psql"
  PGPASSWORD=scrudb psql -h "$HOST" -p "$PORT" -U scrudb -d scrudb -v ON_ERROR_STOP=1 <<'SQL'
SELECT 42 AS answer;
CREATE TABLE compat_items (id INT PRIMARY KEY, label TEXT NOT NULL);
INSERT INTO compat_items (id, label) VALUES (1, 'alpha'), (2, 'beta');
SELECT id, label FROM compat_items ORDER BY id;
UPDATE compat_items SET label = 'beta-updated' WHERE id = 2;
SELECT label FROM compat_items WHERE id = 2;
DELETE FROM compat_items WHERE id = 1;
SELECT COUNT(*) FROM compat_items;
SQL
  echo "psql compatibility checks passed"
else
  echo "error: psql not found in PATH" >&2
  exit 1
fi

if python3 -c "import psycopg" >/dev/null 2>&1; then
  echo "==> Testing with Python psycopg (v3)"
  python3 - "$HOST" "$PORT" <<'PY'
import sys
import psycopg

host, port = sys.argv[1], int(sys.argv[2])
conninfo = f"host={host} port={port} user=scrudb dbname=scrudb sslmode=disable"
with psycopg.connect(conninfo, autocommit=True) as conn:
    with conn.cursor() as cur:
        # scrudb currently sends columns with PG_OID_TEXT (25), so psycopg3 decodes values as str.
        cur.execute("SELECT 1 + 1")
        val = cur.fetchone()[0]
        assert str(val) == "2", f"unexpected SELECT 1 + 1 result: {val!r}"

        cur.execute("CREATE TABLE psycopg_items (id INT PRIMARY KEY, name TEXT)")
        cur.execute("INSERT INTO psycopg_items (id, name) VALUES (%s, %s)", (10, "gamma"))
        cur.execute("SELECT id, name FROM psycopg_items")
        all_rows = cur.fetchall()
        print("psycopg all_rows:", all_rows)
        cur.execute("SELECT id, name FROM psycopg_items WHERE id = %s", (10,))
        row = cur.fetchone()
        assert row is not None and (str(row[0]), row[1]) == ("10", "gamma"), f"unexpected row: {row!r}, all_rows={all_rows!r}"

        cur.execute("SELECT tablename FROM pg_tables WHERE schemaname = 'public'")
        tables = {r[0] for r in cur.fetchall()}
        assert "psycopg_items" in tables, f"missing table in pg_tables: {tables}"

print("psycopg compatibility checks passed")
PY
else
  echo "note: python psycopg not installed; skipping psycopg check"
fi
