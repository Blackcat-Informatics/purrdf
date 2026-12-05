// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
// Why not Rust: The packaged asynchronous Wasm binding must receive and report
// the opt-in ceiling through its real JavaScript host object and JSPI runner.

import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { test } from "node:test";
import { Dataset, QueryEngine, ready } from "../index.mjs";

await ready();

test("source-bound OWL chase admits through the packaged host route", async () => {
  const input = await readFile(new URL("../../../purrdf/tests/fixtures/source-bound-combined.ttl", import.meta.url), "utf8");
  const dataset = Dataset.parse(input, "turtle");
  const engine = new QueryEngine();
  const query = "PREFIX ex: <https://example.org/chase/> ASK { ex:start ex:edge _:w . _:w a ex:B }";
  const ask = (options) => engine.queryEntailmentGovernedAsync(dataset, query, "owl-direct", options);
  try {
    const plain = await ask({ fuel: 10_000_000 });
    assert.match(plain.report, /^termination none$/m);
    await assert.rejects(ask({ maxChaseAnalysisWork: 0 }), (error) => {
      assert.match(error.nativeCauseJson, /"chase-analysis-work"/);
      return true;
    });
    const certified = await ask({ maxChaseAnalysisWork: 1_000_000n, fuel: 10_000_000 });
    assert.equal(certified.phase, "answered");
    assert.equal(certified.outcome.result.boolean, true);
    assert.match(certified.report, /^termination restricted-jointly-acyclic law 1$/m);
    await assert.rejects(
      engine.queryEntailmentGovernedAsync(dataset, query, "rdfs", { maxChaseAnalysisWork: 1 }),
      /maxChaseAnalysisWork requires the owl-direct regime/,
    );
  } finally {
    engine.free();
    dataset.free();
  }
});
