#!/bin/bash
# Baut das Image über den BuildKit-Dienst im Cluster (kein Docker-Daemon in den Job-Pods) und pusht es in die
# Gitea-Registry (Aufruf: image.sh [push|check], Standard push; check baut nur, pusht nichts und braucht keine Zugangsdaten,
# für den Prüfbuild in Pull Requests). Tags: siehe image-tags.sh; bei einem Release von main aus zusätzlich vX.Y.Z, X.Y, X, latest.
# Layer-Cache liegt in der Registry (<image>:buildcache).
#
# Umgebung: GITHUB_REPOSITORY, GITHUB_REF_TYPE, GITHUB_REF_NAME, GITHUB_EVENT_NAME (setzt die Gitea-Action),
#           REGISTRY_USER, REGISTRY_TOKEN (nur bei push; Registry-Token mit "package: write", der Job-Token genügt dort nicht).
set -euo pipefail

mode=${1:-push}
here=$(dirname "$0")
REGISTRY=${REGISTRY:-git.scruzzi.com}
BUILDKIT_ADDR=${BUILDKIT_ADDR:-tcp://buildkitd.gitea-runner.svc:1234}
: "${GITHUB_REPOSITORY:?}"
[ "$mode" = check ] || : "${REGISTRY_USER:?REGISTRY_USER fehlt}" "${REGISTRY_TOKEN:?REGISTRY_TOKEN fehlt}"
# Die Gitea-Registry lehnt wiederholte Trennzeichen (a--b) ab, daher zusammenziehen.
IMAGE="${REGISTRY}/$(printf '%s' "$GITHUB_REPOSITORY" | tr '[:upper:]' '[:lower:]' | sed -E 's/-+/-/g')"

sha=$(git rev-parse --short=12 HEAD)
ref_type=${GITHUB_REF_TYPE:-branch}
ref=${GITHUB_REF_NAME:-$(git rev-parse --abbrev-ref HEAD)}
release_tag=$(bash "${here}/release-tag.sh")

# Zugangsdaten nur in einem Wegwerf-Verzeichnis halten. MUSS vor dem Anlegen des Builders stehen: buildx speichert seine
# Builder in DOCKER_CONFIG und fände den Remote-Builder sonst nicht mehr (Fehler: "failed to connect to the docker API").
DOCKER_CONFIG=$(mktemp -d); export DOCKER_CONFIG
trap 'rm -rf "$DOCKER_CONFIG"' EXIT

if docker buildx inspect bk >/dev/null 2>&1; then docker buildx use bk >/dev/null
else docker buildx create --name bk --driver remote "$BUILDKIT_ADDR" --use >/dev/null; fi
docker buildx inspect --bootstrap >/dev/null
case "$mode" in
  check)
    # Prüfbuild ohne Push und ohne Zugangsdaten (läuft auch in Pull Requests); kein Registry-Cache, nur der des BuildKit-Dienstes.
    echo "[image] Prüfbuild ohne Push"
    docker buildx build --pull --output type=cacheonly .
    ;;
  push)
    logged_in=false
    for attempt in 1 2 3; do
      if printf '%s' "$REGISTRY_TOKEN" | docker login "$REGISTRY" -u "$REGISTRY_USER" --password-stdin >/dev/null 2>&1; then
        logged_in=true
        break
      fi
      echo "[image] Anmeldung an ${REGISTRY} fehlgeschlagen (Versuch ${attempt}/3), warte kurz..." >&2
      sleep 2
    done
    if [ "$logged_in" != "true" ]; then
      echo "[image] Anmeldung an ${REGISTRY} fehlgeschlagen" >&2
      exit 1
    fi
    tags=()
    while read -r t; do
      [ -n "$t" ] && tags+=(-t "${IMAGE}:${t}")
    done < <({
      bash "${here}/image-tags.sh" "$ref_type" "$ref" "$sha"
      if [ "$ref_type" = "branch" ] && [ -n "$release_tag" ]; then bash "${here}/image-tags.sh" tag "$release_tag" "$sha"; fi
    } | sort -u)
    echo "[image] Tags: ${tags[*]//-t /}"
    cache_args=()
    if [ -n "${BUILDKIT_S3_ENDPOINT:-}" ] && [ -n "${BUILDKIT_S3_BUCKET:-}" ]; then
      s3_region=${BUILDKIT_S3_REGION:-truenas}
      s3_prefix="$(printf '%s' "$GITHUB_REPOSITORY" | tr '[:upper:]' '[:lower:]' | sed -E 's/[^a-z0-9]+/-/g')"
      echo "[image] Verwende TrueNAS S3 BuildKit-Cache: ${BUILDKIT_S3_ENDPOINT}/${BUILDKIT_S3_BUCKET}/${s3_prefix}"
      cache_args+=(
        --cache-from "type=s3,region=${s3_region},bucket=${BUILDKIT_S3_BUCKET},endpoint_url=${BUILDKIT_S3_ENDPOINT},use_path_style=true,blobs_prefix=${s3_prefix}/blobs/,manifests_prefix=${s3_prefix}/manifests/"
        --cache-to "type=s3,region=${s3_region},bucket=${BUILDKIT_S3_BUCKET},endpoint_url=${BUILDKIT_S3_ENDPOINT},use_path_style=true,blobs_prefix=${s3_prefix}/blobs/,manifests_prefix=${s3_prefix}/manifests/,mode=max,ignore-error=true"
      )
    else
      cache_args+=(
        --cache-from "type=registry,ref=${IMAGE}:buildcache"
        --cache-to "type=registry,ref=${IMAGE}:buildcache,mode=max,ignore-error=true"
      )
    fi
    docker buildx build --pull --push "${tags[@]}" "${cache_args[@]}" .
    ;;
  *)
    echo "Aufruf: image.sh [push|check]" >&2
    exit 2
    ;;
esac
