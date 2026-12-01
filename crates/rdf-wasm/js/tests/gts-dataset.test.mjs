// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
// Why not Rust: verify byte ownership and the native error handle in the shipped JavaScript binding.

import assert from "node:assert/strict";
import { test } from "node:test";
import { Dataset, GtsReadLimits, ready } from "../index.mjs";

await ready();

const SIGNED = Uint8Array.from(Buffer.from("87010201018101810181018b0209f5f4825820aed9c3796c4d24e1e9f62276ec6d12f473f7b556d4ce8c7722eb5bc91f69a511810118195820bf7c77ab6065e6df5cac5256b37a5f0b2072d6265d76819adbd25a4315a76af18101581961757468656e7469636174656420524446206361727269657258206a677f9e0065b7d4e626c5851133cbc4d2f1861ac7d5da1c0f4117a53c8163cf808b020ef4f482015820f733a13df0147a3b287b67766b9bffd703ffe388bdb11a51928507e429d677710058203509b2354ccb23077193aa8d11f579a6d31f8490068cb9663d801d4492379251810140582073a855b48ee9eceedb836f2f507ac31741bc9ffe8a795eeb36822a77d63b97908183015820d519e4273f46432028dcc1e5368194b2928c393f3ea5e9bea846df682976440f584072a5c12bf3715c6df5e3fb71f618335f8505beccaa95caac330e992e91a7c409fc63ddfc376072a72340c5e5b5c82957f9e7174f605461a3386b9eed94712305", "hex"));
const HEAD = Uint8Array.from(Buffer.from("73a855b48ee9eceedb836f2f507ac31741bc9ffe8a795eeb36822a77d63b9790", "hex")), KID = Uint8Array.from(Buffer.from("d519e4273f46432028dcc1e5368194b2928c393f3ea5e9bea846df682976440f", "hex")), PUBLIC = Uint8Array.from(Buffer.from("a6d2455ea3a5771aba9fcb037924114c92f9f325049f6b4269e739d9048bb869", "hex"));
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
  const authenticated = Dataset.fromGtsAuthenticatedV1(SIGNED, KID, new Uint32Array([32]), new Uint8Array([1]), PUBLIC, new Uint32Array([32]), "v1-all-trusted", HEAD, GtsReadLimits.defaults());
  assert.equal(authenticated.generation, 2);
  assert.deepEqual(Uint8Array.from({ length: 32 }, (_, index) => authenticated.observedHeadByte(index)), HEAD);
  assert.deepEqual([authenticated.signatures, authenticated.authenticatedSegments, authenticated.trustedKeysSupplied], [1, 1, 1]);
  const pinned = authenticated.intoDataset();
  assert.equal(pinned.size, 0);
  pinned.free();
  assert.throws(() => Dataset.fromGtsAuthenticatedV1(SIGNED, KID, new Uint32Array([32]), new Uint8Array([1]), PUBLIC, new Uint32Array([32]), "v1-all-trusted", HEAD), /GtsReadLimits/); assert.throws(() => Dataset.fromGtsAuthenticatedV1(SIGNED, KID, new Uint32Array([32]), new Uint8Array([1]), PUBLIC, new Uint32Array([32]), "v1-all-trusted", new Uint8Array(32), GtsReadLimits.defaults()), /differs from the caller-pinned head/);
});
