<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing `purrdf-shapes`

This crate validates RDF data against SHACL shapes and runs SHACL Rules (SRL). The entry
types are `engine::PreparedShapes`, `engine::PreparedValidator` and the `srl` module. See the
[README](README.md) for the contract.

## Automatic

- **Rule imports.** A depth-first walk borrows the root imports and keeps
  pending child IRIs on a work list. Each imported document releases its
  source text before the walk opens the next one. The work list holds eight
  entries inline and admits further storage through the allocation interface.

- **Package verification.** Name maps retain only the first differing
  key and its original values, including nested JSON. Forward losses use
  the ledger's canonical order and retain the first unequal occurrence.

- **Schema emission.** A failed package check retains both versions of
  the first differing artifact, including absence. A rejected GraphQL
  value retains its original JSON tree and codec direction. Inspect
  these fields by reference to avoid another copy.

- **Shape loading.** `LintReport::load_cause` borrows the original
  refusal, including any nested query or declaration. The first call to
  `load_error` formats and caches the message for the life of the report.
  A rejected node expression reuses the owning term from its prefix
  scope to identify the shape field alongside the original query.

- **Schema import failures.** The JSON reader's refusal stays inline, with
  its original byte offset and allocation cause. Only the first `detail()`
  call retains a formatted string. Property import borrows the array items
  and contained constants while it lowers cardinality. It retains the
  original JSON pointer through array alternatives and embedded triples.
  A refusal copies the rejected operands into admitted storage so inspection
  can borrow them after the source document is released.

- **Rule grouping.** The group guard probes Datalog partitions with the
  available predicate, subject and object bindings. Each input solution
  retains its inner mappings through the aggregate folds. Initial positive
  patterns keep the native clause join plan. Following probes, filters,
  assignments, groups and negations run in authored order. Negation stops
  at the first complete match. Its depth-first cursors retain only the
  active branch and resume points. Sorted binding
  vectors give equal solutions a common hash and admit growth and term
  copies through the storage interface. Explanations retain contributing
  row identifiers in pattern order when proof recording is active.
  Sequence plans borrow aggregate definitions from the rule. The guard
  table reserves space before insertion and uses keyed lookups. Plan order
  determines evaluation and identity. Scalar queries inherit the base IRI
  in scope for each rule. Guard and
  program identities use version 2 to include that base because a relative
  IRI can resolve differently in each imported document.

- **Pattern validation.** Short regular expressions share an immutable
  program across parallel workers. Boolean bitset searches use no per-worker
  cache. Message substitutions write captures directly to the output.

- **Shared catalogs and borrowed reads.** A `PreparedValidator` shares the class-reference
  catalog and its input dataset. `bind_shared_dataset`, `bind_view` and
  `bind_delta_with_shapes_graph` read the original dictionaries and indexes through one SHACL
  adapter and do not rebuild the base dataset to evaluate ordinary constraints, paths or
  SPARQL targets.
- **Deterministic parallel phases.** Validation phases run on the `purrdf-par` pool with an ordered fold;
  tests check identical results under serial and parallel chunk geometries.
- **Canonical ordering by cached key.** Focus nodes are ordered with `sort_by_cached_key`
  so a report is deterministic (`benches/canonical_sort.rs`).
- **SHACL declarations and triple rules.** The loader matches type and
  subclass declarations by interned ID. It converts matching subjects to terms
  once per declaration scan. A triple rule borrows the focus node for each
  omitted position until it constructs the output triples.
- **Semi-naive rules.** `srl::infer` evaluates a recursive rule by per-rule deltas, and skips
  a decomposition anchored at an atom that gained no row (`benches/srl_closure.rs`).
- **Partial rule store.** The rule store receives only the base rows whose predicate a rule
  body reads. Where a body reads the store and no base row has such a predicate, it receives
  the first base row; where no body reads the store, it receives none. The frozen base
  graph answers for the other rows, and the limits and the usage count them as stored. The
  whole graph is loaded when a body has a variable predicate or reads the base graph by name,
  when a computed term can reach a row a body reads or a later pattern, and when fewer than
  one row in eight would stay out. `srl::infer_triples` always loads the whole graph.
  `benches/rules_base_load.rs` reports time and allocations for a rule that reads no base
  row, and for a join that derives nine tenths of the base size.
