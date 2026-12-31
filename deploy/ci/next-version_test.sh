#!/bin/bash
# Tests für next-version.sh, release-tag.sh und release-notes.sh in einem temporären Git-Repository.
# Aufruf: bash deploy/ci/next-version_test.sh
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cd "$work"
git init -q -b main . && git config user.email t@t && git config user.name t && git config commit.gpgsign false
n=0
commit() { n=$((n + 1)); echo "$n" >f; git add f; git commit -q -m "$1" ${2:+-m "$2"}; }
fail=0
expect() { # <beschreibung> <erwartet>
  local got; got=$(bash "$here/next-version.sh")
  if [ "$got" = "$2" ]; then echo "ok: $1 -> '${got}'"; else echo "FEHLER: $1: erwartet '$2', erhalten '${got}'"; fail=1; fi
}

commit "feat: erster Stand"
expect "kein Tag vorhanden, feat" "v0.1.0"
git tag -a v0.1.0 -m v0.1.0
expect "direkt nach dem Tag" ""

commit "docs: README"; commit "ci: Workflow"; commit "test: mehr Tests"; commit "chore: Aufräumen"
expect "nur docs/ci/test/chore" ""
commit "Merge branch 'x'"; commit "irgendwas ohne Typ"
expect "Commits ohne Conventional-Typ" ""
commit "fix(cache): Race behoben"
expect "fix -> Patch" "v0.1.1"
commit "feat(apt): neues Format"
expect "feat -> Minor" "v0.2.0"
commit "fix: noch ein fix"
expect "feat und fix -> Minor" "v0.2.0"
commit "refactor!: Config-Format geändert"
expect "Breaking (!) bei Major 0 -> Minor" "v0.2.0"
git tag -a v0.2.0 -m v0.2.0
commit "perf: schneller"
expect "perf -> Patch" "v0.2.1"
git tag -a v0.2.1 -m v0.2.1
commit "fix: kleiner fix" "BREAKING CHANGE: Pfade ändern sich"
expect "BREAKING CHANGE im Text bei Major 0 -> Minor" "v0.3.0"
git tag -a v0.3.0 -m v0.3.0
git tag -a v1.0.0-rc.1 -m rc
commit "fix: nach rc"
expect "Vorabversion zählt nicht als letzter Tag" "v0.3.1"
git tag -a v1.0.0 -m v1.0.0
commit "feat!: grosser Umbau"
expect "Breaking ab Major 1 -> Major" "v2.0.0"
git reset -q --hard v1.0.0; commit "feat: ein feature"
expect "feat nach 1.0.0 -> Minor" "v1.1.0"

# release-tag.sh
tagrun=$(GITHUB_REF_TYPE=tag GITHUB_REF_NAME=v9.9.9 bash "$here/release-tag.sh")
mainrun=$(GITHUB_REF_TYPE=branch GITHUB_REF_NAME=main GITHUB_EVENT_NAME=push bash "$here/release-tag.sh")
prrun=$(GITHUB_REF_TYPE=branch GITHUB_REF_NAME=feat/x GITHUB_EVENT_NAME=pull_request bash "$here/release-tag.sh")
otherpush=$(GITHUB_REF_TYPE=branch GITHUB_REF_NAME=feat/x GITHUB_EVENT_NAME=push bash "$here/release-tag.sh")
[ "$tagrun" = v9.9.9 ] && [ "$mainrun" = v1.1.0 ] && [ -z "$prrun" ] && [ -z "$otherpush" ] \
  && echo "ok: release-tag.sh (Tag, main, PR, anderer Branch)" || { echo "FEHLER: release-tag.sh: '$tagrun' '$mainrun' '$prrun' '$otherpush'"; fail=1; }

# release-notes.sh
git reset -q --hard v1.0.0
commit "feat(apt): Hosted-Repos" ; commit "fix: Race" ; commit "docs: README"; commit "feat!: Umbau"
notes=$(bash "$here/release-notes.sh" v2.0.0)
for want in "## Änderungen seit v1.0.0" "### Inkompatible Änderungen" "Umbau" "### Neu" "**apt:** Hosted-Repos" "### Korrekturen und Verbesserungen" "Race" "### Dokumentation, Tests, CI, Sonstiges" "README"; do
  grep -qF -- "$want" <<<"$notes" || { echo "FEHLER: Release-Notes ohne '$want'"; fail=1; }
done
# Existiert der Tag schon, gilt der Stand davor
git tag -a v2.0.0 -m v2.0.0
notes2=$(bash "$here/release-notes.sh" v2.0.0)
[ "$notes" = "$notes2" ] && echo "ok: release-notes.sh (vor und nach dem Tag identisch)" || { echo "FEHLER: Notes vor/nach Tag unterschiedlich"; fail=1; }
exit $fail
