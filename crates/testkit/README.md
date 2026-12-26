<!-- SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca> -->
<!-- SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0 -->

# purrdf-testkit

Shared Rust test and benchmark support, used throughout PurRDF and available
to downstream projects. Add it to your test dependencies:

```toml
[dev-dependencies]
purrdf-testkit = "4.0.1"
```

Its first-party dependencies are `purrdf-hash`, the root of the crate graph,
`purrdf-regex` and `thin-rust-error`.
The library builds for `wasm32-unknown-unknown`; executing its harness on that
target requires the external host described below. File-system helpers are
native facilities.

## What it provides

* **Golden files** — `purrdf_testkit::assert_golden!("dir/name.txt", &text)`
  compares `text` with the calling crate's `tests/golden/dir/name.txt` byte for
  byte, CRLF and trailing whitespace included. `PURRDF_REGENERATE_GOLDEN=1`
  rewrites the file from the produced text instead; the diff is the review.
* **Caller workspace paths** — `purrdf_testkit::workspace_root!()` captures
  the calling crate's manifest directory. It selects an explicit ancestor
  `[workspace]`, or the nearest `[package]` when no workspace is declared.
  `paths::workspace_root_from` accepts an explicit starting path;
  `paths::try_workspace_root_from` returns manifest read errors. These helpers
  recognize table-header lines; they do not resolve Cargo's
  `package.workspace` override. Downstream corpus paths belong to the caller.
* **Temporary paths under `target/`** — `temp_dir!()` and `temp_file!()` in
  integration tests and benches (they read `CARGO_TARGET_TMPDIR` at the call
  site), `TempDir::for_unit_test()` and `NamedTempFile::for_unit_test()` in a
  crate's `src/` unit tests. Names are unique per process, thread and instant;
  creation is exclusive and a collision is an error; the path is removed on
  drop. A caller may place the target directory under the system temporary
  directory; these helpers still keep every path beneath that target.
* **Frozen differential vectors** — `purrdf_testkit::vectors` records an
  implementation's answers to a line-oriented file whose header carries a
  SHA-256 of its own body, and replays the file against a replacement,
  reporting the first record it disagrees with. An edited record fails the
  digest check before any replay runs.
* **A `harness = false` runner** — `purrdf_testkit::harness::main(trials)`
  prints libtest's console output (including the exact
  `test result: … passed; … failed; … ignored; 0 measured; … filtered out; finished in …s`
  tally line), accepts libtest's flags, runs cases on `--test-threads` workers
  with per-case panic isolation, and refuses any flag it does not implement.
  `purrdf_testkit::harness_main!(case_a, case_b)` writes the `main` that runs
  plain functions as cases named after them. The same target runs on
  `wasm32-unknown-unknown` in Node under `scripts/wasm-test-runner.sh`, the
  cargo runner `make wasm-test` sets: the command line, environment, console
  and clock are Node's, cases run serially, and since a panic aborts a WASM
  module, a panicking case is reported `FAILED` with its message and tally
  before the module traps and the runner exits non-zero.
  `PURRDF_TEST_REQUIRE_EXACT=1` requires nonempty exact filters and refuses the
  run unless every filter executes one case. `make wasm-test` enables it after
  runner preflight; native subprocess tests use the existing fixture to check
  absent, partial, ignored, skipped and duplicate selections. Unset or `0`
  preserves normal libtest behavior.
  `harness::without_host_clock_or_entropy` runs a computation with every host
  clock and entropy source throwing on WASM, for answers that must be a
  function of their inputs alone; `harness::print_line` prints a line that
  reaches the console on both targets.