- **Shared base graph under the rules regime.** Validation under `sh:RulesEntailment` reads the
  data graph itself with the inferred triples as a delta over it. A SHACL rule reads the same
  way when every rule of the set answers by the graph as a set of triples. A rule set that
  mints blank nodes, selects by an open order, folds a SPARQL `SUM`, `AVG`, `MIN` or `MAX`,
  or checks a shape in a node expression reads a frozen copy at each rebuild. `COUNT` and the
  node-expression aggregates keep the shared graph.
- **Compact triple carrier.** `srl::infer_triples` reads a graph-free `TripleRead` and returns
  an `Inference<TripleDataset>` that keeps compact triple, reifier and annotation tables; no
  quad dataset is materialized.
- **Pre-binding fast path** for SHACL scalar SPARQL calls (shared with the evaluator).

## Opt-in

- **Prepare once.** `PreparedShapes::new(Arc<Shapes>)` analyzes the shape tree; each
  `bind_*` returns a cheap `PreparedValidator` for one snapshot.
- **Change path.** `engine::validate_change(&validator, &delta)` re-validates only the focus
  nodes `PreparedValidator::affected_focus_node_ids` returns (a superset), and falls back to a
  full validation when the answer is `Everything`. `validate_focus_node_ids` validates a chosen
  `FocusId` set.
- **Prepared product.** `PreparedShapes::to_product` writes a binary product at build time;
  `ShapesProduct::open` (framing and digests only) returns a `ShapesProductView`, whose
  `admit` (memo path) or `rebuild` (re-derive from the carried dataset) restores it without
  parsing shapes text.
- **Governors.** `validate_with_governors` and `validate_change_with_governors` share one
  fresh SPARQL budget and return the tripped governor and consumption. Governed focus nodes
  run serially in source order so the budget has one charge order; ordinary validation keeps
  parallel focus execution.
- **Emit several languages.** Call `CompiledSchemaCatalog::parse(&compiled)` once,
  then call `emit_graphql`, `emit_typescript`, `emit_pydantic` and `emit_linkml`
  on that catalog. Each method checks its own language constraints. GraphQL
  uses the sorted definitions for value translation. Pydantic rewrites one
  definition at a time and uses the same Python literal in the module and
  model body. GraphQL, TypeScript and Pydantic packages share the source
  bytes. Verified import parses those bytes again and checks the package
  against a fresh emission. Standalone emitters borrow the source during
  validation and rendering. Only a successful package that needs the
  source pays for a copy. Catalog errors carry the JSON reader error and
  byte offset inline. The four emitters borrow the original cause during
  inspection. LinkML caches the catalog message on demand for `detail()`.
- **Schema coverage memory.** `SchemaCompileRequest::with_coverage_memory_limit(bytes)`
  bounds the class/property coverage relation. The builder counts the cells and the
  provenance they hold from the facts alone, before it allocates any cell or row, and
  refuses with `SchemaCompileError::CoverageMemoryLimit { limit, required, cells,
  provenance_bytes, emission_bytes }`. `compile_schema` and `compile_schema_relation` count the
  schema they emit too. A request without a limit is never refused for size.
  `SchemaCompileRequest::sparse_coverage_report` returns the report as one default decision
  per property plus rows only for classes that differ, with each distinct provenance record
  stored once; `SchemaSparseCoverageReport::expand` yields exactly the rows
  `coverage_report` returns. `compile_schema_relation` and `class_expression_report` build
  the relation with no per-cell report rows. Requests for reports alone
  skip the property maps and templates used for emission. Dense and sparse
  reports reuse one column of decisions across properties. Memory limits
  still charge the full relation for the selected form, so the same inputs
  reach the same refusal boundaries.
