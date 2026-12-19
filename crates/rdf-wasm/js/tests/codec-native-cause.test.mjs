// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
// Why not Rust: the thrown JavaScript error and its nativeCause properties are
// observed through the shipped wasm-bindgen package on a real wasm host.

import { test } from "node:test";
import assert from "node:assert/strict";

import { Dataset, ready } from "../index.mjs";

await ready();

// A codec refusal carries the original IRI error's typed fields across the wasm
// boundary, and a usable base parses the same document.
test("an unusable base IRI exposes the native IRI error's fields", () => {
  assert.throws(() => Dataset.parse("", "turtle", "not an iri"), (error) => {
    const native = JSON.parse(error.nativeCauseJson);
    assert.ok(native.code.startsWith("iri"), native.code);
    assert.ok(native.fields && Object.keys(native.fields).length > 0);
    error.nativeCause?.free?.();
    return true;
  });
  assert.ok(Dataset.parse("", "turtle", "https://example.org/base"));
});
