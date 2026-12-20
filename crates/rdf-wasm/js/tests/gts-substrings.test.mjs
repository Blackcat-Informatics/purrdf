// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
// Why not Rust: exercise the actual wasm-bindgen BigInt, typed arrays and error transport.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import { GtsReadLimits, admitGtsSubstringRequests, probeGtsSubstrings, ready } from "../index.mjs";

await ready();

test("GTS substring batches preserve BigInt targets and typed host refusals", () => {
  const image = readFileSync(new URL("../../../gts/tests/fixtures/v2/P5/string-index.plain.bin", import.meta.url));
  const digest = Buffer.from("b3d46473fbcf78c0d340cdefceeede369f94c1e7eece75f28eb09a337880c3a3", "hex");
  const missing = (1n << 64n) - 1n;
  const limits = GtsReadLimits.defaults();
  const none = new Uint8Array();
  const probe = (
    maxRequests, maxMatches, memberFlags = Uint8Array.of(0, 0),
    literalLimit = 5n, readLimits = limits, lengths = Uint32Array.of(3, 2),
  ) => probeGtsSubstrings(
    image, Uint8Array.of(65), BigUint64Array.of(0n, 0n, 0n, 5n, 2n, 0n, missing, 0n, 5n, 2n),
    memberFlags, Buffer.concat([digest, digest]), lengths,
    Uint8Array.of(121, 97, 107, 70, 70), readLimits, maxRequests, maxMatches, literalLimit,
    none, none, none, new Uint32Array(), none,
  );
  try {
    const results = probe(2n, 1n);
    try {
      const [first, second] = results;
      assert.equal(results.length, 2);
      assert.equal(first.segment, 0n);
      assert.equal(first.position, 0n);
      assert.equal(first.member, undefined);
      assert.equal(first.targetLength, 5n);
      assert.deepEqual(first.targetDigest, Uint8Array.from(digest));
      assert.deepEqual(first.matches, BigUint64Array.of(2n));
      assert.equal(first.coverage, "scanned");
      assert.equal(first.bodyBytes, 5n);
      assert.equal(second.position, missing);
      assert.equal(second.coverage, "incomplete");
      assert.equal(second.indexId, undefined);
      assert.equal(second.signer, undefined);
    } finally {
      results.forEach(result => result.free());
    }
    assert.throws(() => probe(2n, 0n), error => (
      error instanceof Error && error.code === "gts-substring-match-limit"
    ));
    admitGtsSubstringRequests(10n, 2n, 64n, 2n, 2n, 0n, BigInt(image.length), 5n, limits, 5n);
    assert.throws(
      () => admitGtsSubstringRequests(
        (1n << 64n) + 10n, 2n, 64n, 2n, 2n, 0n, BigInt(image.length), 5n, limits, 5n,
      ),
      /request column length exceeds the unsigned 64-bit range/,
    );
    const priorSet = Object.getOwnPropertyDescriptor(BigUint64Array.prototype, "set");
    const shortImageLimit = new GtsReadLimits(image.length - 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0);
    Object.defineProperty(BigUint64Array.prototype, "set", {
      configurable: true,
      value() { assert.fail("request coordinates copied before count admission"); },
    });
    try {
      assert.throws(() => probe(1n, 0n, Uint8Array.of(2, 0)), error => (
        error instanceof Error && error.code === "gts-substring-request-limit"
      ));
      assert.throws(() => probe(2n, 1n, undefined, 4n), /literal bytes exceed maxLiteralBytes/);
      assert.throws(() => probe(2n, 1n, undefined, 5n, shortImageLimit), error => (
        error instanceof Error && error.code === "rdf-ir-gts-read-limit"
      ));
      assert.throws(
        () => probe(2n, 1n, undefined, 5n, limits, Uint32Array.of(4, 0)),
        /literal lengths leave unused bytes/,
      );
    } finally {
      shortImageLimit.free();
      if (priorSet) {
        Object.defineProperty(BigUint64Array.prototype, "set", priorSet);
      } else {
        delete BigUint64Array.prototype.set;
      }
    }

    const pack = readFileSync(new URL(
      "../../../gts/tests/fixtures/v2/P5/string-index.members.bin", import.meta.url,
    ));
    const members = probeGtsSubstrings(
      pack, Uint8Array.of(65), BigUint64Array.of(0n, 2n, 1n, 5n, 1n),
      Uint8Array.of(1), digest, Uint32Array.of(3), Buffer.from("yak"),
      limits, 1n, 1n, 3n, none, none, none, new Uint32Array(), none,
    );
    try {
      assert.equal(members.length, 1);
      assert.equal(members[0].member, 1n);
      assert.equal(members[0].coverage, "scanned");
      assert.deepEqual(members[0].matches, BigUint64Array.of(2n));
    } finally {
      members.forEach(result => result.free());
    }
  } finally {
    limits.free();
  }
});
