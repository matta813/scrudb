#!/bin/bash
# Gibt den Release-Tag für den aktuellen CI-Lauf aus (oder nichts):
#   Lauf für einen Tag v*            -> dieser Tag
#   Push auf main                    -> nächster Tag aus den Commits (next-version.sh), leer wenn kein Release nötig
#   alles andere (Pull Request, ...) -> nichts
# Umgebung (setzt die Gitea-Action): GITHUB_REF_TYPE, GITHUB_REF_NAME, GITHUB_EVENT_NAME
set -euo pipefail
here=$(dirname "$0")
case "${GITHUB_REF_TYPE:-}" in
  tag) echo "${GITHUB_REF_NAME:?}" ;;
  branch)
    if [ "${GITHUB_REF_NAME:-}" = "main" ] && [ "${GITHUB_EVENT_NAME:-}" = "push" ]; then
      bash "$here/next-version.sh"
    fi
    ;;
esac
