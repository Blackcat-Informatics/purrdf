<!-- SPDX-License-Identifier: CC-BY-4.0 -->
# Optimizing with `purrdf-rdf`

The codec and GTS-adapter layer over `purrdf-core`. Overview in the
[crate README](README.md). Benches in `benches/`: `native_codecs`,
`stream_parse_alloc`, `gts_ingest`, `flat_view_canon`, `archive_scope`, `segment_set` and others (report-only).

## Automatic

- **Chunk-parallel N-Triples and N-Quads.** `parse_dataset` routes those two
  formats through a chunk-parallel tokenizer (`purrdf-par`) when the input is at least
  1 MiB; below that it stays sequential with no added overhead. Chunks are
  line-aligned, between 256 KiB and 4 MiB, and are rejoined in document order, so
  the dataset is byte-for-byte what the sequential path produces. Chunk size
  follows `purrdf_par::current_num_threads()`, so the parse runs on the calling
  pool; on `wasm32` the chunks run in order on the calling thread.
- **One lowering path.** Streaming, sequential and parallel parsing all call the
  same per-line grammar and the same lowering.
- **Deterministic output.** Serializers sort canonically, so the bytes do not
  depend on interning order.
- **Hot path stays zero-cost.** Span tracking is a separate monomorphization; the
  default path pays nothing for it.

## Opt-in

- **Parse from a reader.** `parse_dataset_from_reader(reader, media_type, base)`
  consumes N-Triples, N-Quads and HexTuples one line at a time without holding the
  source text. Other formats are read to a buffer first.
- **Serialize to a writer.** `serialize_dataset_to_writer_with(&view,
  NativeRdfFormat, base, &SerializeOptions, &mut writer)` and
  `serialize_dataset_to_writer` write into a destination instead of building the
  finished document in memory. `SerializeOptions` has `selection`,
  `statement_layer` and `jsonld_options`.
- **Reuse a compiled JSON-LD context.** `CompiledJsonLdContext::compile` once, then
  `serialize_dataset_to_jsonld_with_context(&view, &context)` across many
  datasets (documented as the allocation-light overload).
- **Governed parsing.** `parse_dataset_controlled` parses Turtle 1.2 or TriG
  under an `Admission` and a `Progress` for caller-owned storage, work and stop
  authority. It refuses every other format and always retains the source
  occurrences and spans.
- **Source spans.** `ParseOptions { track_source_spans: true, .. }` with
  `parse_dataset_with`; it costs memory and pins the sequential line pipeline.
  Leave it off unless diagnostics need locations.
- **Selected GTS blobs.** `import_gts_events_with_blobs` with `GtsBlobLimits`
  retains only the named payloads from one read;
  `import_gts_events_with_blobs_and_replay` adds caller-owned replay storage.
- **GTS composition from views.** `SnapshotBuilder::add_view_scoped` ingests a
  composite or delta view without first freezing it (the `gts_ingest` bench
  compares `flat`, `view` and `delta` variants).
- **Explicit encodings.** `parse_dataset_from_encoded_reader` with
  `EncodedReadOptions` (profile, limits, `line_bytes`, `workspace_bytes`) for GB 18030
  input.

```rust,ignore
use purrdf_rdf::{parse_dataset_from_reader, serialize_dataset_to_writer, NativeRdfFormat};

let file = std::fs::File::open("data.nq")?;
let ds = parse_dataset_from_reader(file, "application/n-quads", None)?;
let mut out = std::io::BufWriter::new(std::fs::File::create("out.nq")?);
serialize_dataset_to_writer(&*ds, NativeRdfFormat::NQuads, None, &mut out)?;
```

## Archive-sized segments

An archive segment is one scope of about 128 records, each its own named graph,
carried from a read dataset to a GTS file. `cargo bench -p purrdf-rdf --bench
archive_scope` reproduces it at 64,000 quads (2.4 to 2.8 MB encoded) and 512,000
quads (20 to 24 MB), through the shared harness, ten samples per row. Measured on
an AMD Ryzen AI Max+ 395 (32 threads), Linux 7.3, rustc nightly 2026-11-16, the
bench profile, with the host otherwise idle; medians:

| Step | 64,000 quads | 512,000 quads |
|---|---|---|
| `DatasetImporter` into a builder, then freeze | 37 ms | 402 ms |
| Write generation 1 (`to_gts`, `Writer::deterministic_owned`) | 404 ms | 3.08 s |
| Write generation 2 (`to_gts_v2`, `SegmentWriter`) | 34 ms | 293 ms |
| Read generation 1 (`read_gts_dataset`) | 383 ms | 2.88 s |
| Read generation 2 (`read_gts_dataset`) | 280 ms | 1.44 s |

- **Import is not the per-row cost.** The importer resolves each distinct source
  term once through its memo and interns it once, so a 512,000-quad scope imports
  in 0.4 s, about 0.8 microseconds per quad. The work is the hash and store of each distinct term, and
  it is paid once per term, not once per row. `DatasetImporter` over a resident
  `RdfDataset` has no cheaper public path to a builder, and none is needed: the
  segment writers take the `RdfDataset` directly, so a consumer that holds one
  skips the builder altogether. Time well beyond these figures is spent in the
  source view's `resolve` and row iteration, which the importer calls once per
  distinct term and once per row, so a view backed by a store pays the store's
  read cost there. Materialize the scope into one resident dataset first and
  import from that.
