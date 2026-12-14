// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
// Why not Rust: checks the BigInt and number values a JavaScript caller hands the built wasm package and the coded errors it throws back

// The fixed state host boundary. Native Rust owns layout validation, masked
// writes and every refusal; this case checks only that 64-bit values cross
// wasm-bindgen exactly as BigInt, that lossy host values are refused with
// their code, and that a refused write leaves the image bytes unchanged.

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

function refused(state, action, code) {
  const before = state.bytes();
  assert.throws(action, (error) => error instanceof Error && error.code === code);
  assert.deepEqual(state.bytes(), before);
}

test("fixed state 64-bit fields cross the host boundary exactly as BigInt", () => {
  const state = new FixedState(DECLARATION);
  assert.match(state.layoutPin, /^[0-9a-f]{64}$/);

  const top = 2n ** 64n - 1n;
  state.setUnsigned(1n, 0n, top);
  assert.equal(state.getUnsigned(1, 0), top);
  assert.deepEqual([...state.bytes().subarray(0, 8)], Array(8).fill(0xff));
  refused(state, () => state.setUnsigned(1, 0, 2n ** 64n), "purrdf-wasm-fixed-state-host-value");
  refused(state, () => state.setUnsigned(1, 0, 2 ** 53), "purrdf-wasm-fixed-state-host-value");
  refused(state, () => state.setUnsigned(1, 0, -1n), "purrdf-wasm-fixed-state-host-value");
  state.setUnsigned(1, 0, 2 ** 53 - 1);
  assert.equal(state.getUnsigned(1, 0), 2n ** 53n - 1n);

  const bottom = -(2n ** 63n);
  state.setSigned(2, 0, bottom);
  assert.equal(state.getSigned(2, 0), bottom);
  refused(state, () => state.setSigned(2, 0, bottom - 1n), "purrdf-wasm-fixed-state-host-value");

  state.setUnsigned(3, 0, 65535n);
  assert.equal(state.getUnsigned(3, 0), 65535n);
  refused(state, () => state.setUnsigned(3, 0, 65536n), "layout-value-overflow");
  refused(state, () => state.setUnsigned(3, 1, 1n), "layout-index-out-of-range");
  refused(state, () => state.setUnsigned(3, 0.5, 1n), "purrdf-wasm-fixed-state-host-value");
  refused(state, () => state.setSigned(3, 0, 1n), "layout-kind-mismatch");
  assert.throws(
    () => new FixedState(JSON.stringify({ size: 1, fields: [{ id: 1, name: "x", type: "unsigned", bits: 16, bit_offset: 0 }] })),
    (error) => error.code === "layout-out-of-bounds",
  );
});
