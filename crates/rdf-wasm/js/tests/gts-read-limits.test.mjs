// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
// Why not Rust: JavaScript number coercion occurs only through the actual wasm-bindgen host boundary.

import assert from "node:assert/strict";
import { test } from "node:test";
import { GtsReadLimits, ready } from "../index.mjs";

await ready();

const limits = first => new GtsReadLimits(first, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0);

test("authenticated GTS read limits reject lossy JS numbers beside the largest valid integer", () => {
  for (const invalid of [-1, 0.5, Number.NaN, Number.POSITIVE_INFINITY, 4_294_967_296]) {
    assert.throws(() => limits(invalid), /finite nonnegative integers/);
  }
  const boundary = limits(4_294_967_295);
  boundary.free();
  const defaults = GtsReadLimits.defaults();
  defaults.free();
});
