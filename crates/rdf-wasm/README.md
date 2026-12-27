<!--
SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
-->

# purrdf (wasm) — RDF 1.2 in the browser & Node, the RDF/JS way

`purrdf` is a `wasm32`, **in-memory** RDF 1.2 engine compiled from the
[`purrdf`](../purrdf) umbrella crate and surfaced to JavaScript/TypeScript through the
[RDF/JS](https://rdf.js.org/) community spec (`DataFactory`, `DatasetCore`,
`Stream`/`Sink`).

This crate (`purrdf-wasm`) is the Rust cdylib; the published npm/ESM package lives
in [`js/`](./js/) and is named **`@blackcatinformatics/purrdf`**.

> **Try it live** — the [RDF-1.2 playground](https://blackcat-informatics.github.io/purrdf/playground/)
> runs this exact wasm build in your browser: parse, SPARQL, SHACL, serialize, and
> canonicalize/compare graphs client-side, no toolchain and no server.

## The RDF-1.2 wedge

No incumbent RDF/JS library carries RDF-1.2 **quoted-triple terms** or **directional
literals**. purrdf's `DataFactory` exposes both — the deliberate "overcome, don't
inherit" extension to stock RDF/JS:

```js
import { ready, DataFactory, Dataset } from "@blackcatinformatics/purrdf";

await ready(); // one-time async wasm instantiation

const f = new DataFactory();

// A quoted triple, usable as a subject/object (RDF-star / RDF 1.2).
const quoted = f.quotedTriple(
  f.namedNode("https://ex/alice"),
  f.namedNode("https://ex/knows"),
  f.namedNode("https://ex/bob"),
);

// A base-direction literal (rdf:dirLangString).
const rtl = f.directionalLiteral("مرحبا", "ar", "rtl");

const ds = new Dataset();
ds.add(f.quad(f.namedNode("https://ex/s"), f.namedNode("https://ex/says"), rtl));
ds.add(f.quad(f.namedNode("https://ex/stmt"), f.namedNode("https://ex/asserts"), quoted));

// Quoted triples + directions survive a round-trip through N-Quads.
const nq = ds.serialize("nquads");
const reparsed = Dataset.parse(nq, "nquads");
```

## API

`yamlSourceExport(source, sourceIri, profileJson)` accepts original Uint8Array
bytes and explicit UTF-8 profile JSON bytes, returning a computed `root` and
`takeDataset()` result. `yamlSourceReconstruct(dataset, root, profileJson)` freezes
the current native Dataset and returns independent original Uint8Array bytes.
See the [package source-carrier API](js/README.md#yaml-source-carrier) for admission,
ownership and native error handling.

- **`ready(bytesOrUrl?)`** — await once before anything else (instantiates the wasm
  from bytes, a URL, or a compiled `WebAssembly.Module`).
- **`DataFactory`** — `namedNode`, `blankNode`, `literal(value, languageOrDatatype?)`,
  `typedLiteral`, `directionalLiteral`, `variable`, `defaultGraph`, `quad`,
  `quotedTriple`, `fromTerm`, `fromQuad`.
- **`Dataset`** (RDF/JS `DatasetCore`) — `new Dataset(rememberEmptyGraphs?)`,
  `Dataset.parse(input, format, base?, rememberEmptyGraphs?)`,
  `serialize(format)`, `serializeWithLoss(format)`,
  `add`/`delete`/`has`/`match`/`quads`/`size`, and iteration
  (`for (const quad of dataset)`). Formats, for both `parse` and `serialize`:
  `turtle`, `ntriples`, `nquads`, `trig`, `rdfxml`, `jsonld`, `yamlld` (or their
  media types). `serializeWithLoss` returns the same document plus the realized loss
  of producing it — the statement-layer rows, base directions, and named-graph rows
  the target could not carry — the JS twin of the C ABI's `purrdf_serialize` count
  out-params.
- **Named graph lifetime** — omitted or `true` remembers empty named graphs:
  removing the last quad or `CLEAR` keeps the graph; `DROP` removes it.
  `new Dataset(false)` or `Dataset.parse(input, format, base, false)` opts out
  to row-driven existence. `rememberEmptyGraphs` reports the selected policy;
  `snapshot()`, `match()` and applied synchronous/asynchronous UPDATEs preserve it.
  Missing remembered graph targets are errors unless `SILENT`; use `DROP` when
  removing the graph itself is intended. Policy is not serialized into RDF.
- **Dataset identity** — `Dataset.isomorphic(other, policy)` compares the complete
  datasets under one blank-node relabeling, including remembered empty named graphs.
  `Dataset.canonicalize(policy)` produces canonical N-Quads with decimal blank-node
  labels. Empty graphs contribute no statements, so distinct datasets can produce
  identical text. Read the verdict or text from the returned `CanonicalResult.value`
  and call `.free()` on the result when finished.
- **Visualization** — `Dataset.visualModel(options?)` returns the renderer-neutral
  RDF 1.2 statement model; `visualExport` adds the semantic scene, deterministic
  geometry, hashes, diagnostics, and element index; `visualSvg` returns a
  self-contained SVG paired with that complete export. All results are plain,
  structured-clone-safe objects.
- **Governed evaluation** — `QueryEngine.queryGoverned` / `updateGoverned` run the same
  evaluator under caller-supplied ceilings (`fuel`, `deadlineMs`, `maxAnswers`,
  `maxIntermediateCells`, `maxScratchBytes`, `maxRemoteRequests`, `maxLiveBytes`) plus a
  `CancellationToken`. A tripped governor is an **outcome, not an exception**: the result
  carries which governor stopped the run, the per-dimension evidence, and — on the query
  path — the rows already reached together with a certificate saying whether they are a
  lower bound, an upper bound, or neither. A tripped UPDATE applies nothing at all.
  `explainQuery` renders the metered charge ledger those budgets are sized from.
- **Dated native XPath regex laws** — every evaluating `QueryEngine` method takes an
  `xpathRegex` option naming the law `REGEX` and `REPLACE` evaluate under:
  `"xpath-2.0-2010-12-14"` (XPath F&O 2.0 Second Edition) or `"xpath-3.1-2017-03-21"`
  (XPath F&O 3.1). Both admit backreferences; only the 3.1 law admits non-capturing
  groups and the `q` flag. `Dataset.query`, `queryRawConfigured` and
  `queryRawWithContext` take it as their trailing argument, and the SHACL validation
  entries (`shaclValidateToSarif`, `shaclValidateChangesToSarif` and the four
  `shaclProductValidateToSarif…` entries) as theirs, where it governs `sh:pattern` and
  the `REGEX`/`REPLACE` of SPARQL-based targets, constraints and SHACL-AF functions. The
  shapes-graph tools that evaluate patterns take it as their trailing argument too:
  `shaclEntail` and `shaclApplyRules` (the `REGEX`/`REPLACE` of SHACL rules, SHACL-AF
  functions, node expressions and SPARQL 1.2 RL filters and assignments, and the
  `sh:pattern` of rule conditions) and `shaclEvalNodeExpr` (filter-shape `sh:pattern`s
  and function-call or SPARQL-based `REGEX`/`REPLACE`). `shaclLintShapes` compiles and
  matches no pattern, so it takes none. The asynchronous twins take it in their options
  object. Absent, the compatibility regex
  is unchanged. Names match exactly; any other string is refused with the code
  `purrdf-wasm-options`, naming the accepted ones. A selected law runs under finite
  production bounds: a pattern its grammar refuses keeps the ordinary expression-error
  (or SHACL finding) behaviour, while a resource refusal throws with the resource's own
  code (`xpath-pattern-bytes`, `xpath-match-steps`, …) and never becomes an unbound,
  `false`, partial or conforming answer.
- **Dated SHACL laws** — `shaclValidateToSarif` takes a `shaclProfile` argument (after
  `xpathRegex`; its asynchronous twin takes it in its options object): the stable id of
  one exact SHACL law, `"shacl-rec-2017-07-20"` (the 2017 Recommendation),
  `"shacl-wd-2026-09-18"` (the SHACL 1.2 working draft) or `"shacl-ed-2026-10-16"` (the
  data-shapes editor's draft the W3C SHACL 1.2 test suite is graded under; typed as
  `ShaclLaw`). It is the law `purrdf validate --shacl-profile` selects on the CLI.
  Absent, the compatibility law runs, unchanged. An id that names no law throws with the
  `unsupported-profile` status, a shapes graph the selected law's text refuses throws at
  load, and an `xpathRegex` naming a law other than the one the dated law requires
  throws. Node-expression and SPARQL 1.2 RL entries are law-independent.
- **Asynchronous twins** — every evaluating `QueryEngine` method, and `Dataset.query`,
  has a Promise-returning twin (`queryAsync` … `updateGovernedAsync`) that takes host
  handlers for `SERVICE` and `LOAD`. See
  [Asynchronous queries and federation](#asynchronous-queries-and-federation).
- **SHACL** — `shaclValidateToSarif(shapesTtl, dataNt)` validates an N-Triples data
  graph against a Turtle shapes graph and returns a SARIF 2.1.0 report (a trailing
  `shapesGraph` names the IRI SHACL-SPARQL's `$shapesGraph` is pre-bound to, as
  `purrdf validate --shapes-graph` does);
  `shaclValidateChangesToSarif(shapesTtl, dataNt, addedNt?, removedNt?)` validates a
  CHANGE to that graph instead — both halves of the delta, expanded into the focus
  nodes it can move — and returns the report beside the scope it describes, because
  a shapes graph whose constraints read through SPARQL query text has no bounded
  footprint and falls back to validating everything;
  `shaclEntail(shapesTtl, dataNt)` materializes the SHACL-AF `sh:rule` inferences,
  bounded by the same four rule-evaluation limits `shaclApplyRules` takes
  (`maxTermGeneratingRounds`, `maxGeneratedTerms`, `maxStoredFacts`, `maxJoinSteps`),
  and returns a `ShaclEntailment` (`ntriples`, and `diagnostics`: the shapes graph's
  mandatory diagnostics, one `ShaclDiagnostic` — `rule`, `shape` — per empty `sh:in` /
  `sh:xone` list, which every run reports — `ShaclRulesInference` and
  `shaclEvalNodeExpr`'s `ShaclNodeExprOutcome` carry the same array, and
  a validation's SARIF log carries them as note-level
  `invocations[0].toolExecutionNotifications`). Beside validation, `shaclApplyRules(dataNt, shapesTtl?, srl?, …)` runs
  SHACL 1.2 rules or a SPARQL 1.2 RL rule set and returns the inference graph (and,
  on request, its proof), `shaclCheckRules(srl, srlBase?, importIris?,
  importDocuments?, level?)` checks a SPARQL 1.2 RL rule set to a level (`syntax`,
  `well-formed`, or `stratified` by default) without running it,
  `shaclEvalNodeExpr(shapesTtl, dataNt, expr, focus, scope?, …)`
  evaluates one node expression, named by IRI or label, by a walk from a named node
  (`exprAt` / `exprVia`), or inline as Turtle (`exprTurtle`), and
  `shaclLintShapes(shapesTtl)` certifies a shapes graph against the W3C
  `shacl-shacl.ttl` and reports every function call's binding.
- **Entailment regimes** — `entailMaterialize(document, regime, program, importIris,
  importDocuments, premiseIris)` closes an N-Quads (or N-Triples) document — together with
  its `owl:imports` closure, supplied by the caller — under any of the SEVEN SPARQL
  entailment regimes
  (`simple` / `rdf` / `rdfs` / `owl-rl` / `d` / `owl-direct` / `rif`; none is
  refused for being the regime it is) and returns both the canonical N-Quads closure and a
  byte-stable reasoning report; `entailRules(regime)` /
  `entailImplementedRules(regime)` expose the specification's rule table and the
  subset this build fires, so the gap is measurable rather than asserted. Unlike
  `shaclEntail` these take no shapes graph. `entailCheckGoldenVectors()` replays
  the project's committed cross-host golden vector artifact through the loaded
  wasm and throws on the first byte that differs from the native reference.
- **`Sink`** — a streaming consumer (`push(quad)` / `finish() → Dataset`) over the
  `purrdf-events` ingestion protocol; **`datasetToStream`** / **`streamToDataset`**
  are the async RDF/JS Stream/Sink helpers.

```js
const { svg, export: graph } = reparsed.visualSvg({
  mode: "compact",
  vocabulary: [{ prefix: "ex", namespace: "https://ex/" }],
  svg: { title: "RDF 1.2 claim graph" },
});

console.log(graph.model.statements, graph.model.relations);
document.querySelector("#graph").innerHTML = svg;
```

Use `mode: "incidence"` to inspect exact subject/predicate/object ports and nested
triple terms, or `mode: "table"` for one row per structural statement. A quoted
triple is never rendered as asserted unless an assertion occurrence is present.

## Asynchronous queries and federation

The crate has two lanes over one evaluator. The synchronous lane is offline: it installs
no `SERVICE` or `LOAD` source and runs each call to completion inside one wasm call. The
asynchronous lane (`src/async_query.rs`) runs the same evaluator as a *job* on its own
stack region. The job suspends through WebAssembly JavaScript Promise Integration (JSPI)
when it needs a `SERVICE` or `LOAD` answered, and yields to the event loop every
`yieldEveryPolls` governor polls. The host does the I/O and owns its policy; PurRDF keeps
the parsing, the evaluation, the joins, the `SILENT` semantics and the result encoding.

- **Twins** — `queryAsync`, `selectAsync`, `askAsync`, `constructAsync`, `describeAsync`,
  `queryRawAsync`, `queryRawBytesAsync`, `queryRawWithContextAsync`,
  `queryGovernedAsync`, `queryEntailmentGovernedAsync`, `updateAsync`,
  `updateGovernedAsync`, `explainQueryAsync`, `queryGovernedNegotiatedAsync` and
  `Dataset.queryAsync`. Each
  reads a snapshot of the dataset taken when it starts and resolves to its synchronous
  twin's shape.
- **SHACL twins** — `shaclValidateToSarifAsync`, `shaclValidateChangesToSarifAsync`,
  `shaclEntailAsync`, `shaclApplyRulesAsync`, `shaclEvalNodeExprAsync`,
  `shaclProductValidateToSarifAsync`, `shaclProductValidateToSarifRebuildAsync`,
  `shaclProductValidateToSarifExpectingAsync` and
  `shaclProductValidateToSarifRebuildExpectingAsync`, each taking exactly its synchronous
  twin's arguments, then the host options. SHACL evaluates SPARQL, so each runs its
  synchronous twin's own body as a job whose signal and sources are installed as the
  SHACL engine's execution scope (`purrdf_shapes::sparql::enter_execution_scope`): the
  signal is polled between focus nodes as well as inside queries. SHACL-SPARQL admits no
  `SERVICE` in any query, so a shapes graph with one is refused while it loads, on either
  lane. The engine's per-thread scopes
  are swapped with the stack context at every suspension, so a synchronous validation
  run while a job waits sees none of the job's governors, sources or registries. Each
  resolves to exactly what its synchronous twin returns; a refused product rejects with
  the same `ShaclProductRefusal`, and an `owl:imports` closure not in hand with the same
  `ShaclImportError`.
- **Host handlers** — `resolveService(request, ctx)` answers a `SERVICE` request with
  SPARQL Results JSON, a `Response`, or a typed failure: `{ kind: "transport" }` or
  `{ kind: "denied" }`. Either fails the query, and under `SERVICE SILENT` either is the
  join identity, recorded on the evidence's `silenced`. A handler that throws has
  faulted, and a fault fails the job even under `SILENT`. `ctx.silent` is for information only; an empty answer is not the
  handler's to invent. `resolveLoad` answers each hop of a `LOAD` the same way, with a
  document and its media type, or a redirect the job follows itself. A `ServiceCatalog`
  selects the `secure-v1` network profile when `networkProfile` is omitted and
  authorizes every request —
  every `LOAD` source and redirect included — before the handler is called (deny by
  default) and bounds each by its profile's `timeoutMs`. `allowUnlisted` is the separate
  decision to grant otherwise-unlisted destinations. Explicit `secure-v1` requires a
  catalog. Omitting both options preserves the unrestricted v4 handler behavior;
  `networkProfile: "v4-unrestricted"` names that compatibility path explicitly. The
  host still resolves and pins DNS, rejects loopback/link-local/private/cloud-metadata
  addresses, exposes redirects, confines credentials to their catalogued origin,
  enforces timeouts and caps response bodies. `localServices` answers named endpoints
  in process from a `Dataset`. In a browser, the
  remote endpoint's CORS policy governs whether `fetch` can read an answer. Every error
  carries its stable code as `error.code`.
- **Scheduling** — `signal: AbortSignal` cancels a job at its next yield or effect; one
  asynchronous update of a dataset may be in flight at a time (another is refused with
  `native-sparql-update-in-flight`), and it commits only if the dataset (`id`,
  `generation`) did not change while it ran;
  `configureAsync({ maxConcurrentJobs })` bounds the jobs in flight. Each job runs on a
  stack region exactly as large as the module's own shadow stack, so no option sizes it
  and a request nested too deeply is the same typed stack refusal
  (`native-sparql-evaluation-stack-exhausted`) on both lanes; `evidence.async` reports what the job did, its stack high-water
  mark included. The budget kept under V8's own call stack is the same size on both
  lanes: a request past it (`native-sparql-host-stack-exhausted`, graph patterns nested
  past 284 levels on either lane) must nest less deeply. A job that traps poisons the
  instance.
- **Hosts** — JSPI is on by default in Chrome and Edge 137+, Firefox 139+, Safari 27,
  Node 24.20+ and Cloudflare Workers (workerd). `hasAsyncQueries()` reports it; without
  it the twins reject before touching wasm and the synchronous API is unchanged. On
  Workers `Date.now()` does not advance during CPU-bound execution, so a synchronous
  `deadlineMs` cannot trip during CPU-bound work there; the asynchronous lane observes
  the deadline at every yield and every effect.
- **Cloudflare adapter** — `@blackcatinformatics/purrdf/cloudflare` provides
  `createFetchServiceResolver`, `createFetchLoadResolver` and `handleSparqlRequest`, a
  SPARQL 1.1 Protocol endpoint built on `SparqlProtocolRequest`. `maxRemoteRequests` is
  the exact control for the Workers subrequest limit, and the Cache API it can use does
  nothing on `workers.dev` hostnames.

The package [README](./js/README.md#asynchronous-queries-federation-and-the-cloudflare-adapter)
states the full contracts and carries a `fetch`-based `resolveService` and a complete
Worker, both executed by `js/tests/docs-worker-recipe.test.mjs`. CI also runs the Worker
under real workerd (`js/tests/workerd/run-worker-recipe.mjs`, through an exactly pinned
Miniflare): a joined `SERVICE`, `SERVICE SILENT` over a failing endpoint, a catalog
denial, an endpoint's failure, and a request served while a long query runs.

## Scope

- **In-memory only** — a persistent (RocksDB) store and the logic engine do not
  compile to wasm and are excluded by design. SPARQL runs over the in-memory
  dataset. The synchronous methods install no `SERVICE` or `LOAD` source, so there a
  remote `SERVICE` or `LOAD` fails explicitly unless written `SILENT`; the
  asynchronous twins reach remote endpoints only through the handlers the host
  passes them.
- Text codecs ride purrdf's native codecs — no Store dependency and no
  `purrdf-gts` RDF-codec feature.
- A quoted-triple term as a quad **object** round-trips through every format
  this surface accepts — `turtle`, `trig`, `ntriples`, `nquads`, `jsonld`,
  `yamlld`, and `rdfxml` (via `rdf:parseType="Triple"`) — byte-identically
  under canonicalization.

## Building

```sh
make wasm-pkg        # release wasm + wasm-bindgen ESM bindings → js/pkg/
make wasm-pkg-test   # the above + TypeScript, Node, and packed-tarball gates
```

Requires the `wasm32-unknown-unknown` Rust target and the `wasm-bindgen-cli`
release that the root `Cargo.lock` holds for `wasm-bindgen`; a command of any
other release is refused. Print the release with:

```sh
cargo run -q --locked -p helper-census -- --wasm-bindgen-release
```

The root `Cargo.toml` requirement is a lower bound. A change to the locked
release also records that release's archive name and SHA-256 in
`.github/actions/wasm-toolchain/action.yml` and the archive name in
`.github/release-downloads.tsv`; `helper-census --workflow-security` refuses an
archive of another release. The action reads the release from that archive name
and builds nothing to learn it.

## License

Licensed under any one of the following, at your option:

- [MIT license](https://github.com/Blackcat-Informatics/purrdf/blob/main/LICENSE-MIT)
- [Apache License, Version 2.0](https://github.com/Blackcat-Informatics/purrdf/blob/main/LICENSE-APACHE)
- [Mulan Permissive Software License, Version 2 (MulanPSL-2.0)](https://github.com/Blackcat-Informatics/purrdf/blob/main/LICENSE-MULAN)

The `purrdf-events` ingestion protocol this package depends on carries the same offer.
An earlier version of this section named that offer twice as though the two differed,
which is what the mechanical substitution left behind when both halves became equal.
