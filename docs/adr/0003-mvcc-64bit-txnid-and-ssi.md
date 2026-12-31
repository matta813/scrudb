# 0003: MVCC mit monotoner 64-Bit-`TxnId`, Versionsketten, SI/SSI und Auto-VACUUM

- **Status:** Accepted
- **Datum:** 2026-12-31
- **Issue:** #1
- **Betroffene Crates:** `scrudb-storage`, `scrudb-exec`, `scrudb-common`

## Kontext

In einer transaktionalen SQL-Datenbank dürfen sich lesende und schreibende Transaktionen nicht unnötig gegenseitig blockieren. Klassische 32-Bit-Transaktions-IDs (wie historisch in PostgreSQL) führen zudem nach rund 2–4 Milliarden Transaktionen zu **Transaction-ID-Wraparound**-Risiken, die aufwendige Freeze-Operationen erzwingen.

## Entscheidung

Das Concurrency-Control-Modell von `scrudb` basiert auf:

1. **Monotone 64-Bit-`TxnId`:**
   - Jede Transaktion erhält eine streng monoton steigende `u64`-ID (`TxnId`), beginnend ab einem reservierten Startwert (z. B. `1`; `0` = ungültig/nicht gesetzt).
   - Bei 1 Million Transaktionen pro Sekunde reicht der 64-Bit-Raum für mehrere hunderttausend Jahre — **Wraparound-Freeze entfällt vollständig**.
2. **MVCC-Versionsketten:**
   - Mehrere Versionen eines logischen Datensatzes koexistieren gleichzeitig mit `xmin`/`xmax`-Metadaten (`TxnId`-basiert).
   - Leseoperationen arbeiten gegen einen konsistenten Snapshot und blockieren keine Schreiber; Schreiber blockieren keine Leser.
   - Index-Einträge verweisen auf logische Tupel bzw. stabile RIDs, sodass Versionsaktualisierungen möglichst wenig Write-Amplifikation auf Sekundärindizes verursachen.
3. **Snapshot Isolation (SI) und Serializable Snapshot Isolation (SSI):**
   - **Standard-Isolationslevel:** *Snapshot Isolation (SI)* — verhindert Dirty Reads, Non-Repeatable Reads und Lost Updates bei hoher Parallelität.
   - **Strengstes Level:** *Serializable Snapshot Isolation (SSI)* — erweitert SI um leichte Conflict-Detection (`rw`-Antidependencies / Predicate-Locks auf Tupel-/Seitenebene), um Write-Skew-Anomalien abzufangen und echte Serialisierbarkeit ohne klassisches Two-Phase-Locking zu erreichen.
4. **Auto-VACUUM:**
   - Alte Tupelversionen, deren `xmax` unterhalb des ältesten aktiven Snapshots (`oldest_active_xmin`) liegt, werden im Hintergrund asynchron durch Auto-VACUUM abgeräumt.
   - Freigegebener Speicher wird in der Free-Space-Map (FSM) der 8 KiB Slotted Pages wiederverwendbar gemacht.
   - Da kein XID-Wraparound existiert, dient Auto-VACUUM ausschließlich der Speicher- und Scan-Effizienz — nicht der Vermeidung eines Datenbank-Notstopps.

## Begründung & Alternativen

| Alternative | Bewertung |
| --- | --- |
| **32-Bit-`TxnId` + Freeze-VACUUM** | Spart 4 Byte pro Metadatenfeld, bringt aber erhebliche Betriebsrisiken durch Wraparound und hohe Freeze-I/O-Last. |
| **Strict 2PL (Pessimistic Locking)** | Einfach zu verstehen, aber Leser und Schreiber blockieren sich gegenseitig; schlechter Fit für HTAP/analytische Scans. |
| **Nur SI ohne SSI** | Verfehlt echte `SERIALIZABLE`-Semantik (Write-Skew bleibt unentdeckt). |
| **64-Bit-MVCC + SI/SSI + Auto-VACUUM (gewählt)** | Eliminiert Wraparound-Probleme, bietet lock-freie Lese-Snapshots und echte Serialisierbarkeit bei Bedarf. |

## Konsequenzen

### Positiv
- Kein Transaction-ID-Wraparound und kein aggressives Emergency-Freeze-VACUUM.
- Gleichzeitige OLTP-Schreiblast und konsistente OLAP-Lese-Snapshots ohne Lesesperren.
- Klare Trennung zwischen `SNAPSHOT` (Default) und `SERIALIZABLE` (SSI) im Transaktionsmanager.

### Negativ / Risiken
- 64-Bit-`xmin`/`xmax` erhöhen den Tuple-Header im Vergleich zu 32-Bit-IDs um mindestens 8 Byte pro Version (durch Kompression / Page-Epoch-Deltas später optimierbar).
- SSI kann unter hoher Write-Contention zu Serialization-Failures (Abort + Client-Retry) führen.
- Langlebige offene Snapshots verzögern das Abräumen alter Versionen durch Auto-VACUUM (Bloat-Risiko muss über Monitoring/Thresholds begrenzt werden).

## Offene Punkte & Nächste Schritte

- [ ] Tuple-Header-Format (`xmin`, `xmax`, Flags, Prev-Version-Pointer) final festlegen.
- [ ] Snapshot-Registry und Berechnung von `oldest_active_xmin` in `scrudb-storage` implementieren.
- [ ] `rw`-Conflict-Tracking und Predicate-Lock-Granularität für SSI definieren.
- [ ] Heuristiken für Auto-VACUUM-Trigger (Dead-Tuple-Ratio, Page-Dirty-Rate) dokumentieren.
