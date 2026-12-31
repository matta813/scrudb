# 0001: Dual-Mode-Architektur: Embedded-SDK und pgwire-Server aus einer Codebasis

- **Status:** Accepted
- **Datum:** 2026-12-31
- **Issue:** #1
- **Betroffene Crates:** `scrudb`, `scrudb-server`, `scrudb-protocol`, `scrudb-common`

## Kontext

Moderne Datenanwendungen und Entwicklungs-Workflows verlangen häufig sowohl einen einfachen **Embedded-Betrieb** (wie SQLite oder DuckDB — kein separater Prozess, direkte Library-Integration, ideale Testbarkeit) als auch einen klassischen **Client/Server-Betrieb** (wie PostgreSQL — Netzwerkzugriff, Connection-Pooling, parallele Clients, Standard-Tooling).

Wenn beide Modi in getrennten Codebasen oder mit unterschiedlichen Storage-/Execution-Pfaden entwickelt werden, drohen Verhaltensabweichungen, doppelter Wartungsaufwand und schwer reproduzierbare Bugs.

## Entscheidung

`scrudb` verfolgt eine **Dual-Mode-Architektur** auf Basis einer einzigen Rust-Workspace-Codebasis und einer einzigen Binary (`scrudb`):

1. **Embedded-SDK (Library-API):**
   - Anwendungen können die Engine direkt im selben Prozess über das Root-Crate `scrudb` einbinden.
   - Kein Netzwerk-Overhead, direkter Zugriff auf SQL-Parsing, Planner, Executor und lokale Storage-Engine.
   - Ermöglicht deterministische In-Process-Tests und Simulationen (siehe [ADR 0002](./0002-storage-slotted-pages-and-wal.md)).
2. **pgwire-Server (Netzwerk-Modus):**
   - Dieselbe Engine wird von `scrudb-server` in Kombination mit `scrudb-protocol` über das PostgreSQL-Wire-Protokoll (pgwire v3) exponiert.
   - Start als eigenständiger Server-Prozess über Subcommand/Konfiguration derselben Binary `scrudb`.
   - Bestehende PostgreSQL-Treiber, ORMs und CLI-Tools (`psql`) können ohne proprietäre Client-Bibliothek angebunden werden (siehe [ADR 0005](./0005-pgwire-and-hybrid-indexing.md)).

### Gemeinsamer Schichtenaufbau

```text
  [ Embedded-Caller ]        [ psql / JDBC / Rust-Client ]
           │                               │
           │ Rust API                      │ pgwire v3 (TCP / TLS)
           ▼                               ▼
           │                   scrudb-server + scrudb-protocol
           │                               │
           └───────────────┬───────────────┘
                           ▼
        scrudb-sql → scrudb-planner → scrudb-exec
                           │
               scrudb-index / scrudb-storage
                           │
                     scrudb-common
```

## Begründung & Alternativen

| Alternative | Bewertung |
| --- | --- |
| **Nur Embedded (SQLite-Modell)** | Einfach, aber schließt Multi-Host-Deployments, klassische DB-Container und Standard-Clients über Netzwerk aus. |
| **Nur Server (PostgreSQL-Modell)** | Schwergewichtigeres Setup für lokale Tools, CLI-Apps und schnelle Integrationstests. |
| **Getrennte Codebasen / zwei Engines** | Hoher Wartungsaufwand und Gefahr von Semantik-Divergenz zwischen Tests und Produktion. |
| **Dual-Mode (gewählt)** | Eine Engine-Semantik für beide Einsatzarten, minimales Deployment (ein Binary, `scratch`-Container-Image) und optimale Testbarkeit. |

## Konsequenzen

### Positiv
- Identische SQL-, Transaktions- und Storage-Semantik in Embedded- und Server-Betrieb.
- Einfaches Packaging: ein einzelnes `scrudb`-Binary für `scratch`-Docker-Images und lokale Nutzung.
- Schnelle, isolierte Integrationstests ohne Start eines separaten Server-Prozesses.
- Klare Workspace-Grenzen: `scrudb-server` und `scrudb-protocol` bleiben dünne Adapter-Schichten.

### Negativ / Risiken
- Concurrency-Modell muss sowohl Single-Process-Embedded-Zugriffe (ggf. mit File-Locking) als auch parallele Netzwerk-Sessions sauber tragen.
- Öffentliche Rust-API und Server-Konfiguration müssen von Beginn an getrennt versioniert und dokumentiert werden (`missing_docs = "warn"`).

## Offene Punkte & Nächste Schritte

- [ ] CLI-Flag-Struktur für `scrudb` festlegen (z. B. `scrudb serve`, `scrudb exec`, `--version`).
- [ ] File-Locking-Strategie definieren, um gleichzeitigen schreibenden Zugriff mehrerer Embedded-Prozesse auf dasselbe Datenverzeichnis sicher zu verhindern.
- [ ] Embedded-Rust-API (`Database::open`, `Connection`, `Transaction`) als minimales Interface spezifizieren.
