// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
// Why not Rust: exercise ownership of the exact Wasm term arena through JavaScript.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import {
  GtsReadLimits, GtsSourceProbe, GtsSourceTerms, GtsStatementPattern, ready,
  selectGtsSourceIndex, selectGtsStatements,
} from "../index.mjs";

await ready();

test("GTS statement probes keep nested operands after the Wasm arena wrapper is freed", () => {
  const fixtures = new URL("../../../gts/tests/fixtures/v2/P5/", import.meta.url);
  const image = Uint8Array.from(readFileSync(new URL("source-index.all.bin", fixtures)));
  const { cases } = JSON.parse(readFileSync(new URL("source-index.json", fixtures), "utf8"));
  const vector = cases.find(entry => entry.label === "all-families");
  const frozen = vector.result.plans.find(plan => plan.item === 10 && plan.test[1] === 2);
  const [decision, first, count, locations, identifier, signer] = frozen.plan;
  const hex = value => Uint8Array.from(Buffer.from(value, "hex"));
  const [key, algorithm, publicKey] = vector.read.held_keys[0];
  const keyId = hex(key);
  const held = hex(publicKey);
  const limits = new GtsReadLimits(image.length, ...Array(10).fill(1 << 20));
  const terms = new GtsSourceTerms(limits);
  const encoder = new TextEncoder();
  const utf8 = value => encoder.encode(value);
  const datatype = terms.addIri(utf8("http://www.w3.org/2001/XMLSchema#integer"));
  const value = terms.addTyped(utf8("7"), datatype);
  const subject = terms.addIri(utf8("urn:s"));
  const predicate = terms.addIri(utf8("urn:p"));
  const triple = terms.addTriple(subject, predicate, value);
  const nested = GtsSourceProbe.statementComponent(terms, 2n, triple);
  const missing = GtsSourceProbe.statementComponent(terms, 2n, triple + 1n);
  const pattern = new GtsStatementPattern(terms, undefined, undefined, triple);
  assert.equal(terms.addIri(utf8("urn:late")), triple + 1n);
  terms.free();
  function select(probe) {
    const plan = selectGtsSourceIndex(
      image, utf8("example"), 0n, 9n, probe, limits, 65536n, BigInt(locations.length),
      keyId, Uint8Array.of(algorithm), held, Uint32Array.of(held.length), keyId,
    );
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
  try {
    assert.deepEqual(select(nested), {
      segment: 0n, position: 9n, family: 2,
      decision, firstFrame: BigInt(first), frameCount: BigInt(count),
      locations: BigUint64Array.from(locations.flat().map(value => BigInt(value))),
      indexId: hex(identifier[1]), signer: hex(signer[1]),
    });
    assert.deepEqual(select(missing), {
      segment: 0n, position: 9n, family: 2,
      decision: "scan", firstFrame: 0n, frameCount: 0n, locations: new BigUint64Array(),
      indexId: undefined, signer: undefined,
    });
    const binding = [0n, 2n, 0n, 0n, 0n, 0n];
    const annotation = [0n, 3n, 0n, BigInt(vector.result.annotation_count), 1n, 0n];
    for (const [includeHidden, rows] of [[false, binding], [true, [...binding, ...annotation]]]) {
      const statements = selectGtsStatements(
        image, utf8("example"), pattern, includeHidden, limits, 65536n, 16n,
        keyId, Uint8Array.of(algorithm), held, Uint32Array.of(held.length), keyId,
      );
      try {
        assert.equal(statements.examinedRows, 2n);
        assert.deepEqual(statements.rows, BigUint64Array.from(rows));
      } finally {
        statements.free();
      }
    }
  } finally {
    pattern.free();
    missing.free();
    nested.free();
    limits.free();
  }
});
