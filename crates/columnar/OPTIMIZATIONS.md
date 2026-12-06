<!-- SPDX-License-Identifier: CC-BY-4.0 -->
# Optimizing with `purrdf-columnar`

The five-table Parquet codec for RDF 1.2 and blobs. Overview in the
[crate README](README.md); the schema, encodings and measurements are in
[COLUMNAR.md](../../docs/COLUMNAR.md).

## Automatic

- **Backend-independent output.** Term ids are reassigned from the canonical
  term order, so the bytes do not depend on a store's ids or ingest order.
- **Adaptive encoding.** The default `EncodingPolicy::Adaptive` compares PLAIN,
  applicable delta codecs and a bounded chunk dictionary on actual page data,
  and keeps PLAIN on a tie or when a candidate exceeds its bounds.
- **Pruning metadata.** Every chunk and page carries min/max and null counts, and
  each chunk has a column index and offset index.
- **Incremental output.** The writer emits chunks as row groups finish and
  reuses group buffers across groups.
- **Group-at-a-time reads.** The reader decodes one group and releases it before
  the next, and validates sizes before large allocations.

## Opt-in

- **`WriteOptions`** fields (all real): `compression`, `encoding`,
  `dictionary_max_entries` (default 4096), `dictionary_max_bytes` (default
  1 MiB), `columns: Vec<ColumnOptions>`, `bloom: Option<BloomOptions>`,
  `page_bytes`, `page_rows`, `row_group_bytes`, `row_group_rows`.
- **Compression.** `Compression::Uncompressed` (default), `Zstd` (level 3) or
  `ZstdLevel(i32)`. Invalid levels are refused before any work.
- **Per-column overrides.** `ColumnOptions { table, column, compression, encoding, bloom }`.
- **Bloom filters.** `bloom: Some(BloomOptions::default())` (10 bits per value,
  64 KiB cap) for integer and text columns; a column override can enable binary.
- **Streaming write.** `write_to(view, blobs, &options, |table, bytes| ...)`
  hands each chunk to your callback instead of collecting files.
- **Blob streaming.** `write_with_blob_sources_to(view, &blobs, callback)` with a
  `BlobSource` implementation replays each payload from a reader through one
  fixed buffer rather than holding it resident.
- **Selective read.** `read_with_ordinals(&files, &requested)` retains only the
  requested original rows (it still validates every file and row).

```rust,ignore
use purrdf_columnar::{write_to, Compression, EncodingPolicy, WriteOptions};

let options = WriteOptions {
    compression: Compression::ZstdLevel(3),
    encoding: EncodingPolicy::Plain,
    ..WriteOptions::default()
};
// `sink_for` is the caller's own lookup from a `Table` to its writer.
let report = write_to(&dataset, &blobs, &options, |table, bytes| {
    sink_for(table).write_all(bytes)
})?;
```

## Maximum throughput

- Choose `EncodingPolicy::Plain` to avoid candidate measurement. COLUMNAR.md
  states that the adaptive writer is slower in its observations because it
  measures candidate encodings and compression, and that `Plain` limits that
  work.
- Use `Compression::Uncompressed` when output size does not matter; compression
  adds CPU.
- Raise `row_group_rows` and `page_rows` for fewer, larger groups only if memory
  allows: these are operating targets, one large value may occupy its own page.
- Use `project()` only when a relational host needs rows; it eagerly retains all
  rows, while `write` consumes borrowed canonical cells.
- Do not enable Bloom filters unless readers will probe by equality.

## Minimum memory

- Prefer `write_to` over `write` or `write_with_options`: the resident APIs hold
  every complete output file as additional storage.
- Use `write_with_blob_sources_to` for large blobs: only sorted blob descriptors,
  a fixed read buffer and footer metadata are retained for the blob table. It
  uses default options and native uncompressed files.
- Lower `row_group_bytes`, `page_bytes` and the dictionary caps; setting either
  dictionary cap to zero disables dictionaries.
- Memory that remains resident regardless: preparation retains the canonical
  dictionary and sorted rows, and footer metadata grows with group count.
  `read` keeps the term dictionary and the dataset builder.
- Output buffering through `write_to` is bounded; total export memory is not.

## Trade-offs

- Adaptive encoding and Zstandard shrink files and improve pruning, at higher CPU
  and allocation traffic (COLUMNAR.md gives measured requested-byte figures for
  its fixture).
- Smaller groups cut peak buffers but add footer metadata and pages.
- Bloom filters cost file bytes and write time and reduce read volume only for
  equality probes; saturation raises false positives.
- A failed `write_to` leaves partial files: there is no rollback, so write to a
  temporary location and rename on success.
