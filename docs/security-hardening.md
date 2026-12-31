# Security Hardening & Threat Model

This document complements [SECURITY.md](../SECURITY.md) with architecture-level security controls and operational guidance.

## Built-in Design Guarantees

- **Zero external crates** — minimizes supply-chain attack surface dramatically.
- **No `unsafe` code** — workspace lint `unsafe_code = "warn"` prevents accidental memory-unsafety.
- **Bounded connections** — `max_connections` enforced at the TCP `pgwire` layer with SQLSTATE `53300`.
- **Safe error handling** — malformed SQL or unsupported features return structured `ErrorResponse` messages without dropping or corrupting the session state.

## GitHub Native Security Stack

This repository relies on GitHub's built-in security features:

| Control | Status | Scope |
| --- | --- | --- |
| **CodeQL** (`.github/workflows/codeql.yml`) | Enabled | `rust` (`build-mode: none`) & `actions` |
| **Dependabot** (`.github/dependabot.yml`) | Enabled | `cargo`, `github-actions`, `docker` (weekly) |
| **Dependabot Alerts & Security Updates** | Enabled | Vulnerability alerts & automated PRs |
| **Dependency Review** (`.github/workflows/dependency-review.yml`) | Enabled | Pull requests targeting `dev` or `main` |
| **Secret Scanning & Push Protection** | Enabled | Blocks leaked tokens/keys on push |
| **Private Vulnerability Reporting** | Enabled | Confidential security advisories |

## Deployment Hardening Checklist

When running `scrudb` in containers or Kubernetes:

1. Bind to `127.0.0.1` or an internal network interface; never expose port `5432` directly to the public internet without TLS and network policies.
2. Run the container as a non-root user with a read-only root filesystem and only `--data-dir` mounted writable.
3. Enforce Kubernetes `NetworkPolicy`, resource limits, and dedicated persistent volumes for WAL durability.
4. Keep `SCRUDB_LOG_ERRORS` disabled in production environments where SQL text might contain sensitive user data.
5. Never commit passwords, tokens, or TLS private keys to the repository.

## Reporting a Vulnerability

Please report security issues privately through GitHub's **Private Vulnerability Reporting** tab (see [SECURITY.md](../SECURITY.md)).
