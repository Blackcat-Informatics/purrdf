<!-- SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca> -->
<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# purrdf-par

Structured parallelism for PurRDF: the one place the workspace runs work on more
than one thread.

Every plan operation, `join` and the sort return the value a single thread
computes in a loop, in chunk order, whatever order the threads finish in. That
value does not depend on the thread count when the callbacks do not observe the
worker, the pool size or per-thread state (`current_thread_index`, a state shared
by `map_chunks_init` or `map_init`, a thread-local); `broadcast` returns one value
per worker, so its result follows the pool size. The parsers, the GTS
reader, the SPARQL evaluator, the SHACL, Datalog and HNSW engines and the slice
catalog all fan out through it.

* `Pool` and `PoolBuilder` — a fixed set of worker threads with a stated count
  (a count of zero is refused), an optional start handler that runs on each
  worker before it takes work, and `install` to run a closure, and everything it
  starts, on a chosen pool. `PoolBuilder::build_default` configures the default
  pool, which starts on first use with the host's thread count.
* `current_num_threads` and `current_thread_index` — the pool the caller is on.
* `map`, `map_init`, `map_mut`, `map_chunks`, `try_map_chunks` (the same with a typed
  allocation refusal), `map_chunks_init`, `for_each`,
  `for_each_index` and `for_each_until` — a fixed chunk plan, a pure function of
  the input length and a chunk length (`chunk_len_for_threads` is the usual
  plan). The threads working on a plan claim chunk indexes from one atomic
  counter and write each result into that chunk's own slot, so results are read
  back in chunk order.
* `join` — runs the second closure on an idle worker when one exists and in
  place otherwise, and cannot deadlock from a worker. Both closures run, and an
  unwinding panic is resumed on the caller afterwards; under `panic = "abort"` (the
  default on `wasm32-unknown-unknown`) a panic ends the process at once, so the
  second closure does not run.
* `sort_unstable_by` — an in-place ordered sort that splits across the pool,
  allocates nothing and places equal items identically at every thread count.
* `broadcast` — runs a closure once on every worker, to set per-thread state or
  to start the pool before a measurement.

A thread that starts a plan from inside a worker takes part in it and invites
idle workers to help, and it waits only for chunks another thread is already
running, so nested plans finish even when every other worker is busy. A panic in
a chunk cancels the chunks not yet claimed and is resumed, with its payload, on
the thread that started the plan.

Workers are long-lived, so per-thread state (a plan cache, a floating-point
environment installed by a start handler) survives from one plan to the next.
Work started on a thread that belongs to no pool runs on the pool's workers, not
on that thread. The exceptions are a plan of a single chunk on the default pool
when no start handler is set, which has nothing to share and runs on the caller,
and `sort_unstable_by`, whose scans and top-level partition (and so its first
calls to the comparison) run on the caller before the halves split across the
pool. On a
host with one thread no default pool starts, so work started outside every pool
runs on the caller and `current_thread_index()` is `None` there.

Broadcasts on one pool run one at a time. A worker waiting its turn takes part in
the broadcast that is running, so concurrent callers, from outside the pool or
from inside `install`, all complete. A broadcast from inside a chunk of a plan or
the second closure of a `join` is refused with `PoolError::BroadcastInsidePlan`,
because the thread waiting for that work cannot take part. The refusal is the same
on every thread, at every pool size and on `wasm32`.

On `wasm32-unknown-unknown` there are no threads: every plan runs in chunk order
on the calling thread and the results are those of the threaded build for
callbacks that do not observe the pool. The crate
has no Cargo features and no optional dependency; its only dependency is
`thin-rust-error`.

Two modules contain `unsafe` code, each with its safety argument beside it.
`src/native/region.rs` erases the lifetime that lets already-running workers run a
closure borrowed from the caller's stack: a plan returns only after every claimed
chunk has finished and no helper can still enter it, on every path including a
panic. `src/native/job.rs` lets a worker run the second closure of `join` from the
caller's frame without allocating: the caller either removes the queued reference
before any worker pops it or waits for the worker that did.

## Build and test

```sh
cargo test -p purrdf-par
cargo build --target wasm32-unknown-unknown -p purrdf-par
```

See the repository `README.md` for the full gates.

## License

Licensed under any one of the following, at your option:

- [MIT license](https://github.com/Blackcat-Informatics/purrdf/blob/main/LICENSE-MIT)
- [Apache License, Version 2.0](https://github.com/Blackcat-Informatics/purrdf/blob/main/LICENSE-APACHE)
- [Mulan Permissive Software License, Version 2 (MulanPSL-2.0)](https://github.com/Blackcat-Informatics/purrdf/blob/main/LICENSE-MULAN)
