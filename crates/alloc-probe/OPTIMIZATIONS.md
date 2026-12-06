<!-- SPDX-License-Identifier: CC-BY-4.0 -->
# Optimizing with `purrdf-alloc-probe`

This crate is a measuring instrument for other crates' allocation behavior; it
does not speed up or shrink anything itself. See the [crate README](README.md).
Use it to prove a throughput or memory change.

## Automatic

Nothing runs unless a binary registers the allocator. The counting hooks are
inert otherwise, and the crate adds nothing to a production build when kept as a
development dependency.

## Opt-in

- Register `CountingAllocator` once per binary with `#[global_allocator]`.
- `CurrentThreadWindow::open()`, `sample()` and `close()` count the opening
  thread only: use it in `cargo test`, where tests run concurrently.
- `WholeProcessWindow::open()`, `sample()`, `close()` and `metered(leg)` count
  every thread: use it for `purrdf-par` fan-out. Only one may be open at a time;
  opening a second panics.
- `whole_process_report(work)` returns the value and the rendered `Measurement`.
- `resident_kib()` reads `/proc/self/statm` on Linux and returns `0` elsewhere.

```rust,ignore
use purrdf_alloc_probe::{CountingAllocator, CurrentThreadWindow};

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

let window = CurrentThreadWindow::open();
do_the_thing();
let measured = window.close();
assert_eq!(measured.allocations, 0);
```

## Maximum throughput

Compare the allocation count of two designs over the same input; fewer
allocations is the proxy for less allocator traffic. Measure after a warm-up
call so lazily built state does not count.

## Minimum memory

Read the four quantities separately: count, requested bytes (traffic), retained
bytes (what the result holds) and peak working bytes (high-water mark of live
bytes). Use peak to size a memory budget and retained to size a stored result.

## Trade-offs

A per-thread window misses worker threads and a whole-process window absorbs
unrelated threads' traffic; neither errors, so choose by what the code under test
does. Retained and peak bytes are allocator layout sizes, not resident memory,
and a buffer moved across threads changes the meaning of a per-thread retained
delta.
