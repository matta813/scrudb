# scrudb

[![CI](https://github.com/matta813/scrudb/actions/workflows/ci.yml/badge.svg?branch=dev)](https://github.com/matta813/scrudb/actions/workflows/ci.yml)
[![CodeQL](https://github.com/matta813/scrudb/actions/workflows/codeql.yml/badge.svg?branch=dev)](https://github.com/matta813/scrudb/actions/workflows/codeql.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

A custom SQL database written from scratch in pure Rust — **zero external crate dependencies**, **zero `unsafe`**, and a built-in PostgreSQL wire protocol (`pgwire v3`) TCP server.

> **Status:** Active development on `dev`. Core SQL engine, WAL-backed persistence, and `pgwire v3` server are working and being validated against real-world Django/psycopg3 migrations.

## Architecture

| Crate | Responsibility |
| --- | --- |
| `scrudb-common` | Shared error types, SQLSTATE codes, checksums, config, telemetry |
| `scrudb-storage` | WAL segments (`.seg`), manifest persistence, torn-tail recovery, page primitives |
| `scrudb-sql` | SQL lexer, recursive-descent parser, AST |
| `scrudb-planner` | Catalog, binder, scope/alias resolution, optimizer, logical plans |
| `scrudb-exec` | Vectorized/volcano execution engine, aggregates, joins, transactions |
| `scrudb-index` | Indexing primitives and lookup structures |
| `scrudb-protocol` | PostgreSQL wire protocol v3 encoding/decoding |
| `scrudb-server` | Server config, connection limits, session lifecycle |
| `scrudb` (root) | Embedded `Database` API, CLI (`serve`, `repl`, `exec`, `version`, `doctor`), TCP `pgwire` server |

See [docs/architecture.md](docs/architecture.md) for more detail.

## Quickstart

```bash
# Build & test (requires Rust 2024 edition / 1.101.0+)
cargo test --locked
cargo build --release --locked

# Start TCP pgwire v3 server
./target/release/scrudb serve --listen 127.0.0.1:5432 --data-dir ./scrudb-data

# Or load settings from a TOML configuration file
./target/release/scrudb serve --config deploy/config/scrudb.conf.example

# Execute SQL directly or open interactive REPL
./target/release/scrudb exec "CREATE TABLE items (id INT, name TEXT);"
./target/release/scrudb repl
```

### Configuration

`scrudb serve` resolves settings in strict precedence order:
1. CLI flags (`--listen`, `--data-dir`)
2. Environment variables (`SCRUDB_*`, plus `SCRUDB_CONFIG` for the file path)
3. Configuration file (`--config`, `SCRUDB_CONFIG`, or platform default if present)
4. Built-in defaults

Platform default config paths loaded automatically when present:
- Linux / BSD: `/etc/scrudb/scrudb.conf` (data dir helper: `/var/lib/scrudb`)
- macOS (Apple Silicon): `/opt/homebrew/etc/scrudb/scrudb.conf` (data dir helper: `/opt/homebrew/var/scrudb`)
- macOS (Intel): `/usr/local/etc/scrudb/scrudb.conf` (data dir helper: `/usr/local/var/scrudb`)
- Windows: `%ProgramData%\scrudb\scrudb.conf` (data dir helper: `%ProgramData%\scrudb\data`)

See [deploy/config/scrudb.conf.example](deploy/config/scrudb.conf.example) for all supported keys and environment overrides. Unknown keys and invalid values fail fast on startup.

See [docs/quickstart.md](docs/quickstart.md) and [docs/deployment-k8s.md](docs/deployment-k8s.md).

## Documentation

- [Architecture Overview](docs/architecture.md)
- [Quickstart](docs/quickstart.md)
- [Kubernetes Deployment](docs/deployment-k8s.md)
- [PostgreSQL Migration Notes](docs/migration-postgresql.md)
- [Benchmarks](docs/benchmarks.md) & [TPC-H / YCSB Notes](docs/benchmarks-tpch-ycsb.md)
- [Security Hardening Guide](docs/security-hardening.md)
- [ADRs](docs/adr/)

## Branch & Release Model

- `dev` — active development branch
- `main` — default/stable branch (Pull Requests from `dev` to `main`)
- Commits follow [Conventional Commits](https://www.conventionalcommits.org/).
- Releases are **opt-in**: a push or merge to `main` runs CI and builds container images (`main`, `sha-<short>`) without cutting a release. Trigger a release explicitly via `workflow_dispatch` on `main` (`create_release=true`) or by pushing a `v*` tag.

## Security & Contributing

- Security policy & vulnerability reporting: [SECURITY.md](SECURITY.md) & [docs/security-hardening.md](docs/security-hardening.md)
- GitHub built-in security enabled: **CodeQL** (Rust + Actions), **Dependabot** (`cargo`, `github-actions`, `docker`), **Dependency Review**, **Secret Scanning**, **Push Protection**, and **Private Vulnerability Reporting**
- Contributing guidelines: [CONTRIBUTING.md](CONTRIBUTING.md)
- Code of Conduct: [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md)

## License

Licensed under the [MIT License](LICENSE).
