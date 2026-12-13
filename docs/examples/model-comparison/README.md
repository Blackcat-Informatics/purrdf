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

Conditions: `rustc 1.102.0-nightly (2026-11-16)`, x86_64 Linux 7.3, AMD
Ryzen AI Max+ 395 with 32 logical CPUs and the `performance` governor,
`serde 1.0.230` and `serde_json 1.0.157`, the `[profile.bench]` above
(`opt-level = 3`, fat LTO, one codegen unit). The process was not pinned to a
CPU. Each timing value is the median of 100 samples. The allocation figures
are exact counts for one operation of each executable's counting allocator.
The target was the host triple `x86_64-unknown-linux-gnu` with no `--target`,
built by `rustc 1.102.0-nightly (5df8c02af 2026-11-16)`. The run did not
record `RUSTFLAGS` or a Cargo configuration, so any flags the managed Cargo
wrapper applied are unknown.

Throughput is bytes of JSON per second. Decode borrows each host name from
the input, and encode writes into a fresh buffer.

| Operation | Records | Derived | Handwritten | Serde |
| --- | ---: | ---: | ---: | ---: |
| Decode | 16 | 111.5 MiB/s | 105.5 MiB/s | 895.4 MiB/s |
| Decode | 256 | 110.7 MiB/s | 102.7 MiB/s | 901.0 MiB/s |
| Encode | 16 | 230.6 MiB/s | 139.8 MiB/s | 1.148 GiB/s |
| Encode | 256 | 145.2 MiB/s | 153.9 MiB/s | 1.594 GiB/s |

Allocation requests, requested bytes, retained bytes and peak working bytes
for one operation:

| Operation | Records | Derived | Handwritten | Serde |
| --- | ---: | --- | --- | --- |
| Decode | 16 | 53, 9896, 384, 968 | 53, 9896, 384, 968 | 3, 672, 384, 384 |
| Decode | 256 | 777, 155816, 6144, 6728 | 777, 155816, 6144, 6728 | 7, 12192, 6144, 6144 |
| Encode | 16 | 121, 11816, 1024, 1807 | 121, 11816, 1024, 1807 | 8, 2040, 1024, 1024 |
| Encode | 256 | 1805, 182456, 16384, 17167 | 1805, 182456, 16384, 17167 | 12, 32760, 16384, 16384 |

The derived and handwritten PurRDF mappings request identical allocations,
and both retain the same bytes as Serde: the difference is in transient
requests and in time. In this workload the PurRDF decoder takes about eight
times as long as Serde and requests about 110 times as many allocations at 256
records. The derive matches the handwritten mapping in allocations, and its decode
throughput is within 8 percent. Encoding 16 records took 6.216 µs for the
handwritten mapping and 3.767 µs for the derived one, although both request
identical allocations and bytes and the 256-record results are close. That
anomaly was not re-measured, so the equivalence of the handwritten encoder at
16 records is not established.
The comparison does not isolate the cause of the gap with a compiled-in
Serde visitor.
