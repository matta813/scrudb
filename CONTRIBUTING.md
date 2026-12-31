# Contributing to scrudb

Thank you for your interest in contributing to **scrudb**!

## Engineering Principles

1. **Zero external crate dependencies** — keep `scrudb` pure Rust `std` unless a deliberate ADR justifies otherwise.
2. **Zero `unsafe` code** — `unsafe_code = "warn"` is enforced across the workspace.
3. **Document public APIs** — `missing_docs = "warn"` is enabled workspace-wide.
4. **Correctness before cleverness** — add a focused regression test for every parser, binder, executor, or protocol fix.

## Branch & Pull Request Workflow

- **`dev`** is the active development branch. Base your feature/fix branches on `dev` and open Pull Requests against `dev`.
- **`main`** is the default/stable branch. Changes are promoted from `dev` to `main` via Pull Request.
- **Releases are opt-in** — merging into `main` does **not** automatically publish a release.

### Commit Messages

All Pull Requests are checked for [Conventional Commits](https://www.conventionalcommits.org/):

```text
<type>(<optional scope>): <lowercase description>
```

Allowed types: `feat`, `fix`, `docs`, `style`, `refactor`, `perf`, `test`, `build`, `ci`, `chore`, `revert`.

Examples:
- `fix(planner): preserve table qualifier on aliased ORDER BY column`
- `docs: add architecture and security hardening guides`
- `test(pgwire): cover extended query cursor FETCH lifecycle`

## Local Checks

Before opening a PR, run:

```bash
cargo fmt --all -- --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
cargo build --locked
```

If you touch CI scripts under `deploy/ci/`, also run:

```bash
for f in deploy/ci/*.sh; do bash -n "$f"; done
bash deploy/ci/next-version_test.sh
bash deploy/ci/image-tags_test.sh
```

## Reporting Bugs & Suggesting Features

- Use the GitHub issue templates under `.github/ISSUE_TEMPLATE/`.
- For security vulnerabilities, **do not** open a public issue — see [SECURITY.md](SECURITY.md).

## Code of Conduct

By participating, you agree to abide by our [Code of Conduct](CODE_OF_CONDUCT.md).
