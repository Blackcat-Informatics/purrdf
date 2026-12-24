# SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
# Why not Rust: verify the exported Python records, typed refusals and integer widths.

import json
from pathlib import Path
import purrdf
import pytest

def test_public_shard_queries_keep_pins_and_exact_bags_across_the_python_boundary():
    crates = Path(__file__).resolve().parents[3] / "crates"
    files = json.loads((crates / "rdf/tests/gts_shard_hosts.json").read_text())
    images = crates / "gts/tests/golden/snapshot"
    publication, *members = [(bytes.fromhex(f["publication"]), bytes.fromhex(f["state"]),
                              *(images.joinpath(f"{f[key]}.bin").read_bytes() for key in ("file", "source")))
                             for f in files]
    history = bytes([77]) * 32
    size = sum(len(data) + len(source) for _, _, data, source in [publication, *members])
    def open_set(limit, entries=members, pages=()):
        return purrdf.gts.GtsShardSet(history, "visible", publication, entries, pages, purrdf.GtsReadLimits(encoded_input_bytes=limit))

    with pytest.raises(ValueError, match="four page families"):
        open_set(size, pages=range(17))
    with pytest.raises(ValueError) as refused:
        open_set(size - 1, [*members, ()])
    assert json.loads(refused.value.native_cause_json)["code"] == "gts-read-limit"
    archive = open_set(size)
    query = "PREFIX e: <https://example.org/> SELECT ?x WHERE { ?s e:p ?x . ?x e:q e:tail }"
    with pytest.raises(OverflowError):
        archive.query(query, "core", 1 << 64)
    source = purrdf.gts.query_gts_attachments(publication[3], b"public", query, "urn:bind",
                                             indexed=True, read_limits=purrdf.GtsReadLimits(), max_answers=1)
    assert "tripped" in source["fields"]["result"]["value"]["fields"]
    expected = None
    for mode in ["core", "accelerator", "required"]:
        fields = archive.query(query, mode, (1 << 64) - 1)["fields"]
        evidence = fields["evidence"]["value"]["fields"]
        assert tuple(evidence[k]["value"] for k in ("history", "publication", "state")) == (history, *publication[:2])
        assert evidence["requests"]["value"] > 0
        rows = fields["result"]["value"]["fields"]["result"]["value"]["fields"]["rows"]["value"]
        expected = rows[0] if expected is None else expected
        assert len(rows) == 2 and rows[0] == rows[1] == expected
    assert "tripped" in archive.query_governed(query, "core", 1 << 24, max_answers=1)["fields"]
    assert archive.release_member(members[0][0])
    objects = {pin: data for pin, _, data, _ in members}
    def count(read=None):
        return archive.query_evidence("SELECT (COUNT(*) AS ?n) WHERE { ?s <https://example.org/p> ?x }", 1 << 20, read=read)["fields"]
    partial = count()
    assert partial["result"]["value"]["fields"]["lower_bound"]["value"] == 1
    scan = partial["solutions"]["value"]["fields"]["scans"]["value"][0]["value"]["fields"]
    assert scan["missing"]["value"][0]["value"]["fields"]["publication"]["value"] == members[0][0]
    assert count(lambda pin, at, n: objects[pin][at:at + n])["result"]["value"]["fields"]["exact"]["value"] == 2
