#!/bin/bash
# Gibt den nächsten Release-Tag (vX.Y.Z) aus Conventional Commits seit dem letzten Release-Tag aus,
# oder nichts, wenn kein Release nötig ist. Muss in einem Git-Repository mit allen Tags laufen.
#
#   BREAKING CHANGE im Text oder "!" nach dem Typ  -> Major (solange Major 0: Minor)
#   feat                                            -> Minor
#   fix, perf, refactor                             -> Patch
#   docs, test, ci, chore, build, style, sonstige   -> kein Release
#
# Vorabversionen (v1.2.3-rc.1) zählen nicht als letzter Tag.
set -euo pipefail

last=$(git describe --tags --abbrev=0 --match 'v[0-9]*.[0-9]*.[0-9]*' --exclude '*-*' 2>/dev/null || true)
if [ -z "$last" ]; then
  base="v0.0.0"; range="HEAD"
else
  base=$last; range="${last}..HEAD"
fi

bump=0 # 0 keiner, 1 patch, 2 minor, 3 major
while IFS= read -r -d $'\x1e' msg; do
  msg=${msg#$'\n'}
  subject=${msg%%$'\n'*}
  type="" bang=""
  if [[ $subject =~ ^([a-z]+)(\([^\)]*\))?(!)?: ]]; then
    type=${BASH_REMATCH[1]} bang=${BASH_REMATCH[3]}
  fi
  [ -z "$type" ] && continue
  if [ -n "$bang" ] || grep -qE '^BREAKING[ -]CHANGE' <<<"$msg"; then
    [ $bump -lt 3 ] && bump=3
    continue
  fi
  case "$type" in
    feat) [ $bump -lt 2 ] && bump=2 ;;
    fix | perf | refactor) [ $bump -lt 1 ] && bump=1 ;;
  esac
done < <(git log --format='%B%x1e' "$range")

[ $bump -eq 0 ] && exit 0

[[ $base =~ ^v([0-9]+)\.([0-9]+)\.([0-9]+)$ ]]
major=${BASH_REMATCH[1]} minor=${BASH_REMATCH[2]} patch=${BASH_REMATCH[3]}
if [ $bump -eq 3 ] && [ "$major" = "0" ]; then bump=2; fi
case $bump in
  3) major=$((major + 1)) minor=0 patch=0 ;;
  2) minor=$((minor + 1)) patch=0 ;;
  1) patch=$((patch + 1)) ;;
esac
echo "v${major}.${minor}.${patch}"