- **Generation 2 is the faster carrier for this workload.** It writes 10 times
  faster than generation 1 and reads 2 times faster at 512,000 quads, and its
  segments are 14 percent smaller. Use `to_gts_v2` and `write_gts_v2`; they write
  one committed canonical segment. Generation 2 writes terms in the dictionary's
  arrival order, so two imports of one scope write the same segment, while an
  import and its source may differ in bytes; generation 1 canonicalizes term
  order and writes the same bytes for both.
- **Remaining slow path.** The generation 1 writer costs about 6 microseconds per
  quad (`SnapshotBuilder` ingest, the term remap and CBOR terms in
  `Writer::deterministic_owned`) and its reader about the same. Its bytes are a
  frozen carrier, so the cost is documented, not changed. A producer with no
  generation 1 reader to serve writes generation 2.

## A set of segment files

`SegmentSetIndex` queries a set of generation 2 segment files as one dataset that
decodes a segment only when a query touches it (`gts::segment_set` states the
contract). Build the index while each segment is closed (`push_segment`), store
`encode()` beside the segments, and later `decode` and `open` it over a
`SegmentSource`; evaluate through `PagedDataset::query_view` and the evaluator's
fallible view entry point. The segments must be quad-disjoint, which rolled,
time-partitioned files are; the set keeps no overlap ledger.

`cargo bench -p purrdf-rdf --bench segment_set` measures 64 segments of 2,000 quads
each (128,000 quads, 65,686 bytes per segment, a 9.4 MB index) through the shared
harness, ten samples per row. Measured on an AMD Ryzen AI Max+ 395 (32 threads),
Linux 7.3, rustc nightly 2026-11-16, the bench profile, while other builds shared
the host, so the spread is wide; medians of one run:

| Row | Median |
|---|---|
| `open_index` (decode the index, install the parts) | 99 ms |
| `bound_lazy_set` (decode, open, one subject query: 1 of 64 segments decoded) | 202 ms |
| `bound_materialize_then_query` (decode all 64, same query) | 191 ms |
| `bound_opened_set` (same query on a set already opened and queried) | 20 ms |
| `scan_lazy_set` (decode, open, count every row: 64 of 64 segments decoded) | 398 ms |
| `scan_materialize_then_query` | 143 ms |
| `scan_opened_set` | 284 ms |

- **What the lazy path saves.** The decode of segments no query touches: a subject
  query decodes one segment in 64. Against materializing first, a cold one-shot
  query is level (the index decode costs as much as the 63 decodes it avoids) and
  the saving appears once the set is kept open: a repeated bound query costs a tenth
  of materializing.
- **What it costs.** The index is not small: it stores a source-directory record
  of 37 bytes per row in each of two directories, about 74 bytes per quad here, and
  opening decodes all of it and merges every page's statistics. Opening reads no
  segment, but it is proportional to the index, not to the segment count. A query
  that touches every segment is slower than resident evaluation, 2.0 times with the
  set open (the paged read path concatenates streams across pages and keeps each
  admitted page resident) and 2.8 times from cold. Use the set when queries are
  selective; materialize the union when they scan.

## Maximum throughput

- Prefer N-Triples or N-Quads for bulk ingest of multi-megabyte documents: they
  are the only formats with the chunk-parallel path. Hand them to `parse_dataset`
  as one contiguous `&[u8]` of at least 1 MiB.
- Do not use `parse_dataset_from_reader` when you already hold the bytes; the
  buffered path is the one that parallelizes.
- Do not request span tracking on bulk loads.
- Batch many small documents into one larger N-Quads input rather than parsing
  thousands of tiny ones; small inputs never reach the parallel path.
- Compile JSON-LD contexts once and reuse them.

## Minimum memory

- Stream N-Triples, N-Quads or HexTuples with `parse_dataset_from_reader`. Peak
  residency drops from source text plus statements plus graph plus dataset to one
  line plus graph plus dataset; it is not constant-memory (the frozen dataset and
  the two-pass statement-layer fold remain resident).
- Serialize with the `*_to_writer*` functions to avoid holding the finished
  document; the emitter's graph is still proportional to the dataset.
- Turtle, TriG, RDF/XML, TriX, JSON-LD and YAML-LD are read to a buffer first;
  streaming gains nothing there.
- Use `GtsBlobLimits` and selected imports instead of importing every payload.
  These limits do not bound the RDF dataset or the codec working memory.

## Trade-offs

- Streaming trades the parallel path for lower source-side memory.
- Parallel parse trades CPU cores and chunk staging for wall time.
- A write failure to a writer may leave a prefix of the document written; the
  sink is not transactional.
- The parallel phases run on the calling `purrdf-par` pool; see [choosing the thread count and pool](../../docs/HOW_TO_OPTIMIZE.md#choosing-the-thread-count-and-pool).
