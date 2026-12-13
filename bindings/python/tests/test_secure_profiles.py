# SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
# SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
# Why not Rust: exercises secure_profiles and secure_profile_admit of the installed CPython extension

"""The Python surface of the versioned secure profiles.

The defaults are the frozen JSON the Rust, WebAssembly and C contract tests also read,
so the four surfaces report one identity, version and budget set. A refusal is pinned
beside the neighbouring request that is admitted.
"""

from __future__ import annotations

import json
from pathlib import Path

import pytest

import purrdf

GOLDEN = (
    Path(__file__).parents[3] / "crates/validate/tests/fixtures/secure-profiles-v1.json"
).read_text(encoding="utf-8")


def test_the_profiles_report_the_frozen_identity_version_and_budgets() -> None:
    assert purrdf.secure_profiles() == GOLDEN.rstrip("\n")
    assert [(p["id"], p["version"]) for p in json.loads(purrdf.secure_profiles())] == [
        ("purrdf-secure-document-ingestion", 1),
        ("purrdf-secure-query-execution", 1),
        ("purrdf-secure-offline-reasoning", 1),
        ("purrdf-secure-gts-import", 1),
    ]


def test_a_caller_selects_a_profile_and_may_lower_a_budget() -> None:
    default = json.loads(purrdf.secure_profile_admit("purrdf-secure-query-execution", 1))
    assert default["budgets"]["fuel"] == 100_000_000
    lowered = json.loads(
        purrdf.secure_profile_admit("purrdf-secure-query-execution", 1, '{"fuel": 10}')
    )
    assert lowered["budgets"]["fuel"] == 10
    assert lowered["budgets"]["max_answers"] == default["budgets"]["max_answers"]


@pytest.mark.parametrize(
    ("id", "version", "payload", "code"),
    [
        ("purrdf-secure-query-execution", 1, '{"fuel": 100000001}', "budget-above-ceiling"),
        ("purrdf-secure-query-execution", 1, '{"fuel": 1, "nope": 1}', "unknown-budget"),
        ("purrdf-secure-query-execution", 2, None, "unsupported-version"),
        ("purrdf-secure-query-execution", -1, None, "unsupported-version"),
        ("purrdf-secure-query-execution", 1 << 100, None, "unsupported-version"),
        ("purrdf-secure-query-execution", -(1 << 100), None, "unsupported-version"),
        ("purrdf-secure-query", 1, None, "unknown-profile"),
        ("purrdf-secure-gts-import", 1, "[]", "malformed-request"),
        ("purrdf-secure-query-execution", 1, '{"fuel":', "malformed-request"),
    ],
)
def test_a_refusal_raises_value_error_with_its_stable_code_and_native_cause(
    id: str, version: int, payload: str | None, code: str
) -> None:
    with pytest.raises(ValueError, match=f"^{code}: ") as raised:
        purrdf.secure_profile_admit(id, version, payload)
    assert raised.value.native_cause["code"].startswith("profile-")
    assert json.loads(raised.value.native_cause_json)


def test_the_ceiling_itself_is_admitted() -> None:
    admitted = json.loads(
        purrdf.secure_profile_admit("purrdf-secure-gts-import", 1, '{"work": 150000000}')
    )
    assert admitted["budgets"]["work"] == 150_000_000
