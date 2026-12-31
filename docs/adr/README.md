# Architecture Decision Records (ADRs)

Dieses Verzeichnis dokumentiert die grundlegenden Architekturentscheidungen von **scrudb** im [MADR-ähnlichen Format](https://adr.github.io/). Jede Entscheidung ist versioniert, nachvollziehbar begründet und mit den betroffenen Workspace-Crates verknüpft.

## Index

| Nr. | Titel | Status | Datum | Betroffene Crates |
| --- | --- | --- | --- | --- |
| [0001](./0001-dual-mode-embedded-and-server.md) | Dual-Mode-Architektur: Embedded-SDK und pgwire-Server aus einer Codebasis | Accepted | 2026-12-31 | `scrudb`, `scrudb-server`, `scrudb-protocol` |
| [0002](./0002-storage-slotted-pages-and-wal.md) | Storage-Engine: 8 KiB Slotted Pages, CRC32C, ARIES-WAL und `StorageDevice`-Trait für DST | Accepted | 2026-12-31 | `scrudb-storage`, `scrudb-common` |
| [0003](./0003-mvcc-64bit-txnid-and-ssi.md) | MVCC mit monotoner 64-Bit-`TxnId`, Versionsketten, SI/SSI und Auto-VACUUM | Accepted | 2026-12-31 | `scrudb-storage`, `scrudb-exec` |
| [0004](./0004-vectorized-execution-and-htap.md) | Vektorisierte Ausführung (Columnar DataChunks), SIMD, parallele Morsels und kalter Columnar-Tier | Accepted | 2026-12-31 | `scrudb-exec`, `scrudb-planner`, `scrudb-storage` |
| [0005](./0005-pgwire-and-hybrid-indexing.md) | pgwire-v3-Kompatibilität und hybride Indexarchitektur (B-Link, GIN, BM25, HNSW, BRIN) | Accepted | 2026-12-31 | `scrudb-protocol`, `scrudb-index`, `scrudb-planner` |

## Status-Lebenszyklus

- **Proposed**: Entwurf zur Diskussion; noch nicht implementiert.
- **Accepted**: Entscheidung getroffen und verbindlich für die weitere Umsetzung.
- **Superseded by NNNN**: Durch eine neuere ADR abgelöst (Original bleibt zur Nachvollziehbarkeit erhalten).
- **Deprecated**: Nicht mehr relevant.

## Neue ADR erstellen

1. Nächste freie vierstellige Nummer wählen (z. B. `0006-kurztitel.md`).
2. Vorlage unten kopieren und alle Abschnitte ausfüllen.
3. Zeile im Index oben ergänzen.
4. Änderungen über einen Pull Request gegen `dev` einreichen.

## ADR-Vorlage

```markdown
# NNNN: Prägnanter Titel der Entscheidung

- **Status:** Proposed | Accepted | Superseded by XXXX | Deprecated
- **Datum:** YYYY-MM-DD
- **Issue:** #X
- **Betroffene Crates:** `scrudb-...`

## Kontext

Welches Problem oder welche Anforderung liegt vor? Welche Rahmenbedingungen gelten?

## Entscheidung

Was genau wird entschieden und wie sieht die Zielarchitektur aus?

## Begründung & Alternativen

Warum wurde diese Lösung gewählt? Welche Alternativen wurden geprüft und verworfen?

## Konsequenzen

### Positiv
- ...

### Negativ / Risiken
- ...

## Offene Punkte & Nächste Schritte

- [ ] ...
```
