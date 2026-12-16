<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Typed JSON comparison

Measure one workload through a derived PurRDF model, a handwritten PurRDF
mapping over the same JSON codec, and a borrowed Serde JSON model. The
input is a compact array of 16 or 256 records. Each record holds a bounded
integer, an unescaped host name and a Boolean. Every decoder must return the
same values and borrow each host name directly from the corresponding input
span. Every encoder must produce byte-identical compact JSON. These guards
run outside both measurement windows.

Both PurRDF mappings use the same record shape and storage policy. The
handwritten mapping rejects unknown and repeated fields and accepts
fields in any order. These cases check the common successful workload, not
equivalence of invalid-input policy, allocation ceilings or error paths.

## Run the comparison

Create `.stage/model-comparison/benches` in the canonical checkout and copy
[`fixture.rs`](fixture.rs), [`timing.rs`](timing.rs) and
[`allocation.rs`](allocation.rs) there. Save the following manifest as
`.stage/model-comparison/Cargo.toml`, outside the PurRDF workspace graph.
Adjust the three relative paths if measuring a linked worktree rather than
the canonical checkout. Do not add Serde to a PurRDF package, including its
development or build dependencies.

```toml
[workspace]
resolver = "3"

[package]
name = "model-comparison"
version = "0.0.0"
edition = "2024"
publish = false
autobenches = false

[dependencies]
purrdf-model = { path = "../../crates/model" }
purrdf-testkit = { path = "../../crates/testkit" }
purrdf-alloc-probe = { path = "../../crates/alloc-probe" }
serde = { version = "=1.0.230", features = ["derive"] }
serde_json = "=1.0.157"

[[bench]]
name = "timing"
harness = false

[[bench]]
name = "allocation"
harness = false

[profile.bench]
opt-level = 3
lto = "fat"
codegen-units = 1
debug = 0
strip = "none"
```

```bash
cargo generate-lockfile --manifest-path .stage/model-comparison/Cargo.toml
cargo bench --locked --manifest-path .stage/model-comparison/Cargo.toml --bench timing
cargo bench --locked --manifest-path .stage/model-comparison/Cargo.toml --bench allocation
```

Keep the generated lock alongside the measurement record. Report the
PurRDF revision, Rust version, CPU, target, compiler flags, input sizes
and JSON library versions. Use the same CPU affinity and build profile
for all three paths. The timing harness reports bytes per second for
complete decode and fresh-buffer encode separately. The counting allocator
is installed only in the second executable, where each return value is
still live when the window closes. Report allocation requests, total requested
bytes, retained bytes and peak working bytes per operation. Neither result
includes fixture construction or a cost for compatibility outside the
shared JSON workload.

## Recorded results

The comparison uses `rustc 1.102.0-nightly (5df8c02af 2026-11-16)` on
x86_64 Linux 7.3 with an AMD Ryzen AI Max+ 395. The isolated bench profile
uses optimization level 3, fat LTO and one code generation unit.
The comparison dependencies are `serde 1.0.230` and `serde_json 1.0.157`.
These are shared-host runs without CPU pinning. The wrapper controls build
flags. Timing uses the middle estimate over 100 samples per operation.
Decode borrows each host name from the input. Encode writes a fresh buffer.

| Operation | Records | Derived | Handwritten | Serde |
| --- | ---: | ---: | ---: | ---: |
| Decode | 16 | 131.0 MiB/s | 98.03 MiB/s | 552.8 MiB/s |
| Decode | 256 | 133.6 MiB/s | 103.0 MiB/s | 582.2 MiB/s |
| Encode | 16 | 260.7 MiB/s | 254.1 MiB/s | 1.275 GiB/s |
| Encode | 256 | 276.6 MiB/s | 287.5 MiB/s | 1.279 GiB/s |

Each cell reports allocation requests, requested bytes, retained bytes
and peak working bytes for one operation.

| Operation | Records | Derived | Handwritten | Serde |
| --- | ---: | --- | --- | --- |
| Decode | 16 | 6, 1200, 384, 912 | 6, 1200, 384, 912 | 3, 672, 384, 384 |
| Decode | 256 | 10, 12720, 6144, 6672 | 10, 12720, 6144, 6672 | 7, 12192, 6144, 6144 |
| Encode | 16 | 10, 2752, 1024, 1736 | 10, 2752, 1024, 1736 | 8, 2040, 1024, 1024 |
| Encode | 256 | 14, 33472, 16384, 17096 | 14, 33472, 16384, 17096 | 12, 32760, 16384, 16384 |

Both PurRDF mappings retain the same bytes as Serde. At 256 records they
make three additional requests on decode and two on encode. Serde remains
faster in both directions. The timing comparison does not isolate the
cause or predict throughput on other workloads.
