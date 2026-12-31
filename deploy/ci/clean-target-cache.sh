#!/bin/bash
# Entfernt eigene Crate-Artefakte, Inkremental-Caches und Build-Ausgaben aus target/,
# damit im CI-Cache nur die kompilierten externen Abhängigkeiten landen.
# Unterstützt sowohl das klassische Cargo-Layout (deps/.fingerprint) als auch das neue
# Build-Dir-Layout ab Rust 1.100 (build/<crate>).
set -euo pipefail

target_dir=${1:-target}
[ -d "$target_dir" ] || exit 0

shopt -s nullglob
rm -rf \
  "${target_dir}/tmp" \
  "${target_dir}"/*/incremental \
  "${target_dir}"/*/*/incremental \
  "${target_dir}"/*/scrudb \
  "${target_dir}"/*/scrudb.d \
  "${target_dir}"/*/scrudb* \
  "${target_dir}"/*/libscrudb* \
  "${target_dir}"/*/*/scrudb \
  "${target_dir}"/*/*/scrudb.d \
  "${target_dir}"/*/*/scrudb* \
  "${target_dir}"/*/*/libscrudb* \
  "${target_dir}"/*/build/scrudb-* \
  "${target_dir}"/*/build/scrudb \
  "${target_dir}"/*/*/build/scrudb-* \
  "${target_dir}"/*/*/build/scrudb \
  "${target_dir}"/*/deps/*scrudb* \
  "${target_dir}"/*/*/deps/*scrudb* \
  "${target_dir}"/*/.fingerprint/scrudb-* \
  "${target_dir}"/*/*/.fingerprint/scrudb-*
