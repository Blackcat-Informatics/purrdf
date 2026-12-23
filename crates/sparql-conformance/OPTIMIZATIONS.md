<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing runs of `purrdf-sparql-conformance`

`purrdf-sparql-conformance` is the native W3C SPARQL conformance harness, an
unpublished test crate. It is not a production path and offers no consumer
optimization of the engine. See the [README](./README.md) and
[docs/CONFORMANCE.md](../../docs/CONFORMANCE.md). This file states what sets the run
time and memory of the harness.

## Automatic

- The `sparql_conformance` test target uses `harness = false` and hands its discovered
  manifests to the `purrdf-testkit` libtest-compatible runner, which runs cases on
  `--test-threads` workers with per-case panic isolation.
- Discovery is exact: the data-r2 inventory executes each of its 482 standard cases
  exactly once, and a tripwire accounts for every vendored file no manifest lists.
- A passing case in the expected-failure ledger fails as XPASS, so the ledger cannot
  accumulate stale entries.

## Opt-in

- **Select the target.** Run only the corpus you need:

  ```sh
  cargo test -p purrdf-sparql-conformance --test governor_corpus
  cargo test -p purrdf-sparql-conformance --test construct_corpus
  cargo test -p purrdf-sparql-conformance --test community_conformance -- --nocapture
  ```

  These forms come from `docs/CONFORMANCE.md`. The umbrella `make conformance` runs
  the whole matrix; `CONFORMANCE_ARGS` passes arguments to `scripts/conformance-matrix.py`.
- **Filter and threads.** The `harness = false` target accepts libtest's flags,
  including a name filter and `--test-threads`. `PURRDF_TEST_REQUIRE_EXACT=1` requires
  that each filter runs exactly one case.
- **Community corpus runner.** The binary `community-conformance CORPUS
  NEW_OUTPUT_DIRECTORY` writes `records.json`, `earl.nt` and `scoreboard.txt`; the
  directory must not exist.

## Maximum throughput

- Raise `--test-threads` for the manifest-driven target and select one test target
  rather than the whole package.
- Use the managed Cargo wrapper. Cargo serializes access to its build
  directory. Reserve the measurement lock for timed comparisons.

## Minimum memory

- SHACL and RDFC peer replay drain both process output pipes concurrently.
  Each runner keeps
  at most 8 MiB of data from each pipe per case. Excess output fails the
  case before JSON decoding. The general adapter retains its full replies.
  SHACL stores a prefix and digest for large diagnostics. RDFC writes each
  canonical document before the next request and keeps the digest in the
  inventory. See the [publication limits](../../docs/CONFORMANCE.md).
- Select a single target and lower `--test-threads`; each worker holds its case's
  dataset and result set.
- The harness runs cases through `purrdf-sparql-eval`; per-query ceilings belong to the
  governor corpus (`governor_corpus`, `governor_correctness_corpus`), not to bulk runs.

## Trade-offs

Fewer threads reduce peak memory and lengthen the run. The full discovery is the
conformance contract, so narrowing a run is for development; the counts the harness
asserts hold only for a full discovery. This crate states no throughput figure.
