// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
// Why not Rust: exercise the package's BigInt positions, byte admission and native error ownership.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import { GtsReadLimits, GtsSourceProbe, ready, selectGtsSourceIndex } from "../index.mjs";

await ready();

function snapshot(plan) {
  try {
    return {
      segment: plan.segment, position: plan.position, family: plan.family,
      decision: plan.decision, firstFrame: plan.firstFrame, frameCount: plan.frameCount,
      locations: plan.locations, indexId: plan.indexId, signer: plan.signer,
    };
  } finally {
    plan.free();
  }
}

test("GTS source plans preserve full-width coordinates and native read refusals", () => {
  const fixtures = new URL("../../../gts/tests/fixtures/v2/P5/", import.meta.url);
  const image = Uint8Array.from(readFileSync(new URL("source-index.all.bin", fixtures)));
  const { cases } = JSON.parse(readFileSync(new URL("source-index.json", fixtures), "utf8"));
  const vector = cases.find(entry => entry.label === "all-families");
  const hex = value => Uint8Array.from(Buffer.from(value, "hex"));
  const [key, algorithm, publicKey] = vector.read.held_keys[0];
  const keyId = hex(key);
  const held = hex(publicKey);
  const otherLimits = Array(10).fill(1 << 20);
  const imageLength = image.length;
  const exact = new GtsReadLimits(imageLength, ...otherLimits);
  const short = new GtsReadLimits(imageLength - 1, ...otherLimits);
  const audience = new TextEncoder().encode("example");
  const binding = vector.result.plans[0];
  const range = vector.result.plans.find(plan => plan.item === 14);
  const iri = GtsSourceProbe.bindingIri("urn:s");
  const signed = GtsSourceProbe.scalarRange("integer", 6n, 8n);
  const missing = (1n << 64n) - 1n;
  const upper = GtsSourceProbe.scalarRange("integer", missing, missing);
  const select = (probe, position, {
    data = image, limits = exact, segment = 0n, payload = 65536n,
    locations = 2n, trusted = keyId,
  } = {}) => snapshot(selectGtsSourceIndex(
    data, audience, segment, position, probe, limits, payload, locations,
    keyId, Uint8Array.of(algorithm), held, Uint32Array.of(held.length), trusted,
  ));

  Object.defineProperties(image, {
    length: { get() { throw new Error("the input length property cannot determine admission"); } },
    byteLength: { get() { throw new Error("the input byteLength property cannot determine admission"); } },
  });
  try {
    for (const [family, probe, frozen] of [[1, iri, binding], [6, signed, range]]) {
      const [decision, first, count, locations, indexId, signer] = frozen.plan;
      const position = BigInt(frozen.item - 1);
      const expected = {
        segment: 0n, position, family, decision, firstFrame: BigInt(first), frameCount: BigInt(count),
        locations: BigUint64Array.from(locations.flat().map(value => BigInt(value))),
        indexId: hex(indexId[1]), signer: hex(signer[1]),
      };
      assert.deepEqual(select(probe, position, { locations: BigInt(locations.length) }), expected);
      assert.deepEqual(select(probe, position, { trusted: new Uint8Array() }),
        { ...expected, decision: "order", signer: undefined });
    }
    const position = BigInt(range.item - 1);
    const scan = {
      segment: 0n, position, family: 6, decision: "scan", firstFrame: 0n, frameCount: 0n,
      locations: new BigUint64Array(), indexId: undefined, signer: undefined,
    };
    assert.deepEqual(select(signed, position, { locations: 0n }), scan);
    assert.deepEqual(select(signed, position, { payload: 0n }), scan);
    assert.deepEqual(select(signed, missing, { segment: missing }), { ...scan, segment: missing, position: missing });
    assert.throws(() => select(signed, missing + 1n), /exceeds its native range/);
    const beyond = select(upper, position);
    assert.equal(beyond.decision, "restrict");
    assert.deepEqual(beyond.locations, new BigUint64Array());

    assert.throws(() => select(signed, position, { limits: short }), error => {
      const cause = error.nativeCause;
      try {
        const native = JSON.parse(cause.json);
        assert.equal(native.code, "gts-read-limit");
        assert.equal(native.fields.resource.value.fields.resource.value, "encoded-input-bytes");
        assert.equal(BigInt(native.fields.required.value), BigInt(imageLength));
        assert.equal(BigInt(native.fields.limit.value), BigInt(imageLength - 1));
        return true;
      } finally {
        cause.free();
      }
    });
  } finally {
    upper.free(); signed.free(); iri.free(); short.free(); exact.free();
  }
});
