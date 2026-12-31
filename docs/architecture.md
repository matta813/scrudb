# scrudb Architecture

`scrudb` is structured as a multi-crate pure-Rust workspace with zero external crate dependencies.

## High-Level Data Flow

```text
Client (psql / psycopg3 / Django / embedded API)
  │
  ▼
pgwire v3 TCP server (src/pgwire_server.rs)
  • Simple Query Protocol
  • Extended Query Protocol (Parse / Bind / Describe / Execute / Sync)
  • Server-side cursors (DECLARE / FETCH / CLOSE)
  │
  ▼
Database (src/lib.rs)
  • Transaction & catalog coordination
  • pg_catalog / information_schema introspection helpers
  │
  ▼
scrudb-sql ──► scrudb-planner ──► scrudb-exec
 (lexer/AST)    (binder/plan)      (executor)
  │
  ▼
scrudb-storage (WAL segments `.seg`, `manifest.scrudb`, torn-tail recovery)
```

## Workspace Crates

- **`scrudb-common`** — `DbError`, SQLSTATE codes, config, checksums, telemetry.
- **`scrudb-storage`** — WAL log store, segment rotation, CRC integrity, recovery primitives.
- **`scrudb-sql`** — SQL tokenizer, parser, AST definitions.
- **`scrudb-planner`** — catalog traits, scope/alias resolution, binding, logical plans, optimization passes.
- **`scrudb-exec`** — plan execution, expression evaluation, joins, aggregates, sorting, limits, `RETURNING`.
- **`scrudb-index`** — index data structures and lookup helpers.
- **`scrudb-protocol`** — PostgreSQL v3 wire framing and message types.
- **`scrudb-server`** — connection admission control and server configuration.
- **`scrudb` (root crate)** — public `Database` API, WAL persistence integration, CLI, and TCP `pgwire` server.

## Persistence & Recovery

When started with `--data-dir <path>`, `scrudb` writes:
- `manifest.scrudb` — durable metadata header
- `wal/wal_*.seg` — append-only WAL segments

On restart, committed transactions are replayed and any torn tail record is safely truncated.

## Real-World Compatibility Testing

`scrudb` is actively tested against real Django / `psycopg3` schema and data migrations (including Floppy's 13-app migration suite) to uncover parser, binder, catalog introspection, and wire-protocol gaps directly against production-style SQL.
