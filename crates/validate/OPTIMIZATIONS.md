<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing `purrdf-validate`

`purrdf-validate` is the string boundary over the SHACL engine, entailment,
rules and SARIF rendering. Its string-in, string-out calls parse their inputs on
every call, so performance depends on how much work you keep out of that path.
The contract is in the [README](README.md).

## Automatic

- **Public shard exports.** `Release::publish` retains one immutable
  object per distinct member and one for the set. A table keyed by
  state and projected dataset shares member selections across intervals
  while preserving each bound and blank map. The builder selects each
  member from its locator, close and manifest. It charges all
  representations and discovery against one output budget. Discovery
  keeps binary digests and lengths in one reserved member vector. The
  compact writer borrows this vector and the Rete metadata and reports
  storage refusals before the host activates the site.
  Site admission checks each ASCII hostname under a fallible storage
  account. It releases normalization scratch after each A-label and
  retains the active routes if a replacement cannot be checked.

- **Public GTS shards.** `ShardInputs` checks the combined encoded
  size of the set, members and sources before allocating each pair.
  `ShardQueries` reuses the certified archive with fresh range and
  workspace accounts per operation. A prepared `ShardPlan` retains
  query terms across executions. Its scans keep witnesses and
  consulted blocks so a caller can inspect incomplete coverage.
  A VALUES table selects a driving triple that binds every column.
  Equal restrictions share one consultation, preserving input order
  and multiplicity before the remaining joins.
  Supply member ranges through `query_evidence_ranges` after certification
  to release resident publications at the cost of per-query reads.
  Shard requests and reopening approvals share one allocation account
  per document across the JSON tree, record fields and arrays. Decoding
  preserves the original members so duplicate names remain detectable.
- **Byte-deterministic reports.** The same inputs always produce the same SARIF
  JSON; the crate samples no clock (invocation times are caller-supplied).
- **One implementation for every host.** Python, WebAssembly, C and the command
  line route through these functions, so a fix or speedup here reaches all of
  them.
- **Options travel with the call.** `validate_with_shapes_product` reuses the
  admitted shapes value when the request's `ValidationOptions` equal the
  product's, and clones the shapes value only when they differ.
- **Change-scoped validation.** `validate_changes_to_sarif_string` validates a
  data graph plus added and removed rows through the engine's change path and
  returns the `ChangeScope` it validated (for example
  `ChangeScope::Bounded { focus_nodes }`); a change that moves a
  `sh:shapesGraph` link falls back to `ChangeScope::Everything`.

## Opt-in

| Need | Call |
|---|---|
| Compile shapes once, validate many times | `pack_shapes_product(shapes_ttl, base, imports, &mut control)` once; then `validate_with_shapes_product(&product, data_nt, &options)` per data graph |
| Hold the prepared shapes in process | `admit_shapes_product(&product)` returns `PreparedShapes` |
| Bind a product to its expected identity | `validate_with_shapes_product_expecting`, `admit_shapes_product_expecting` |
| Validate an edit instead of the whole graph | `validate_changes_to_sarif_string` |
| Bound rule runs | `RuleLimits { max_term_generating_rounds, max_generated_terms, max_stored_facts, max_join_steps }` (`None` selects the finite engine default for rounds and generated terms, and no ceiling for stored facts and join steps) |
| Bound materialization | `MaterializeLimits { max_stored_facts, max_join_steps, max_term_arena_bytes, host }` |
| Governed query calls | `governors::from_parts` |

```rust,ignore
use purrdf_validate::{SarifOptions, pack_shapes_product, validate_with_shapes_product};

// Once: parse and prepare the shapes, write the product bytes.
let product = pack_shapes_product(shapes_ttl, None, &[], &mut control)?;
// Many times: only the data graph is parsed per call.
for data_nt in graphs {
    let sarif = validate_with_shapes_product(&product, data_nt, &SarifOptions::default())?;
}
```

## Maximum throughput

- **Do not call `validate_to_sarif_string` in a loop with the same shapes.** It
  takes the shapes as Turtle text, so shapes parsing and import resolution
  repeat on each call. Pack a product once instead.
- **`validate_with_shapes_product` restores the product on every call**
  (`restore_shapes_product_with_options` runs inside it). For a Rust caller that
  validates many graphs in process, call `admit_shapes_product` once and keep
  the `PreparedShapes`; validate each data graph through the shapes engine with
  `prepared.bind_shared_dataset(data)?.validate()?` (`data` an
  `Arc<RdfDataset>`; `bind_dataset(&data)` takes a borrowed dataset and builds
  an owned projection), set request options once with
  `PreparedShapes::with_validation_options`, and render with
  `report_to_sarif_string(&report, &options)`. The product path calls
  `validate_shared_dataset` on the selected `PreparedShapes` and reuses its
  analysis.
- **Validate edits with the change path** when the data changes by a small
  delta; a bounded scope validates only the affected focus nodes.
- **Data graphs are N-Triples text.** Producing N-Triples once and passing the
  same string avoids reserialization.
- **Keep the import table small and complete.** Every shapes-graph entry point
  resolves `owl:imports` from the table you pass; an unresolved import is a
  refusal, not a silent omission.
- **Parallelism.** None in the crate; validation calls are independent.

## Minimum memory

- **Bound rule and entailment runs** with `RuleLimits` and `MaterializeLimits`;
  `None` imposes no logical ceiling on `MaterializeLimits` or on the stored-fact and
  join-step fields of `RuleLimits` (rounds and generated terms keep finite defaults), so
  set them for untrusted input. A run past
  a limit fails naming the limit and the knob.
- **Use change-scoped validation** to avoid re-validating a full graph.
- **Free the product bytes or `PreparedShapes`** when finished.
- **No streaming interface.** Documents are in-memory strings.

## Trade-offs

- A packed product removes shapes parsing from every call but must be stored
  and admitted; a product written by another build can be refused (a
  `StageId` refusal), and `rebuild_shapes_product` re-derives the preparation
  from the carried dataset at extra cost.
- The change path narrows the work but returns `ChangeScope::Everything`, a
  full validation of the mutated graph, when the shapes graph has no bounded
  footprint (its constraints read through SPARQL query text) or when a change
  moves a `sh:shapesGraph` link, so do not assume a bounded run. A bounded
  report covers only the affected focus nodes: its `conforms` means the change
  introduced no violation, not that the graph conforms.
- Limits bound memory and time but refuse legitimate large runs.

`tests/evaluation_limits.rs` and the DL budget tests exercise the limits; the
repository holds no recorded throughput figures for this crate, and it has no
bench target.

## Prepared SHACL products

Validation retains the parsed dataset and binds the prepared shapes to a
shared view. Matching validation options reuse the preparation. A request
with different options creates its own configured preparation.

## Validation refusals and reasoning limits

Rule preflight keeps the native refusal in a fallibly allocated box. The
visitor borrows its import table errors and stratification cycle directly.

Product validation retains the original request refusal in shared storage.
Structured inspection borrows it before any host formatting. Positive
reasoning limits use a six-field model index and retain the exact decimal
string and parse error when conversion fails.
