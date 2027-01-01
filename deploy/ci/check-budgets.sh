#!/usr/bin/env bash
set -euo pipefail

# Checks release binary size budget and runs the standalone zero-dependency microbenchmark.

MAX_BYTES="${SCRUDB_MAX_BINARY_BYTES:-10485760}" # 10 MiB default budget
BIN="target/release/scrudb"

cargo build --release --locked

if [ ! -f "$BIN" ]; then
  echo "error: expected release binary at $BIN" >&2
  exit 1
fi

size_bytes=$(wc -c < "$BIN" | tr -d '[:space:]')
size_mib=$(python3 -c "print(f'{${size_bytes} / (1024 * 1024):.2f}')")
budget_mib=$(python3 -c "print(f'{${MAX_BYTES} / (1024 * 1024):.2f}')")

echo "release binary size: ${size_bytes} bytes (${size_mib} MiB), budget: ${MAX_BYTES} bytes (${budget_mib} MiB)"

echo "==> Building and running benches/microbench.rs"
rustc --edition=2024 -O benches/microbench.rs -o target/microbench
bench_out=$(./target/microbench)
echo "$bench_out"

if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
  {
    echo "## Budgets & Microbenchmark"
    echo ""
    echo "| Metric | Value | Budget |"
    echo "|--------|-------|--------|"
    echo "| Release binary size | ${size_mib} MiB (${size_bytes} B) | ${budget_mib} MiB (${MAX_BYTES} B) |"
    echo ""
    echo '```text'
    echo "$bench_out"
    echo '```'
  } >> "$GITHUB_STEP_SUMMARY"
fi

if [ "$size_bytes" -gt "$MAX_BYTES" ]; then
  echo "error: release binary (${size_bytes} B) exceeds budget (${MAX_BYTES} B)" >&2
  exit 1
fi
