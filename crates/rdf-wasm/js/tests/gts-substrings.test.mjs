// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
// Why not Rust: exercise the actual wasm-bindgen BigInt, typed arrays and error transport.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import { GtsReadLimits, admitGtsSubstringRequests, probeGtsSubstrings, ready } from "../index.mjs";

await ready();

test("GTS substring batches preserve BigInt targets and typed host refusals", () => {
  const image = readFileSync(new URL("../../../gts/tests/fixtures/v2/P5/parity-base.bin", import.meta.url));
  const digest = Buffer.from("768d616e09d0ebde2228f7a5611507825fe8c0b8468dc65fbc7195129d8093bf", "hex");
  const missing = (1n << 64n) - 1n;
  const limits = GtsReadLimits.defaults();
  const none = new Uint8Array();
  const probe = (
    maxRequests, maxMatches, memberFlags = Uint8Array.of(0, 0),
    literalLimit = 5n, readLimits = limits, lengths = Uint32Array.of(4, 1),
  ) => probeGtsSubstrings(
    image, Uint8Array.of(65), BigUint64Array.of(0n, 0n, 0n, 38n, 2n, 0n, missing, 0n, 38n, 2n),
    memberFlags, Buffer.concat([digest, digest]), lengths,
    Uint8Array.of(98, 108, 111, 98, 70), readLimits, maxRequests, maxMatches, literalLimit,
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
      assert.equal(first.targetLength, 38n);
      assert.deepEqual(first.targetDigest, Uint8Array.from(digest));
      assert.deepEqual(first.matches, BigUint64Array.of(8n));
      assert.equal(first.coverage, "scanned");
      assert.equal(first.bodyBytes, 38n);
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
      "../../../gts/tests/fixtures/v2/P4/pack-compressed.one-frame.bin", import.meta.url,
    ));
    const memberDigest = Buffer.from("fd333553fcd5a9a21f2f02d8975a121d076261ab21681b642bd99ce82fb597ab", "hex");
    const members = probeGtsSubstrings(
      pack, Uint8Array.of(65), BigUint64Array.of(0n, 0n, 0n, 3n, 1n),
      Uint8Array.of(1), memberDigest, Uint32Array.of(3), Buffer.from("abc"),
      limits, 1n, 1n, 3n, none, none, none, new Uint32Array(), none,
    );
    try {
      assert.equal(members.length, 1);
      assert.equal(members[0].member, 0n);
      assert.equal(members[0].coverage, "scanned");
      assert.deepEqual(members[0].matches, BigUint64Array.of(0n));
    } finally {
      members.forEach(result => result.free());
    }
  } finally {
    limits.free();
  }
});
