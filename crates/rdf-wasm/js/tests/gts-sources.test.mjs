// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
// Why not Rust: exercise the package's BigInt positions, byte admission and native error ownership.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import { GtsReadLimits, GtsSourceProbe, GtsSourceTerms, ready, selectGtsSourceIndex } from "../index.mjs";

await ready();

function snapshot(plan) {
  try {
    return {
      segment: plan.segment, position: plan.position, family: plan.family, decision: plan.decision,
      firstFrame: plan.firstFrame, frameCount: plan.frameCount, finding: plan.finding, reason: plan.reason,
      locations: plan.locations, indexId: plan.indexId, signer: plan.signer,
    };
  } finally { plan.free(); }
}

test("GTS source plans preserve full-width coordinates and native read refusals", () => {
  const fixtures = new URL("../../../gts/tests/fixtures/v2/P5/", import.meta.url);
  const image = Uint8Array.from(readFileSync(new URL("source-index.all.bin", fixtures)));
  const { cases } = JSON.parse(readFileSync(new URL("source-index.json", fixtures), "utf8"));
  const vector = cases.find(entry => entry.label === "all-families");
  const hex = value => Uint8Array.from(Buffer.from(value, "hex"));
  const [key, algorithm, publicKey] = vector.read.held_keys[0];
  const keyId = hex(key), held = hex(publicKey);
  const imageLength = image.length, otherLimits = Array(10).fill(1 << 20);
  const [exact, short] = [imageLength, imageLength - 1].map(n => new GtsReadLimits(n, ...otherLimits));
  const terms = new GtsSourceTerms(exact);
  const utf8 = text => new TextEncoder().encode(text), audience = utf8("example");
  const [s, p, r, a] = ["urn:s", "urn:p", "urn:r", "urn:a"].map(text => terms.addIri(utf8(text)));
  const literal = terms.addTyped(utf8("7"), terms.addIri(utf8("http://www.w3.org/2001/XMLSchema#integer")));
  const hide = GtsSourceProbe.hideLine(terms, "annotation", r, a, literal);
  const edges = GtsSourceProbe.adjacency(terms, "outgoing", p, s);
  const [aliases, unbound] = [s, 99n].map(term => GtsSourceProbe.definition(terms, term));
  const iri = GtsSourceProbe.bindingTerm(terms, s);
  terms.free();
  const signed = GtsSourceProbe.scalarRange("integer", 6n, 8n);
  const missing = (1n << 64n) - 1n;
  const upper = GtsSourceProbe.scalarRange("integer", missing, missing);
  const select = (probe, position, {
    data = image, limits = exact, segment = 0n, payload = 65536n,
    locations = 4n, trusted = keyId,
  } = {}) => snapshot(selectGtsSourceIndex(
    data, audience, segment, position, probe, limits, payload, locations,
    keyId, Uint8Array.of(algorithm), held, Uint32Array.of(held.length), trusted,
  ));

  Object.defineProperties(image, {
    length: { get() { throw new Error("the input length property cannot determine admission"); } },
    byteLength: { get() { throw new Error("the input byteLength property cannot determine admission"); } },
  });
  try {
    for (const [family, probe] of [[1, iri], [3, hide], [4, edges], [5, aliases], [6, signed]]) {
      const frozen = vector.result.plans.find(plan => plan.item === family + 8);
      const [decision, first, count, locations, indexId, signer] = frozen.plan;
      const position = BigInt(frozen.item - 1);
      const expected = {
        segment: 0n, position, family, decision, firstFrame: BigInt(first), frameCount: BigInt(count),
        locations: BigUint64Array.from(locations.flat().map(value => BigInt(value))),
        indexId: hex(indexId[1]), signer: hex(signer[1]), finding: undefined, reason: undefined,
      };
      assert.deepEqual(select(probe, position, { locations: BigInt(locations.length) }), expected);
      assert.deepEqual(select(probe, position, { trusted: new Uint8Array() }),
        { ...expected, decision: "order", signer: undefined });
    }
    const position = 13n;
    const scan = {
      segment: 0n, position, family: 6, decision: "scan", firstFrame: 0n, frameCount: 0n,
      locations: new BigUint64Array(), indexId: undefined, signer: undefined, finding: undefined, reason: undefined,
    };
    const data = Uint8Array.from(readFileSync(new URL("source-index.omitted.bin", fixtures)));
    assert.deepEqual(select(signed, position, { data }), { ...scan, finding: 18n, reason: 105n });
    assert.deepEqual(select(unbound, 12n, { data }), { ...scan, position: 12n, family: 5, finding: 18n, reason: 105n });
    for (const grant of [{ locations: 0n }, { payload: 0n }]) assert.deepEqual(select(signed, position, grant), scan);
    assert.deepEqual(select(signed, missing, { segment: missing }), { ...scan, segment: missing, position: missing });
    assert.throws(() => select(signed, missing + 1n), /exceeds its native range/);
    const beyond = select(upper, position);
    assert.deepEqual([beyond.decision, beyond.locations], ["restrict", new BigUint64Array()]);

    assert.throws(() => select(signed, position, { limits: short }), error => {
      const cause = error.nativeCause;
      try {
        const { code, fields } = JSON.parse(cause.json);
        assert.equal(code, "gts-read-limit");
        assert.equal(fields.resource.value.fields.resource.value, "encoded-input-bytes");
        assert.equal(BigInt(fields.required.value), BigInt(imageLength));
        assert.equal(BigInt(fields.limit.value), BigInt(imageLength - 1));
        return true;
      } finally { cause.free(); }
    });
  } finally {
    [upper, signed, iri, hide, edges, aliases, unbound, short, exact].forEach(value => value.free());
  }
});
