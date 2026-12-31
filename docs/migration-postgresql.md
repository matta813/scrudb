# Migration: PostgreSQL → scrudb

Dieses Dokument beschreibt den aktuellen Kompatibilitätsstand zwischen **PostgreSQL** und **scrudb** sowie den empfohlenen Migrationspfad für bestehende Anwendungen und SQL-Skripte.

## Kompatibilitätsmatrix

Statuslegende: ✅ **unterstützt** · 🟡 **teilweise / eingeschränkt** · ⏳ **geplant (Roadmap)**

| Bereich | PostgreSQL Feature | scrudb Status | Hinweise |
| --- | --- | --- | --- |
| **Wire Protocol** | PostgreSQL v3 Simple Query (`Q`) | ✅ | `scrudb serve` über TCP (`pgwire v3`) |
| **Wire Protocol** | Extended Query (`Parse`/`Bind`/`Execute`) | 🟡 | Basis-Handling in `scrudb-protocol`, Ausbau geplant |
| **Wire Protocol** | TLS / SCRAM-SHA-256 Auth | ⏳ | Aktuell nur vertrauenswürdige/interne Netze verwenden |
| **DDL** | `CREATE TABLE [IF NOT EXISTS]` | ✅ | Grundtypen `INT`, `BIGINT`, `FLOAT`, `DOUBLE`, `TEXT`, `BOOL` |
| **DDL** | `DROP TABLE [IF EXISTS]` | ✅ | Multi-Table-Drop unterstützt |
| **DDL** | `ALTER TABLE`, `CREATE INDEX`, `VIEW` | ⏳ | Parser vorbereitet, Executor-Anbindung folgt |
| **DML** | `INSERT INTO ... VALUES (...), (...)` | ✅ | Multi-Row-Inserts |
| **DML** | `SELECT`, `WHERE`, `ORDER BY`, `LIMIT` | ✅ | Inkl. Hidden-`ORDER BY`-Spalten außerhalb der Projektion |
| **DML** | `UPDATE ... SET ... WHERE ...` | ✅ | Gibt `affected_rows` zurück |
| **DML** | `DELETE FROM ... WHERE ...` | ✅ | Gibt `affected_rows` zurück |
| **Aggregate** | `COUNT(*)`, `SUM(...)` | ✅ | Unqualifizierte Aggregate unterstützt |
| **Aggregate** | `GROUP BY`, `HAVING`, Window Functions | 🟡 | In Binder/Planner vorbereitet |
| **Joins** | `INNER` / `LEFT` / `RIGHT` / `FULL JOIN` | 🟡 | Basis-Planung vorhanden, vollständige E2E-Abdeckung in Arbeit |
| **Transaktionen** | `BEGIN` / `COMMIT` / `ROLLBACK` | ✅ | Snapshot-basiertes Rollback (SQL & Embedded API) |
| **Transaktionen** | `SAVEPOINT`, `SERIALIZABLE` Isolation | ⏳ | Geplant für Multi-Version Concurrency Hardening |
| **Diagnose** | `EXPLAIN [FORMAT TEXT\|JSON\|TREE]` | ✅ | Zeigt optimierten logischen/physischen Plan |
| **Persistenz** | Crash-Safe WAL Replay | ✅ | `WalLogStore` bei `--data-dir` / `Database::open` |
| **Observability** | Prometheus Metrics & Audit/Slow-Query Log | ✅ | `scrudb_common::metrics` (Registry, Redaction) |

## Empfohlener Migrationsablauf

1. **Schema exportieren (nur DDL):**
   ```bash
   pg_dump --schema-only --no-owner --no-privileges -d mydb > schema.sql
   ```
2. **Inkompatible Konstrukte bereinigen:**
   - PostgreSQL-spezifische Extensions (`CREATE EXTENSION ...`), `SERIAL`-Sequences und `TABLESPACE`-Optionen entfernen bzw. auf `INT` / `BIGINT` abbilden.
   - `ALTER TABLE ... ADD CONSTRAINT` vorerst dokumentieren und auf Anwendungsebene validieren.
3. **Daten als SQL-`INSERT`-Statements exportieren:**
   ```bash
   pg_dump --data-only --inserts --column-inserts -d mydb > data.sql
   ```
4. **In `scrudb` importieren & verifizieren:**
   ```bash
   scrudb exec --data-dir ./scrudb-data "$(cat schema.sql)"
   scrudb exec --data-dir ./scrudb-data "$(cat data.sql)"
   scrudb exec --data-dir ./scrudb-data "SELECT COUNT(*) FROM users"
   ```
5. **Client-Verbindung umstellen:**
   - Bestehende PostgreSQL-Treiber auf den `scrudb serve`-Endpunkt richten (`sslmode=disable` bis TLS-Terminierung durch Ingress/Sidecar oder natives TLS erfolgt).
   - Vor dem Cutover parallele Schatten-Tests über [`tests/sqllogictest_runner.rs`](../tests/sqllogictest_runner.rs) und `EXPLAIN`-Vergleiche fahren.
6. **Betrieb & Rollback:**
   - Siehe [`docs/deployment-k8s.md`](./deployment-k8s.md) für Healthchecks, Ressourcenlimits und Rolling Updates.
   - Das Original-PostgreSQL-Backup bis zum erfolgreichen Abschluss der Verifikationsphase behalten.
