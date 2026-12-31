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
  "${target_dir}"/*/mcp-gate \
  "${target_dir}"/*/mcp-gate.d \
  "${target_dir}"/*/mcp_gate* \
  "${target_dir}"/*/libmcp_gate* \
  "${target_dir}"/*/*/mcp-gate \
  "${target_dir}"/*/*/mcp-gate.d \
  "${target_dir}"/*/*/mcp_gate* \
  "${target_dir}"/*/*/libmcp_gate* \
  "${target_dir}"/*/build/mcp-gate-* \
  "${target_dir}"/*/build/mcp-gate \
  "${target_dir}"/*/*/build/mcp-gate-* \
  "${target_dir}"/*/*/build/mcp-gate \
  "${target_dir}"/*/deps/*mcp_gate* \
  "${target_dir}"/*/*/deps/*mcp_gate* \
  "${target_dir}"/*/.fingerprint/mcp-gate-* \
  "${target_dir}"/*/*/.fingerprint/mcp-gate-*
