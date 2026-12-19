// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
// Why not Rust: checks the native cause fields carried by the errors the built wasm package throws for lossy JavaScript host values

// A refused host value reaches native Rust only through the JavaScript
// boundary, so the structured fields of its native cause are read from the
// error the packaged `FixedState` throws.

import { test } from "node:test";
import assert from "node:assert/strict";

import { ready, FixedState } from "../index.mjs";

await ready();

const DECLARATION = JSON.stringify({
  size: 18,
  fields: [
    { id: 1, name: "total", type: "unsigned", bits: 64, bit_offset: 0 },
    { id: 2, name: "delta", type: "signed", bits: 64, bit_offset: 64 },
    { id: 3, name: "exposure", type: "unsigned", bits: 16, bit_offset: 128 },
  ],
});

test("a refused host value keeps its structured fields in the native cause", () => {
  const state = new FixedState(DECLARATION);
  const causeOf = (action) => {
    let thrown;
    assert.throws(action, (error) => {
      thrown = error;
      return error instanceof Error;
    });
    return JSON.parse(thrown.nativeCauseJson);
  };

  const integer = causeOf(() => state.setUnsigned(1, 0, 2n ** 64n));
  assert.equal(integer.code, "purrdf-wasm-fixed-state-host-value");
  assert.equal(integer.fields.argument.value, "value");
  assert.equal(integer.fields.bits.value, "64");
  assert.equal(integer.fields.type.value, "bigint");
  assert.equal(integer.fields.value.value, String(2n ** 64n));

  const identifier = causeOf(() => state.setUnsigned(2 ** 32, 0, 1n));
  assert.equal(identifier.code, "purrdf-wasm-fixed-state-host-value");
  assert.equal(identifier.fields.argument.value, "field");
  assert.equal(identifier.fields.bits.value, "32");
  assert.equal(identifier.fields.value.value, String(2 ** 32));

  const kind = causeOf(() => state.getSigned(1, 0));
  assert.equal(kind.code, "layout-kind-mismatch");
  assert.equal(kind.fields.expected.value, "signed");

  // The neighbouring valid reads cross the boundary without a cause.
  assert.equal(state.getUnsigned(1, 0), 0n);
  assert.equal(state.getSigned(2, 0), 0n);
});
