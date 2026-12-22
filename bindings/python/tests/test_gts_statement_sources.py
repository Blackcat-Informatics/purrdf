# SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
# SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
# Why not Rust: exercise the installed Python term arena and source dispatcher.

import json
from pathlib import Path

import pytest

from purrdf.gts import GtsReadLimits, GtsSourceTerms, select_gts_source_index, select_gts_statements


def test_signed_nested_statement_probe():
    fixtures = Path(__file__).resolve().parents[3] / "crates/gts/tests/fixtures/v2/P5"
    image = (fixtures / "source-index.all.bin").read_bytes()
    cases = json.loads((fixtures / "source-index.json").read_text())["cases"]
    case = next(case for case in cases if case["label"] == "all-families")
    frozen = next(
        plan for plan in case["result"]["plans"]
        if plan["item"] == 10 and plan["test"][1] == 2
    )
    decision, first, count, locations, identifier, signer = frozen["plan"]
    key, algorithm, public = case["read"]["held_keys"][0]
    key_id = bytes.fromhex(key)
    limits = GtsReadLimits()
    terms = GtsSourceTerms(limits)
    datatype = terms.add_iri(b"http://www.w3.org/2001/XMLSchema#integer")
    value = terms.add_typed(b"7", datatype)
    subject = terms.add_iri(b"urn:s")
    predicate = terms.add_iri(b"urn:p")
    triple = terms.add_triple(subject, predicate, value)

    def select(handle):
        return select_gts_source_index(
            image, b"example", (0, 9), ("statement-component", terms, 2, handle),
            read_limits=limits, payload_limit=65536, location_limit=len(locations),
            held_keys=[(key_id, algorithm, bytes.fromhex(public))], trusted_keys=[key_id],
        )

    assert select(triple) == {
        "segment": 0, "position": 9, "family": 2,
        "decision": decision, "first_frame": first, "frame_count": count,
        "locations": [tuple(location) for location in locations],
        "index_id": bytes.fromhex(identifier[1]), "signer": bytes.fromhex(signer[1]),
    }
    assert select((1 << 64) - 1) == {
        "segment": 0, "position": 9, "family": 2,
        "decision": "scan", "first_frame": 0, "frame_count": 0,
        "locations": [], "index_id": None, "signer": None,
    }

    def statements(include_hidden, read_limits):
        return select_gts_statements(
            image, b"example", terms, (None, None, triple), include_hidden=include_hidden,
            read_limits=read_limits, payload_limit=65536, location_limit=16,
            held_keys=[(key_id, algorithm, bytes.fromhex(public))], trusted_keys=[key_id],
        )

    binding = (0, 2, 0, None, False, False)
    annotation = (0, 3, 0, case["result"]["annotation_count"], True, False)
    one = GtsReadLimits(rows=1)
    two = GtsReadLimits(rows=2)
    assert statements(False, one) == {"examined_rows": 2, "rows": [binding]}
    assert statements(True, two) == {"examined_rows": 2, "rows": [binding, annotation]}
    with pytest.raises(ValueError, match="rows"):
        statements(True, one)
