// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
// Why not Rust: verify byte ownership and the native error handle in the shipped JavaScript binding.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { Dataset, GtsReadLimits, ready } from "../index.mjs";
const fixture = name => readFileSync(new URL(`../../../gts/tests/fixtures/v2/P6/composite-honest.${name}`, import.meta.url));
const [head, key] = fixture("host.txt").toString().trim().split("\n"), [kid, , publicKey] = key.split(":");
const SIGNED = Uint8Array.from(fixture("bin")), HEAD = Uint8Array.from(Buffer.from(head, "hex")), KID = Buffer.from(kid, "hex"), PUBLIC = Buffer.from(publicKey, "hex");
await ready();
test("GTS dataset methods authenticate before publishing owned datasets", () => {
  const statement = "<https://example.org/s> <https://example.org/p> <https://example.org/o> .";
  const dataset = Dataset.parse(statement, "ntriples");
  const bytes = dataset.toGtsV2();
  dataset.free();
  assert.ok(bytes instanceof Uint8Array);
  const restored = Dataset.fromGts(bytes);
  try {
    assert.equal(restored.serialize("ntriples").trim(), statement);
  } finally {
    restored.free();
  }
  assert.throws(() => Dataset.fromGts(bytes.subarray(0, -1)), error => { assert.ok(error instanceof Error); try { assert.match(error.nativeCauseJson, /gts-v2-torn-tail/); assert.equal(error.nativeCause.json, error.nativeCauseJson); return true; } finally { error.nativeCause?.free(); } });
  const authenticated = Dataset.fromGtsAuthenticatedV1(SIGNED, KID, new Uint32Array([32]), new Uint8Array([2]), PUBLIC, new Uint32Array([PUBLIC.length]), "v1-all-trusted", HEAD, GtsReadLimits.defaults());
  assert.equal(authenticated.generation, 2);
  assert.deepEqual(Uint8Array.from({ length: 32 }, (_, index) => authenticated.observedHeadByte(index)), HEAD);
  assert.deepEqual([authenticated.signatures, authenticated.authenticatedSegments, authenticated.trustedKeysSupplied], [1, 1, 1]);
  const pinned = authenticated.intoDataset();
  assert.equal(pinned.size, 0);
  pinned.free();
  assert.throws(() => Dataset.fromGtsAuthenticatedV1(SIGNED, KID, new Uint32Array([32]), new Uint8Array([2]), PUBLIC, new Uint32Array([PUBLIC.length]), "v1-all-trusted", HEAD), /GtsReadLimits/); assert.throws(() => Dataset.fromGtsAuthenticatedV1(SIGNED, KID, new Uint32Array([32]), new Uint8Array([2]), PUBLIC, new Uint32Array([PUBLIC.length]), "v1-all-trusted", new Uint8Array(32), GtsReadLimits.defaults()), /differs from the caller-pinned head/);
});
