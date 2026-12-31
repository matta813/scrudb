# 0002: Storage-Engine: 8 KiB Slotted Pages, CRC32C, ARIES-WAL und `StorageDevice`-Trait für DST

- **Status:** Accepted
- **Datum:** 2026-12-31
- **Issue:** #1
- **Betroffene Crates:** `scrudb-storage`, `scrudb-common`

## Kontext

Eine verlässliche SQL-Datenbank benötigt ein stabiles, crash-sicheres Persistenzformat, das sowohl zufällige OLTP-Zugriffe als auch effiziente Sequential-Scans unterstützt. Gleichzeitig sind Speicherfehler (Bitflips, torn writes, unterbrochene Flushes) und Crash-Recovery notorisch schwer mit rein klassischen Unit-Tests abzudecken.

## Entscheidung

Die Storage-Engine in `scrudb-storage` basiert auf folgenden vier Säulen:

1. **8 KiB Slotted Pages:**
   - Feste Seitengröße von **8192 Bytes (8 KiB)** — bewährter Kompromiss zwischen Random-I/O-Amplifikation, Cache-Lokalität und Seitenanzahl (kompatibel mit gängigen OS-/Filesystem-Blockgrößen als Vielfaches von 4 KiB).
   - **Slotted-Page-Layout:** fester Page-Header am Seitenanfang, Slot-Array wächst nach unten, Tupel-Payloads wachsen vom Seitenende nach oben.
   - Stabile Tupel-Identifikation (`PageId`, `SlotId`) ermöglicht In-Page-Kompaktierung ohne sofortige Aktualisierung aller Index-Einträge.
2. **CRC32C-Checksummen pro Page und WAL-Record:**
   - Jede Seite und jeder WAL-Record trägt eine **CRC32C (Castagnoli)**-Prüfsumme.
   - Beim Lesen werden stille Datenkorruption (Bit-Rot) und torn writes sofort erkannt und gemeldet statt stillschweigend falsche Daten zurückzugeben.
   - CRC32C lässt sich auf modernen x86_64- und ARM64-CPUs hardwarebeschleunigt berechnen (SSE4.2 / ARMv8 CRC), mit portabler Software-Fallback-Implementierung ohne `unsafe`.
3. **ARIES-inspiriertes Write-Ahead Log (WAL):**
   - **Write-Ahead-Prinzip:** Jede Änderung an einer Daten-Page wird zuerst als sequenzieller WAL-Record geschrieben und bei Commit per `sync` gesichert, bevor die modifizierte Page persistiert wird.
   - **Recovery in drei Phasen:** *Analysis* (ermittelt aktive Transaktionen und dirty pages), *Redo* (wiederholt alle fehlenden Änderungen ab `redo_lsn`), *Undo* (rollt nicht-committete Transaktionen rückwärts ab).
   - Checkpointing begrenzt die Recovery-Zeit und erlaubt das sichere Truncaten alter WAL-Segmente.
4. **`StorageDevice`-Trait für Deterministic Simulation Testing (DST):**
   - Sämtliche Dateisystem- und Block-I/O-Operationen werden hinter einem `StorageDevice`-Trait abstrahiert.
   - **Produktions-Backend:** echtes OS-Filesystem (mit gezieltem `fsync`/`sync_data`).
   - **Simulations-Backend:** deterministisches In-Memory-Gerät mit steuerbarem PRNG-Seed für Latenz, Reordering, partielle Writes, Crash-Injection und gezielte Bitflips.
   - Jeder gefundene Crash-/Korruptions-Bug lässt sich über seinen Seed exakt reproduzieren.

## Begründung & Alternativen

| Alternative | Bewertung |
| --- | --- |
| **4 KiB Pages** | Kleinere Write-Amplifikation, aber doppelte Header-/Slot-Overhead-Rate und ungünstiger für größere Tupel/B-Tree-Fanout. |
| **16 KiB / 32 KiB Pages** | Höherer B-Tree-Fanout, aber stärkere Read/Write-Amplifikation bei kleinen OLTP-Point-Lookups. |
| **LSM-Tree als einzige Storage-Engine** | Stark bei Write-Throughput, aber komplexere Compaction, Read-Amplifikation und weniger direkter Fit für In-Place-Slotted-MVCC + pgwire-Semantik. |
| **Direkte `std::fs`-Aufrufe ohne Trait** | Geringerer Abstraktionsaufwand, macht deterministisches Crash- und Fault-Injection-Testing jedoch praktisch unmöglich. |

## Konsequenzen

### Positiv
- Hohe Datenintegrität durch durchgehende CRC32C-Prüfung auf Page- und WAL-Ebene.
- Deterministische Reproduzierbarkeit von Crash-Recovery- und Fault-Injection-Tests über `StorageDevice`.
- Guter Kompromiss aus OLTP-Random-I/O und sequenziellem Scan-Verhalten durch 8 KiB Pages.
- Klare Trennung zwischen logischem Page-Format und physischem I/O-Backend.

### Negativ / Risiken
- Torn-Write-Schutz erfordert neben CRC32C entweder Double-Write-Buffer oder Full-Page-Writes nach Checkpoints im WAL.
- Die `StorageDevice`-Abstraktion verlangt Disziplin: kein direkter `std::fs`-Zugriff außerhalb der Backend-Implementierung.
- ARIES-Recovery und Checkpointing erhöhen die initiale Komplexität der Storage-Engine gegenüber einem einfachen Copy-on-Write-Format.

## Offene Punkte & Nächste Schritte

- [ ] Exaktes Byte-Layout des 8 KiB Page-Headers (Version, PageType, LSN, CRC32C, FreeSpace-Pointer) in `scrudb-storage` spezifizieren.
- [ ] WAL-Record-Typen und Full-Page-Write-Policy nach Checkpoints festlegen.
- [ ] Erstes In-Memory-`StorageDevice` mit Fault-Injection-Hooks und Seed-Reporting implementieren.
- [ ] Hardware-CRC32C vs. Software-CRC32C gegen die Baseline in [benchmarks.md](../benchmarks.md) messen.
