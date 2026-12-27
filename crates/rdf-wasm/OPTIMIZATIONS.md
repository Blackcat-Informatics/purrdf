<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing `purrdf-wasm`

`purrdf-wasm` is the `wasm32` in-memory engine behind the npm package
`@blackcatinformatics/purrdf`. See the [README](./README.md) for the API and the
[package README](./js/README.md) for the JavaScript contracts. The sections below
cover what the build does for a caller and how a caller shapes use of it.

## Automatic

- **Graph formats.** Default format selection stops at the first named
  graph, including graphs on reifiers and annotations. Explicit rejection
  of a single-graph syntax collects all distinct graph terms for inspection.

- `queryGtsAttachments` checks the image and literal against their
  transfer ceilings before each copy. Disable indexing to omit the
  relation lookup arrays and scan every selected body. Statement
  and dictionary probes share their source term arenas. The result
  includes physical coordinates for the declared statement,
  dictionary and stored value predicates.

- `GtsShardInputs.add` captures the two byte views and checks their
  combined size before copying into the final buffers. Certification
  consumes the inputs. Reuse `GtsShardSet` to avoid repeating it.
  A range callback on `queryEvidenceJson` crosses into JavaScript for
  each uncached member read. It receives a copy of the publication pin.
  The engine copies responses only after checking their exact lengths.
- The wasm artifact is built with WebAssembly SIMD (`+simd128`), so byte scanning in
  the parsers runs through the SIMD backend with no call-site action. The runtime
  must support wasm SIMD.
- The engine is the same Rust engine as the native crates: fixed-key hashing, interned
  terms and the same deterministic serializers. Output bytes do not depend on iteration
  order.
- `Dataset.parse(input, format, ...)` and `Sink` intern terms once. `Sink` declares a
  leaf value once and reuses its protocol id for every later quad that repeats it.
- `Dataset.snapshot()` and every query read a frozen snapshot of the dataset, so a
  query needs no caller-side copy.
- Each synchronous call runs to completion inside one wasm call. The asynchronous
  twins run the same evaluator as a job on a stack region the size of the module's
  own shadow stack, so no option sizes it.

## Opt-in

- **Reuse a `QueryEngine`.** A `QueryEngine` keeps the native plan cache alive across
  calls. The report-only bench `benches/query_engine_reuse.rs` compares one reused
  engine against a fresh engine per call.

  ```js
  const engine = new QueryEngine();
  for (const q of queries) engine.select(dataset, q);
  ```

- **Governed evaluation** bounds work and memory: `engine.queryGoverned(dataset, sparql,
  { fuel, deadlineMs, maxAnswers, maxIntermediateCells, maxScratchBytes })`. A tripped
  governor is an outcome, not an exception. `noCeiling: true` removes resource ceilings
  and accounting explicitly. Governor options passed to an ungoverned call throw.
- **Asynchronous twins** (`queryAsync`, `queryGovernedAsync`, ...) yield to the event
  loop and need JSPI (`hasAsyncQueries()` reports it). `configureAsync({
  maxConcurrentJobs })` bounds the jobs in flight, and `signal: AbortSignal` cancels
  one.
- **Regex law.** `xpathRegex` selects `"xpath-2.0-2010-12-14"` or
  `"xpath-3.1-2017-03-21"`. The package README does not state a performance
  difference between them; choose by semantics.
- **Receipt binding.** `dataset.contentIdentity()` computes a digest of every row on
  the call; no query computes it.
- **Empty-graph policy.** `new Dataset(false)` or `Dataset.parse(input, format, base,
  false)` selects row-driven graph existence instead of remembering empty graphs.

## Maximum throughput

- Instantiate once with `await ready()` and keep the module alive.
- Parse a whole document with `Dataset.parse` instead of pushing quads one at a time
  across the JS boundary; each `Sink.push` crosses the boundary once per quad.
- Keep one `QueryEngine` and one `Dataset`, and issue many queries against them.
- Prefer `queryRaw` when the caller needs a wire-format document, because it
  serializes in Rust and returns the document, where `select` builds typed objects.
- The bundled parse bench (`js/bench/parse.bench.mjs`) drives `Dataset.parse(corpus,
  "ntriples")` over a generated N-Triples corpus; use it to measure your own host.
- The package documents no shared-memory parallelism. Parallelism means several
  instances, for example in workers, each holding its own data.

## Minimum memory

- Call `free()` on wasm-bindgen handles (`Dataset`, `QueryEngine`, results) when done;
  the JavaScript garbage collector does not size wasm linear memory down.
- A `snapshot()` is an independent dataset with an identity of its own. It shares
  the frozen content until either dataset changes; after a change, holding the
  snapshot retains the old content beside the new. Drop snapshots that are not
  needed.
- Use `maxAnswers`, `maxIntermediateCells` and `maxScratchBytes` to cap a query's
  answer sequence, largest intermediate bag and scratch arena.
- `yamlSourceExport` copies the source bytes into the bridge and checks the selected
  source-byte ceiling before copying; bridge copies, host buffers and dataset
  snapshots are separate and are not bounded by one combined ceiling.
- The engine is in-memory only; there is no persistent store on this target.

## Trade-offs

A reused engine keeps its plan cache resident, which costs memory to save planning
time. Governors add accounting to every charged step; `noCeiling: true` removes that
accounting where the caller trusts the query. The asynchronous lane adds yield and
suspension points, so it is for federation and cooperative scheduling, not for the
shortest synchronous latency. A snapshot trades memory for isolation from later
changes.

The benches `benches/query_engine_reuse.rs` and `js/bench/parse.bench.mjs` are
report-only. `parse.bench.mjs` reads `BENCH_TRIPLES`, `BENCH_ITERS` and
`BENCH_WARMUP`; its run time and memory grow with the triple count.

## Fixed state declarations

The model decoder reads record, dictionary and reserved range declarations
directly into layout specifications. Compilation moves unit strings and
table payloads into their destinations and reserves both field vectors
using the decoded count.

## Model boundaries

Visual options and asynchronous query settings use the shared JSON record
reader. Fixed state declarations use the model mapping. Refusals keep the
operand and native cause through inspection. Integer values outside the
exact JavaScript number range cross the diagnostic boundary as decimal text.
