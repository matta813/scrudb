#!/usr/bin/env bash
set -euo pipefail

# Enforces scrudb's core engineering invariants:
#   1. Zero external crate dependencies in Cargo.lock (only workspace members).
#   2. Zero `unsafe` usage or `allow(unsafe_code)` overrides in workspace Rust code.

expected_crates=(
  "scrudb"
  "scrudb-common"
  "scrudb-exec"
  "scrudb-index"
  "scrudb-planner"
  "scrudb-protocol"
  "scrudb-server"
  "scrudb-sql"
  "scrudb-storage"
)

if [ ! -f Cargo.lock ]; then
  echo "error: Cargo.lock not found" >&2
  exit 1
fi

bad=0

# 1. Verify Cargo.lock contains only the workspace crates and no external source/checksum.
mapfile -t lock_crates < <(awk -F'"' '/^name = "/ { print $2 }' Cargo.lock | sort -u)
for crate in "${lock_crates[@]}"; do
  allowed=0
  for exp in "${expected_crates[@]}"; do
    if [ "$crate" = "$exp" ]; then
      allowed=1
      break
    fi
  done
  if [ "$allowed" -ne 1 ]; then
    echo "error: unexpected external crate in Cargo.lock: $crate" >&2
    bad=1
  fi
done

if grep -qE '^(source|checksum) = ' Cargo.lock; then
  echo "error: Cargo.lock contains external registry/git sources or checksums" >&2
  grep -nE '^(source|checksum) = ' Cargo.lock >&2
  bad=1
fi

# 2. Verify no Cargo.toml declares external dependencies or weakens unsafe_code lint.
while IFS= read -r toml; do
  if grep -qE 'unsafe_code\s*=\s*"allow"' "$toml"; then
    echo "error: unsafe_code lint disabled in $toml" >&2
    bad=1
  fi
done < <(find . -maxdepth 4 -name Cargo.toml -not -path './target/*')

# 3. Verify no `unsafe` keyword or `#[allow(unsafe_code)]` appears in source/test/bench files.
# Comments and docstrings are ignored so prose mentioning "unsafe" is allowed.
python3 - <<'PY'
import pathlib, re, sys

bad = 0
allow_re = re.compile(r'#\s*!?\s*\[\s*allow\s*\([^)]*unsafe_code[^)]*\)\s*\]')
unsafe_re = re.compile(r'\bunsafe\b\s*(\{|fn\b|impl\b|trait\b|extern\b|mod\b)')

for root in ("src", "crates", "tests", "benches"):
    p = pathlib.Path(root)
    if not p.exists():
        continue
    for path in sorted(p.rglob("*.rs")):
        for lineno, raw in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
            code = raw.split("//", 1)[0]
            if allow_re.search(code):
                print(f"error: allow(unsafe_code) found in {path}:{lineno}: {raw.strip()}", file=sys.stderr)
                bad = 1
            if unsafe_re.search(code):
                print(f"error: unsafe code found in {path}:{lineno}: {raw.strip()}", file=sys.stderr)
                bad = 1

sys.exit(bad)
PY

if [ "$bad" -ne 0 ]; then
  exit 1
fi

echo "invariants ok: ${#lock_crates[@]} workspace crates, 0 external dependencies, 0 unsafe code"
