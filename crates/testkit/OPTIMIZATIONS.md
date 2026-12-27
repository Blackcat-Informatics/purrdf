<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing with `purrdf-testkit`

`purrdf-testkit` is development support: goldens, properties, a test runner and a
micro-benchmark harness. It is not a production path, and nothing here makes a
production crate faster. See the [README](./README.md). This file covers what affects
the run time and memory of the tests and benches that use it.

## Automatic

- The benchmark harness warms up, samples at a fixed iteration count per sample and
  reports the median time per iteration with the MAD and a 95% bootstrap interval
  seeded from the benchmark id through `purrdf_hash::mix`, so one set of samples
  always yields one report.
- Every property's seed derives from its module path and name, never OS entropy, so
  runs repeat.
- String strategies resolve the pattern with `purrdf-regex` once. Each draw
  reuses the compiled generator and the character counts for each class.
  The generator takes ownership of literal strings and class intervals.
  Named Unicode classes borrow the shared tables.
- Temporary paths stay beneath the target directory and are removed on drop.
- The `harness = false` runner runs cases on `--test-threads` workers with per-case
  panic isolation.

## Opt-in

- **Bench time.** The default is 100 samples, 3 s warm-up and 5 s measurement per
  benchmark. `--quick` caps that at 10 samples, 0.5 s warm-up and 1 s measurement.
  A group can set `sample_size`, `warm_up_time`, `measurement_time` and `throughput`
  on the group (the minimum sample size is 10). `--test` runs each routine once.
- **Compare runs.** `--save-baseline` and `--baseline` save and compare records.
  `PURRDF_BENCH_HOME` selects where `estimates.json` is written.
- **Batched setup.** `Bencher::iter_batched`, `iter_batched_ref` and
  `iter_with_large_drop` keep setup and teardown out of the timed region.

  ```rust,ignore
  group.bench_function("fresh", |b| {
      b.iter_batched(Engine::new, |e| black_box(e.run()), BatchSize::SmallInput);
  });
  ```

- **Property depth.** `prop::cases_from_env(n)` reads `PURRDF_PROP_CASES` for
  properties that offer a deeper search on demand; `PURRDF_PROP_SEED` replaces the
  seed for one run.
- **Regenerate a golden** with `PURRDF_REGENERATE_GOLDEN=1`; the diff is the review.
- **Exact selection.** `PURRDF_TEST_REQUIRE_EXACT=1` requires nonempty exact filters
  and refuses a run in which a filter does not execute one case.

## Maximum throughput of test runs

- Prefer one property (`prop_test!`) to many copied cases, and a byte-exact golden
  (`assert_golden!`) to hand-written comparisons.
- Raise `--test-threads` for independent cases. On `wasm32-unknown-unknown` cases run
  serially.
- Use `--quick` for smoke runs and the defaults when a figure will be recorded.

## Minimum memory of test runs

- A benchmark's memory is that of its routine; the harness stores samples per
  benchmark. Keep fixtures small, or build them once outside `iter`.
- Property shrinking replays a recorded choice sequence, so failing inputs are
  regenerated, not stored.
- `--test-threads` multiplies resident fixtures; lower it for large corpora.

## Trade-offs

More samples and longer measurement tighten the interval and lengthen the run.
`--quick` is fast and its intervals are wide. Higher `PURRDF_PROP_CASES` finds more
and costs proportionally more time. Benchmarks report time; allocation measurement
belongs to `thin_rust_alloc_probe`, which AGENTS.md names as the shared harness for
allocation counts.
