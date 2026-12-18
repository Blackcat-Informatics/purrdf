<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing `purrdf-zstd`

Tuning guidance for the Zstandard codec. The [README](README.md) states the
product; the source identity is in [PROVENANCE.md](PROVENANCE.md).

## Automatic

- **CPU kernel selection.** Scalar, SSE2, BMI2, AVX2, NEON, SVE and wasm SIMD
  kernels exist; target predicates and native CPU detection select among them
  with no caller action. `purrdf_zstd::active_cpu_kernel_name()` reports the
  active tier for diagnostics.
- **Fixed-size decode fast path.** `FrameDecoder::decode_all` and
  `decode_all_to_vec` decode a single frame straight into the output slice when
  the frame declares its content size, bypassing the per-block drain copy.
- **In-place input for slices.** `compress_slice_to_vec` and
  `FrameCompressor::compress_independent_frame` read the input slice by
  reference. When the matcher supports a borrowed window for the configured
  strategy, dictionary and input size, it scans without a per-block history copy.
- **Source-size sizing.** The slice entry points derive the size hint from the
  input length, so small inputs use smaller match-finder tables and windows.
- **Content checksum on the encoder is off by default**, matching upstream, so
  frames carry no `XXH64` trailer unless requested.

## Opt-in

| Need | Call |
|---|---|
| Speed or ratio | `CompressionLevel::Fastest`, `Default`, `Better`, `Best`, `Level(n)`, `from_level(n)` (negative levels are ultra-fast; 1 to 22 follow C zstd numbering) |
| Fine tuning | `CompressionParameters::builder(level)` with `window_log`, `hash_log`, `chain_log`, `search_log`, `min_match`, `target_length`, `strategy`, `enable_long_distance_matching`, then `build()`; apply with `compress_with_parameters`, `FrameCompressor::set_parameters` or `StreamingEncoder::set_parameters` |
| Reuse a compressor | one `FrameCompressor`, then `compress_independent_frame_into(&input, &mut out)` per frame |
| Dictionary | `EncoderDictionary::from_bytes` once, `FrameCompressor::set_encoder_dictionary`; decode with `FrameDecoder::add_dict_from_bytes` or `add_dict_handle` |
| Train a dictionary | `dictionary::train_fastcover_raw_from_slice`, `create_fastcover_dict_from_source` with `FastCoverOptions` |
| Skip the checksum cost on decode | `FrameDecoder::set_content_checksum(ContentChecksum::None)` (default `EmitOnly`; `Verify` fails on mismatch) |
| Bounded block latency | `FrameCompressor::set_target_block_size(Some(n))` |
| Budget memory | `encoding::estimated_compression_workspace_bytes(level)`, `FrameCompressor::heap_size`, `FrameDecoder::workspace_size` |
| Size an output buffer | `encoding::compress_bound(n)`; `WILDCOPY_OVERLENGTH` for decode slices |

```rust,ignore
use purrdf_zstd::encoding::{CompressionLevel, FrameCompressor};

let mut cctx: FrameCompressor = FrameCompressor::new(CompressionLevel::Default);
let mut out = Vec::new();
for block in blocks {
    // One compressor reused: matcher tables, scratch and `out` are recycled.
    cctx.compress_independent_frame_into(block, &mut out);
    sink.write_all(&out)?;
}
```

## Maximum throughput

- **Reuse the compressor.** The one-shot `compress_slice_to_vec` allocates and
  primes from scratch per call; a long-lived `FrameCompressor` with
  `compress_independent_frame_into` reuses tables and the output buffer.
  With the default matcher and `Send` input and output handles, the compressor
  can move to another thread between calls and retain its tables.
- **Hand the encoder a slice.** `compress_slice_to_vec` avoids buffering that
  `compress_to_vec` (which drains a `Read` into a `Vec` first) performs.
- **Parse a dictionary once.** `EncoderDictionary::from_bytes` skips the decode
  table build the encoder never reads, and `set_encoder_dictionary` reattaches
  it without reparsing. Share a decode dictionary across frames with
  `add_dict_handle`. Dictionaries help most on many small, similar inputs.
- **Declare sizes.** Write content-size frames (the default) so the decoder can
  take the direct path; reserve `Vec::with_capacity(frame_content_size)` and use
  `decode_all_to_vec`, which never grows the vector.
- **Turn off decode checksums** when integrity is checked elsewhere
  (`ContentChecksum::None`); the `XXH64` pass is a measurable share of decode time.

## Minimum memory

- **Stream.** `StreamingEncoder` accepts bytes incrementally and flushes blocks
  as they fill; `StreamingDecoder` decodes from a `Read`. Prefer
  `StreamingEncoder` to `compress_to_vec`, which holds the whole input plus
  output (its documentation gives roughly input plus output, and up to twice the
  input transiently for an unsized `Read`).
- **`encoding::compress` buffers the compressed output** until the frame ends so
  it can fill the content-size field; peak memory is the compressed size, not
  the input.
- **Lower levels and smaller windows.** Memory grows with the level: for
  inputs over 256 KiB the level table's window log rises from 19 at level 1 to
  21 at levels 3 to 8, 22 at levels 9 to 16 and 27 at level 22, with hash and
  chain tables growing alongside. Check a level first with
  `estimated_compression_workspace_bytes`.
- **Pledge sizes on the stream.** `StreamingEncoder::set_pledged_content_size`
  or `set_source_size_hint` before the first write shrinks tables for small
  inputs.
- **Training buffers the whole corpus.** `create_fastcover_*_from_source`
  read the entire sample into memory; train on a bounded sample.

## Trade-offs

- Higher levels and long-distance matching raise ratio and CPU time and memory
  together.
- The streaming encoder bounds memory but does not fill the content size unless
  you pledge it, which in turn costs the decoder the direct-decode fast path.
- A pledged size is enforced exactly; a size hint is not.
- Decode checksum `None` is fastest and detects nothing; `Verify` detects
  corruption at a CPU cost.
- `from_level` and `CompressionLevel::Level` clamp out-of-range values with the
  default matcher.
- A block never exceeds the frame's window, which the format requires and every
  reader enforces. A `window_log` below 17 therefore cuts blocks to the window,
  so each block carries less to match against and its header repeats more often;
  larger windows and sources shorter than the window are unaffected.

The repository holds no recorded zstd throughput figures in
`docs/BENCHMARKS.md`; this crate has no bench target of its own.
