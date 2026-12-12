<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing `purrdf-shapes`

This crate validates RDF data against SHACL shapes and runs SHACL Rules (SRL). The entry
types are `engine::PreparedShapes`, `engine::PreparedValidator` and the `srl` module. See the
[README](README.md) for the contract.

## Automatic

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
- **Semi-naive rules.** `srl::infer` evaluates a recursive rule by per-rule deltas, and skips
  a decomposition anchored at an atom that gained no row (`benches/srl_closure.rs`).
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
  the relation with no per-cell report rows.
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
- Schema coverage on a large ontology: the dense report holds one row per class and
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
  measured the same way. The emission term is twice the definitions' tree bytes plus twice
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
  cell per kind and omits shapes-derived class bodies, properties skipped by augmentation,
  vocabulary enumerations, annotations, catalog definitions, and allocator and map
  overhead. On the generated ontology the required bytes exceed the measured peak (table
  below); a different ontology can sit closer to or below its estimate. A limit therefore
  refuses an oversized relation before it is built, and an oversized emission with the
  margin measured here.

  `benches/schema_surface_alloc.rs` measures it on a generated ontology of 2,132 classes,
  814 properties and 3,258 existential restrictions fanned out over a class tree (1,735,448
  cells; release profile, whole-process counting allocator, one host; bytes and counts, not
  timings):

  | Row | Retained bytes | Peak bytes | Allocations |
  |---|---|---|---|
  | `coverage_report` before | 640,047,461 | 1,799,004,452 | 21,203,546 |
  | `coverage_report` (dense, interned) | 544,902,325 | 1,255,633,491 | 14,164,180 |
  | `sparse_coverage_report` | 5,852,150 | 714,632,478 | 5,434,448 |
  | `class_expression_report` (relation only) | 2,352,276 | 710,739,902 | 5,367,773 |
  | `coverage_report` refused at a one MiB limit | 0 | 42,339,711 | 1,084,450 |

  The sparse form holds 34,802 rows and 4,072 distinct provenance records for those
  cells. A refusal needs only the facts, so it peaks at a few percent of a build.

  The compile path on the same generator at an eighth, a quarter and a half of that scale
  (26,866, 108,199 and 433,862 cells; the full scale is the relation row above plus an
  emission that grows with the cells). Unbounded `compile_schema`; the same request
  refused by a one MiB limit (the relation check, before any cell is built); the request
  admitted by the relation bytes alone, which builds the relation and refuses the emitted
  schema; and the request admitted by the total the second refusal named:

  | Scale | `compile_schema` peak | Refused peak (relation) | Relation bytes | Refused at emission peak | Required bytes | Admitted peak |
  |---|---|---|---|---|---|---|
  | one eighth | 330,276,417 | 4,384,163 | 30,680,930 | 25,655,707 | 389,789,922 | 330,276,417 |
  | one quarter | 1,310,858,245 | 9,748,899 | 106,215,711 | 90,393,430 | 1,523,712,469 | 1,310,858,245 |
  | one half | 5,214,950,348 | 20,369,799 | 389,925,086 | 329,527,465 | 6,008,212,614 | 5,214,950,348 |

  A refusal on the relation allocates no cell, so its peak is the order of
  `coverage_report/dense_refused`. The required bytes are 1.18, 1.16 and 1.15 times the
  unbounded peak.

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
- The parallel phases run on the calling `purrdf-par` pool; see [choosing the thread count and pool](../../docs/HOW_TO_OPTIMIZE.md#choosing-the-thread-count-and-pool).
