// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
// Why not Rust: verify the flat key-table marshaling of the shipped JavaScript binding.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { selectGtsSummaries, ready } from "../index.mjs";

const vectors = new URL("../../../gts/tests/fixtures/v2/P5/", import.meta.url);
const bytes = name => Uint8Array.from(readFileSync(new URL(name, vectors)));
const hex = text => Uint8Array.from(Buffer.from(text, "hex"));
const document = JSON.parse(readFileSync(new URL("segment-summary.json", vectors), "utf8"));
const none = new Uint8Array(0);
await ready();

function select(file, selection, read, operands) {
  const held = (read.held_keys ?? []).map(([id, algorithm, key]) => [hex(id), algorithm, hex(key)]);
  const join = parts => Uint8Array.from(parts.flatMap(part => [...part]));
  const [test, text, low, high] = selection.kind === 1
    ? ["range", selection.test[0], String(selection.test[1][1]), String(selection.test[2][1])]
    : ["iri", selection.test[1], "", ""];
  return selectGtsSummaries(
    file, ...(operands ?? [test, text, "", "unsigned", low, high, none, 0n]),
    join(held.map(([id]) => id)), Uint8Array.from(held.map(([, algorithm]) => algorithm)),
    join(held.map(([, , key]) => key)), Uint32Array.from(held.map(([, , key]) => key.length)),
    join((read.trusted_keys ?? []).map(hex)),
  );
}

test("selectGtsSummaries follows the frozen plans and refuses unreadable input", () => {
  const cases = document.cases.filter(item => item.selection);
  assert.equal(cases.length, 6);
  for (const item of cases) {
    const [exclude, first, count, kind, id, signer] = item.result.plan;
    const [plan] = select(bytes(item.input_file), item.selection, item.read);
    try {
      assert.equal(plan.segment, 0n, item.label);
      assert.deepEqual(
        [plan.exclude, plan.firstFrame, plan.frameCount, plan.kind],
        [exclude, BigInt(first), BigInt(count), BigInt(kind)],
        item.label,
      );
      assert.equal(plan.summaryId && Buffer.from(plan.summaryId).toString("hex"), id[1], item.label);
      assert.equal(plan.signer ? Buffer.from(plan.signer).toString("hex") : undefined, signer[1], item.label);
    } finally {
      plan.free();
    }
  }
  const attested = cases.find(item => item.label === "attested");
  const mixed = Buffer.concat([bytes(attested.input_file), bytes("segment-summary.true.bin")]);
  const plans = select(mixed, attested.selection, attested.read);
  try {
    assert.deepEqual(plans.map(plan => [plan.segment, plan.firstFrame, plan.exclude]), [
      [0n, 1n, true], [1n, 1n, false],
    ]);
  } finally {
    plans.forEach(plan => plan.free());
  }
  const signed = bytes(attested.input_file);
  const invalidRange = ["range", "urn:p", "", "float", "8", "9", none, 0n];
  for (const operands of [
    invalidRange,
    ["range", "urn:p", "", "unsigned", "invalid", "9", none, 0n],
    ["range", "urn:p", "", "unsigned", "9", "8", none, 0n],
    ["literal", "7", "urn:datatype", "unsupported", "", "", none, 0n],
    ["triple", "", "", "", "", "", new Uint8Array(95), 0n],
    ["blank", "", "", "", "", "", Uint8Array.of(122), 1n << 64n],
  ]) {
    const scans = select(mixed, attested.selection, attested.read, operands);
    try {
      assert.deepEqual(scans.map(plan => [
        plan.segment, plan.exclude, plan.firstFrame, plan.frameCount, plan.kind,
        plan.summaryId, plan.signer,
      ]), [
        [0n, false, 0n, 0n, 0n, undefined, undefined],
        [1n, false, 0n, 0n, 0n, undefined, undefined],
      ]);
    } finally {
      scans.forEach(plan => plan.free());
    }
  }
  for (const operands of [
    ["literal", "7", "urn:datatype", "typed", "", "", none, 0n],
    ["triple", "", "", "", "", "", new Uint8Array(96), 0n],
    ["blank", "", "", "", "", "", Uint8Array.of(122), 0n],
  ]) {
    const [plan] = select(signed, attested.selection, attested.read, operands);
    try {
      assert.equal(plan.kind, 2n);
    } finally {
      plan.free();
    }
  }
  assert.throws(() => select(none, cases[0].selection, {}), error => {
    try {
      assert.match(error.message, /byte 0: Empty/);
      const cause = JSON.parse(error.nativeCauseJson);
      assert.equal(cause.code, "gts-v2-read-error");
      assert.deepEqual(cause.fields.offset, { kind: "byte-count", value: "0" });
      assert.equal(cause.fields.failure.value.code, "gts-v2-read-empty");
      return true;
    } finally {
      error.nativeCause?.free();
    }
  });
  assert.throws(() => select(none, attested.selection, {}, invalidRange), /byte 0: Empty/);
  assert.throws(
    () => selectGtsSummaries(bytes("segment-summary.true.bin"), "iri", "urn:z", "", "", "", "", none, 0n, new Uint8Array(31), none, none, new Uint32Array(0), none),
    /held key columns disagree/,
  );
});
