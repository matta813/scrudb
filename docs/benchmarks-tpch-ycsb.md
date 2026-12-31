# TPC-H & YCSB Benchmark-Methodik & Runner-Plan

Ergänzend zu den Zero-Dependency-Mikrobenchmarks in [`docs/benchmarks.md`](./benchmarks.md) definiert dieses Dokument den reproduzierbaren Plan für End-to-End-OLAP (**TPC-H**) und OLTP (**YCSB**) Benchmarks auf **scrudb**.

## Zielsetzung

- Vergleichbare Kennzahlen für Durchsatz (ops/s, QPS) und Latenzverteilung (`p50`, `p95`, `p99`, `max`).
- Frühzeitiges Erkennen von Regressionen zwischen Commits durch deterministische Seeds (`SCRUDB_SEED`).
- Trennung zwischen In-Memory-Engine-Performance und persistenter WAL-I/O-Performance (`--data-dir`).

## Workloads

### 1. YCSB (OLTP)

| Workload | Mix | Fokus |
| --- | --- | --- |
| **A** (Update-heavy) | 50% Read / 50% Update | Schreibpfad, Lock-Contention, WAL-Flush |
| **B** (Read-mostly) | 95% Read / 5% Update | Point-Lookups, Cache-Lokalität |
| **C** (Read-only) | 100% Read | Parser/Binder/Executor-Overhead |
| **E** (Short ranges) | 95% Scan / 5% Insert | `WHERE`/`ORDER BY`/`LIMIT`-Effizienz |

Schema:

```sql
CREATE TABLE usertable (
    ycsb_key INT,
    field0 TEXT,
    field1 TEXT
);
```

### 2. TPC-H (OLAP)

Geplante Scale-Faktoren:

- **SF 0.01** (CI-Smoke, schnelle Regressionserkennung)
- **SF 0.1** (Entwickler-Baseline)
- **SF 1.0** (Release-Baseline auf dediziertem Benchmark-Host)

Primäre Abfragegruppen:

- **Q1 / Q6**: Sequenzieller Scan, Filter-Pushdown, Aggregation (`COUNT`, `SUM`).
- **Q3 / Q5 / Q10**: Multi-Table-Joins, Gruppierung und Sortierung (`ORDER BY`, `LIMIT`).
- **Q14 / Q19**: Selektive Prädikate und Ausdrucksbewertung.

## Reproduzierbarer Runner-Plan

1. **Release-Binary bauen:**
   ```bash
   cargo build --release --locked
   ```
2. **Deterministischen Seed setzen:**
   ```bash
   export SCRUDB_SEED=0x5c80db0120260001
   ```
3. **Metriken erfassen:**
   - Alle Läufe nutzen `scrudb_common::metrics::{MetricsRegistry, Histogram}` für Latenz-Buckets (`1, 5, 10, 25, 50, 100, 250, 500, 1000, 5000 ms`) und Prometheus-Export (`render_prometheus()`).
   - Langsame Abfragen werden über `SlowQueryTracker` mit redacteten Parametern protokolliert.
4. **Messprotokoll speichern:**
   - Commit-SHA (`git rev-parse --short HEAD`)
   - `rustc --version`
   - Hardware (`lscpu`, RAM, SSD/NVMe)
   - Modus (`in-memory` vs. `--data-dir` mit `WalSyncMode`)
   - Warmup-Dauer, Messfenster, `ops/s`, `p50`/`p95`/`p99`

## Baseline-Tabelle

| Datum | Workload | SF / Rows | Modus | Durchsatz | p50 | p95 | p99 | Commit |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| *ausstehend* | YCSB-A | 10k | in-memory | — | — | — | — | — |
| *ausstehend* | YCSB-C | 10k | in-memory | — | — | — | — | — |
| *ausstehend* | TPC-H Q6 | SF 0.01 | in-memory | — | — | — | — | — |

## Nächste Schritte

- CLI-Runner-Subcommand oder separates Benchmark-Binary für automatisierte JSON/CSV-Ausgabe.
- Nächtlicher CI-Job auf `dev` mit Vergleich gegen die letzte freigegebene Baseline.
- Hinzufügen von `p99`-Regressionsschwellenwerten pro Release-Meilenstein.
