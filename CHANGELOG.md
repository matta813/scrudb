# Changelog

Alle nennenswerten Änderungen an **scrudb** werden in dieser Datei dokumentiert.
Das Format basiert auf [Keep a Changelog](https://keepachangelog.com/de/1.1.0/) und folgt [Semantic Versioning](https://semver.org/).

## [Unreleased] — Richtung v1.0.0

### Milestone M12: Quality, Observability & v1.0 Release (#141–#150)

- **Added (#141, #143):** Deterministic Simulation Testing (DST) Harness in `crates/scrudb-common/src/dst.rs` (`SimRng` mit `xorshift64*` & `SCRUDB_SEED`, `SimClock`, `FaultSchedule`, `SimWorld` mit reproduzierbaren Failure-Traces).
- **Added (#142):** Minimaler `.slt` (sqllogictest-artiger) Parser & Runner in `tests/sqllogictest_runner.rs` gegen `scrudb::Database::open_in_memory()`.
- **Added (#144):** TPC-H & YCSB Benchmark-Methodik und reproduzierbarer Runner-Plan in `docs/benchmarks-tpch-ycsb.md`.
- **Added (#145, #146):** Observability-Modul in `crates/scrudb-common/src/metrics.rs` mit `MetricsRegistry` (atomare Counter/Gauges/Histogramme + Prometheus-Text-Exposition), `AuditLogger` und `SlowQueryTracker` (inkl. Redaction sensibler Werte via `telemetry::redact_value`).
- **Added (#147):** Kubernetes-Deployment-Manifeste & Dokumentation (`docs/deployment-k8s.md`, `deploy/`).
- **Added (#150):** Quickstart-Guide (`docs/quickstart.md`), PostgreSQL-Migrationsleitfaden (`docs/migration-postgresql.md`) und vollständiges `CHANGELOG.md`.

### Geplante Schritte bis v1.0.0 GA

- Vollständige E2E-Abdeckung für Extended Query Protocol (`Parse`/`Bind`/`Execute`), Joins, `GROUP BY`/`HAVING` und `ALTER TABLE`.
- Natives TLS & SCRAM-SHA-256-Authentifizierung für `pgwire`.
- Automatisierte TPC-H/YCSB-CI-Baselines und kontinuierliche DST-Chaos-Läufe.
- Stabile API-Garantie und Release-Tag `v1.0.0`.

## [0.1.0] — Basis-Implementierung (M1–M11)

### Added

- **Workspace-Architektur:** Modulare Crates `scrudb-common`, `scrudb-storage`, `scrudb-sql`, `scrudb-planner`, `scrudb-exec`, `scrudb-index`, `scrudb-protocol`, `scrudb-server` sowie Root-Crate `scrudb`.
- **Zero-Dependency Core Primitives (`scrudb-common`):** CRC32C-Checksummen, Konfiguration (`Config`, `WalSyncMode`), strukturierte Fehler mit SQLSTATE, `MemoryTracker` sowie strukturiertes Logging (`Pretty`/`Json`) mit automatischer Redaction sensibler Keys.
- **SQL Pipeline:** Lexer, Parser, Binder, kostenbasierter Optimizer (`EXPLAIN` in `TEXT`/`JSON`/`TREE`) und vektorisierter Executor (`DataChunk`).
- **Embedded Public API (`src/lib.rs`):** Thread-sicheres `Database` (`open`, `open_in_memory`, `open_with`), `PreparedStatement`, Transaktionen (`transaction`, `BEGIN`/`COMMIT`/`ROLLBACK` mit Snapshot-Rollback).
- **Persistenz (`src/persistence.rs`):** WAL-basiertes `WalLogStore` für dateibasierte Datenbanken (`--data-dir`) mit deterministischem Replay beim Neustart.
- **CLI & REPL (`src/main.rs`):** Subcommands `exec`, interaktive `repl` (`\dt`, `\d`, `\timing`, `\?`, `\q`), `serve`, `doctor` (inkl. `--json`) und `--version`.
- **PostgreSQL Wire Protocol (`src/pgwire_server.rs`):** Multi-threaded `pgwire v3` TCP-Server.
- **Packaging & CI:** Multi-Stage-`Dockerfile` (`rust:1-alpine` → `scratch`, non-root `65532:65532`), CI/Security-Pipelines und `benches/microbench.rs`.
