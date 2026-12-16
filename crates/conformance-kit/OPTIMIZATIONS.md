<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing with `purrdf-conformance-kit`

`purrdf-conformance-kit` grades parsed RDF and query results for conformance
harnesses. It is a development library, not a production path. See the
[README](./README.md). The caller owns acquisition, parsing, engine execution and
transport; this crate only compares observations and renders reports.

## Automatic

- Comparison goes through the kernel's canonicalization, so blank-node
  correspondence is decided by one global bijection and results do not depend on
  iteration order.
- Result-set comparison retains row multiplicity and, for unordered results, treats
  header order as transport metadata; ordered results keep row positions.
- A malformed input or an exhausted comparison is a typed `GradeError` and never
  counts as a pass.
- Observation and record JSON reads project the existing value tree into model
  events in declaration order. The projection borrows text and does not build
  another tree or serialize and parse the input again.

## Opt-in

- **Bound the comparison.** `bag::compare_solutions`, `bag::canonical_solutions`,
  `report::compare_graphs` and `report::compare_contextual` take a
  `purrdf_core::CanonicalizationControl` argument. That control carries the caller's
  explicit search policy and an optional stop signal, and records per-run receipts;
  each engine invocation gets a fresh ceiling. See its documentation in `purrdf-core`
  for construction.
- Use `graph::Reader` with an explicit `GraphMatch` selection so only the intended
  graph is read.

## Maximum throughput

- Parse each corpus document once and reuse the parsed dataset for every comparison.
- Run independent cases on separate threads in the caller's harness; each comparison
  takes its own `&mut CanonicalizationControl`.

## Minimum memory

- Grade case by case and drop each parsed dataset and result set after its verdict.
- Keep inventories and reviewed-case catalogs to the cases in the current run.

## Trade-offs

A tight canonicalization control keeps worst-case time and memory bounded and turns a
hard case into a refusal that the caller must record as an outcome, not as a pass.
No benchmark in this crate states a throughput figure.

## Outcome records

The JSON tree writer retains static model field names until the value arrives
and copies each into the output object once. Sequence frames reserve their
declared member count.

## Inventory and review documents

Fixed JSON records use the model field index and write borrowed members
directly in declaration order. Outcome records share the model mapping for
ordinary fields. The outcome reader retains its native path and constructor
checks for domain-specific fields.
