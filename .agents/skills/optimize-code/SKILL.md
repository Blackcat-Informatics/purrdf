---
name: optimize-code
description: Make a measured performance or memory change to purrdf code, using the shared bench and allocation harnesses, instruction counts where timing noise hides a difference, a saved baseline, and the crate's OPTIMIZATIONS.md. Use when a change claims a speed, allocation, memory or instruction-count improvement, or when a hot path must be measured before it is changed.
---

# Optimize purrdf code

`docs/HOW_TO_OPTIMIZE.md` and `AGENTS.md` ("Performance discipline") own the
rules. This skill is the procedure.

## 1. Measure before changing

- Name the behavior the change must keep. The comparison runs on the same
  contract: the same inputs, the same output bytes, the same refusals.
- Time with `purrdf_testkit::bench`. Run one bench with
  `cargo bench -p <package> --bench <name>`. Save a baseline before the change
  with `--save-baseline NAME`, then compare with `--baseline NAME`. A reported
  regression needs its whole interval above the threshold; a noisy result is not
  a regression.
- Count allocations with `thin_rust_alloc_probe`. Report allocation calls,
  requested bytes, retained-byte delta and peak working bytes separately.
  Requested bytes are traffic. Retained and peak bytes are what the change
  leaves and needs.
- Use instruction counts when timings cannot separate two versions. The
  commands are in `docs/BENCHMARKS.md`. They need Linux `perf` with permission
  to count `instructions:u`. Counts are not latency; say so in the report.
- Quote a bench-harness number. A test's wall clock is not a benchmark, because
  `[profile.dev]` is optimized but does not use the bench profile.

Add or extend a bench when the change claims a win. A bench that proves nothing
new is not added.

## 2. Change the smallest thing

- Hot maps use the fixed-key hasher (`purrdf_core::FastMap` or `FixedState`).
  No `std` map on the default hasher, anywhere.
- Avoid a `String` per token or term. Move values out of buffers rather than
  cloning. Size collections before parse loops.
- A change that only pays back on a later run is not an improvement for a single
  run. Show the single-run cost too.
- Do not optimize for binary size or WASM size. The repository does not measure
  them as goals.

## 3. Record the trade-off

A change that adds, removes or alters an optimization, an opt-in, or a memory
or speed trade-off updates the crate's `OPTIMIZATIONS.md` in the same change.
Update `docs/HOW_TO_OPTIMIZE.md` when its summary changes. Then run the
`repo-doc-update` checks, including `helper-census --crate-docs`.

## 4. Verify the contract still holds

- Run the tests that cover the behavior, selected by crate, not the whole
  workspace. Run the conformance suites from `conformance-testing` when the
  path is conformance-graded.
- Show the byte-identity of any output that the change touches. A change to
  emitted bytes updates the affected goldens and says why.
- The commit hook runs the full gate. Do not run by hand what the hook is about
  to run.

## Report

State the host and build conditions, the baseline command and the changed
command, each result with its interval or count, the allocation figures, and
the files that were updated. A claim without its measurement is not a result.
