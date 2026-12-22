# SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
# Why not Rust: verify the exported Python records, typed refusals and integer widths.

import json
from pathlib import Path

import purrdf
import pytest


def test_public_shard_queries_keep_pins_and_exact_bags_across_the_python_boundary():
    crates = Path(__file__).resolve().parents[3] / "crates"
    files = json.loads((crates / "rdf/tests/gts_shard_hosts.json").read_text())

    def image(name):
        return (crates / "gts/tests/golden/snapshot" / f"{name}.bin").read_bytes()

    publication, *members = [
        (bytes.fromhex(f["publication"]), bytes.fromhex(f["state"]), image(f["file"]), image(f["source"]))
        for f in files
    ]
    history = bytes([77]) * 32
    size = sum(len(data) + len(source) for _, _, data, source in [publication, *members])

    def open_set(limit, entries=members, pages=()):
        limits = purrdf.GtsReadLimits(encoded_input_bytes=limit)
        return purrdf.gts.GtsShardSet(history, "visible", publication, entries, pages, limits)

    with pytest.raises(ValueError, match="four page families"):
        open_set(size, pages=range(17))
    with pytest.raises(ValueError) as refused:
        # Admission must stop before inspecting the trailing invalid tuple.
        open_set(size - 1, [*members, ()])
    assert json.loads(refused.value.native_cause_json)["code"] == "gts-read-limit"
    archive = open_set(size)
    query = "PREFIX e: <https://example.org/> SELECT ?x WHERE { ?s e:p ?x . ?x e:q e:tail }"
    with pytest.raises(OverflowError):
        archive.query(query, "core", 1 << 64)
    answers = []
    for mode in ["core", "accelerator", "required"]:
        record = archive.query(query, mode, (1 << 64) - 1)
        fields = record["fields"]
        evidence = fields["evidence"]["value"]["fields"]
        assert evidence["history"]["value"] == history
        assert evidence["publication"]["value"] == publication[0]
        assert evidence["state"]["value"] == publication[1]
        assert evidence["requests"]["value"] > 0
        rows = fields["result"]["value"]["fields"]["result"]["value"]["fields"]["rows"]["value"]
        assert len(rows) == 2 and rows[0] == rows[1]
        answers.append(rows)
    assert answers[0] == answers[1] == answers[2]