* **Property-based testing** — `purrdf_testkit::prop` and `prop_test!`.
  Strategies (ranges, `any::<T>()`, `prop::collection::{vec, btree_set,
  btree_map}`, `prop::option::of`, `prop::sample::select`, `prop_oneof!`,
  `Just`, `prop_map`/`prop_filter`/`prop_flat_map`/`prop_recursive`, and
  `prop::string::regex`, which walks the same resolved expression
  as `purrdf-regex`) draw bounded integers from a recorded choice
  sequence. A failing input is shrunk by editing that sequence and replaying
  it, so a shrunk value always satisfies its generator; the failure prints the
  value and the sequence in hex, and `prop::replay(&strategy, hex)` turns it
  into an ordinary regression test. `prop::state_machine` checks an
  implementation against a reference model over generated, shrinkable runs of
  operations. Every property's seed is derived from its module path and name —
  never OS entropy — and `PURRDF_PROP_SEED` replaces it for one run;
  `prop::cases_from_env(n)` reads `PURRDF_PROP_CASES` for properties that offer
  a deeper search on demand.
* **A micro-benchmark harness** — `purrdf_testkit::bench`, which every
  `harness = false` bench target in the workspace runs on:
  `bench_group!(benches, target)` and `bench_main!(benches)` over
  `fn target(c: &mut Bench)`, with `benchmark_group`, `BenchmarkId`,
  `Throughput`, and `Bencher::iter`/`iter_batched`/`iter_batched_ref`/
  `iter_with_large_drop`. Each benchmark is warmed up, sampled at a fixed
  iteration count per sample, and reported as its median time per iteration
  with the MAD and a 95% bootstrap interval seeded from its id through
  `purrdf_hash::mix`, so one set of samples always yields one report. Outliers
  are counted by Tukey's fences, throughput is printed as a rate, and
  `--save-baseline`/`--baseline`/`--baseline-lenient` save and compare records
  with a bootstrapped change. Every measured benchmark writes a fixed-schema
  `estimates.json` under `PURRDF_BENCH_HOME`, or else `purrdf-bench/` beside the
  build's `CARGO_TARGET_TMPDIR` (`target/purrdf-bench/` by default); `--test`
  runs each routine once instead, and an unknown option is refused by name. The
  harness also supports `wasm32-unknown-unknown`, where the store options are
  refused because there is no file system. `make wasm-test` runs only its
  host-clock and store-refusal tests; general benchmark routines stay native.

## WASM harness host

The published crate includes the Rust host imports. PurRDF's Node runner,
`scripts/wasm-test-runner.sh`, lives in the repository and is not included in
the crate archive. A downstream host must generate matching wasm-bindgen
glue and install `globalThis.__purrdf_testkit_host` before starting the module.
Its methods are:

| Method | Contract |
| --- | --- |
| `argCount()`, `arg(index)` | Argument count and indexed string after the module path. |
| `envVar(name)` | Environment string, or `undefined` when absent. |
| `writeStdout(text)`, `writeStderr(text)` | Write exact text without adding a newline. |
| `stdoutIsTerminal()` | Boolean terminal status. |
| `nowMillis()` | Monotonic milliseconds for harness timing, available during a seal. |
| `seal()`, `unseal()` | Nestable withdrawal and restoration of host clocks and entropy visible to the computation under test. |
| `exit(status)` | Record the module's exit status; returning without one is a runner error. |
| `arm(name, report, startedMillis)`, `disarm()` | Retain and clear the active case's failure report. |
| `fail(message)` | Print the armed report once, replacing the message and elapsed-time slots before the module traps. |

The report slots are `\u0000purrdf-testkit-message\u0000` and
`\u0000purrdf-testkit-elapsed\u0000`; elapsed time is seconds with two decimal
places. A runner must report a trap or uncaught host exception as failure,
including exceptions outside an armed case. The repository runner is the
reference for the host seal and failure handling. General Rust semantics and
conformance tests run natively; PurRDF selects WASM execution only for actual
target and host obligations.

## License

First-party code is available under MIT OR Apache-2.0 OR MulanPSL-2.0.
The bundled JSON Schema meta-schemas retain BSD-3-Clause terms, so the package
expression is `(MIT OR Apache-2.0 OR MulanPSL-2.0) AND BSD-3-Clause`.
See `PROVENANCE.md`, `metaschemas/REUSE.toml` and `licenses/NOTICE.txt` for
origins and complete recipient notices.
