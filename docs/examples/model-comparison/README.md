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
