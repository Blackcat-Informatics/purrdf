# SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
# SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
# Why not Rust: exercise dataset and exception ownership through the actual Python extension.

"""GTS generation selection and structured refusals at the dataset boundary."""

import pytest
from purrdf import GtsReadLimits, GtsTrustedKeyV1, RdfDataset, RdfFormat

SIGNED = bytes.fromhex("87010201018101810181018b0209f5f4825820aed9c3796c4d24e1e9f62276ec6d12f473f7b556d4ce8c7722eb5bc91f69a511810118195820bf7c77ab6065e6df5cac5256b37a5f0b2072d6265d76819adbd25a4315a76af18101581961757468656e7469636174656420524446206361727269657258206a677f9e0065b7d4e626c5851133cbc4d2f1861ac7d5da1c0f4117a53c8163cf808b020ef4f482015820f733a13df0147a3b287b67766b9bffd703ffe388bdb11a51928507e429d677710058203509b2354ccb23077193aa8d11f579a6d31f8490068cb9663d801d4492379251810140582073a855b48ee9eceedb836f2f507ac31741bc9ffe8a795eeb36822a77d63b97908183015820d519e4273f46432028dcc1e5368194b2928c393f3ea5e9bea846df682976440f584072a5c12bf3715c6df5e3fb71f618335f8505beccaa95caac330e992e91a7c409fc63ddfc376072a72340c5e5b5c82957f9e7174f605461a3386b9eed94712305")
HEAD = bytes.fromhex("73a855b48ee9eceedb836f2f507ac31741bc9ffe8a795eeb36822a77d63b9790")
KEY = GtsTrustedKeyV1(bytes.fromhex("d519e4273f46432028dcc1e5368194b2928c393f3ea5e9bea846df682976440f"), "ed25519", bytes.fromhex("a6d2455ea3a5771aba9fcb037924114c92f9f325049f6b4269e739d9048bb869"))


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
