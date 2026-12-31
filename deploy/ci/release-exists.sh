#!/bin/bash
# Exit 0, wenn für den Tag schon ein Release existiert; 1, wenn nicht; 2 bei Fehlern der API.
# Aufruf: release-exists.sh <tag>. Umgebung: TOKEN (Gitea-Token), API (z. B. https://git.scruzzi.com/api/v1/repos/Mattia/cachehub)
set -euo pipefail
tag=${1:?Aufruf: release-exists.sh <tag>}
code=$(curl -s -o /dev/null -w '%{http_code}' -H "Authorization: token ${TOKEN:?TOKEN fehlt}" "${API:?API fehlt}/releases/tags/${tag}")
case "$code" in
  200) exit 0 ;;
  404) exit 1 ;;
  *) echo "release-exists: unerwarteter Status ${code}" >&2; exit 2 ;;
esac
