<!-- SPDX-License-Identifier: CC-BY-4.0 -->
# Optimizing with `purrdf-rdf`

The codec and GTS-adapter layer over `purrdf-core`. Overview in the
[crate README](README.md). Benches in `benches/`: `native_codecs`,
`stream_parse_alloc`, `gts_ingest`, `flat_view_canon` and others (report-only).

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
