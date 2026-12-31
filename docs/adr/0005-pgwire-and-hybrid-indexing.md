# 0005: pgwire-v3-Kompatibilität und hybride Indexarchitektur (B-Link, GIN, BM25, HNSW, BRIN)

- **Status:** Accepted
- **Datum:** 2026-12-31
- **Issue:** #1
- **Betroffene Crates:** `scrudb-protocol`, `scrudb-index`, `scrudb-planner`, `scrudb-server`

## Kontext

Eine neue SQL-Datenbank wird nur dann produktiv nutzbar, wenn sie sich nahtlos in das bestehende Ökosystem einfügt (Clients, ORMs, BI-Tools, Migrationen). Gleichzeitig erfordern moderne Workloads mehr als klassische B-Tree-Point-Lookups: JSON/Array-Suche, Volltextsuche mit Ranking, Vektor-Ähnlichkeitssuche für KI/RAG und kompakte Bereichsindizes für große Zeitreihen-/Append-Only-Tabellen.

## Entscheidung

### 1. pgwire-v3-Kompatibilität (`scrudb-protocol`)

- `scrudb` implementiert das **PostgreSQL Wire Protocol v3** als primäres Netzwerkprotokoll.
- Unterstützt werden schrittweise:
  - Startup-Handshake & Authentifizierung (inkl. konfigurierbarem TLS).
  - Simple Query Protocol (`Query`, `RowDescription`, `DataRow`, `CommandComplete`, `ReadyForQuery`).
  - Extended Query Protocol (`Parse`, `Bind`, `Execute`, `Describe`, `Sync`) für Prepared Statements und parametrisierte Queries.
  - Kompatibles `ErrorResponse`/`NoticeResponse`-Mapping auf PostgreSQL-`SQLSTATE`-Codes.
- Ziel ist sofortige Nutzbarkeit mit `psql`, `tokio-postgres`/`sqlx`, JDBC und gängigen SQL-GUIs, ohne einen eigenen Client-Treiber erzwingen zu müssen.

### 2. Hybride Indexarchitektur (`scrudb-index`)

Statt für jeden Datentyp einen Kompromiss über denselben Index zu erzwingen, stellt `scrudb-index` eine modulare Index-Architektur mit einheitlichem Index-Trait bereit:

| Indextyp | Primärer Einsatzzweck | Kernmerkmal |
| --- | --- | --- |
| **B-Link-Tree** | Primärschlüssel, Unique-Constraints, Range-Scans, Gleichheit | Hohe Nebenläufigkeit durch Right-Sibling-Pointer und feingranulares Latch-Coupling |
| **GIN** (Generalized Inverted Index) | Arrays, JSONB, Tags, Multi-Value-Spalten | Invertierte Posting-Lists für schnelle Containment-/Overlap-Abfragen |
| **BM25** | Volltextsuche mit Relevanz-Ranking | Term-Frequenz- und Dokumentlängen-Normalisierung direkt im Index |
| **HNSW** (Hierarchical Navigable Small World) | Semantische / Vektor-Ähnlichkeitssuche (ANN) | Mehrschichtiger Proximity-Graph für schnelle k-NN-Abfragen |
| **BRIN** (Block Range Index) | Sehr große, natürlich sortierte / Append-Only-Tabellen | Minimaler Speicherbedarf durch Min/Max-Zusammenfassungen pro Block-Range |

Der `scrudb-planner` wählt kostenbasiert den passenden Index (oder Kombinationen wie Bitmap-Index-Scans) auf Basis von Statistiken und unterstützten Operatoren.

## Begründung & Alternativen

| Alternative | Bewertung |
| --- | --- |
| **Eigenes proprietäres Wire-Protokoll** | Hoher Aufwand für Client-SDKs in jeder Sprache; blockiert Standard-Tooling (`psql`, ORMs, BI). |
| **MySQL-Protokoll** | Weniger ausdrucksstarke Standard-Typen/Semantik für Arrays, JSONB, `SERIALIZABLE`-Error-Codes und Erweiterbarkeit. |
| **Nur B-Tree + Full-Table-Scan** | Für moderne Misch-Workloads (Volltext, Vektoren, große Zeitreihen) nicht konkurrenzfähig. |
| **pgwire v3 + hybride Indizes (gewählt)** | Sofortige Ökosystem-Kompatibilität und zielgenaue Index-Strukturen je Workload-Profil. |

## Konsequenzen

### Positiv
- Nahtlose Integration in bestehende PostgreSQL-Toolchains und Entwickler-Workflows.
- Spezialisierte Indizes vermeiden Workarounds über externe Such-/Vektor-Datenbanken (weniger Infrastruktur-Komplexität).
- B-Link-Tree verhindert Root-/Branch-Bottlenecks bei stark parallelen Schreib-Workloads.

### Negativ / Risiken
- Vollständige pgwire-Kompatibilität (insb. Katalog-Abfragen von ORMs/GUIs wie `pg_catalog`) erfordert kontinuierliche Pflege.
- Mehrere Indextypen bedeuten zusätzlichen WAL-/Recovery- und MVCC-Testaufwand (insbesondere für HNSW und BM25).
- HNSW-Indizes haben spürbaren RAM-Bedarf und müssen klar über Budget-Parameter begrenzbar sein.

## Offene Punkte & Nächste Schritte

- [ ] Basis-Implementierung des Simple Query Protocol in `scrudb-protocol` abschließen und mit `psql` Smoke-Test absichern.
- [ ] Gemeinsames `Index`-Trait (Insert, Delete, Scan, WAL-Hooks, Checkpoint) in `scrudb-index` definieren.
- [ ] Umsetzungsreihenfolge priorisieren: **B-Link-Tree → BRIN → GIN → BM25 → HNSW**.
- [ ] Minimal notwendige `pg_catalog`-Views für Standard-Clients inventarisieren.
