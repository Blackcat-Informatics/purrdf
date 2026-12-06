<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing runs of `helper-census`

`helper-census` is a host tool: the structural census of the workspace's Rust, the
checker behind `scripts/check-shared-helpers.py`, and the non-Rust ratchet. It is not
shipped and is not a production path. It has no README; `helper-census --help` prints
the modes, and the crate documentation is `src/main.rs`.

## Automatic

- Each mode reads the workspace itself and reports; the census compares function
  bodies after normalization, so the same algorithm under different names, constants
  and borrow spellings is found as one group.
- The non-Rust ratchet compares the target tree with the merge-base by path, with no
  rename detection.

## Opt-in

- **Run one mode, not all.** The modes are separate and each is cheaper than a full
  gate: `--check`, `--index`, `--census JOB`, `--count JOB`, `--no-features`,
  `--non-rust-ratchet`, `--wasm-imports FILE`, `--job-homes`, `--dump-ledger` and
  others listed by `--help`.
- **Narrow the root.** `--root DIR` and `--ledger FILE` select the tree and ledger.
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
