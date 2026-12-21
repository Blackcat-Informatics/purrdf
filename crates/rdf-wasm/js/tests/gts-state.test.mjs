// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
// Why not Rust: verify the package's typed arrays, full-width BigInt tokens and thrown callback values.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import { accessGtsState, GtsReadLimits, ready } from "../index.mjs";

await ready();

test("GTS state ranges preserve host pins, charges and custody failures", () => {
  const base = new URL("../../../gts/tests/golden/", import.meta.url);
  const file = Uint8Array.from(readFileSync(new URL("working-private.bin", base)));
  const pins = JSON.parse(readFileSync(new URL("working-private.json", base), "utf8"));
  const trusted = Object.fromEntries(Object.entries(pins).map(([key, value]) => [
    key, typeof value === "number" ? BigInt(value) : Uint8Array.from(Buffer.from(value, "hex")),
  ]));
  const policy = new GtsReadLimits(...Array(11).fill(1 << 24));
  const token = (1n << 63n) + 1n;
  const limits = Array(10).fill(1n << 24n);
  let verified = false, fail = false, held = false;
  const host = {
    authorize(decision, audience, identity, length, validator, kind, position) {
      for (const [key, value] of Object.entries({ decision, audience, identity, length, validator })) {
        assert.deepEqual(value, trusted[key]);
      }
      return kind === "page" && position === 0n;
    },
    fetch(identity, length, validator, offset, count) {
      assert.equal(typeof offset, "bigint");
      return { identity, length, validator, data: file.slice(Number(offset), Number(offset + count)) };
    },
    key(name) {
      assert.deepEqual(name, new Uint8Array(32).fill(32));
      return new Uint8Array(32).fill(48);
    },
    remaining() { return held ? 63n : 64n; },
    opening() { held = true; return token; },
    verified(value) { assert.equal(value, token); held = false; verified = true; },
    report() { if (fail && verified) throw "custody failure"; },
  };
  const page = budget => accessGtsState(file.subarray(0, 1562), trusted, host, "page", 0n, policy, budget);
  try {
    const first = page(limits);
    assert.equal(first.data[30], 46);
    first.data.fill(0);
    assert.equal(page(first.charges).data[30], 46);
    assert.ok(verified);
    verified = false;
    fail = true;
    assert.throws(() => page(limits), e => e.hostCause === "custody failure" && e.charges[0] > 1562n);
    for (const cause of [new Error("pins unavailable"), Object.freeze(new Error("pins unavailable"))]) {
      Object.defineProperty(trusted, "bank", { configurable: true, get() { throw cause; } });
      assert.throws(() => page(limits), e =>
        (Object.isFrozen(cause) ? e.hostCause === cause : e === cause) &&
        e.charges.length === limits.length && e.charges.every(n => n === 0n));
    }
  } finally {
    policy.free();
  }
});
