<!-- SPDX-License-Identifier: CC-BY-4.0 -->
# Optimizing with `purrdf`

`purrdf` is the umbrella facade. It re-exports `purrdf-rdf` at the root and the
other published crates under modules (`columnar`, `gts`, `sparql`, `shapes`,
`shex`, `entail`, `datalog`, `geo`, `text`, `hnsw`, `retrieval`, `validate`,
`iri`, `xsd`, `events`, `viz`, `slice`, `markdown`, `mime`, `json`, `toml`,
`yaml`, `glob`, `regex`). Overview in the [crate README](README.md).

The root and the re-export modules have no engine of their own to tune:
every optimization is the one of the crate behind the module, so follow that
crate's `OPTIMIZATIONS.md`:

- Root parse and serialize: [`purrdf-rdf`](../rdf/OPTIMIZATIONS.md).
- Dataset IR, canonicalization, views: [`purrdf-core`](../rdf-core/OPTIMIZATIONS.md).
- `purrdf::columnar`: [`purrdf-columnar`](../columnar/OPTIMIZATIONS.md).
- See [`purrdf-regex`](../regex/OPTIMIZATIONS.md) for `purrdf::regex`.
- `purrdf::iri`, `purrdf::xsd`, `purrdf::events`:
  [iri](../iri/OPTIMIZATIONS.md), [xsd](../xsd/OPTIMIZATIONS.md),
  [events](../rdf-events/OPTIMIZATIONS.md).

## Automatic

Nothing beyond the sub-crates. There are no Cargo features, so every consumer gets
the same code paths; there is no feature to enable for speed or to disable for
size.

## Opt-in

Code that lives in the facade itself:

- **GTS to Parquet in one step.** `prepare_gts_columnar` and
  `prepare_gts_columnar_with_read_limits` build a columnar export from a GTS
  file under blob and whole-read ceilings;
  `prepare_gts_columnar_to` and `prepare_gts_columnar_to_with_read_limits` hand
  inline blobs to a caller-owned `GtsBlobStager` and return a
  `GtsStagedColumnarSource` without retained payloads, so inline blob payloads
  need not be held resident. Blob admission is explicit
  (`GtsBlobLimits`) and omissions are reported.
- **Embedding artifacts.** `EmbeddingStreamWriter` writes a PURREMB artifact to an
  initially empty seekable output, retaining one row buffer and one digest state
  per projection; it requires rows in strictly increasing `TargetId` order per
  matrix (`next_matrix` names the next one). `EmbeddingBuilder` accepts rows in
  any order and builds the artifact resident. `verify_embedding_source`
  and `verify_external_pack` check attachments.
- **Governed entailment.** `query_with_entailment_governed` and
  `query_with_entailment_closure_governed` run a query under the governor's
  limits, returning a `GovernedEntailment`. `EntailmentClosure` configures the
  regime, the `owl:imports` table and the closure's evaluation limits
  (`with_limits`); `ClosureRelations` rebuilds dataset-derived relations over the
  closure (`ClosureRelations::NONE` when none are). See the `reasoning` module
  docs for contracts.

```rust,ignore
// Reach the same parallel-capable parser through the facade.
let ds = purrdf::parse_dataset(&bytes, "application/n-quads", None)?;
```

## Maximum throughput

Use the entry points named in the per-crate pages. Through the facade, depend on
`purrdf` alone and call the root functions; there is no speed difference from
calling `purrdf-rdf` directly because the root re-exports it.

## Minimum memory

Prefer the streaming and writer-based entry points of the sub-crates, and the
`_to` forms of `prepare_gts_columnar` for large GTS blobs.

## Measure typed document writes

Run `cargo bench -p purrdf --bench document_counts -- --counts` on Linux
with user instruction counters available. The benchmark measures TOML,
XML and YAML reads and writes and SHACL Rust generation. It retains the output
through each window, checks decoded records or generated field counts
afterward and excludes input construction. Set `PURRDF_DOCUMENT_ROWS`
and `PURRDF_DOCUMENT_SAMPLES` to vary the workload and sample count.

## Trade-offs

The facade compiles every module, which costs build time and not run-time
performance. A binary that needs only the codecs can depend on `purrdf-rdf`
directly to compile less.
