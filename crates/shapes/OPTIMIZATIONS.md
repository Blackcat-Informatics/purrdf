<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing `purrdf-shapes`

This crate validates RDF data against SHACL shapes and runs SHACL Rules (SRL). The entry
types are `engine::PreparedShapes`, `engine::PreparedValidator` and the `srl` module. See the
[README](README.md) for the contract.

## Automatic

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
  provenance_bytes }`. A request without a limit is never refused for size.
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
  beside the shared records). It does not count the per-class property definitions the
  relation keeps for schema emission, nor the emitted schema, which grow with the included
  cells.
  `benches/schema_surface_alloc.rs` measures it on a generated ontology of 2,132 classes,
  814 properties and 3,258 existential restrictions fanned out over a class tree (1,735,448
  cells; release profile, whole-process counting allocator, one host; bytes and counts, not
  timings):

  | Row | Retained bytes | Peak bytes | Allocations |
  |---|---|---|---|
  | `coverage_report` before | 640,047,461 | 1,799,004,452 | 21,203,546 |
  | `coverage_report` (dense, interned) | 544,902,325 | 1,255,633,491 | 14,124,726 |
  | `sparse_coverage_report` | 5,852,150 | 714,642,846 | 5,395,008 |
  | `class_expression_report` (relation only) | 2,352,276 | 710,729,534 | 5,328,305 |
  | `coverage_report` refused at a one MiB limit | 0 | 42,323,471 | 1,044,974 |

  The sparse form holds 34,802 rows and 4,072 distinct provenance records for those
  cells. The remaining peak of the sparse and relation-only forms is the relation's
  per-class property definitions, which the limit does not bound; a refusal needs only the
  facts, so it peaks at a few percent of a build.

## Trade-offs

- Prepared state costs memory per retained `PreparedShapes`; per-snapshot bindings are small
  but hold their dataset.
- The change path trades a dependency-footprint walk for less validation, and returns a
  superset; `Everything` pays for a full validation anyway.
- Complete reports (`validate_complete_dataset`) retain the exact data and shapes
  acquisitions beside each report, which costs more than the closed report.
- A sparse or relation-only coverage build keeps no per-cell rows, so a consumer that needs
  every row calls `SchemaSparseCoverageReport::expand` and pays the dense size then; the
  dense report also pays the up-front count of cells and provenance, a pass over the cells
  that allocates nothing per cell.
- The parallel phases run on the calling `purrdf-par` pool; see [choosing the thread count and pool](../../docs/HOW_TO_OPTIMIZE.md#choosing-the-thread-count-and-pool).
