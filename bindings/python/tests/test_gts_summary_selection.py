# SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
# SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
# Why not Rust: this calls the shipped Python function on the frozen GTS vector files.

"""``select_gts_summaries`` follows the frozen plans of the segment-summary vector."""

import json
from pathlib import Path

import pytest

import purrdf

VECTORS = Path(__file__).resolve().parents[3] / "crates" / "gts" / "tests" / "fixtures" / "v2" / "P5"


def _cases() -> list[dict]:
    document = json.loads((VECTORS / "segment-summary.json").read_text())
    return [case for case in document["cases"] if "selection" in case]


def _test_of(selection: dict) -> tuple:
    test = selection["test"]
    if selection["kind"] == 1:
        return ("range", test[0], "unsigned", test[1][1], test[2][1])
    return ("iri", test[1])


def _plan_of(result: list) -> dict:
    def identifier(option: list) -> bytes | None:
        return bytes.fromhex(option[1]) if option[0] == 2 else None

    exclude, first, count, kind, summary_id, signer = result
    return {
        "exclude": exclude,
        "first_frame": first,
        "frame_count": count,
        "kind": kind,
        "summary_id": identifier(summary_id),
        "signer": identifier(signer),
    }


@pytest.mark.parametrize("case", _cases(), ids=lambda case: case["label"])
def test_selection_follows_the_frozen_plan(case: dict) -> None:
    """P7-78a: unsigned, untrusted and touching summaries skip nothing; a trusted
    signature with a disjoint interval or an absent term excludes and names its signer."""
    read = case["read"]
    held = [
        (bytes.fromhex(key[0]), key[1], bytes.fromhex(key[2]))
        for key in read.get("held_keys", [])
    ]
    trusted = [bytes.fromhex(key) for key in read.get("trusted_keys", [])]
    data = (VECTORS / case["input_file"]).read_bytes()
    plans = purrdf.select_gts_summaries(
        data, _test_of(case["selection"]), held_keys=held, trusted_keys=trusted
    )
    assert plans == [_plan_of(case["result"]["plan"])]


def test_a_file_that_is_not_gts_is_refused_not_scanned() -> None:
    """A refused read raises; the neighbouring frozen file reads."""
    with pytest.raises(ValueError):
        purrdf.select_gts_summaries(b"not a gts file", ("iri", "urn:z"))
    data = (VECTORS / "segment-summary.true.bin").read_bytes()
    assert len(purrdf.select_gts_summaries(data, ("iri", "urn:z"))) == 1
