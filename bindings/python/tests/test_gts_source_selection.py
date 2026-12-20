# SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
# SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
# Why not Rust: verify the installed Python entry point and its typed plan and error values.

import json
from pathlib import Path

import purrdf
import pytest


def test_source_selection_keeps_coordinates_evidence_and_probe_limits():
    fixtures = Path(__file__).resolve().parents[3] / "crates/gts/tests/fixtures/v2/P5"
    image = (fixtures / "source-index.all.bin").read_bytes()
    cases = json.loads((fixtures / "source-index.json").read_text())["cases"]
    clear = next(case for case in cases if case["label"] == "all-families")
    key, algorithm, public = clear["read"]["held_keys"][0]
    key_id = bytes.fromhex(key)
    held = [(key_id, algorithm, bytes.fromhex(public))]
    limits = purrdf.GtsReadLimits(encoded_input_bytes=len(image))
    terms = purrdf.GtsSourceTerms(limits)
    subject, predicate, reifier, annotation = map(terms.add_iri, (b"urn:s", b"urn:p", b"urn:r", b"urn:a"))
    value = terms.add_typed(b"7", terms.add_iri(b"http://www.w3.org/2001/XMLSchema#integer"))
    binding, _, hide, outgoing, definition, typed = clear["result"]["plans"][::2]
    select = purrdf.gts.select_gts_source_index
    for family, vector, test in [
        (1, binding, ("binding-term", terms, subject)),
        (3, hide, ("hide-annotation", terms, reifier, annotation, value, None)),
        (4, outgoing, ("outgoing", terms, predicate, subject, None)),
        (5, definition, ("definition", terms, subject)),
        (6, typed, ("range", ("integer", 6), ("integer", 8))),
    ]:
        decision, first, count, locations, identifier, signer = vector["plan"]
        target = (0, vector["item"] - 1)
        result = select(
            image, b"example", target, test, read_limits=limits,
            payload_limit=65536, location_limit=len(locations),
            held_keys=held, trusted_keys=[key_id],
        )
        assert result == {
            "segment": target[0], "position": target[1], "family": family,
            "decision": decision, "first_frame": first, "frame_count": count,
            "locations": [tuple(location) for location in locations],
            "index_id": bytes.fromhex(identifier[1]),
            "signer": bytes.fromhex(signer[1]),
        }
        order = select(
            image, b"example", target, test, read_limits=purrdf.GtsReadLimits(),
            payload_limit=65536, location_limit=len(locations),
            held_keys=held,
        )
        assert order == result | {"decision": "order", "signer": None}

    target = (0, typed["item"] - 1)
    test = ("range", ("integer", 6), ("integer", 8))
    for payload_limit, location_limit in [(65536, 0), (0, 1)]:
        scan = select(
            image, b"example", target, test, read_limits=purrdf.GtsReadLimits(),
            payload_limit=payload_limit, location_limit=location_limit,
            held_keys=held, trusted_keys=[key_id],
        )
        assert scan == {
            "segment": 0, "position": target[1], "family": 6, "decision": "scan",
            "first_frame": 0, "frame_count": 0, "locations": [],
            "index_id": None, "signer": None,
        }
    missing = select(image, b"example", ((1 << 64) - 1, target[1]), test,
                     read_limits=limits, payload_limit=65536, location_limit=1, held_keys=held, trusted_keys=[key_id])
    assert missing == scan | {"segment": (1 << 64) - 1}
    omitted = (fixtures / "source-index.omitted.bin").read_bytes()
    for data, extra in [(image[:-1], {}), (omitted, {"finding": (18, 105)})]:
        assert select(
            data, b"example", target, test, read_limits=limits,
            payload_limit=65536, location_limit=1, held_keys=held, trusted_keys=[key_id],
        ) == scan | extra
    for data, extra in [(image, {}), (omitted, {"finding": (18, 105)})]:
        result = select(data, b"example", (0, 12), ("definition", terms, 2**64 - 1),
                        read_limits=limits, payload_limit=65536, location_limit=2)
        assert result == scan | {"family": 5, "position": 12} | extra
    sealed = next(case for case in cases if case["label"] == "sealed-prefix")
    sealed_target = (0, sealed["result"]["item"] - 1)
    concealed = select(
        (fixtures / "source-index.sealed.bin").read_bytes(),
        b"example", sealed_target, ("iri", "urn:s"),
        read_limits=purrdf.GtsReadLimits(), payload_limit=65536, location_limit=2,
        held_keys=held, trusted_keys=[key_id],
    )
    assert concealed == scan | {"position": sealed_target[1], "family": 1}
    with pytest.raises(ValueError):
        select(
            image, b"example", target, test, read_limits=purrdf.GtsReadLimits(encoded_input_bytes=len(image) - 1),
            payload_limit=65536, location_limit=1, held_keys=held, trusted_keys=[key_id],
        )
