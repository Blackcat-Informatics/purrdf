<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing runs of `helper-census`

`helper-census` is a host tool: the structural census of the workspace's Rust, the
checker behind `scripts/check-shared-helpers.py`, the Cargo policy checks and the
non-Rust ratchet. It is not
shipped and is not a production path. It has no README; `helper-census --help` prints
the modes, and the crate documentation is `src/main.rs`.

## Automatic

- Each mode reads the workspace itself and reports; the census compares function
  bodies after normalization, so the same algorithm under different names, constants
  and borrow spellings is found as one group.
- The non-Rust ratchet compares the target tree with the merge-base by path, with no
  rename detection.
- `--cargo-policy` acquires each Cargo request, git listing and committed file once per
  invocation and shares it between the checks that read it. Requests that differ in
  any argument (the full graph, a `--filter-platform` graph, an `--all-features`
  graph, `--no-deps` and each `--unit-graph`) stay separate inputs. Nothing is kept
  between invocations, so no stored state has to be proved current. Each run prints
  its cargo, git, JSON, TOML and file-read counts on standard error.

## Opt-in

- **Prioritize integration tests.** `--cargo-policy integration-order CRATE ...`
  orders every integration shard by target count in the named packages, then
  by affected target count. The graph includes normal and build dependencies
  and each test package's direct development dependencies. Ties keep the
  existing shard order. The command reads Cargo metadata once. It cannot
  infer every shared fixture or host dependency, so it never skips a shard.

- **Run one mode, not all.** The modes are separate and each is cheaper than a full
  gate: `--check`, `--index`, `--census JOB`, `--count JOB`, `--no-features`,
  `--non-rust-ratchet`, `--wasm-imports FILE`, `--build-dir-sizes DIR`, `--job-homes`, `--dump-ledger` and
  others listed by `--help`.
- **Narrow the root.** `--root DIR` and `--ledger FILE` select the tree and ledger.
- **Group or select Cargo checks.** `--cargo-policy` with no check name runs every
  Cargo policy check over one evidence owner; naming checks (`toolchain`,
  `build-profiles`, `banned-deps`, `ledger-complete`, `layers`, `ring-fence`,
  `test-shards`) runs only those. `toolchain` needs no Cargo invocation at all, and
  `build-profiles` is the only check that asks for unit graphs.
- **Ratchet target.** `--non-rust-ratchet` takes `--base REV` or `--merge-base-with
  REF` and `--target (index | worktree | rev:REV)`. Use `--target index` to check only
  staged files:

  ```sh
  helper-census --non-rust-ratchet --merge-base-with origin/main --target index
  ```

- `--baseline [PATH]` writes every isomorphic group, shim group, hex table and
  cross-package constant as JSON (default `target/helper-census/clone-baseline.json`
  under the root).

## Maximum throughput

The tool is single-process and the usage text lists no parallelism option. Run only
the mode a task needs, and reuse the output of `--index` rather than regenerating it
for several consumers.

## Minimum memory

The usage text states no memory or limit option; running a narrower mode is the lever
the tool offers.

## Trade-offs

A whole-workspace census is the mandatory check for shared helpers and is not a
per-edit ritual. A narrower mode is quicker and does not establish the facts of the
others.

## Assembly reports

The model reader indexes request, identity and report fields once per
object. Configuration and site names remain dynamic. The merger checks
those keys against the request before publishing the combined report.
