<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing runs of `purrdf-bench`

`purrdf-bench` is benchmark tooling, never published and never part of a production
path. It generates deterministic corpora for report-only comparison lanes. See the
[README](./README.md) and [docs/BENCHMARKS.md](../../docs/BENCHMARKS.md), which owns
the lane parameters. This file states what drives the run time and memory of the
generators.

## Automatic

- **Index-pure minting.** Every IRI is minted from its index under a fixed seed, so
  shard `k` of `n` needs no coordination with any other shard: no shared dictionary,
  no ordering barrier, no merge. Concatenating all shards is byte-identical to one
  whole run.
- One slot emits exactly one line, so `lines == --quads` holds and the line count is
  known before generating.
- Output is deterministic, so runs are comparable.
- With `--claims`, the global row index selects a claim and a field.
  A shard recomputes the validity tick from the claim number without
  retaining earlier rows or reading another shard.

## Opt-in

- **Shard the run.** `--shard K --shards N` emits only shard `K`'s slice:

  ```sh
  cargo run -p purrdf-bench --release --bin bench-corpus -- --quads 1000000 --iris 100000 --shard 3 --shards 16
  ```

- **Manifest only.** `--manifest` reports the profile and counts; the README states it
  digests nothing, and that a capture is the manifest plus a digest of the consumed
  bytes.
- **Stream, do not store.** The lane `scripts/scale-corpus.sh` (`make scale-corpus`)
  defaults to `SCALE_MODE=stream` (parallel shards, each piped to a sink, nothing
  retained). `SCALE_MODE=pipe` writes the ordered whole run to standard output and
  `SCALE_MODE=files` with `SCALE_OUT` materializes it. `SCALE_SINK` replaces the built-in
  digest sink with any command reading standard input, and `SCALE_BIN` reuses a
  prebuilt `bench-corpus`.
- `lubm-corpus` takes the required options `--universities`, `--index`, `--seed`,
  `--ontology`, `--document-base` and `--out` (the output directory must not exist).
- Build with `--release` for generation.

## Maximum throughput

- Raise `SCALE_SHARDS`; shards are independent processes, so they run in parallel
  (the `stream` mode runs them in parallel).
- Pipe into the consumer instead of writing files, so storage bandwidth is not on the
  path.
- Run the lane with `SCALE_MODE=pipe` from `scripts/scale-corpus.sh` directly, not
  through `make` on a make older than 4.4, so directory banners do not enter the
  payload.

## Minimum memory

- Streaming keeps no corpus in memory or on disk. The generators emit lines as they
  mint them, per the README's statement that a run is "streamed into whatever consumes
  it, not stored".
- Use more, smaller shards to bound each process's work.
- Size is set by `--quads` and by the entity index space `--iris`: the docs measure
  177.4 bytes per row at a 10^6-entity space and 182.8 bytes per row at a 10^10-entity
  space, so output size is a function of both.

## Trade-offs

More shards add processes and consumers to coordinate. `files` mode costs storage
(about 1.83 TB for 10^10 rows over a 10^10-entity space, per the README). Streaming
keeps nothing and cannot be re-read; a capture needs its digest recorded during the
run. The corpus classes are deliberately adversarial, so a result on it is a capacity
claim, not a typical-workload speed claim. All lanes are report-only and none is a gate.

## University corpus receipts

The artifact selector reads Cargo JSON lines through a reusable model
frame buffer. It retains the selected executable and the buffer capacity
needed by the largest line. Receipt and acceptance writers borrow record
members and emit compact JSON directly into the output string.
