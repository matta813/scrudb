#!/bin/bash
# Gibt die Image-Tags (einer pro Zeile) für einen Build aus.
#
# Aufruf: image-tags.sh <ref_type: branch|tag> <ref_name> <kurz-sha>
#
#   Tag v1.2.3        -> v1.2.3, 1.2, 1 (ab Major 1), latest, sha-<kurz>
#   Tag v0.2.0        -> v0.2.0, 0.2, latest, sha-<kurz>          (kein "0": Major 0 ist nicht stabil)
#   Tag v1.2.3-rc.1   -> v1.2.3-rc.1, sha-<kurz>                  (Vorabversion: weder X.Y noch latest)
#   Branch main       -> main, sha-<kurz>
#   Branch dev        -> dev, sha-<kurz>
#   anderer Branch    -> sha-<kurz>
set -euo pipefail

ref_type=${1:?Aufruf: image-tags.sh <branch|tag> <ref> <kurz-sha>}
ref=${2:?}
sha=${3:?}

echo "sha-${sha}"
if [ "$ref_type" = "tag" ]; then
  if [[ "$ref" =~ ^v([0-9]+)\.([0-9]+)\.([0-9]+)$ ]]; then
    major=${BASH_REMATCH[1]} minor=${BASH_REMATCH[2]}
    echo "$ref"
    echo "${major}.${minor}"
    [ "$major" != "0" ] && echo "$major"
    echo "latest"
  else
    # Vorabversion oder ungewöhnlicher Tag: nur der exakte Name, Zeichen sanitisieren
    echo "$ref" | tr -c 'A-Za-z0-9._\n-' '-'
  fi
elif [ "$ref" = "main" ] || [ "$ref" = "dev" ]; then
  echo "$ref"
fi
