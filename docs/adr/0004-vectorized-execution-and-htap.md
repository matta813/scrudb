# 0004: Vektorisierte Ausführung (Columnar DataChunks), SIMD, parallele Morsels und kalter Columnar-Tier

- **Status:** Accepted
- **Datum:** 2026-12-31
- **Issue:** #1
- **Betroffene Crates:** `scrudb-exec`, `scrudb-planner`, `scrudb-storage`

## Kontext

Ein rein zeilenbasiertes Volcano-Iterator-Modell (`next()` pro Tupel) verursacht bei aggregierenden oder filternden Abfragen erheblichen Overhead durch virtuelle Funktionsaufrufe, schlechte CPU-Cache-Nutzung und fehlende Vektorisierung. Gleichzeitig soll `scrudb` sowohl latenzarme OLTP-Abfragen als auch durchsatzstarke analytische Abfragen (HTAP — Hybrid Transactional/Analytical Processing) auf derselben Datenbank bedienen können.

## Entscheidung

Die Ausführungs-Engine (`scrudb-exec`) und der Storage-Layer (`scrudb-storage`) folgen einer vektorisierten HTAP-Architektur:

1. **Columnar `DataChunk`-Modell:**
   - Operatoren verarbeiten Batches statt Einzelzeilen: ein `DataChunk` enthält eine feste Zielgröße an Zeilen (typischerweise **1024 bis 2048 Werte**) in spaltenorientierten Vektoren inklusive **Null-Bitmap (Validity-Mask)** und optionalem **Selection-Vector** (für spätes Materialisieren nach Filtern).
   - Reduziert Dispatch-Overhead um mehrere Größenordnungen und hält Arbeitsdaten im L1/L2-CPU-Cache.
2. **SIMD-Optimierung:**
   - Kern-Kernels (Filter-Prädikate, Arithmetik, Aggregationen, Hash-Berechnung, Bitmask-Operationen) werden so gestaltet, dass sie sich gut für Auto-Vektorisierung und gezielte SIMD-Pfade eignen.
   - Wo Plattform-Intrinsics eingesetzt werden, erfolgt ein sicherer Laufzeit-Dispatch mit portabler Fallback-Implementierung (unter Beachtung der Workspace-Lint-Policy `unsafe_code = "warn"`).
3. **Morsel-Driven Parallelism:**
   - Analytische Scans und Aggregationen werden in unabhängige Datenpakete (*Morsels*, z. B. Bereiche von Pages oder Row-Groups) zerlegt.
   - Ein Worker-Pool zieht Morsels dynamisch (Work-Stealing), sodass Lastspitzen und Skew zwischen CPU-Kernen automatisch ausgeglichen werden.
4. **Kalter Columnar-Tier (HTAP):**
   - **Heißer Tier:** 8 KiB Slotted Pages mit MVCC für aktuelle, veränderliche OLTP-Daten (siehe [ADR 0002](./0002-storage-slotted-pages-and-wal.md) und [ADR 0003](./0003-mvcc-64bit-txnid-and-ssi.md)).
   - **Kalter Tier:** Ältere, überwiegend unveränderte Daten können in kompakte, komprimierte Columnar-Row-Groups überführt werden (besseres Kompressionsverhältnis, Min/Max-Zone-Maps für Predicate Pushdown, deutlich schnellerer Scan).
   - Der `scrudb-planner` entscheidet kostenbasiert über den kombinierten Zugriff auf heißen und kalten Tier, sodass Abfragen jederzeit eine konsistente Sicht über alle Daten erhalten.

## Begründung & Alternativen

| Alternative | Bewertung |
| --- | --- |
| **Klassisches Tuple-at-a-Time (Volcano)** | Einfach zu implementieren, aber bei Scans und Aggregationen um ein Vielfaches langsamer. |
| **JIT-Kompilierung (LLVM)** | Sehr hohe Peak-Performance, aber extreme Build-Komplexität, lange Compile-Zeiten pro Query und schwere `scratch`-Image-Abhängigkeiten. |
| **Separate OLAP-Datenbank (ETL-Sync)** | Hoher Betriebsaufwand und Stale-Data-Latenz zwischen Transaktions- und Analyse-System. |
| **Vektorisierte DataChunks + Morsels + HTAP (gewählt)** | Sehr hoher Durchsatz ohne LLVM-Abhängigkeit, gute Erweiterbarkeit und konsistente Live-Analysen. |

## Konsequenzen

### Positiv
- Deutlich bessere CPU-Cache- und SIMD-Auslastung gegenüber zeilenbasierter Ausführung.
- Lineare Skalierung analytischer Abfragen auf Multi-Core-Systemen durch Morsel-Driven Parallelism.
- Einheitliche Plattform für OLTP und OLAP ohne externe ETL-Pipelines.

### Negativ / Risiken
- Konvertierung zwischen heißen Slotted Pages und `DataChunk`-Vektoren benötigt effiziente Scan-Operatoren.
- Konsistente Transaktions-Snapshots über heißen und kalten Tier erhöhen die Komplexität von Compaction und Pruning.
- SIMD-Codepfade erhöhen den Testaufwand (Ergebnisgleichheit zwischen Skalar-Fallback und SIMD-Pfad sicherstellen).

## Offene Punkte & Nächste Schritte

- [ ] `DataChunk`-, `Vector`- und `SelectionVector`-Typen in `scrudb-exec` definieren.
- [ ] Standard-Chunk-Größe (1024 vs. 2048) benchmarken (L1/L2-Cache-Verhalten).
- [ ] Schnittstelle für Morsel-Scheduler und maximale Worker-Konkurrenz festlegen.
- [ ] Kriterien für den Übergang von heißen Pages in kalte Columnar-Row-Groups spezifizieren.
