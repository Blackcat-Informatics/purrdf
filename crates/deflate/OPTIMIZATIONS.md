<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing `purrdf-deflate`

How to get the throughput or memory frontier out of the DEFLATE and gzip
codec. The contract is in the [README](README.md); this file covers tuning.

## Automatic

- **Runtime kernel dispatch.** `Deflater::new`, `Inflater::new` and
  `GzipDecoder::new` pick the fastest kernel path the processor supports:
  SSE2 or AVX2 on x86_64, NEON on `aarch64`, simd128 in a `+simd128` `wasm32`
  build, otherwise portable code. The kernels cover decoder match copy, encoder
  match length and encoder window hashing. Every path returns the same bytes.
- **Deterministic output.** Encoded bytes depend only on the input and the
  level, never on the kernel path or on how the input is split across writes,
  so a faster path never changes an identity.
- **Reused decoder state.** Window and Huffman table scratch are reused across
  gzip members. With warm tables, decoding the same member into reserved output
  performs no heap allocation (checked by an allocation-counter test).
- **No intermediate buffer in gzip decode.** The gzip path updates CRC-32 from
  the bytes in the inflater's window and verifies each trailer without a
  separate output copy.
- **Bounded decoder footprint.** The decoder holds about 128 KiB whatever the
  input; `Inflater::max_live_heap_bytes()` returns the exact upper bound.

## Opt-in

| Need | Call |
|---|---|
| Choose speed or density | `Level::FASTEST`, `Level::DEFAULT` (6), `Level::BEST`, `Level::NONE` (stored), or `Level::new(n)` for 0 to 9 |
| Refuse a decompression bomb | `gzip::decompress_with_limit`, `inflate::decompress_with_limit`, `GzipDecoder::set_limit`, `Inflater::set_limit`, `GzipReader::with_limit` |
| Decode into a buffer you own | `inflate::decompress_into`, `Inflater::feed_to_vec`, `GzipDecoder::feed_to_vec` |
| Decode into a fixed slice | `Inflater::feed`, `GzipDecoder::feed` (reports consumed, written and whether more input or output room is needed) |
| Pin a kernel path (measurement and testing only) | `Deflater::with_backend`, `Inflater::with_backend`, `GzipDecoder::with_backend`, `GzipWriter::with_backend`; each returns `None` when the processor cannot run that `Backend` |
| Stream encode | `Deflater::write` / `finish` / `sync_flush`, or `GzipWriter` |

```rust,ignore
use purrdf_deflate::{GzipDecoder, Level, gzip};

let framed = gzip::compress(&bytes, Level::FASTEST);

// Reserve once, then append: no output-buffer growth.
let mut out = Vec::with_capacity(expected_len);
let mut decoder = GzipDecoder::new();
decoder.set_limit(expected_len as u64);
let progress = decoder.feed_to_vec(&framed, &mut out)?;
```

Pinning a backend (`with_backend`) is for measurement and testing. Automatic
selection is already the fastest path, so pinning only slows a run.

## Maximum throughput

- **Level.** `Level::FASTEST` uses greedy matching on short chains (candidate
  chain of 4 per search); `Level::DEFAULT` uses lazy matching with a chain of
  128; `Level::BEST` searches a chain of 4096. Choose by the density you need,
  not by default.
- **Decode into reserved capacity.** Call `Vec::reserve` with the known decoded
  size, then use `feed_to_vec` or `decompress_into`. Once the tables are warm
  this path allocates nothing.
- **Reuse one decoder across members.** Feeding a multi-member stream to one
  `GzipDecoder` reuses the window and tables; creating a decoder per member
  repeats that setup.
- **Feed large chunks.** The decoder is push-based and accepts any chunk size;
  larger slices reduce per-call overhead.
- **Encode whole inputs through `gzip::compress` or `deflate::compress` when
  the data is in memory.** `gzip::compress` writes straight into the result
  buffer in 16 KiB chunks without the writer adapter's pending-output buffer.
- **Run on a processor with AVX2** (`x86_64`) or NEON (`aarch64`) for the widest
  copy and compare kernels.

## Minimum memory

- **Stream both directions.** `GzipReader` decodes as a `Read` with a fixed
  decoder footprint; `GzipWriter` and `Deflater::write` take input in pieces
  and append completed output to a caller-owned `Vec` or sink.
- **Always set a limit on untrusted input.** The limit refuses at the first
  byte past it with `Error::LimitExceeded`, so output memory is bounded by the
  limit.
- **Use `Level::NONE` for the smallest encoder state.** Store-only mode
  allocates no hash tables (the head and previous-position tables stay empty).
  Every other level, `Level::FASTEST` included, allocates the same full head
  table and a previous-position table of up to one window; the level changes
  search effort, not encoder memory.
- **Avoid the convenience functions for large data.** `gzip::decompress` and
  `compress` allocate and return a whole `Vec`; encoder output starts at no
  more than 64 KiB plus framing slack and grows as needed.

## Trade-offs

- Higher levels buy density at the cost of CPU: the chain length grows from 4
  to 4096 across levels 1 to 9. Output size and speed trade directly.
- Reserving decoded output up front gives the allocation-free decode path but
  holds the full decoded size; the slice API (`feed`) keeps output memory fixed
  at the cost of the caller managing backpressure.
- A decode limit costs nothing in throughput but turns oversize input into an
  error rather than a large allocation.
- Byte identity with another encoder is not a goal, so do not compare compressed
  digests against output from a different DEFLATE library.

Measured numbers: `benches/gzip.rs` reports encode and decode throughput and
compressed size at 4 KiB, 1 MiB and 16 MiB over text, random and repeated-token
inputs at `Level::DEFAULT`, and times each available kernel path on the 1 MiB
text case. The repository holds no recorded figures for it.
