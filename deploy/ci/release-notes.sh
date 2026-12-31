#!/bin/bash
# Erzeugt den Release-Text (Markdown) aus den Conventional Commits seit dem vorigen Release-Tag.
# Aufruf: release-notes.sh <neuer-tag> [ziel-commit]
# Existiert der Tag schon, gilt der Stand vor dem Tag (<tag>^), sonst der Ziel-Commit (Default HEAD).
set -euo pipefail

tag=${1:?Aufruf: release-notes.sh <tag> [commit]}
target=${2:-HEAD}
if git rev-parse -q --verify "refs/tags/${tag}" >/dev/null; then
  end="${tag}"
  start_ref="${tag}^"
else
  end="$target"
  start_ref="$target"
fi
prev=$(git describe --tags --abbrev=0 --match 'v[0-9]*.[0-9]*.[0-9]*' --exclude '*-*' "$start_ref" 2>/dev/null || true)
range=${prev:+${prev}..}${end}

declare -a breaking features fixes others
while IFS= read -r -d $'\x1e' msg; do
  msg=${msg#$'\n'}
  subject=${msg%%$'\n'*}
  short=${subject%%$'\t'*}
  hash=${subject##*$'\t'}
  # Format: "<betreff>\t<kurz-hash>"
  [[ $subject == *$'\t'* ]] || continue
  type="" bang="" text=$short
  if [[ $short =~ ^([a-z]+)(\(([^\)]*)\))?(!)?:[[:space:]]*(.*)$ ]]; then
    type=${BASH_REMATCH[1]} scope=${BASH_REMATCH[3]} bang=${BASH_REMATCH[4]} text=${BASH_REMATCH[5]}
    [ -n "$scope" ] && text="**${scope}:** ${text}"
  fi
  line="- ${text} (\`${hash}\`)"
  if [ -n "$bang" ] || grep -qE '^BREAKING[ -]CHANGE' <<<"$msg"; then breaking+=("$line"); continue; fi
  case "$type" in
    feat) features+=("$line") ;;
    fix | perf) fixes+=("$line") ;;
    docs | test | ci | chore | build | style) others+=("$line") ;;
    refactor) fixes+=("$line") ;;
    *) others+=("$line") ;;
  esac
done < <(git log --format='%s%x09%h%n%b%x1e' "$range")

echo "## Änderungen${prev:+ seit ${prev}}"
section() { local title=$1; shift; [ $# -gt 0 ] || return 0; printf '\n### %s\n\n' "$title"; printf '%s\n' "$@"; }
section "Inkompatible Änderungen" "${breaking[@]}"
section "Neu" "${features[@]}"
section "Korrekturen und Verbesserungen" "${fixes[@]}"
section "Dokumentation, Tests, CI, Sonstiges" "${others[@]}"
exit 0
