# scrudb

Eigene SQL-Datenbank in Rust.

## Repository-Struktur

```text
.
├── .gitea/workflows/   # CI- & Security-Pipelines (dev/main Branch-Modell)
├── deploy/ci/          # Wiederverwendbare CI-Skripte (Versionierung, Images, Releases)
├── src/                # Rust-Library & Binary
├── tests/              # Integrations- & Smoke-Tests
├── Cargo.toml
├── Dockerfile          # Multi-Stage Build (rust:1-alpine -> scratch)
└── renovate.json       # Renovate-Konfiguration (Base-Branch: dev)
```

## Branch-Modell

* `dev` ist der Standard-/Arbeits-Branch.
* `main` ist der Release-Branch.
* Commits folgen [Conventional Commits](https://www.conventionalcommits.org/).

## Entwicklung

```bash
cargo fmt --all -- --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
cargo run --locked -- --version
```
