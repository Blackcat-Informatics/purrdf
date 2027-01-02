<!-- SPDX-License-Identifier: CC-BY-4.0 -->
# How to optimize PurRDF for speed or memory

This guide summarizes how to get maximum throughput or minimum memory from the
PurRDF workspace. Each package keeps the detail in its own `OPTIMIZATIONS.md`,
linked from the [crate table](#crate-table); this page covers the choice between
the two goals, what the workspace does without being asked, and how to measure a
change.

## The two frontiers

- **Maximum throughput.** Work per second over a given input. The levers are
  preparing state once and reusing it, borrowed and batched entry points,
  caller-owned output buffers, and the compiled-once forms of patterns,
  contexts, plans and shapes.
- **Minimum memory.** Bytes held at once. The levers are streaming and
  pull-style readers, digest-only and verdict-only paths that build no document,
  analysis without projection, admission and limit options that refuse work
  before it allocates, and smaller streaming state.

The two frontiers usually pull in opposite directions: reusable prepared state
costs retained bytes, and a streaming path often gives up reuse. Every
`OPTIMIZATIONS.md` therefore has the same sections: **Automatic**,
**Opt-in**, **Maximum throughput**, **Minimum memory** and **Trade-offs**.

To choose:

1. Decide whether the same input, schema, query or key is used repeatedly. If it
   is, prepare once and hold the prepared value (a throughput choice that spends
   memory). If every run sees new input, prefer the streaming and digest-only
   paths.
2. Decide whether the input is trusted. For untrusted input, set the limit and
   governor options; they bound work and memory and turn overload into a typed
   refusal.
3. Measure both axes on your workload (see [How to measure](#how-to-measure))
   before and after. Bench numbers are host-dependent observations, not
   guarantees.

## What is automatic

These need no caller action, and the bytes produced do not change, except
where an entry says so. The per-package pages name the exact entry points.

- **Runtime instruction-set dispatch.** `purrdf-hash` selects BLAKE3, SHA-1,
  SHA-2 and CRC-32 kernels by CPU detection; `purrdf-deflate` and `purrdf-zstd`
  select scalar or vector kernels the same way; `purrdf-geo-kernel` dispatches
  without changing answers. `purrdf-lex` scanners are branch-free chunked code
  that the compiler lowers to vector compares, with no runtime dispatch.
  Pinning a backend exists for tests and measurement.
- **Fixed-key hashing.** Maps use the fixed-key table hasher from
  `purrdf-hash` (`FastMap`, `FastSet`, `FixedState`). It is deterministic within
  a build, so it never serves as a stored identity.
- **Interned values and borrowed views.** `purrdf-core` stores each term once
  and quad rows are copyable ids; reads of resident datasets hand out borrowed
  terms and allocate nothing. Pack construction shares the dictionary’s term ids
  across sections. Canonical labelling shares incidence rows and moves only
  touched members during refinement. A fold of a single triple with leaf
  components needs no traversal allocation for a small answer. A term lookup in a
  segmented image of format version 10 reads one page of a hash index and one dictionary
  page for an IRI, and more for a literal or a triple term, whose parts are looked up first.
  A key wider than a dictionary page adds its overflow pages. Versions 7 to 9 have no hash
  index. Their lookup by value binary-searches a sorted reverse index, so its page count
  grows with the dictionary: at 2,000,001 terms on 4096-byte pages of 32 terms, version 9
  reads up to 28 pages for short IRIs and 340 for long ones. Segmented
  visibility checks stop translating a row as soon as one of its terms is
  absent from the removal dictionary, and a stack query remembers term addresses
  and reifier declarations for each source. Composite views allocate traversal
  stacks only for triple terms. Provenance tables index the original
  values by id. Import closure borrows linked roots and the FnO writer
  streams quads into the output. Parsers in `purrdf-lex` and `purrdf-iri` return
  borrowed results where no escape forces a copy.
- **Cached plans and join orders.** `purrdf-sparql-eval` memoizes parsed plans
  and basic-graph-pattern join orders in bounded caches, orders patterns by
  estimated cost, and streams joins. A property path starts at the nodes the
  enclosing join has already bound, and triple patterns beside a path with one fixed end
  are looked up at the nodes it reaches. For such a query the row sequence without `ORDER BY`
  may differ; this is the exception to the unchanged row order, and governor profile
  version 30 records it, as the planning entry below does for its counts.
- **Answers that the first rows settle.** `ASK` stops at its first solution, and a
  closing `LIMIT` stops at its last row, where the pattern needs no order, grouping or
  duplicate check. The answer and the row order are unchanged. Such a query uses less
  fuel and can leave an error in a later block of rows unmet. A `SELECT` under a
  live-byte ceiling evaluates the whole pattern, as before; governor profile version 31 records it ([details](../crates/sparql-eval/OPTIMIZATIONS.md)).
- **Planning without counting.** With no caller ceiling, joins over a layered
  segmented stack are ordered from header statistics less resident removals.
  A bound subject, a predicate and object pair without a tracked frequency and
  an object under an unbound predicate are still counted. Rows that layers
  repeat are counted once for each and can cost read requests; a ceiling gives
  the counted plan. This entry is the exception to the unchanged bytes: the two
  plans give equal solutions as a multiset, but the sequence of rows, `LIMIT`
  and `OFFSET` without `ORDER BY`, `SAMPLE`, `GROUP_CONCAT` and the last digits
  of a `SUM` or `AVG` over floating-point values may differ
  ([details](../crates/sparql-eval/OPTIMIZATIONS.md)).
- **Deterministic parallel phases.** `purrdf-sparql-eval` and `purrdf-shapes`
  fork row and validation phases over the `purrdf-par` pool with an ordered fold, so results
  keep a deterministic order. `purrdf-hash` creates no threads; BLAKE3
  parallelism is scheduled by the caller (see below).
- **Digest without a document.** Canonical digests hash lines in final order
  and build no canonical document; the digest-only run charges the same scratch
  account and nothing more to the owned account. See the
  [canonicalization profile](RDF12-CANON-PROFILE.md).

## What is opt-in

- **Prepared state reuse.** Compile or prepare once, evaluate many times:
  `PreparedCanon` for canonical state, `PreparedShapes` and the shapes product,
  `seminaive::compile` executables, prepared queries and plans, compiled glob
  and JSON-LD contexts, `FrameCompressor` and dictionaries, `BaseIri`, and
  `Reasoner` preparation.
- **Streaming and digest-only paths.** Reader and writer entry points,
  `read_to_sink` for GTS, `write_to` for columnar output, `serialize_into` for
  SPARQL results, pull readers in `purrdf-lex`, and verdict-only or
  structure-only forms such as `Schema::is_valid`.
- **Admission and limit options.** The `*_with_memory` and `Admission`-based
  entry points charge storage before allocating and keep the refusal typed.
  Limit structures bound untrusted input: read limits for GTS, decompression
  limits, evaluation limits for Datalog and entailment, `RuleLimits` for
  validation.
- **Governors and cooperative stop.** SPARQL `QueryGovernors` (named
  `UNBOUNDED` or `METERED`, with fuel, deadline and answer ceilings, and a live-workspace ceiling for a
  native prepared SELECT that trades parallel allocation for a bounded peak), the
  matching shapes governors, and stop signals polled between rounds and stages.
  The command line, the C interface, the WebAssembly package and the Python
  package expose the same governors.
- **Caller-scheduled parallelism.** `blake3::hash_with_join` takes the caller's
  join; a sequential join is valid on hosts without threads.
- **Smaller state.** `blake3::RecordHasher` instead of `Hasher`, an explicit
  `Streaming<BUFFER>`, `TextIndexConfig::with_surface_index(false)`, and
  graph-free text corpora.
- **Bulk and batch entry points.** `RdfDatasetBuilder::replay_quads` with a
  known count, `RdfEventSink::quads` batches, `assign_batch` in the geometry
  kernel, and `search_batch` in `purrdf-hnsw`.

## Choosing the thread count and pool

Several phases run in parallel on the `purrdf-par` pool, and each keeps its
result identical to a sequential run:

- `purrdf-sparql-eval` forks row loops with an ordered fold;
  `EvalOptions::force_sequential` is a measurement seam.
- `purrdf-shapes` runs validation phases with an ordered fold.
- `purrdf-datalog` evaluates the rules of a semi-naive round in parallel when
  the round has more than one rule and the pool more than one thread.
- `purrdf-rdf` parses N-Triples and N-Quads input of at least 1 MiB with a
  chunk-parallel tokenizer; smaller input stays sequential.
- `purrdf-hnsw` builds in rounds proposed in parallel, and `search_batch` maps
  queries with order preserved.
- `purrdf-slice` loads slice directories in parallel in `SliceCatalog::discover`.
- `purrdf-gts` recomputes frame content ids in parallel across frames and splits
  large BLAKE3 inputs through `purrdf_par::join`.

`purrdf-par` is the one pool in the workspace. Each phase runs on the pool of
the calling thread: the default pool unless the caller is inside another, and
its chunk plans follow `purrdf_par::current_num_threads()`. The default pool
starts on first use with the host's thread count, read once per process. To set
it for the process, call `Pool::builder().threads(n).build_default()`
before first use; a second configuration is refused with
`PoolError::DefaultAlreadyStarted`. To choose a count for one scoped run, build a
pool with `Pool::new(n)` and run the call inside `pool.install(|| ...)`.
Workers are long-lived, so per-thread caches and a start handler's
floating-point environment carry from one plan to the next.

A plan's chunk boundaries are a pure function of the input length and the chunk
length, so for a fixed chunk length the chunks and their order do not depend on the
thread count or on which thread ran a chunk. The `map` family sizes its chunks from
the thread count, so its per-chunk values follow the pool while the concatenated
result is the same when the callbacks do not observe the pool. A plan of one chunk on the default pool, with no
start handler, runs on the caller and costs no handoff.

On `wasm32` there are no threads: every plan runs in chunk order on the calling
thread, and the output is the same.

Cost on each frontier:

- **Throughput.** More workers help only above the thresholds above; a
  single-threaded pool gets no gain from parallel evaluation.
- **Memory.** For `purrdf-hnsw`, fewer workers lower concurrent working memory
  and the built index is the same at any worker count. For `purrdf-gts` `read_to_sink` uses one thread and less memory.
- **Hashing.** `purrdf-hash` creates no threads; BLAKE3 parallelism comes from
  the caller's `hash_with_join`.

## Crate table

| Package | Guide | Main opt-in |
|---|---|---|
| `purrdf` | [crates/purrdf/OPTIMIZATIONS.md](../crates/purrdf/OPTIMIZATIONS.md) | GTS-to-Parquet in one step (`prepare_gts_columnar`), PURREMB streaming writer, governed entailment |
| `purrdf-core` | [crates/rdf-core/OPTIMIZATIONS.md](../crates/rdf-core/OPTIMIZATIONS.md) | Bulk `replay_quads`, `RdfDataset::union_filtered` for selection before import, `*_with_memory` admission, `prepare_canon_view` prepared canonical state, view limits, folded input digest without retained line encodings (`digest_fold`), `canonical_relabel_view` and `flat_default_graph_quads_view` over a view without freezing it, `canonical_relabel_consuming` releasing input rows as the canonical copy is emitted |
| `purrdf-rdf` | [crates/rdf/OPTIMIZATIONS.md](../crates/rdf/OPTIMIZATIONS.md) | Reader and writer entry points, reusable `CompiledJsonLdContext`, governed parsing, opt-in written-tag counts, selected GTS blobs, certified shard queries, indexed projection inputs and direct record output |
| `purrdf-columnar` | [crates/columnar/OPTIMIZATIONS.md](../crates/columnar/OPTIMIZATIONS.md) | `WriteOptions` compression and encoding, per-column overrides, bloom filters, streaming and blob-streaming writes |
| `purrdf-gts` | [crates/gts/OPTIMIZATIONS.md](../crates/gts/OPTIMIZATIONS.md) | Read limits for untrusted input, hostile mark limits for whole and forward reads, `read_to_sink` without a final union graph, stream readers including `forward::Stream::direct_only` without retained payload bodies, direct canonical writing and single-pass compaction of a complete segment, per-frame zstd for live generation 2 writers (`SegmentWriter::compressed`), recorded frame positions and `forward::read_frame_at` for single-frame reads, `forward::walk_structure` for a header-only walk of a large file, a bounded persistent term table for live row appends (`SegmentWriter::with_term_table`, `intern_term`, `add_lines`), live packs of a chosen size (`SegmentWriter::add_pack`), bounded payload reuse by reference with a shared byte budget for payload copies and an optional blocked Bloom filter (`PayloadReuse`, `SegmentWriter::new_reusing`), summary-guided scans that skip covered row frames (`v2::SummaryRead::scan`), unit substring filters (`UnitFilter`) and authenticated substring selection and ordered joins over verified clear units (`v2::WholeSubstringRead`), source occurrence plans for six families (including `v2::BindingSourceRead`), with `read_forward` owning verified postings and withholding the directory on a read-wide decoded or formed capacity refusal, prepared statement queries over signed posting candidates (`v2::StatementQueryRead`), bounded joins with per-solution proofs (`snapshot::native::compound::evaluate`), locally certified snapshot descriptor discovery (`SnapshotSelection::required_descriptors`) and checked roll-set catalogues with opt-in holder reconciliation (`v2::roll_set`) |
| `purrdf-sparql-algebra` | [crates/sparql-algebra/OPTIMIZATIONS.md](../crates/sparql-algebra/OPTIMIZATIONS.md) | `parse_query_admitted` and the `_with_memory` twins of lexer, walkers and validators |
| `purrdf-sparql-eval` | [crates/sparql-eval/OPTIMIZATIONS.md](../crates/sparql-eval/OPTIMIZATIONS.md) | Prepared plans, row cursor, streaming UNION under cell limits, streaming and resident order windows, borrowed group keys, bound argument counting, `QueryGovernors`, plan-cache sizing, fixed coordinates |
| `purrdf-sparql-results` | [crates/sparql-results/OPTIMIZATIONS.md](../crates/sparql-results/OPTIMIZATIONS.md) | `serialize_into` streaming, `SolutionsWriter` row-at-a-time output; no tuning options |
| `purrdf-shapes` | [crates/shapes/OPTIMIZATIONS.md](../crates/shapes/OPTIMIZATIONS.md) | `PreparedShapes`, partial rule store over a shared base graph, shared graph selection, distinct class targets, in-place path deduplication, change-path validation, prepared product, governors, cooperative stop, `CompiledSchemaCatalog` for multiple languages, sparse coverage and memory limits, streamed schema and OpenAPI emission, shared field definitions and LinkML slots, schema import expansion limit |
| `purrdf-shex` | [crates/shex/OPTIMIZATIONS.md](../crates/shex/OPTIMIZATIONS.md) | `XPathValidator` pattern reuse, `MatcherLimits`, XPath-law selection |
| `purrdf-datalog` | [crates/datalog/OPTIMIZATIONS.md](../crates/datalog/OPTIMIZATIONS.md) | Compile once with `seminaive::compile`, evaluation limits, `StopSignal`, input facts withheld from the store, demand-driven and incremental evaluation, acyclic chase |
| `purrdf-entail` | [crates/entail/OPTIMIZATIONS.md](../crates/entail/OPTIMIZATIONS.md) | `materialize_with` limits, `Reasoner` preparation budget, `prepare_explanations`, resumable RDFS session, `PositiveWorld` |
| `purrdf-slice` | [crates/slice/OPTIMIZATIONS.md](../crates/slice/OPTIMIZATIONS.md) | Incremental cache keys, link units, ownership-analysis parser options |
| `purrdf-geo` | [crates/geo/OPTIMIZATIONS.md](../crates/geo/OPTIMIZATIONS.md) | No opt-ins of its own; use the kernel's batch and prepared entry points |
| `purrdf-geo-kernel` | [crates/geo-kernel/OPTIMIZATIONS.md](../crates/geo-kernel/OPTIMIZATIONS.md) | Shared standard query identity, `assign_batch`, `PreparedGeodesic`, `MetricContext`, `PreparedGeometry`, spatial indexes, `ExecutionLimits` |
| `purrdf-text` | [crates/text/OPTIMIZATIONS.md](../crates/text/OPTIMIZATIONS.md) | Omit the surface index, graph-free corpus, ranking profile, ceilings, delta updates |
| `purrdf-retrieval` | [crates/retrieval/OPTIMIZATIONS.md](../crates/retrieval/OPTIMIZATIONS.md) | Bounded request, caller-supplied `Statistics`, stage-wise stop, reusable `Plan` |
| `purrdf-hnsw` | [crates/hnsw/OPTIMIZATIONS.md](../crates/hnsw/OPTIMIZATIONS.md) | `Reassociated` arithmetic build, batch search, admitted search, persisted images |
| `purrdf-yaml` | [crates/yaml/OPTIMIZATIONS.md](../crates/yaml/OPTIMIZATIONS.md) | `analyze` without projecting RDF, per-phase `Bounds` |
| `purrdf-jsonschema` | [crates/jsonschema/OPTIMIZATIONS.md](../crates/jsonschema/OPTIMIZATIONS.md) | Shared `Metaschemas`, `is_valid` verdict only, regex `MatchLimits` |
| `purrdf-glob` | [crates/glob/OPTIMIZATIONS.md](../crates/glob/OPTIMIZATIONS.md) | Compile once with `CompiledGlob` or `CompiledGlobSet`, `max_work`, `compile_with_storage` |
| `purrdf-validate` | [crates/validate/OPTIMIZATIONS.md](../crates/validate/OPTIMIZATIONS.md) | Pack shapes once with `pack_shapes_product`, validate edits only, `RuleLimits` |
| `purrdf-hash` | [crates/hash/OPTIMIZATIONS.md](../crates/hash/OPTIMIZATIONS.md) | `FixedState` map hasher, caller-scheduled `hash_with_join`, `RecordHasher`, caller buffers for SHAKE, hex and word IDs, `Multiset256` accounting |
| `purrdf-lex` | [crates/lex/OPTIMIZATIONS.md](../crates/lex/OPTIMIZATIONS.md) | JSON pull validation and admission, declared-order JSON record index, NFC quick check, percent decoding, XML attribute checks and egress, CBOR extent indexes, YAML stream limits and verbatim scalar checks |
| `purrdf-regex` | [crates/regex/OPTIMIZATIONS.md](../crates/regex/OPTIMIZATIONS.md) | Shared programs, Boolean bitsets, ordered captures, execution budgets |
| `purrdf-capnp` | [crates/capnp/OPTIMIZATIONS.md](../crates/capnp/OPTIMIZATIONS.md) | Borrowed terms, shared wire references, bounded result pages, cached queryable packs, direct builder writes |
| `purrdf-iri` | [crates/iri/OPTIMIZATIONS.md](../crates/iri/OPTIMIZATIONS.md) | Allocation-free `absolute_verdict`, borrowed `components`, single-allocation resolution without dot segments, `BaseIri::relativize`, `*_with_memory` variants |
| `purrdf-xsd` | [crates/xsd/OPTIMIZATIONS.md](../crates/xsd/OPTIMIZATIONS.md) | `XsdDatatype::from_iri` once, memory-admitted parsing, prepared coefficients, explicit XSD 1.0 parsing |
| `purrdf-layout` | [crates/layout/OPTIMIZATIONS.md](../crates/layout/OPTIMIZATIONS.md) | One shared compiled field table, overlap checks without per-element storage, masked and whole-byte checked writes, validated bulk writes and patches, `read_parts` range reads |
| `purrdf-http` | [crates/http/OPTIMIZATIONS.md](../crates/http/OPTIMIZATIONS.md) | Borrowed `Copy` requests, a response body built in the caller's memory with `exchange_with_memory`, `workspace_certificate` |
| `purrdf-events` | [crates/rdf-events/OPTIMIZATIONS.md](../crates/rdf-events/OPTIMIZATIONS.md) | Batch `quads` rows, skip forward-reference buffering, cancel early |
| `purrdf-cdt` | [crates/cdt/OPTIMIZATIONS.md](../crates/cdt/OPTIMIZATIONS.md) | Fallible-storage parsing, datatype dispatch once, total value order |
| `purrdf-deflate` | [crates/deflate/OPTIMIZATIONS.md](../crates/deflate/OPTIMIZATIONS.md) | `Level`, decompression limits, caller-owned output buffers (`Backend` pinning is for measurement and testing) |
| `purrdf-zstd` | [crates/zstd/OPTIMIZATIONS.md](../crates/zstd/OPTIMIZATIONS.md) | `CompressionLevel`, `CompressionParameters`, `FrameCompressor` reuse, dictionaries |
| `purrdf-ed25519` | [crates/ed25519/OPTIMIZATIONS.md](../crates/ed25519/OPTIMIZATIONS.md) | No options; keep one `SigningKey` or `VerifyingKey` across calls |
| `purrdf-aes` | [crates/aes/OPTIMIZATIONS.md](../crates/aes/OPTIMIZATIONS.md) | Keep one `Aes256Gcm` per key; seal in place; batch frames per key; `Backend` pinning is for measurement and testing |
| `purrdf-stack` | [crates/stack/OPTIMIZATIONS.md](../crates/stack/OPTIMIZATIONS.md) | `on_stack`, `reserve`, `walk` and floor replacement for stack-bounded work |
| `purrdf-par` | [crates/par/OPTIMIZATIONS.md](../crates/par/OPTIMIZATIONS.md) | `build_default` thread count, scoped `Pool::install`, `start_handler`, `broadcast` warm-up, chunk geometry |
| `purrdf-wasm` | [crates/rdf-wasm/OPTIMIZATIONS.md](../crates/rdf-wasm/OPTIMIZATIONS.md) | Reuse a `QueryEngine`, governed and asynchronous evaluation, receipt binding, empty-graph policy |
| `purrdf-capi` | [crates/rdf-capi/OPTIMIZATIONS.md](../crates/rdf-capi/OPTIMIZATIONS.md) | Compiled JSON-LD context, callback serialization, governed queries, GTS read limits, `PurrdfTermView` |
| Python package | [bindings/python/OPTIMIZATIONS.md](../bindings/python/OPTIMIZATIONS.md) | `CompiledJsonLdContext`, reusable `Shapes`, `Store.checkpoint()`, `query_governed`, `GtsBlobLimits` |
| `purrdf-rdflib` | [bindings/python-rdflib-shadow/OPTIMIZATIONS.md](../bindings/python-rdflib-shadow/OPTIMIZATIONS.md) | No flag; install `purrdf[rdflib]` |
| `purrdf-cli` | [crates/cli/OPTIMIZATIONS.md](../crates/cli/OPTIMIZATIONS.md) | Pack container for repeated reads, prepared SHACL products, `shape --no-labelling`, `--fuel` and `--deadline` governors, entailment limits, `--explain` |
| `purrdf-testkit` | [crates/testkit/OPTIMIZATIONS.md](../crates/testkit/OPTIMIZATIONS.md) | Bench time options, `--save-baseline` and `--baseline`, batched setup, property depth |
| `purrdf-conformance-kit` | [crates/conformance-kit/OPTIMIZATIONS.md](../crates/conformance-kit/OPTIMIZATIONS.md) | Bounded solution comparison, explicit `GraphMatch` selection, typed outcome and inventory records |
| `purrdf-sparql-conformance` | [crates/sparql-conformance/OPTIMIZATIONS.md](../crates/sparql-conformance/OPTIMIZATIONS.md) | Select the corpus, libtest filter and threads, bounded SHACL and RDFC peer replay |
| `purrdf-shacl-conformance` | [crates/shacl-conformance/OPTIMIZATIONS.md](../crates/shacl-conformance/OPTIMIZATIONS.md) | No speed or memory option; choose the corpus and cases to grade |
| `purrdf-hash-conformance` | [crates/hash-conformance/OPTIMIZATIONS.md](../crates/hash-conformance/OPTIMIZATIONS.md) | Digest, SHAKE, hex, word ID, multiset and hasher benchmarks, instruction counts |
| `purrdf-bench` | [crates/bench/OPTIMIZATIONS.md](../crates/bench/OPTIMIZATIONS.md) | `--shard K --shards N`, `--manifest`, streamed mixed and reified inputs (`--claims`) |
| `purrdf-envelope-probe` | [crates/envelope-probe/OPTIMIZATIONS.md](../crates/envelope-probe/OPTIMIZATIONS.md) | Profile selection (`smoke` and larger) and `--groups N` |
| `helper-census` | [crates/helper-census/OPTIMIZATIONS.md](../crates/helper-census/OPTIMIZATIONS.md) | Prioritize integration shards, group source checks with `--source-policy`, narrow with `--root` and `--ledger` |
| `wasm-link` | [crates/wasm-link/OPTIMIZATIONS.md](../crates/wasm-link/OPTIMIZATIONS.md) | `--check`, `--out PATH`, `--verbose` |

## How to measure

A claimed improvement is shown against the same behavioral contract, with host
and build conditions stated. [Benchmarks](BENCHMARKS.md) is the reference; the
points below are its essentials.

- **Shared bench harness.** Timed benches run on `purrdf_testkit::bench`. It
  warms up, times fixed-iteration samples (100 samples, 3 s warm-up and 5 s
  measurement by default), and reports the median with its MAD and a seeded 95%
  bootstrap interval. `make bench` runs the default set and is report-only;
  `cargo bench -p <package> --bench <name>` runs one. `--quick` shortens a run;
  `--save-baseline NAME` and `--baseline NAME` compare runs, and a comparison
  reports a regression only when its whole interval lies above plus 1%.
- **Allocation measurement.** `thin_rust_alloc_probe` supplies a counting allocator
  with current-thread and whole-process windows. Report allocation calls,
  requested bytes, retained-byte delta and peak working bytes. Requested bytes
  are traffic; retained bytes and peak live bytes are the memory a change leaves
  and needs, and the two must not be confused.
- **Instruction counts versus timings.** A bare bench run, `--test` and the
  `make bench` sweep check answers only. Instruction counts come from the
  explicit commands in [Benchmarks](BENCHMARKS.md), which need Linux `perf` and
  permission to count `instructions:u`. The counts are not timings and do not
  establish latency. Use them to resolve differences that timing noise hides,
  and report matching work counts and fixtures when comparing.
- **Build profile.** `[profile.dev]` builds at `opt-level = 3`, so a test run is
  optimized code. Every `cargo bench` uses the bench profile, which inherits the
  release profile and adds fat LTO and one codegen unit, so quote a
  bench-harness number, not a test's wall clock.
- **Scale and comparison lanes.** `make scale-corpus`, `make lubm` and
  `make watdiv` are report-only lanes for corpus-scale and published-workload
  comparisons.

A change that adds, removes or alters an optimization, an opt-in or a
performance or memory trade-off updates the affected package's
`OPTIMIZATIONS.md`, and this page where the summary changes, in the same
change. `helper-census --crate-docs` checks that every package ships its guide
and that the table has exactly one row per package, linking that package's own
guide.