- **Schema import expansion limit.** `SchemaImportConfig::with_shared_expansion_limit(nodes)`
  bounds the schema nodes that the uses of generated shared property definitions read. Import
  reads a shared definition's whole body at each use, so its work and the shapes it builds grow
  with uses times the largest body, not with the artifact's size. A configuration without a
  limit, the default, reads every use and is never refused for its expansion, which keeps the compiler's
  own output importable; set the limit before importing an untrusted schema. A use that takes
  the total past the limit fails with a `SchemaImportError` naming the use. The limit counts the
  nodes of the shared body only: the members of an `enum` definition that a body references are
  counted by the enumeration limit.
- **Schema import enumeration limit.** A `$ref` to an `enum` definition becomes an `sh:in`
  list at each use, so `u` uses of an `m`-member enumeration produce `u * m` terms.
  `SchemaImportConfig::with_enumeration_expansion_limit(members)` bounds the members all uses
  copy; the default is `DEFAULT_ENUMERATION_EXPANSION_LIMIT` (4,194,304). A use that takes the
  total past the limit fails with a `SchemaImportError` naming the use and the enumeration;
  raise the limit for a trusted schema that needs more.
- **Cooperative stop.** `srl::infer_until` and `srl::infer_triples_until` take an
  `Option<&dyn StopSignal>`; `Inference::usage()` returns the `BudgetReport`.

```rust,ignore
use std::sync::Arc;
use purrdf_shapes::engine::PreparedShapes;

let prepared = PreparedShapes::new(Arc::new(shapes));
for snapshot in snapshots {                      // Arc<RdfDataset>, already projected
    let validator = prepared.bind_projected_dataset(snapshot)?;
    let report = validator.validate()?;
}
```

## Maximum throughput

- Parse shapes once and keep `PreparedShapes`; a binding resolves only dataset-local ids,
  class membership and SPARQL targets. `benches/shacl_product_reuse.rs` separates the cold
  parse-and-prepare path from restore.
- Pass an already-projected `Arc<RdfDataset>` to `bind_projected_dataset`; `bind_dataset`
  projects first. Prefer `bind_shared_dataset` or `bind_view` over a retained dataset to avoid
  a copy.
- For repeated small mutations, bind the delta with `bind_delta_with_shapes_graph` and call
  `validate_change` rather than a full validation; bind cost and validate cost are reported
  separately in `benches/shared_views.rs`.
- Ship a prepared product for process start-up instead of parsing Turtle each time.
- Plain Core constraints spend no SPARQL fuel; SPARQL-based constraints cost per focus node.

## Minimum memory

- Bind views over retained datasets rather than materializing: compatibility getters that
  need a concrete native dataset materialize it lazily once, so avoid them.
- Restore a product with `ShapesProduct::open` then `admit` to skip parsing and parse-time
  garbage; `open` alone only checks the container. Producing the product (`to_product`) is
  the peak-memory event: it re-packs and canonicalizes the shapes dataset, and is paid by a
  build tool, not by the restoring process.
- Use the governed entry points with a ceiling so SPARQL constraints cannot grow without
  bound; a trip returns `GovernedValidation::BudgetExhausted` without a report.
- `benches/frozen_eval_allocs.rs` reports allocations, requested and retained bytes per row of
  a frozen workload; use it to compare your own shapes.
- SRL: `infer` retains the full inferred dataset; the closure of a chain of `n` edges holds
  `n(n+1)/2` triples (`benches/srl_closure.rs`), so bound it with a stop signal or the
  `InferOptions` limits (`with_max_stored_facts`, `with_max_generated_terms`,
  `with_max_join_steps`, `with_max_term_generating_rounds`).
- Ontology-complete schemas share the value definition of an optional field that
  appears on several classes. Each class keeps its property key. The field points to
  a local definition outside the `Node` discriminator. Fields that record a loss tied
  to their class stay inline. The compiler moves the definition tree from the JSON
  Schema envelope to OpenAPI and rewrites local references in place.
- LinkML shares a global slot when the same optional bare reference has the same
  source key, generated name and slot URI. Each class names the slot. The emitter
  retains local attributes for required properties, annotations and constraints.
  Each use consumes expression budget and counts toward the class width. The
  document limit counts a shared slot once. The standalone `emit_linkml`
  releases its definitions and planning indexes before YAML readback. A
  shared catalog keeps its definitions until the last owner drops them.
