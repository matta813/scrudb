# Benchmark-Methodik & Baseline-Workflow

Dieses Dokument beschreibt die Benchmark-Strategie von **scrudb** sowie den Ablauf zum Erheben, Vergleichen und Dokumentieren von Performance-Baselines.

## Zielsetzung

- Frühzeitiges Erkennen von Performance-Regressionen in kritischen Hot Paths (Encoding, Hashing, CRC32C, später Page-Scans, WAL, MVCC, Executor).
- Reproduzierbare Vergleiche zwischen Commits, Implementierungsvarianten (z. B. Software- vs. Hardware-CRC32C) und Architektur-Entscheidungen (siehe [ADR 0002](./adr/0002-storage-slotted-pages-and-wal.md) und [ADR 0004](./adr/0004-vectorized-execution-and-htap.md)).
- Keine unnötigen Build-/CI-Abhängigkeiten in der frühen Entwicklungsphase: der initiale Harness in [`benches/microbench.rs`](../benches/microbench.rs) ist vollständig **zero-dependency**.

## Benchmark-Kategorien

| Kategorie | Aktueller Stand | Geplante Erweiterungen |
| --- | --- | --- |
| **Encoding** | Varint (LEB128) & Fixed-Width LE (`u64`) über 256 Werte | Slotted-Page-Tuple-Encoding, Null-Bitmap-Packing |
| **Hashing** | FNV-1a (64 B Key, 8 KiB Page), SplitMix64 (`TxnId`-Mixing) | Hash-Join-Probes, Bloom-Filter-Checks |
| **CRC32C** | Software-Lookup-Table (64 B WAL-Header, 8 KiB Page) | Slicing-by-8, Hardware-SSE4.2/ARMv8-CRC |
| **Storage / WAL** | *geplant* | Page-Read/Write, WAL-Append & Recovery-Replay |
| **Execution (HTAP)** | *geplant* | Vektorisierte `DataChunk`-Filter, Aggregationen, Morsel-Skalierung |
| **Indizes** | *geplant* | B-Link-Tree, BRIN, GIN, BM25, HNSW |

## Messmethodik

1. **Immer im Release-Profil messen** (`-O` bei `rustc`, später `cargo bench`). Debug-Messungen sind nicht aussagekräftig.
2. **Warmup vor Messung:** Jeder Benchmark führt standardmäßig 200 Warmup-Iterationen aus, um CPU-Caches, Branch-Predictor und Taktfrequenz zu stabilisieren.
3. **Mehrere Stichproben, Median als Leitwert:** Es werden standardmäßig 5 Samples à 2000 Iterationen erfasst; der **Median** dient als robuster Leitwert gegen Ausreißer, `min..max` zeigt die Streuung.
4. **`std::hint::black_box` verwenden:** Eingaben und Ergebnisse werden durch `black_box` geleitet, damit der Compiler keine toten Berechnungen wegoptimiert.
5. **Deterministische Eingaben:** Testdaten werden per festem Seed erzeugt, sodass Läufe reproduzierbar bleiben.
6. **Ruhige Messumgebung:** Keine parallelen Builds oder hohen Hintergrundlasten während eines Baseline-Laufs.

## Initialer Baseline-Workflow

### 1. Baseline lokal ausführen

```bash
rustc --edition=2024 -O benches/microbench.rs -o target/microbench
./target/microbench --iters 5000 --samples 7
```

Bei gezielten Vergleichen kann per `--filter` eingeschränkt werden:

```bash
./target/microbench --filter crc32c --iters 10000 --samples 9
```

### 2. Umgebung dokumentieren

Für belastbare Vergleiche immer folgende Rahmendaten mitschreiben:

- Commit-SHA (`git rev-parse --short HEAD`)
- Rust-Version (`rustc --version`)
- CPU-Modell & Kernanzahl (`lscpu | head -n 20`)
- Betriebssystem / Kernel (`uname -a`)
- Compiler-Flags (z. B. `-O`, ggf. `target-cpu`)

### 3. Ergebnisse vergleichen

- Vor der Änderung: Baseline speichern (z. B. `./target/microbench > target/baseline-before.txt`).
- Nach der Änderung: identischen Befehl ausführen (`./target/microbench > target/baseline-after.txt`).
- Nur Abweichungen größer als die beobachtete `min..max`-Streuung als echte Verbesserung oder Regression werten.

## Übergang zu Criterion

Der aktuelle Harness dient als leichter Einstieg ohne Änderungen an `Cargo.toml`. Sobald Benchmarks fest in `cargo bench` integriert werden, erfolgt die Migration auf Criterion wie in [`benches/README.md`](../benches/README.md) beschrieben — inklusive statistischer Auswertung, Ausreißer-Erkennung und HTML-Reports.

## Baseline-Protokoll

| Datum | Commit | CPU / OS | `rustc` | Hinweis |
| --- | --- | --- | --- | --- |
| *ausstehend* | — | — | — | Ersten offiziellen Baseline-Lauf hier eintragen |
