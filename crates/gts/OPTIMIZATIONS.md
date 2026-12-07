<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing `purrdf-gts`

Tuning guidance for reading and writing GTS containers. The contract is in the
[README](README.md); the repository benchmark index is
[docs/BENCHMARKS.md](../../docs/BENCHMARKS.md).

## Automatic

- **Parallel verification in the generation 1 reader.** `reader::read` and
  `read_with_options` recompute every frame's BLAKE3 content id in parallel
  across frames, and fold independent segments in parallel when no content-key
  resolver is supplied. Results are collected by position, so the graph and its
  diagnostics are identical to a sequential fold. On targets without threads
  the work runs inline.
- **Fixed-key hashing.** Internal maps use the workspace fixed-key hasher, with
  no per-process seed, so iteration is stable across runs.
- **Total, non-aborting reader.** Undecodable frames degrade to opaque nodes
  instead of failing the read, so one damaged frame does not discard the rest.
- **Borrowed blob content.** A streaming sink receives blob bytes as
  `BlobContent::Chunks` over the source buffer, or as a bounded reader, without
  concatenating them.
- **Deterministic writer.** The same input and parameters give the same bytes;
  compaction takes its timestamp as a parameter.

## Opt-in

| Need | Call |
|---|---|
| Fold into a `Graph` | `reader::read(&bytes, allow_segments, expected_head)` |
| Untrusted input | `reader::read_with_limits(&bytes, options, GtsReadLimits::DEFAULT)` (generation 1) or `v2::read_with_limits(&bytes, ReadLimits::default())` (either generation) |
| No final union graph | `reader::read_to_sink` or `read_to_sink_with_options` with a `StreamingSink` |
| Read from a stream | `reader::read_to_sink_from_reader(reader, options, &mut sink)` and `read_to_sink_from_reader_with_limits` |
| Write a log | `writer::Writer` (`add_quads`, `add_blob_owned`, `add_blob_transformed`, `into_bytes`) |
| Write a stream to a sink | `v2::SegmentWriter::new(sink)` (also `new_with_parity`, `new_live`) |
| Compress frames | `FrameOptions { transform, zstd_level, dict, .. }`; `WriterOptions { dicts, zstd_level, .. }` |
| Reorder for delivery | `compact::compact_streamable(&data, CompactionParams { .. })` with a `DictPlan` / `DictStrategy` |
| Index for random access | `Writer::add_index`, `add_index_with_mmr` |

```rust,ignore
use purrdf_gts::reader::{GtsReadLimits, ReadOptions, read_with_limits};

let graph = read_with_limits(&bytes, ReadOptions::new(true, None), GtsReadLimits::DEFAULT)?;
```

`GtsReadLimits::DEFAULT` caps input at 256 MiB, 1,000,000 items, 2,000,000
terms and 8,000,000 rows, among other fields; `GtsReadLimits::UNBOUNDED` is the
explicit trusted-input choice.

## Maximum throughput

- **Prefer `read` over a sink when you need a whole graph on many cores.** It is
  the path that fans out content-id hashing and segment folds. The sink readers
  walk frames one at a time on the calling thread.
- **Many segments parallelize; one segment mostly does not.** Segment folds run
  in parallel only for more than one segment and no content-key resolver, so a
  file split into independent segments reads faster than a single long log.
- **Pass owned buffers.** `Writer::add_blob_owned` avoids the clone that
  `add_blob` makes of the payload.
- **Batch rows.** `add_quads`, `add_reifies` and `add_annot` take slices, so
  emit one frame per batch rather than per row.
- **Choose the transform deliberately.** A zstd-family transform trades CPU for
  size per frame; pick the level once in `WriterOptions::zstd_level` so frames
  and catalog agree. A pinned dictionary (`DictStrategy::Pinned`) skips
  training; `Trained` derives one from the pack's blobs.
- **Reuse a dictionary across frames** with `WriterOptions::dicts` and
  `FrameOptions::dict` for many small similar frames.

## Minimum memory

- **Stream.** `read_to_sink_from_reader` consumes one CBOR item at a time and
  does not build the union graph, folded quads or blob payloads. It still keeps
  the segment-local term table and validation sidecars, so memory is not
  independent of segment graph complexity.
- **Move the term table out of memory.** `read_to_sink_with_dictionary` and
  `read_to_sink_from_reader_with_dictionary` (and their `_and_limits` forms)
  keep the segment-local terms in a caller-owned `dictionary::TermStorage` and
  deliver them through `StreamingSink::stored_term`, so the reader holds no
  resident term vector; frame buffers and validation sidecars remain.
  `dictionary::SpillingDictionary::new(resident, external, policy)` migrates
  resident terms to the host's external store before they pass
  `SpillPolicy::AtBytes(n)` live bytes, or uses the external store from the
  first entry with `SpillPolicy::External`. The engine opens no files; the host
  supplies the store.
- **Read generation 2 incrementally.** `v2::forward::Stream::new(ReadCapacity)`
  takes consecutive byte chunks through `feed` and reports arrivals as events.
- **Bound untrusted input** with `GtsReadLimits` (encoded input, items, frame
  and blob sizes, aggregate decoded bytes, terms, rows, metadata, diagnostics,
  work). `v2::ReadLimits` adds generation 2 capacity and nesting depth.
- **Write to a sink.** `v2::SegmentWriter<W>` writes to a caller-owned `Write`
  rather than building a `Vec`.
- **Process blobs through the reader.** `BlobContent::reader` reads a payload
  without concatenating its chunks.
- **Snapshot page sizes.** `benches/v2_native_snapshot.rs` records writer
  workspace, physical requests, decoded bytes and output allocations across page
  sizes and quad orders; use it to pick a page size for your access pattern.

## Trade-offs

- `read_with_limits` first drives the input through the streaming fold and then,
  if every ceiling holds, materializes the graph, so admission costs an extra
  pass over the input. Use `read` only for input you trust.
- Parallel verification uses more cores and transient memory to cut wall time;
  `read_to_sink` uses one thread and less memory.
- Compression and deterministic dictionary training cost CPU at write time and
  save space and bandwidth; dictionaries help most with many small, similar
  frames.
- The resource ceilings protect the host and refuse large valid archives; raise
  the specific field, not the whole contract.

The benchmark suites are `benches/authoring.rs` (zstd-rsyncable blocks, `.nq.gz`
transport decoding, gzip encoding, snapshot emission, reader allocation counts),
`benches/v2_streaming.rs` (generation 2 streaming throughput and scratch
allocation across source read sizes), `benches/v2_native_snapshot.rs` and
`benches/rfc3339.rs` (RFC 3339 `modified` stamps). All are report-only, and the
repository holds no recorded figures for them in `docs/BENCHMARKS.md`.
- The parallel phases run on the calling `purrdf-par` pool; see [choosing the thread count and pool](../../docs/HOW_TO_OPTIMIZE.md#choosing-the-thread-count-and-pool).
