<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing the Python package

`purrdf` for Python is a PyO3 surface over the one Rust engine; see the
[README](./README.md) for the API. This file states what the binding does for a caller
and how to shape use for speed or for memory.

## Automatic

- **Graph names.** A constructed dataset lends its original graph terms
  to the serializer while it reports a single-graph format refusal. The
  sorted list stores a spelling and a borrowed term per distinct name.

- `query_gts_attachments` borrows immutable bytes and releases the GIL
  for the complete read, search and query. Disable `indexed` to omit
  the per-column lookup tables. The result retains the search coverage.
  The `statements` and `dictionary` arguments borrow their source term
  arenas. These relations and `values` retain physical witnesses in
  addition to the visible RDF dataset.

- **Public GTS shards.** `GtsShardSet` copies admitted input bytes
  once, then releases the GIL during certification and query execution.
  Reuse the certified handle for queries over the same publication.
  A range callback on `query_evidence` reacquires the GIL for each
  uncached member read and copies the exact bytes into an admitted buffer.
- **The GIL is released for heavy work.** Parsing, serialization, canonicalization, GTS
  fold and emit, SPARQL query and update evaluation, SHACL and ShEx validation,
  entailment materialization, slice analysis, SSSOM and ranked retrieval convert
  Python arguments to plain Rust data, run the engine through `Python::detach`, and
  build Python results after reacquiring the GIL. Other Python threads make progress
  during a long native call. A rule-inventory lookup (`entail.rules`) is a static table
  read and does not release it.
- **Same engine, same bytes.** Codecs are first-party and byte-deterministic, and
  results are the same as in the Rust, C and WebAssembly surfaces.
- **Copy-on-write store.** `Store` mutation keeps a copy-on-write delta over a frozen
  base, and queries read one frozen snapshot.
- Wheels bundle the native extension, so there is no build step for the caller.

## Opt-in

- **Compile a JSON-LD context once** with `purrdf.CompiledJsonLdContext(options)` and
  pass it to `purrdf.serialize_jsonld(..., context=context)` for every serialization.
- **Reuse prepared shapes.** `shapes.Shapes(shapes_ttl).validate_nt(data_nt)` parses the
  shapes graph once for many data graphs, and `shapes.pack_product` writes a prepared
  product.
- **Prepare a repeated query.** `Store.prepare(query, parameters=[...])` parses and
  admits the query once and returns a `PreparedQuery`; `PreparedQuery.run(bindings)`
  binds the declared parameters and runs it against the store's current contents.
  `Store.query` parses and admits its text on every call. A `PreparedQuery` is not
  thread-safe; give each thread its own.
- **Checkpoint after a bulk load.** `Store.checkpoint()` folds the delta into the base,
  so change-based validation (`PreparedShapes.validate_store_changes`) sees only later
  mutations. It is a real compaction: cheap once after a load, expensive in a tight
  loop.
- **Governed queries.** `Store.query_governed(query, fuel=..., deadline_ms=...,
  max_answers=..., max_intermediate_cells=..., max_scratch_bytes=...)` bounds a query;
  `no_ceiling=True` removes ceilings and metering. `cancel=` takes a
  `CancellationToken`.
- **Limits for hostile input.** `purrdf.GtsBlobLimits(...)` is required, with all five
  fields or the string `"unbounded"`, on `gts_columnar_rows_from_bytes`,
  `gts_columnar_parquet_from_bytes` and the `gts_to_*` exports.
- **Rule limits.** Rules runs stop at 16384 term-generating rounds and at a generated-term
  budget of max(65536, 4 x distinct input terms) by default. Stored facts and join steps
  have no ceiling unless `max_stored_facts` or `max_join_steps` is set; each limit is a
  keyword argument, as the README describes.

```python
import purrdf

store = purrdf.Store()
store.load(path="data.nt", format=purrdf.RdfFormat.N_TRIPLES)  # not run here
store.checkpoint()
```

## Maximum throughput

- Load whole documents with `Store.load` or `purrdf.parse` instead of adding quads one
  at a time; each `add` crosses the boundary. `Store.bulk_load` is an alias of `load`
  and runs the same path.
- Pass `bytes` or `path=` to `load` to avoid building a Python string first.
- Run independent queries from several threads: the engine releases the GIL, so
  threads overlap on native work.
- Reuse the compiled JSON-LD context and prepared shapes across calls.
- Prefer the native API (`purrdf.Store`, `purrdf.parse`) to the `purrdf.compat.rdflib`
  layer for hot paths, since the compat layer adds Python-level adaptation. The
  report-only harness `benchmarks/bench_compat.py` (`make bench-python`) compares the
  shim with real rdflib on your host; the documented ratios are illustrations, not
  guarantees.

## Minimum memory

- Set `max_answers`, `max_intermediate_cells` and `max_scratch_bytes` on queries.
- Use the `serialize(input, output, format)` overload that writes to an `IO[bytes]`
  instead of building the whole document as `bytes`.
- `gts_columnar_rows_from_bytes` and `gts_columnar_parquet_from_bytes` are eager:
  admitted blobs, rows and the returned Parquet bytes are held in memory. The
  `gts_to_sqlite`, `gts_to_duckdb` and `gts_to_parquet` exports stage inline blobs in
  temporary files, and `gts_to_parquet` (which `gts_to_duckdb` loads from) writes
  each Parquet chunk to its file as it is produced; the input bytes, the RDF dataset
  and (for SQLite) the rows stay resident. `GtsBlobLimits` counters are admission charges, not a
  process-memory bound.
- Drop stores and snapshots you no longer need; a checkpoint rebuilds the base.

## Trade-offs

Releasing the GIL helps only when several threads have native work. A checkpoint trades
a one-time rebuild for smaller later deltas. Governors bound cost and add metering;
`no_ceiling=True` trades the bound for speed. Tight GTS limits turn a large blob into a
typed omission rather than memory use.

`benchmarks/bench_compat.py` takes `--sizes` (default 1000, 10000, 100000),
`--repetitions` (default 5) and `--json`; its time grows with both. It is report-only
and not a production path.

## Shared SHACL input

Dataset validation passes a shared native dataset to the validator.
Reuse prepared shapes for repeated runs. Text input still incurs a parse
for each call.

## Projection and product errors

Projection and SHACL product exceptions expose native cause data on the
failure path. Read `native_cause` or `native_cause_json` for typed details
without parsing the exception message.