- The dense schema coverage report holds one row per class and
  property, each with its own copy of its provenance, so it grows with cells times
  provenance. Prefer `sparse_coverage_report`, or `compile_schema_relation` when the report
  is not needed, and state a `with_coverage_memory_limit` so an oversized request is refused
  with the bytes it needs. The relation interns provenance (one record per distinct value,
  referenced by a four-byte index per cell). The limit counts the cell rows and provenance
  of the form requested (a dense row is a `SchemaClassPropertyCoverage` plus its class IRI
  and its own provenance; a sparse or relation-only cell is one `SchemaCoverageDecision`
  beside the shared records). `compile_schema` and `compile_schema_relation` check the limit twice. The relation check
  runs first, before any cell is allocated, and counts the cell rows, the provenance, and a
  conservative count of what each cell's property definition allocates: its key and IRI, its
  ranges, its datatype set (a non-empty set allocates a node whatever its size), its owners
  and restrictions, the node capacity of the maps that hold them (a class's property map
  is charged the nodes its worst case needs), the status map, the report rows of the form,
  and in the sparse form an exception row per cell, the class list and a second copy of
  the provenance table. A shaped-only build allocates no property definition and is
  charged none. The emission check runs after the relation is built and adds an estimate of
  the schema to emit: one cell of each distinct kind (a property with its restriction
  owners) is emitted into a scratch context and measured, each cell is charged its kind's
  measure, and the class bodies, the node discriminator and every restriction fragment are
  measured the same way. The emission term reserves twice the tree payload for
  container capacity, including shared definitions and each reference, plus twice
  both documents' pretty text (a growing string reaches twice its length) plus the loss
  ledger, and it is reported in `emission_bytes`. The count's work and memory grow with the
  distinct kinds, not with the cells. A request with no limit skips both checks.

  What each check bounds. The relation count is conservative and is measured: a test builds
  the relation in each form at an eighth, a quarter and a half of the bench ontology, and
  with a datatype range on every property, and requires the bytes it retains to stay within
  the count made before the build (table below). It is a count of the relation's own
  allocations, not a proof for every ontology, and it does not cover the class bodies,
  restriction fragments and facts the build derives beside the cells, nor the facts the
  count itself reads, which are allocated before the check. Because a class's property map
  is charged its worst case, an ontology whose domains exclude most cells is charged for
  cells it never builds. The emission term is an estimate, not a guarantee: it samples one
  cell per kind and counts the catalog definitions the scratch catalog holds (shared field
  definitions included). It omits shapes-derived class bodies, properties skipped by
  augmentation, vocabulary enumerations, annotations, the catalog definitions only
  production emission generates, and allocator and map overhead. On the generated
  ontology the required bytes exceed the measured peak (table below); a different
  ontology can sit closer to or below its estimate. A limit therefore
  refuses an oversized relation before it is built, and an oversized emission with the
  margin measured here.

  Run `cargo bench --locked -p purrdf-shapes --bench schema_surface_alloc -- 8`
  to measure an eighth of the generated ontology. Its 266 classes, 101
  properties and 407 restrictions produce 26,866 cells. The sparse form
  retains 2,465 rows and 508 distinct provenance records. All cells emit
  fields. JSON Schema occupies 10,532,143 bytes and OpenAPI occupies
  11,698,260 bytes.

  The table gives whole-process allocation counts for one run on Linux
  x86_64 with a Ryzen AI Max+ 395 and Rust nightly `5df8c02af` in the bench
  profile. The package rows use a separate fixed fixture at one sixty-fourth
  scale. The refusal row isolates the cost of rejecting a malformed
  `enum` with one MiB of trailing whitespace. The three packages share one catalog built inside the measurement
  window. The vocabulary row loads the three SHACL vocabulary graphs from
  an already parsed dataset. The triple rule uses the focus as subject and
  object for 512 nodes and produces a dataset with 1,024 quads.

  | Operation | Allocations | Requested bytes | Retained bytes | Peak bytes |
  |---|---:|---:|---:|---:|
  | GraphQL alone | 445,600 | 18,403,867 | 2,255,868 | 4,060,423 |
  | GraphQL refusal | 27 | 1,244 | 44 | 854 |
  | GraphQL, TypeScript and Pydantic | 1,090,030 | 57,959,619 | 4,450,352 | 6,800,615 |
  | Vocabulary loading | 12,845 | 1,773,506 | 227,186 | 348,382 |
  | Triple rule | 65,446 | 8,821,971 | 51,639 | 2,163,801 |
  | `coverage_report` | 293,798 | 26,854,537 | 9,077,850 | 13,472,782 |
  | `sparse_coverage_report` | 156,753 | 16,983,572 | 536,229 | 4,687,912 |
  | `class_expression_report` | 149,992 | 16,264,316 | 293,854 | 4,391,988 |
  | `compile_schema` | 1,960,538 | 212,556,823 | 42,632,346 | 81,574,002 |
  | `compile_schema_relation` | 1,816,735 | 201,968,954 | 33,554,496 | 72,496,152 |

  Bounded emission. `stream_schema_relation` writes the JSON Schema or the OpenAPI document
  to a caller's `io::Write` one definition at a time. A class definition is dropped as soon
  as it is written, so the peak grows with the class count and the shared definitions, not
  with the number of class and property pairs written. The streamed peak holds the
  assembled relation, the class being written, and, until the document ends, the keys of
  the definitions written (to refuse a repeated key), the loss ledger, the
  value-vocabulary enumerations, the shared field and catalog definition bodies (written
  once, at the end, because the classes that use them are still being emitted) and the
  `Node` definition, which grows with the number of classes. Shared field definitions stay
  shared: each is written once and every class references it. The document holds the same
  schema as the materialized one (same length, same members, same losses, same key) with its
  definitions in the order they are produced, not in key order, because a definition is
  written when it is complete and the later definitions are known only after the classes are
  emitted. The request's memory limit bounds the relation, enforced when it is assembled;
  the schema is not held, so no estimate of it is added for a streamed document. A failed
  emission leaves an incomplete document in the sink, which the caller discards.
  `SchemaCompileRequest::assemble_relation` builds the relation once; its `compile`,
  `compile_document` and `stream` then emit from it, so a consumer that needs both
  documents assembles once.

  Run `cargo bench --locked -p purrdf-shapes --bench schema_emission_phases --no-run`, then
  the produced binary as `schema_emission_phases <input> <phase> [<ontology> <namespaces>]`.
  The input is a scale divisor of the generated ontology, or a directory of SHACL shape
  files with the OWL projection and a namespace table (`prefix<TAB>namespace` rows, the
  first naming the primary prefix) as the next two arguments. The phase is `counts`,
  `assemble`, `materialize` (both documents), `materialize_json_schema` or
  `materialize_openapi` (one document held as one string), or `json_schema` or `openapi`
  (one document streamed to a sink that keeps nothing). Each phase is its own process,
  because a peak resident set cannot be reset. The scope columns are the shared harness
  (`WholeProcessWindow`), opened around the phase alone: for an emission, after the fixture
  is parsed and the relation assembled. `VmHWM` is the process's peak resident set, which
  includes the parsed fixture and the assembled relation, held by every emission row. A
  streamed document is compared with the same format materialized alone. One run on Linux
  7.3.8 x86_64 (32 hardware threads), rustc nightly `5df8c02af`, bench profile.

  Generated ontology of `tests/support/coverage_corpus.rs`, one eighth of the classes and
  properties (266 classes, 26,866 cells) and in full (2,132 classes, 1,735,448 cells; the
  documents are 248,136,244 bytes of JSON Schema and 288,940,820 of OpenAPI):

  | Scale | Phase | Allocations | Requested bytes | Scope peak bytes | Process peak RSS (KiB) |
  |---|---|---:|---:|---:|---:|
  | 1/8 | assemble relation | 313,513 | 34,964,722 | 15,209,652 | 32,164 |
  | 1/8 | materialize both documents | 1,503,539 | 167,024,658 | 60,781,629 | 90,468 |
  | 1/8 | stream JSON Schema | 1,443,306 | 123,594,394 | 891,447 | 33,312 |
  | 1/8 | stream OpenAPI | 1,515,772 | 131,766,272 | 1,077,889 | 33,476 |
  | 1 | assemble relation | 6,108,611 | 868,180,975 | 699,714,343 | 774,032 |
  | 1 | materialize both documents | 35,312,373 | 3,790,579,044 | 1,782,685,371 | 2,467,164 |
  | 1 | materialize JSON Schema | 31,646,235 | 2,599,548,101 | 1,091,520,940 | 1,869,592 |
  | 1 | stream JSON Schema | 31,732,741 | 2,647,271,943 | 6,940,678 | 776,688 |
  | 1 | materialize OpenAPI | 35,311,694 | 3,252,641,737 | 1,514,248,304 | 2,228,308 |
  | 1 | stream OpenAPI | 35,420,595 | 2,814,688,106 | 8,217,620 | 777,816 |

  A producer's recovered schema input: 2,892 properties, 5,786 eligible classes
  (16,733,112 eligible pairs), 15,241 explicit rows, 6,884 provenance records and
  10,087,738 admitted unshaped fields by the sparse coverage report. The documents are
  995,375,902 bytes of JSON Schema and 1,191,003,729 bytes of OpenAPI:

  | Phase | Allocations | Requested bytes | Scope peak bytes | Process peak RSS (KiB) |
  |---|---:|---:|---:|---:|
  | assemble relation | 32,516,803 | 5,156,121,130 | 4,387,989,795 | 4,729,656 |
  | materialize both documents | 147,915,411 | 15,500,806,504 | 7,884,321,609 | 11,793,988 |
  | materialize JSON Schema | 127,674,249 | 10,565,774,787 | 5,098,338,980 | 9,956,244 |
  | stream JSON Schema | 127,843,749 | 11,462,096,204 | 26,810,842 | 4,741,800 |
  | materialize OpenAPI | 147,914,227 | 13,351,314,457 | 6,810,578,170 | 11,585,472 |
  | stream OpenAPI | 148,142,176 | 12,351,352,574 | 27,207,994 | 4,744,884 |

  Within each format the streamed emission peaks at 27 MB of scope against 5.1 GB
  (JSON Schema) and 6.8 GB (OpenAPI) materialized. Streaming either document peaks at
  4.52 GiB of resident set, the assembled relation plus 27 MB, so a consumer that emits
  both holds the relation once and stays at that figure; materializing both documents
  reaches 11.25 GiB; the resident set of a materializing run varies with allocator state
  from run to run, while its scope peak does not. A pipeline
  stage under a shared ceiling of 20 GiB (20,971,520 KiB) uses 22.6 percent of it at the
  streamed peak; the other stages of that pipeline are not measured here.

  The dense relation requires 30,680,930 bytes and the emission estimate
  adds 70,596,294 bytes. At the combined limit of 101,277,224 bytes,
  compilation succeeds at the same peak as an unlimited request. A one MiB
  limit refuses compilation before cell allocation, with a peak of 3,008,566
  bytes. The relation limit alone refuses emission at a peak of 24,283,054
  bytes.

  The relation count against the bytes the built relation retains, by form (the retained
  bytes are measured around the build; the count is made before it):

  | Scale | Form | Retained | Counted |
  |---|---|---|---|
  | one eighth | relation only | 11,629,370 | 21,819,085 |
  | one eighth | sparse | 12,165,599 | 25,369,895 |
  | one eighth | dense | 20,707,220 | 30,680,930 |
  | one quarter | relation only | 43,921,356 | 71,759,765 |
  | one quarter | sparse | 45,128,538 | 85,506,956 |
  | one quarter | dense | 79,244,937 | 106,215,711 |
  | one half | relation only | 167,664,800 | 255,153,141 |
  | one half | sparse | 170,335,955 | 309,179,147 |
  | one half | dense | 305,911,616 | 389,925,086 |

  With a datatype range on every property the counts at an eighth are 32,761,419,
  36,420,697 and 47,003,332 bytes against 22,542,717, 23,187,414 and 37,000,635 retained.


