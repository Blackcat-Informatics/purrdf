// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
// Why not Rust: exercise the packaged wasm-bindgen column admission and decision projection.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import { GtsReadLimits, probeGtsSubstringPlans, ready } from "../index.mjs";

await ready();

const fixtures = new URL("../../../gts/tests/fixtures/v2/P5/", import.meta.url);
const readFixture = name => JSON.parse(readFileSync(new URL(name, fixtures)));

function wireDecision(plan) {
  assert.equal(plan.segment, 0n);
  const optDigest = value => value === undefined ? [1] : [2, Buffer.from(value).toString("hex")];
  return [
    plan.decision,
    [
      Number(plan.position),
      plan.member === undefined ? [1] : [2, Number(plan.member)],
      [1, Buffer.from(plan.targetDigest).toString("hex")],
      Number(plan.targetLength),
    ],
    optDigest(plan.indexId),
    optDigest(plan.signer),
  ];
}

test("GTS substring plans enforce the frozen encoded decision grant through WASM", () => {
  const { cases } = readFixture("collection-search.json");
  const exact = cases.find(row => row.label === "ordered-repeat");
  const short = cases.find(row => row.label === "short-output");
  const source = readFixture("string-index.json").cases.find(row => row.label === exact.input.source_case);
  const image = readFileSync(new URL(source.input_file, fixtures));
  const sourcePlans = source.result.plans.map(({ plan }) => plan[1]);
  const held = source.read.held_keys;
  const publicKeys = held.map(([, , key]) => Buffer.from(key, "hex"));
  const limits = GtsReadLimits.defaults();
  const probe = (input, readLimits = limits) => {
    const ordered = input.positions.map(position => sourcePlans.find(row => row[0] === position));
    const literal = Buffer.from(input.literal_hex, "hex");
    return probeGtsSubstringPlans(
      image, Buffer.from("collection"),
      BigUint64Array.from(ordered.flatMap(([position, member, , length]) => [
        0n, BigInt(position), BigInt(member[1] ?? 0), BigInt(length), BigInt(input.probe_limit),
      ])),
      Uint8Array.from(ordered, ([, member]) => Number(member[0] === 2)),
      Buffer.concat(ordered.map(([, , [, digest]]) => Buffer.from(digest, "hex"))),
      literal, readLimits, BigInt(input.output_limit), BigInt(literal.length),
      Buffer.concat(held.map(([id]) => Buffer.from(id, "hex"))),
      Uint8Array.from(held, ([, algorithm]) => algorithm), Buffer.concat(publicKeys),
      Uint32Array.from(publicKeys, key => key.length),
      Buffer.concat(source.read.trusted_keys.map(id => Buffer.from(id, "hex"))),
    );
  };
  try {
    const plans = probe(exact.input);
    try {
      assert.deepEqual(plans.map(wireDecision), exact.result.plans.map(({ plan }) => plan));
    } finally {
      plans.forEach(plan => plan.free());
    }
    assert.equal(short.result.returned_plans, 0);
    assert.throws(() => probe(short.input), { code: "gts-substring-plan-limit" });

    const shortItemsLimit = new GtsReadLimits(image.length, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0);
    const priorSet = Object.getOwnPropertyDescriptor(BigUint64Array.prototype, "set");
    Object.defineProperty(BigUint64Array.prototype, "set", {
      configurable: true,
      value() { assert.fail("the package copied probe coordinates before item admission"); },
    });
    try {
      assert.throws(() => probe(exact.input, shortItemsLimit), { code: "gts-substring-plan-limit" });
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
