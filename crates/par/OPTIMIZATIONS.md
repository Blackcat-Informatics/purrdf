<!-- SPDX-License-Identifier: CC-BY-4.0 -->
# Optimizing with `purrdf-par`

The crate is the one worker pool in the workspace: fixed chunk plans, `join`,
an ordered parallel sort and `broadcast`, with an inline path on `wasm32`. Plan
operations, `join` and the sort return what a single thread computes in a loop,
independently of the thread count when the callbacks do not observe the pool; see
the [crate README](README.md) for the full contract.

## Automatic

- **Fixed chunk plans.** A plan's chunk boundaries are a pure function of the
  input length and the chunk length. Threads claim chunk indexes from one atomic
  counter and write each result into that chunk's own slot, so results are read
  back in chunk order with no merge step.
- **Balanced chunk geometry.** `chunk_len_for_threads` gives about four chunks
  per worker and never fewer than the caller's minimum, so threads that finish
  early claim more and no worker gets a sliver dominated by per-chunk overhead.
- **One-chunk plans run in place.** A plan of a single chunk on the default
  pool with no start handler runs on the calling thread, with no handoff.
- **Allocation-free `join` and sort.** `join` queues a reference to a job in the
  caller's frame, and `sort_unstable_by` sorts in place; in steady state, after the
  pool has started, neither allocates.
- **Spin before park.** A thread waiting for a `join` job, a plan's last chunks
  or new work polls briefly before it parks, because the wait is usually shorter
  than a park and wake.
- **Helping while waiting.** A thread that starts a plan from inside a worker
  runs chunks of it itself and waits only for chunks another thread already
  runs, so nested plans finish even when every other worker is busy.
- **Thread count read once.** The host's available parallelism is read once
  per process; `current_num_threads` is then a thread-local or cached read.

## Opt-in

- **`Pool::builder().threads(n).build_default()`** sets the default pool for
  the process before its first use. A second configuration is refused with
  `PoolError::DefaultAlreadyStarted` and the first stays in force.
- **`Pool::new(n)` with `pool.install(|| ...)`** runs one call, and every plan
  it starts, on a pool of a chosen size.
- **`start_handler`** runs once on each worker before it takes work, to set
  per-thread state such as a floating-point environment.
- **`broadcast`** runs a closure once on every worker, to warm per-thread
  caches or start the pool before a measurement.
- **`init()`** starts the default pool and returns `PoolError::Spawn` as a
  typed error where the first parallel call would panic.

## Maximum throughput

- Pass `current_num_threads()` to `chunk_len_for_threads` so the plan tracks
  the pool, and a minimum chunk large enough that one chunk's work dwarfs the
  claim of a counter.
- Reuse a pool: workers are long-lived, so per-thread caches survive between
  plans. Building a `Pool` per call starts threads each time.
- Prefer `map_chunks` and `map_chunks_init` to `map` when per-chunk state, such
  as a scratch buffer, can be reused across a chunk's items.
- Use `for_each_until` to stop claiming chunks once an answer is known.

## Minimum memory

- A plan holds one result slot per chunk; a larger minimum chunk means fewer
  slots. `try_map_chunks` reserves the slots and the result fallibly, so a caller
  that must return a typed allocation failure uses it in place of `map_chunks`.
- Fewer workers lower concurrent working memory in phases whose per-chunk state
  is large (for example the HNSW build); results do not change.
- On `wasm32` no threads exist and plans run in chunk order on the caller, so
  only one chunk's state is live at a time.

## Trade-offs

- Spinning before parking trades a little processor time on an idle wait for
  lower latency on the common short wait.
- A host-independent plan, from a fixed `threads` argument, keeps chunk
  boundaries identical across hosts at the cost of less balanced load on a host
  with a different core count.
- Broadcasts on one pool run one at a time, so concurrent callers queue behind
  each other; a worker waiting its turn takes part in the running broadcast
  instead of idling. A broadcast from inside a chunk or a joined closure is
  refused with `PoolError::BroadcastInsidePlan`; call it from outside the pool or
  from inside `install`.
