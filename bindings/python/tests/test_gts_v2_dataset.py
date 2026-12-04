# SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
# SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
# Why not Rust: exercise dataset and exception ownership through the actual Python extension.

from pathlib import Path
import pytest
from purrdf import GtsReadLimits, GtsTrustedKeyV1, RdfDataset, RdfFormat

FIXTURE = Path(__file__).resolve().parents[3] / "crates/gts/tests/fixtures/v2/P6/composite-honest"
SIGNED = FIXTURE.with_suffix(".bin").read_bytes()
head_hex, pinned_key = FIXTURE.with_suffix(".host.txt").read_text().splitlines()
kid, _, public = pinned_key.split(":")
HEAD, KEY = bytes.fromhex(head_hex), GtsTrustedKeyV1(bytes.fromhex(kid), "composite", bytes.fromhex(public))

def test_v2_dataset_roundtrip_and_torn_tail() -> None:
    dataset = RdfDataset("<https://example.org/g> { _:s <https://example.org/p> <<( _:s <https://example.org/p> _:o )>> . } <https://example.org/empty> {}", RdfFormat.TRIG)
    encoded = dataset.to_gts_v2()
    assert encoded[:3] == bytes([0x87, 1, 2])
    restored = RdfDataset.from_gts(encoded)
    assert restored.to_nquads(canonical_search="unlimited").value == dataset.to_nquads(canonical_search="unlimited").value

    with pytest.raises(ValueError, match="the file ends inside an item") as refused:
        RdfDataset.from_gts(encoded[:-1])
    assert "gts-v2-torn-tail" in refused.value.native_cause_json


def test_dataset_loader_keeps_the_profiled_v1_reader() -> None:
    dataset = RdfDataset("<https://example.org/s> <https://example.org/p> <https://example.org/o> .", RdfFormat.N_TRIPLES)
    assert RdfDataset.from_gts(dataset.to_gts()).quad_count() == 1


def test_authenticated_v2_boundary_returns_evidence_and_refuses_wrong_head() -> None:
    dataset, evidence = RdfDataset.from_gts_authenticated_v1(SIGNED, [KEY], signature_policy="v1-all-trusted", expected_head=HEAD, read_limits=GtsReadLimits())
    assert dataset.quad_count() == 0
    assert (evidence.generation, evidence.observed_head) == ("v2", HEAD)
    assert (evidence.signatures, evidence.authenticated_segments, evidence.trusted_keys_supplied) == (1, 1, 1)
    with pytest.raises(ValueError, match="differs from the caller-pinned head"): RdfDataset.from_gts_authenticated_v1(SIGNED, [KEY], signature_policy="v1-all-trusted", expected_head=bytes(32), read_limits=GtsReadLimits())
    with pytest.raises(ValueError, match="finite ceilings"): RdfDataset.from_gts_authenticated_v1(SIGNED, [KEY], signature_policy="v1-all-trusted", expected_head=HEAD, read_limits=GtsReadLimits.unbounded())
