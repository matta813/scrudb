#!/bin/bash
# Tests für image-tags.sh. Aufruf: bash deploy/ci/image-tags_test.sh
set -euo pipefail
cd "$(dirname "$0")"
fail=0
check() {
  local want got
  want=$(printf '%s\n' "${@:4}" | sort | paste -sd' ')
  got=$(bash image-tags.sh "$1" "$2" "$3" | sort | paste -sd' ')
  if [ "$want" != "$got" ]; then echo "FEHLER: $1 $2: erwartet [$want], erhalten [$got]"; fail=1; else echo "ok: $1 $2 -> $got"; fi
}
check tag v1.2.3 abc123 sha-abc123 v1.2.3 1.2 1 latest
check tag v0.2.0 abc123 sha-abc123 v0.2.0 0.2 latest
check tag v10.0.1 abc123 sha-abc123 v10.0.1 10.0 10 latest
check tag v1.2.3-rc.1 abc123 sha-abc123 v1.2.3-rc.1
check tag v1.2.3+meta abc123 sha-abc123 v1.2.3-meta
check branch main abc123 sha-abc123 main
check branch dev abc123 sha-abc123 dev
check branch feat/x abc123 sha-abc123
exit $fail
