// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
// Why not Rust: exercise actual wasm-bindgen transfer admission and BigInt result ownership.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import { GtsReadLimits, ready, searchGtsJoinedSubstrings } from "../index.mjs";

await ready();

test("joined GTS substring columns preserve occurrence order across the WASM boundary", () => {
  const fixtures = new URL("../../../gts/tests/fixtures/v2/P5/", import.meta.url);
  const { cases } = JSON.parse(readFileSync(new URL("string-index.json", fixtures)));
  const vector = cases.find(candidate => candidate.label === "three-unit-join");
  const image = readFileSync(new URL(vector.input_file, fixtures));
  const literal = Buffer.from(vector.result.plans[0].literal_hex, "hex");
  const targets = vector.result.plans.map(({ plan }) => {
    const [position, member, [, digest], length] = plan[1];
    return { coordinates: [0n, BigInt(position), BigInt(member[1] ?? 0), BigInt(length)],
      member: Number(member[0] === 2), digest: Buffer.from(digest, "hex") };
  });
  const unavailable = { ...targets[0],
    coordinates: [0n, (1n << 64n) - 1n, ...targets[0].coordinates.slice(2)] };
  const ordered = [...targets, ...targets, ...targets.slice().reverse(), unavailable];
  const held = vector.read.held_keys;
  const publicKeys = held.map(([, , key]) => Buffer.from(key, "hex"));
  const signatureColumns = [
    Buffer.concat(held.map(([id]) => Buffer.from(id, "hex"))),
    Uint8Array.from(held, ([, algorithm]) => algorithm),
    Buffer.concat(publicKeys),
    Uint32Array.from(publicKeys, key => key.length),
    Buffer.concat(vector.read.trusted_keys.map(id => Buffer.from(id, "hex"))),
  ];
  const limits = GtsReadLimits.defaults();
  const search = (
    maxMatches = 2n,
    occurrenceCounts = Uint32Array.of(6, 3, 1),
    readLimits = limits,
    keys = signatureColumns,
  ) => searchGtsJoinedSubstrings(
    image, Buffer.from("collection"), BigUint64Array.from(ordered.flatMap(row => row.coordinates)),
    Uint8Array.from(ordered, row => row.member), Buffer.concat(ordered.map(row => row.digest)),
    occurrenceCounts, Uint32Array.of(literal.length, literal.length, literal.length),
    Buffer.concat([literal, literal, literal]), readLimits, 3n, maxMatches,
    BigInt(literal.length * 3), ...keys,
  );
  try {
    const results = search();
    let ownedOffsets;
    try {
      assert.deepEqual(results.map(result => result.coverage), ["scanned", "scanned", "incomplete"]);
      assert.deepEqual(results.map(result => result.bodyBytes), [6n, 3n, 0n]);
      assert.deepEqual(results.map(result => result.matches), [[0n, 3n], [], []]);
      ownedOffsets = results[0].matches;
    } finally {
      results.forEach(result => result.free());
    }
    assert.deepEqual(ownedOffsets, [0n, 3n]);
    assert.throws(() => search(1n), { code: "gts-substring-match-limit" });

    const shortItemsLimit = new GtsReadLimits(image.length, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0);
    const priorSet = Object.getOwnPropertyDescriptor(BigUint64Array.prototype, "set");
    Object.defineProperty(BigUint64Array.prototype, "set", {
      configurable: true,
      value() { assert.fail("the package copied coordinates before admission"); },
    });
    try {
      assert.throws(() => search(2n, undefined, shortItemsLimit), {
        code: "gts-substring-occurrence-limit",
      });
      assert.throws(() => search(2n, Uint32Array.of(6, 2, 1)), /leave unused target rows/);
      assert.throws(() => search(2n, Uint32Array.of(6, 4, 1)), /exceed the target rows/);
      const [heldIds, algorithms, publicKeyBytes, lengths, trustedIds] = signatureColumns;
      assert.throws(
        () => search(2n, undefined, limits, [
          heldIds.subarray(1), algorithms, publicKeyBytes, lengths, trustedIds,
        ]),
        /held key columns disagree in length/,
      );
      assert.throws(
        () => search(2n, undefined, limits, [
          heldIds, algorithms, publicKeyBytes.subarray(0, -1), lengths, trustedIds,
        ]),
        /public key lengths exceed the key bytes/,
      );
    } finally {
      shortItemsLimit.free();
      if (priorSet) {
        Object.defineProperty(BigUint64Array.prototype, "set", priorSet);
      } else {
        delete BigUint64Array.prototype.set;
      }
    }
  } finally {
    limits.free();
  }
});
