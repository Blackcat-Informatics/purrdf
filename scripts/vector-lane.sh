#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
# SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
#
# Drive the vector-retrieval lane: fetch the pinned external embedding corpus, qualify the
# exact scan against the producer's ground truth, and measure exact scan, HNSW and
# prefix/rerank on it and on an uncorrelated control. Report-only, never a gate.
#
# The lane's logic is the `vector-lane` binary of `purrdf-bench`. This script owns what a
# shell owns: the knobs, the arena, the host tools the binary starts, the build, the clock.

set -euo pipefail

LANE="vector-lane"
LANE_BINARY="vector-lane binary"
# shellcheck source=scripts/lane-common.sh
source "$(dirname "${BASH_SOURCE[0]}")/lane-common.sh"

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
ARENA="${VECTOR_ARENA:-target/vector-lane}"
OUT="${VECTOR_OUT:-target/vector-lane/report}"
MAX_QUERIES="${VECTOR_MAX_QUERIES:-}"

# An absolute path is the arena verbatim; a relative one is resolved against the repository.
case "${ARENA}" in
  /*) ARENA_ROOT="${ARENA}" ;;
  *) ARENA_ROOT="${REPO_ROOT}/${ARENA}" ;;
esac
case "${OUT}" in
  /*) OUT_ROOT="${OUT}" ;;
  *) OUT_ROOT="${REPO_ROOT}/${OUT}" ;;
esac

if [[ -n "${MAX_QUERIES}" ]]; then
  lane_require_positive VECTOR_MAX_QUERIES MAX_QUERIES
fi

# The binary starts these two host tools; refuse their absence before a build.
for tool in curl h5dump; do
  command -v "${tool}" >/dev/null 2>&1 ||
    die "${tool} is not on PATH; the lane fetches with curl and reads the HDF5 container only through h5dump"
done

# The lane measures resident memory through Linux procfs; refuse a host without it before fetching.
[[ -r /proc/self/status ]] ||
  die "/proc/self/status is not readable; the lane measures resident memory through Linux procfs"
[[ -w /proc/self/clear_refs ]] ||
  die "/proc/self/clear_refs is not writable; the lane resets its peak resident memory through Linux procfs"

lane_mkdir_checked "${ARENA_ROOT}" "VECTOR_ARENA='${ARENA}'"
lane_mkdir_checked "${OUT_ROOT}" "VECTOR_OUT='${OUT}'"

args=(--arena "${ARENA_ROOT}" --out "${OUT_ROOT}" --date "$(date -u +%Y-%m-%dT%H:%M:%SZ)" --profile release)
if [[ -n "${MAX_QUERIES}" ]]; then
  args+=(--max-queries "${MAX_QUERIES}")
fi

echo "=== building and running vector-lane (release) ===" >&2
CARGO_BUILD_JOBS=8 cargo run --manifest-path "${REPO_ROOT}/Cargo.toml" --locked --release \
  --jobs 8 -p purrdf-bench --bin vector-lane -- "${args[@]}" || die "the lane's acceptance or measurement failed; see its message above"
echo "report: ${OUT_ROOT}/report.json and ${OUT_ROOT}/report.md" >&2