## Trade-offs

SPARQL rule preflight keeps the original parser or IRI error in fallible
storage. Each rule carries its combined document index. A rejected cycle
retains locations for its member rules. Missing and duplicate table entries
retain only the key and the applicable indices. Inspection borrows those
fields and the nested error. Table resolution borrows each imported text
and uses the resolved IRI list to identify unused entries.

- Prepared state costs memory per retained `PreparedShapes`; per-snapshot bindings are small
  but hold their dataset.
- The change path trades a dependency-footprint walk for less validation, and returns a
  superset; `Everything` pays for a full validation anyway.
- Complete reports (`validate_complete_dataset`) retain the exact data and shapes
  acquisitions beside each report, which costs more than the closed report.
- Counting the emitted schema emits one cell of each distinct kind first, so a bounded
  compilation pays that sample before its emission; an unbounded one does not. The count is
  an estimate with a measured margin, not a proof.
- A sparse or relation-only coverage build keeps no per-cell rows, so a consumer that needs
  every row calls `SchemaSparseCoverageReport::expand` and pays the dense size then; the
  dense report also pays the up-front count of cells and provenance, a pass over the cells
  that allocates nothing per cell.
- Importing a schema with shared field definitions trades the artifact's size for per-use
  work: the compact form is smaller than the inline form, and reading it costs the inline
  form's work at each use. An enumeration that a definition references expands the same way,
  unbounded by the limit.
