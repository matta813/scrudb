# Security Policy

## Unterstützte Versionen

`scrudb` befindet sich in der aktiven Pre-v1.0-Entwicklung. Sicherheitsfixes werden ausschließlich für den aktuellen Entwicklungsstand bereitgestellt.

| Version / Branch | Unterstützt | Hinweise |
| --- | --- | --- |
| `dev` (aktuell `0.1.0`) | ✅ | Aktive Entwicklung, tägliche Security-Scans |
| `main` (Releases) | ✅ | Erhält Release-Builds und Sicherheitsfixes |
| ältere Tags / Commits | ❌ | Bitte auf die neueste Version aktualisieren |

## Sicherheitslücken melden

Bitte melde Sicherheitslücken **nicht** über ein öffentliches Issue.

1. Wende dich vertraulich an die Repository-Maintainer unter `https://git.scruzzi.com/homelab/scrudb` (privates Security-Advisory oder direkter Kontakt).
2. Füge nach Möglichkeit folgende Informationen bei:
   - Betroffene Version / Commit-Hash
   - Beschreibung der Schwachstelle und möglicher Auswirkungen
   - Minimales Reproduktionsbeispiel (PoC), SQL-Query oder Konfigurationsausschnitt
   - Betroffener Bereich (z. B. Storage, Parser, Executor, pgwire, Container, K8s-Manifeste)
3. Wir bestätigen den Eingang zeitnah, bewerten das Risiko und koordinieren einen Fix sowie eine anschließende Offenlegung.

## Aktuelle Sicherheits-Posture

| Bereich | Stand | Details |
| --- | --- | --- |
| **Speichersicherheit** | ✅ | Reines Rust (Edition 2024), Workspace-Lint `unsafe_code = "warn"`, aktuell **0 `unsafe`-Blöcke** in `src/` und `crates/` |
| **Abhängigkeiten** | ✅ | Minimaler Dependency-Footprint (`Cargo.lock` ohne schwere Drittanbieter-Stacks); Updates über Renovate (`baseBranchPatterns: ["dev"]`) |
| **Authentifizierung** | ✅ | Eigene Pure-Rust-Implementierung von SCRAM-SHA-256 und reloadable TLS-Konfiguration in `crates/scrudb-protocol/src/auth.rs` |
| **Container-Image** | ✅ | Multi-Stage-Build mit `+crt-static` nach `FROM scratch`; nur `/scrudb` und CA-Zertifikate; Non-Root `65532:65532` (siehe [`Dockerfile`](./Dockerfile)) |
| **Kubernetes-Manifeste** | ✅ | `restricted` Pod Security Standards, `readOnlyRootFilesystem`, `drop: [ALL]`, `seccompProfile: RuntimeDefault`, Default-Deny `NetworkPolicy` (siehe [`deploy/k8s/`](./deploy/k8s/)) |
| **CI-Security-Scans** | ✅ | Täglich sowie bei `Cargo.lock`-Änderungen: Trivy (`0.75.0`), OSV-Scanner (`2.7.1`) und CycloneDX-SBOM-Upload nach Dependency-Track (siehe [`.gitea/workflows/security.yml`](./.gitea/workflows/security.yml)) |
| **Code-Qualität** | ✅ | `cargo fmt --check`, `cargo clippy --all-targets --locked -- -D warnings`, `cargo test --locked` |

## Hardening-Checkliste für v1.0

Die folgenden Punkte sind vor einer produktiven v1.0-Freigabe umzusetzen bzw. zu verifizieren:

- [ ] **Server-Runtime & TLS:** `scrudb serve` vollständig verdrahten und TLS standardmäßig erzwingen bzw. unsichere Plaintext-Verbindungen explizit abregeln (`sslmode=verify-full`).
- [ ] **SCRAM-SHA-256 & RBAC-End-to-End:** Authentifizierung, Salting/Iterationszahl, Constant-Time-Vergleiche und Autorisierung (`crates/scrudb-protocol/src/rbac.rs`) gegen den Live-pgwire-Pfad testen.
- [ ] **Fuzzing:** Kontinuierliches Fuzzing (`cargo-fuzz`) für SQL-Lexer/Parser, pgwire-Decoder, COPY-Parser, WAL-Recovery und Page-Deserialisierung.
- [ ] **DoS-Schutz & Ressourcen-Limits:** Harte Limits für Nachricht-/Frame-Größen, maximale Verbindungen, Query-Timeouts, Rekursionstiefe (AST/Planner) und Speicherbudget pro Query.
- [ ] **Kryptographie-Review:** Sicherheits-Audit der eigenen SCRAM-SHA-256-/SHA-256-Primitive (oder Abgleich mit standardisierten RFC-Testvektoren) sowie sicheres `CSPRNG`-Seeding für Nonces und Salts.
- [ ] **Container-Signaturen & Provenance:** Images signieren (z. B. Cosign), SLSA-Provenance/SBOM an Releases hängen und in K8s über SHA256-Digest pinnen.
- [ ] **Security-Scans blockierend schalten:** `continue-on-error: true` in `.gitea/workflows/security.yml` für `HIGH`/`CRITICAL`-Findings mit verfügbarem Fix überprüfen und ggf. als Merge-Gate aktivieren.
- [ ] **Audit-Logging:** Sicherheitsrelevante Ereignisse (Auth-Fehler, DDL, Rollenänderungen, TLS-Reload) strukturiert protokollieren — ohne Secrets oder Passwörter in Logs.
- [ ] **Backup-Verschlüsselung & Restore-Test:** Verschlüsselte Backups und dokumentierte, regelmäßig getestete Restore-Prozeduren (siehe [`docs/deployment-k8s.md`](./docs/deployment-k8s.md)).
