#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
# SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
#
# Run the community corpus through the pinned independent engines (report-only).
#
# The engines are fetched by digest into an ignored arena under `target/`, used
# from there and left there; no byte of them lives in this tree. The comparison,
# the triage check and the EARL reports are the `community-engines` binary's. A
# disagreement is evidence, not a failure of the lane: it fails only when an
# artifact cannot be acquired or verified, or when the triage ledger does not
# account exactly for the disagreements observed.
#
# Knobs:
#
#   COMMUNITY_ENGINES_OUT  where the lane works (default target/community-engines)
#   COMMUNITY_ENGINES_BIN  a prebuilt `community-engines` to use instead of building one

set -euo pipefail

# The laws every lane in this repository shares live in ONE implementation that
# all lanes source. See scripts/lane-common.sh.
LANE="community-engines-lane"
LANE_BINARY="community-engines binary"
# shellcheck source=scripts/lane-common.sh
source "$(dirname "${BASH_SOURCE[0]}")/lane-common.sh"

OUT="${COMMUNITY_ENGINES_OUT:-target/community-engines}"
BIN="${COMMUNITY_ENGINES_BIN:-}"

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PINS="${REPO_ROOT}/corpora/community/engines"
CORPUS="${REPO_ROOT}/corpora/community"

case "${OUT}" in
  /*) ARENA="${OUT}" ;;
  *) ARENA="${REPO_ROOT}/${OUT}" ;;
esac

if [[ -n "${BIN}" ]]; then
  lane_require_executable COMMUNITY_ENGINES_BIN 1 "${BIN}" "community-engines"
else
  lane_mkdir_checked "${ARENA}" "COMMUNITY_ENGINES_OUT='${OUT}'"
  (cd "${REPO_ROOT}" && cargo build --release --locked -p purrdf-sparql-conformance \
    --bin community-engines) || die "building the community-engines binary failed"
  BIN="${CARGO_TARGET_DIR:-${REPO_ROOT}/target}/release/community-engines"
  lane_require_executable COMMUNITY_ENGINES_BIN 0 "${BIN}" "community-engines"
fi

lane_mkdir_checked "${ARENA}" "COMMUNITY_ENGINES_OUT='${OUT}'"
ENGINES="${ARENA}/engines"
RESULTS="${ARENA}/results"
[[ -e "${ENGINES}" ]] ||
  "${BIN}" acquire "${PINS}" "${ENGINES}" || die "acquiring the pinned engines failed"
lane_require_nonempty_file "${ENGINES}/engines.json" "the engine description"
[[ ! -e "${RESULTS}" ]] ||
  die "${RESULTS} already exists; remove it or set COMMUNITY_ENGINES_OUT to a new arena"
"${BIN}" run "${CORPUS}" "${ENGINES}" "${PINS}/triage.json" "${RESULTS}" ||
  die "the run failed or the triage ledger does not match the disagreements"
echo "${LANE}: reports under ${RESULTS}"
