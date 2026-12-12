<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing runs of `purrdf-hash-conformance`

`purrdf-hash-conformance` holds the frozen-vector suites and benchmarks of
`purrdf-hash`. It is unpublished and has no README; the crate documentation in
`src/lib.rs` lists its targets. It is a test and benchmark crate, not a production
path, and it does not make `purrdf-hash` faster. It measures `purrdf-hash`'s own
dispatch.

## Automatic

- The digest and hex tests replay frozen vectors over every path the host can run,
  and the benchmarks measure each backend the build can run. The portable table
  hasher always runs, and the AES function runs on a build whose target enables AES.
- The benchmarks are report-only and never gate.

## Opt-in

- **Bench targets.** `benches/digests.rs` (throughput at 64 B, 1 KiB and 1 MiB per
  algorithm and path, base16 codecs, content-address readers, word identities and multiset
  accounting), `benches/hasher.rs`
  (table hasher latency per key class) and `benches/xxh64.rs`. Select one with
  `--bench`:

  ```sh
  cargo bench --locked -p purrdf-hash-conformance --bench hasher
  ```

- **Hex and multiset workloads.** In `digests`, the `hex` group uses decoded
  byte counts for valid input. `reject_first` counts refusals because the
  reader can stop before the end. The `multiset` group inserts or removes
  1,024 precomputed digests per iteration and measures the accounting check
  separately.

- **Word identities.** The `word_ids` group in `digests` covers a full
  reference, a prefix with two payload words, a corrupted final word,
  a 4,096-byte lowercase word and a batch of 256 distinct references.
  Encoding measures maximum-size and exact-size buffers separately
  from owned text. The group uses 20 samples, a 100 ms warm-up and
  300 ms of measurement.

- **AES hasher.** The AES function is measured only when the build enables it, for
  example `RUSTFLAGS='-C target-feature=+aes'` or a `target-cpu` that has it.
- **Instruction counts.** On Linux with a native instruction counter,
  `cargo bench --locked -p purrdf-hash-conformance --bench digests -- --blake3-instructions
  DIR` (a new receipts directory) runs the fixed-work independent-message comparison
  described in `docs/BENCHMARKS.md`: 16,384 deterministic messages per row, three
  `instructions:u` samples each.
- Bench time is set by the `purrdf-testkit` harness: 100 samples with 3 s warm-up and
  5 s measurement by default, and `--quick` for a short run.

## Maximum throughput of runs

Select one bench target and one filter, and use `--quick` for smoke runs. Do not
compare figures from `--quick` runs.

## Minimum memory of runs

The digest benches build inputs of up to 1 MiB and the hasher benches hash whole key
sets, so use the smaller targets when memory matters. Each test target runs natively under `cargo test`; WebAssembly
execution is selected only for the real dispatch and SIMD kernels named in
`docs/WASM_TESTING.md`.

## Trade-offs

Full sampling gives tight intervals and a long run; `--quick` is fast and coarse.
Measuring the AES path requires a build that targets it, and that build is not the
portable one.