- The parallel phases run on the calling `purrdf-par` pool; see [choosing the thread count and pool](../../docs/HOW_TO_OPTIMIZE.md#choosing-the-thread-count-and-pool).

## Target and path evaluation

A single class target can consume the distinct asserted and derived
instances directly. Mixed target sets still combine overlapping IDs
before canonical sorting. Path evaluation compacts repeated IDs in
first-seen order in the existing buffer. This keeps the buffer's
capacity until the result is dropped. SPARQL result conversion moves
owned lexical buffers and preserves the scope of blank nodes.

The Rust generator writes field declarations directly into the admitted
source buffer. Use the `document_counts` bench in `purrdf` to measure
generation with a prepared schema request.

## Resource validation

Reuse `PreparedShapes` and call `bind_resource_graph` with a shared dataset
and an exact selector. The view probes the selected graph in the original
indexes. A shapes graph in SPARQL shares the same selection. A missing
graph keeps its name and the source dictionary and exposes zero rows.
If the composite cannot retain the whole source, SPARQL uses one compact
copy of the selected graph. Core keeps the original view. Set the composite
budget with `bind_resource_graph_with_limits`. Both the copy and the
composite with the shapes graph must fit. Check `view_stats` for this copy.
`RustModels::validate` prepares a copy of the borrowed shapes on its
first call. Repeated calls share the analysis. Source generation alone
does not trigger preparation.

For native graph unions, wildcard graph index runs keep identical triples
adjacent. Remembering the previous triple suffices for ordinary rows.
Statement overlays track only overlay duplicates. Full union scans with
more than one statement row per sixteen ordinary rows merge the sorted
streams against the ordinary rows. Sparse and selective probes use indexed
membership. The native cardinality estimate is an upper bound,
so overlapping graphs can increase the estimate without increasing results.
Subject-bound estimates use the native statement order. Other selective
estimates bound the overlay by its row count to avoid building secondary
indexes. An exhausted scan
over all subjects can prove that the selected graph has no reifiers or
annotations. The view remembers that fact and skips those tables on
later probes. A predicate or object mismatch alone cannot prove absence.
Composite and delta unions retain general duplicate detection. Their boxed
iterators filter the requested predicates and objects without carrying the
native graph's empty-statement hint.

Run `cargo bench -p purrdf-shapes --bench resource_counts -- --counts`
on Linux for allocation reports and retired user instructions. Validation
reuses the parsed shapes and immutable source. The `validate` row
includes shape preparation and the `reuse` row starts with prepared
shapes. Both include selection, binding and validation and retain the
report until the window closes. The `bind` and `evaluate` rows isolate
binding a warm native selection and validating a bound view.
Set `PURRDF_RESOURCE_ROWS` to vary the number of subjects and
`PURRDF_RESOURCE_SAMPLES` to vary the number of fresh child processes.
The union estimate is a bound. Use the union scan to obtain an exact count.
