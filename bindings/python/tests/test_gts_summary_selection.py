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
        "segment": 0,
        "exclude": exclude,
        "first_frame": first,
        "frame_count": count,
        "kind": kind,
        "summary_id": identifier(summary_id),
        "signer": identifier(signer),
    }


def _select(case: dict, data: bytes, test: tuple | None = None) -> list[dict]:
    read = case["read"]
    held = [
        (bytes.fromhex(key[0]), key[1], bytes.fromhex(key[2]))
        for key in read.get("held_keys", [])
    ]
    trusted = [bytes.fromhex(key) for key in read.get("trusted_keys", [])]
    return purrdf.select_gts_summaries(
        data, _test_of(case["selection"]) if test is None else test,
        held_keys=held, trusted_keys=trusted,
    )


@pytest.mark.parametrize("case", _cases(), ids=lambda case: case["label"])
def test_selection_follows_the_frozen_plan(case: dict) -> None:
    """Read selection and its signer through the shipped binding."""
    data = (VECTORS / case["input_file"]).read_bytes()
    plans = _select(case, data)
    assert plans == [_plan_of(case["result"]["plan"])]


def test_the_plan_identifies_its_segment() -> None:
    case = next(case for case in _cases() if case["label"] == "attested")
    signed = (VECTORS / case["input_file"]).read_bytes()
    unsigned = (VECTORS / "segment-summary.true.bin").read_bytes()
    first, second = _select(case, signed + unsigned)
    assert (first["segment"], second["segment"]) == (0, 1)
    assert (first["first_frame"], second["first_frame"]) == (1, 1)
    assert (first["exclude"], second["exclude"]) == (True, False)
    assert second["signer"] is None

    full_scan = _plan_of([False, 0, 0, 0, [1], [1]])
    for test in (
        ("range", "urn:p", "float", 8, 9),
        ("range", "urn:p", "unsigned", -1, 9),
        ("range", "urn:p", "unsigned", 9, 8),
        ("literal", "7", "unsupported", "urn:datatype"),
        ("triple", bytes(31), bytes(32), bytes(32)),
        ("triple", bytes(32), bytes(33), bytes(32)),
        ("blank", 1 << 64, b"z"),
    ):
        assert _select(case, signed + unsigned, test) == [
            full_scan, full_scan | {"segment": 1}
        ]
    class IndexedDigest:
        value = bytes(32)

        def __len__(self):
            return len(self.value)

        def __getitem__(self, index):
            return self.value[index]

    for test in (
        ("literal", "7", "typed", "urn:datatype"),
        ("triple", bytes(32), bytearray(32), IndexedDigest()),
        ("blank", 0, b"z"),
    ):
        assert _select(case, signed, test)[0]["kind"] == 2
    with pytest.raises(TypeError):
        _select(case, signed, ("range", "urn:p", "unsigned", "8", 9))
    with pytest.raises(TypeError):
        _select(case, signed, ("triple", "x", bytes(32), bytes(32)))

    class ShortRange(tuple):
        def __iter__(self):
            pytest.fail("a malformed summary operand must be refused before iteration")

    with pytest.raises(ValueError, match="4 fields"):
        _select(case, signed, ShortRange(("range", "urn:p", "unsigned", 8)))


def test_a_file_that_is_not_gts_is_refused_not_scanned() -> None:
    """A refused read raises; the neighbouring frozen file reads."""
    with pytest.raises(ValueError, match="byte 0: Empty") as refused:
        purrdf.gts.select_gts_summaries(b"", ("iri", "urn:z"))
    cause = refused.value.native_cause
    assert cause["code"] == "gts-v2-read-error"
    assert cause["fields"]["offset"]["value"] == 0
    assert cause["fields"]["failure"]["value"]["code"] == "gts-v2-read-empty"
    with pytest.raises(ValueError, match="byte 0: Empty"):
        purrdf.select_gts_summaries(b"", ("range", "urn:p", "float", 8, 9))
    data = (VECTORS / "segment-summary.true.bin").read_bytes()
    assert len(purrdf.select_gts_summaries(data, ("iri", "urn:z"))) == 1
