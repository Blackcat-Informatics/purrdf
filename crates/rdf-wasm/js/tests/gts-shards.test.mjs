// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
// Why not Rust: exercise the packaged typed array, BigInt and native evidence boundary.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { GtsReadLimits, GtsShardInputs, ready } from "../index.mjs";

await ready();

test("GTS shard inputs admit byte views and return pinned evidence across WASM", () => {
  const files = JSON.parse(readFileSync(new URL("../../../rdf/tests/gts_shard_hosts.json", import.meta.url)));
  const hex = s => Uint8Array.from(Buffer.from(s, "hex"));
  const image = name => Uint8Array.from(readFileSync(
    new URL(`../../../gts/tests/golden/snapshot/${name}.bin`, import.meta.url)));
  const entries = files.map(f => [hex(f.publication), hex(f.state), image(f.file), image(f.source)]);
  const size = entries.reduce((n, [, , data, source]) => n + data.length + source.length, 0);
  const history = new Uint8Array(32).fill(77);
  const [inputs, short] = [size, size - 1].map(n => {
    const limits = new GtsReadLimits(n, ...Array(10).fill(1 << 24));
    try { return new GtsShardInputs(limits); } finally { limits.free(); }
  });
  Object.defineProperty(entries[0][2], "byteLength", { get() { throw Error("use the intrinsic length"); } });
  try {
    short.add(...entries[0]);
    short.add(...entries[1]);
    assert.throws(() => short.add(...entries[2]), error => {
      const cause = error.nativeCause;
      try {
        assert.equal(JSON.parse(cause.json).code, "gts-read-limit");
        return true;
      } finally { cause.free(); }
    });
  } finally { short.free(); }
  for (const entry of entries) {
    inputs.add(...entry);
    entry[2].fill(0);
    entry[3].fill(0);
  }
  assert.throws(() => inputs.certify(history, "visible", new BigUint64Array(20)), RangeError);
  const set = inputs.certify(history, "visible", new BigUint64Array());
  try {
    const query = "ASK { ?s <https://example.org/p> ?x }";
    assert.throws(() => set.queryJson(query, "core", 1n << 64n), /exceeds its native range/);
    const { fields } = JSON.parse(set.queryJson(query, "core", (1n << 64n) - 1n));
    assert.equal(fields.result.value.fields.result.value.fields.value.value, true);
    const receipt = fields.evidence.value.fields;
    assert.equal(receipt.publication.value, files[0].publication);
    assert.equal(receipt.state.value, files[0].state);
    assert.ok(BigInt(receipt.requests.value) > 0n);
  } finally { set.free(); }
});
