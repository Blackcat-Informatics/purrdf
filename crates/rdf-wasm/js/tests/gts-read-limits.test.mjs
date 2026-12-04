// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
// Why not Rust: JavaScript number coercion occurs only through the actual wasm-bindgen host boundary.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { Dataset, GtsReadLimits, ready } from "../index.mjs";
const fixture = name => readFileSync(new URL(`../../../gts/tests/fixtures/v2/P6/composite-honest.${name}`, import.meta.url));
const [head, key] = fixture("host.txt").toString().trim().split("\n"), [kid, , publicKey] = key.split(":");
const SIGNED = Uint8Array.from(fixture("bin")), HEAD = Uint8Array.from(Buffer.from(head, "hex")), KID = Buffer.from(kid, "hex"), PUBLIC = Buffer.from(publicKey, "hex");
await ready();
const limits = value => new GtsReadLimits(value, value, value, value, value, value, value, value, value, value, value);
const authenticate = readLimits => Dataset.fromGtsAuthenticatedV1(SIGNED, KID, new Uint32Array([32]), new Uint8Array([2]), PUBLIC, new Uint32Array([PUBLIC.length]), "v1-all-trusted", HEAD, readLimits);

test("authenticated GTS read limits reject lossy JS numbers beside the largest valid integer", () => {
  for (const invalid of [-1, 0.5, Number.NaN, Number.POSITIVE_INFINITY, 4_294_967_295, 4_294_967_296]) {
    assert.throws(() => limits(invalid), /finite nonnegative integers/);
  }
  for (const policy of [limits(4_294_967_294), GtsReadLimits.defaults()]) {
    const authenticated = authenticate(policy);
    authenticated.intoDataset().free();
    policy.free();
  }
});
