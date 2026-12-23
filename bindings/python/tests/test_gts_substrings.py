# SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
# SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
# Why not Rust: verify Python bytes, integers, result dictionaries and typed exceptions.

from pathlib import Path

import purrdf
import pytest


def test_whole_substring_batch_preserves_targets_and_typed_limits():
    root = Path(__file__).resolve().parents[3]
    image = (root / "crates/gts/tests/fixtures/v2/P5/string-index.plain.bin").read_bytes()
    digest = bytes.fromhex(
        "b3d46473fbcf78c0d340cdefceeede369f94c1e7eece75f28eb09a337880c3a3"
    )
    first = (0, 0, None, digest, 5)
    missing = (0, (1 << 64) - 1, None, digest, 5)
    requests = ((first, b"yak", 0), (missing, b"F", 0))
    limits = purrdf.GtsReadLimits(encoded_input_bytes=len(image))
    result, absent = purrdf.gts.probe_gts_substrings(
        image, b"audience", requests, read_limits=limits, max_requests=2, max_matches=1
    )
    assert result == {
        "target": first,
        "decision": "unknown",
        "index_id": None,
        "signer": None,
        "coverage": "scanned",
        "body_bytes": 5,
        "matches": [2],
    }
    assert absent["target"] == missing
    assert absent["coverage"] == "incomplete"
    with pytest.raises(ValueError) as refusal:
        purrdf.probe_gts_substrings(
            image, b"audience", requests, read_limits=limits, max_requests=2, max_matches=0
        )
    assert refusal.value.code == "gts-substring-match-limit"
    with pytest.raises(ValueError) as refusal:
        purrdf.probe_gts_substrings(
            image, b"audience", (requests[1], None), read_limits=limits,
            max_requests=1, max_matches=0, held_keys=(None,),
        )
    assert refusal.value.code == "gts-substring-request-limit"

    class OversizedDigest(list):
        def __iter__(self):
            raise AssertionError("oversized digests must be refused before iteration")

    bad_target = (0, 0, None, OversizedDigest(digest + b"\0"), 5)
    with pytest.raises(ValueError, match="expected a sequence of length 32"):
        purrdf.probe_gts_substrings(
            b"", b"audience", ((bad_target, b"yak", 0),),
            read_limits=limits, max_requests=1, max_matches=0,
        )
