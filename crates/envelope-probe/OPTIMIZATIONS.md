<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing runs of `purrdf-envelope-probe`

`purrdf-envelope-probe` is a measurement tool, never published and not a production
path. It exists to capture the memory and governor evidence for the small-deployment
envelope; see the [README](./README.md). This file states what sets its run time and
memory.

## Automatic

- The workload set is fixed and deterministic: `roundtrip`, `governed_query`,
  `shacl`, `gts` and `pack_paged`. The report carries allocator peaks, retained
  deltas, the OS high-water mark and governor evidence.
- A metric roster per workload makes a missing metric a refusal rather than a
  silently shorter report.
- Wall time is recorded evidence and is never a pass criterion. The one acceptance
  criterion is the `roundtrip` allocator peak, held to a per-profile ceiling when
  the profile has one.

## Opt-in

- **Select the scale with a profile.** The profiles in the source are `smoke` (64
  groups, the default), `wasm-browser` (14,300), `sbc-32-small` (14,300), `sbc-64`
  (143,000) and `edge-gateway` (1,430,000):

  ```sh
  cargo run -p purrdf-envelope-probe --release -- sbc-64
  cargo run -p purrdf-envelope-probe -- smoke
  ```

- **Override the resident scale** for an exploratory run with `--groups N` (a
  positive integer).

## Maximum throughput

Not applicable: the probe measures memory, and a fast run is not a goal. Build with
`--release` so the measured behavior matches the shipped profile.

## Minimum memory

The run's memory is the profile's workload at its scale, so choose the smallest profile
that answers the question (`smoke` for verification). The process memory ceiling is
pinned by the harness around the probe, such as a cgroup `MemoryMax` or a wasm
linear-memory maximum; the probe only measures it.

## Trade-offs

A larger profile gives evidence closer to a real deployment and takes more time and
memory to run. `--groups` gives an intermediate point that carries no profile
acceptance meaning. A profile with no measured ceiling reports `"peak_ceiling_bytes":
null` and passes without a check, so it supplies a reading and no guarantee.
