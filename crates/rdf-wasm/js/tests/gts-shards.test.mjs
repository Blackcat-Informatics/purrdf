// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
// Why not Rust: exercise the packaged typed array, BigInt and native evidence boundary.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { GtsReadLimits, GtsShardInputs, queryGtsAttachments, ready } from "../index.mjs";
await ready();
test("GTS shard inputs admit byte views and return pinned evidence across WASM", () => {
  const files = JSON.parse(readFileSync(new URL("../../../rdf/tests/gts_shard_hosts.json", import.meta.url)));
  const hex = s => Uint8Array.from(Buffer.from(s, "hex"));
  const image = name => readFileSync(new URL(`../../../gts/tests/golden/snapshot/${name}.bin`, import.meta.url));
  const entries = files.map(f => [hex(f.publication), hex(f.state), image(f.file), image(f.source)]);
  const size = entries.reduce((n, [, , data, source]) => n + data.length + source.length, 0);
  const history = new Uint8Array(32).fill(77);
  const [limits, low] = [size, size - 1].map(n => new GtsReadLimits(n, ...Array(10).fill(1 << 24)));
  const inputs = new GtsShardInputs(limits), short = new GtsShardInputs(low);
  const u8 = new Uint8Array();
  const file = queryGtsAttachments(entries[0][3], u8, "ASK { ?s ?p ?o }", "urn:bind", true, limits, null,
    u8, u8, u8, new Uint32Array(), u8, null, null, null, null, { fuel: 0n });
  assert.ok(JSON.parse(file).fields.result.value.fields.tripped);
  for (const limit of [limits, low]) limit.free();
  Object.defineProperty(entries[0][2], "byteLength", { get() { throw Error("use the intrinsic length"); } });
  function checkCause(check) {
    return e => { try { return check(e, e.nativeCause.json); } finally { e.nativeCause.free(); } };
  }
  try {
    for (const entry of entries.slice(0, 2)) short.add(...entry);
    assert.throws(() => short.add(...entries[2]), checkCause((e, json) => JSON.parse(json).code === "gts-read-limit"));
  } finally { short.free(); }
  const objects = new Map(entries.slice(1).map(([pin,, data]) => [Buffer.from(pin).toString("hex"), Uint8Array.from(data)]));
  for (const entry of entries) inputs.add(...entry);
  for (const [, , data, source] of entries) for (const bytes of [data, source]) bytes.fill(0);
  assert.throws(() => inputs.certify(history, "visible", new BigUint64Array(20)), RangeError);
  const set = inputs.certify(history, "visible", new BigUint64Array());
  try {
    const query = "ASK { ?s <https://example.org/p> ?x }";
    assert.throws(() => set.queryJson(query, "core", 1n << 64n), /exceeds its native range/);
    const { fields } = JSON.parse(set.queryJson(query, "core", (1n << 64n) - 1n));
    assert.equal(fields.result.value.fields.result.value.fields.value.value, true);
    const receipt = fields.evidence.value.fields;
    assert.deepEqual([receipt.publication.value, receipt.state.value], [files[0].publication, files[0].state]);
    assert.ok(BigInt(receipt.requests.value) > 0n);
    assert.ok(JSON.parse(set.queryGovernedJson(query, "core", 1n << 24n, { fuel: 0n })).fields.tripped);
    assert.throws(() => set.queryGovernedJson(query, "core", 1n << 24n, { fuel: -(1n << 64n) }), RangeError);
    assert.ok(set.releaseMember(entries[1][0]));
    const read = (pin, at, n) => objects.get(Buffer.from(pin).toString("hex")).subarray(Number(at), Number(at + n));
    const complete = fn => JSON.parse(set.queryEvidenceJson(query, 1n << 20n, "accelerator", fn)).fields.solutions.value.fields.complete.value;
    assert.deepEqual([complete(null), complete(read)], [false, true]);
    assert.throws(() => complete(() => { throw Error("read failed"); }), checkCause((e, json) => e.cause.message === "read failed" && json.includes("gts-snapshot-read")));
  } finally { set.free(); }
});
