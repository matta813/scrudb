#!/usr/bin/env bash
set -euo pipefail

# Container persistence, restart, and doctor check against a built scrudb Docker image.
IMAGE="${1:-scrudb:restore-check}"
PORT="${SCRUDB_RESTORE_PORT:-15433}"
VOL_NAME="scrudb-restore-check-$$"
CTR_NAME="scrudb-restore-check-$$"

cleanup() {
  docker rm -f "$CTR_NAME" >/dev/null 2>&1 || true
  docker volume rm -f "$VOL_NAME" >/dev/null 2>&1 || true
}
trap cleanup EXIT

wait_for_ready() {
  for _ in $(seq 1 50); do
    if PGPASSWORD=scrudb psql -h 127.0.0.1 -p "$PORT" -U scrudb -d scrudb -t -A -c "SELECT 1" >/dev/null 2>&1; then
      return 0
    fi
    sleep 0.2
  done
  echo "error: container did not become ready on port ${PORT}" >&2
  docker logs "$CTR_NAME" >&2 || true
  return 1
}

docker volume create "$VOL_NAME" >/dev/null
# Fresh Docker named volumes are owned by root:root; ensure scrudb's non-root UID 65532 can write /data.
docker run --rm -v "${VOL_NAME}:/data" alpine:3.21 chown -R 65532:65532 /data

echo "==> Starting first container and writing data"
docker run -d --name "$CTR_NAME" \
  -p "127.0.0.1:${PORT}:5432" \
  -v "${VOL_NAME}:/data" \
  "$IMAGE" serve --listen 0.0.0.0:5432 --data-dir /data >/dev/null

wait_for_ready

PGPASSWORD=scrudb psql -h 127.0.0.1 -p "$PORT" -U scrudb -d scrudb -v ON_ERROR_STOP=1 <<'SQL'
CREATE TABLE restore_test (id INT PRIMARY KEY, payload TEXT NOT NULL);
INSERT INTO restore_test (id, payload) VALUES (1, 'durable-row-1'), (2, 'durable-row-2');
SELECT COUNT(*) FROM restore_test;
SQL

echo "==> Stopping and removing container (simulating wipe/recreate)"
docker rm -f "$CTR_NAME" >/dev/null

echo "==> Starting fresh container on same volume"
docker run -d --name "$CTR_NAME" \
  -p "127.0.0.1:${PORT}:5432" \
  -v "${VOL_NAME}:/data" \
  "$IMAGE" serve --listen 0.0.0.0:5432 --data-dir /data >/dev/null

wait_for_ready

out=$(PGPASSWORD=scrudb psql -h 127.0.0.1 -p "$PORT" -U scrudb -d scrudb -t -A -v ON_ERROR_STOP=1 \
  -c "SELECT id || ':' || payload FROM restore_test ORDER BY id;")
expected=$'1:durable-row-1\n2:durable-row-2'

if [ "$out" != "$expected" ]; then
  echo "error: data mismatch after restart" >&2
  echo "expected:" >&2
  echo "$expected" >&2
  echo "got:" >&2
  echo "$out" >&2
  exit 1
fi

docker rm -f "$CTR_NAME" >/dev/null

echo "==> Running scrudb doctor on persisted volume"
docker run --rm -v "${VOL_NAME}:/data" "$IMAGE" doctor --data-dir /data

echo "restore-check ok"
