<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing `purrdf-sparql-eval`

This crate evaluates the `purrdf-sparql-algebra` algebra over a `DatasetView` in interned
`TermId` space. The entry type is `NativeSparqlEngine`. See the [README](README.md) for the
contract; this file covers cost.

## Automatic

- **Call shape diagnostics.** A rejected read keeps its operator and
  column evidence. Admission charges the retained column buffer to the
  workspace. Call `CallReadRefusal::reason` only when a sentence is
  needed, since each call builds a string.

- **Query stack.** On WebAssembly a separate call frame holds planning
  temporaries during descent. That frame is released before the ordinary
  loop resumes a parent. Streamed consumers can still evaluate expressions
  during descent, including correlated substitution for a definition-path
  `EXISTS`. Suspension and row delivery keep the same owner and stack reserve.

- **Certified path and value probes.** Bound repetitions of one predicate
  can use a graph-specific proof of absence. Zero-length alternatives
  and positive witnesses use ordinary path semantics. Direct conjunctive
  filters lend parsed bounds to the object scan. Eligible backends can
  skip disjoint value ranges while the full filter still checks every
  returned candidate. An annotation scan uses the range only while its
  reifier is unbound; a bound reifier reads its own annotations. On a
  paged view that lookup admits the reifier's page even when its value
  interval is disjoint from the filter, so the page counts against the
  page and byte limits and its rows are charged as fuel. For one graph the join planner can rank
  patterns sharing a subject variable by the estimated number of rows
  whose subjects have every requested predicate. A zero estimate has no
  exclusion force and cannot reduce a workspace bound.

- **Bound path endpoints.** A property path between two variables starts at the nodes the
  left operand of its join, `OPTIONAL` or `MINUS` binds, and not at every node of the graph.
  This covers a triple pattern, `VALUES`, `BIND` or a subquery before the path, `LATERAL`, and
  an inline table directly after it. Where the object is bound, and the subject is unbound or
  bound to more nodes than the object, the path first runs backward from the objects. That
  walk can cost more than the forward one, so it is speculative: it runs on a context and
  storage of its own, enters every probe, machine step, edge and frontier entry in an
  account of its own, and gives way to the forward walk in the middle of a traversal, at no
  charge to the query, once its edges exceed the fuel that remains, its work passes an
  allowance, or the live bytes it holds leave less room than twice their amount and 4,096
  bytes. Its storage is released before the forward walk begins. A walk that completes is
  kept only if its edges do not outnumber the quads of the active graph. The allowance is an
  eighth of the dataset's quads, or five times the quads for a single object, which is
  enough for one closure of a single predicate over all of them; a closure over a longer
  path takes more steps for each edge. It is also at most what remains of the execution's
  credit: an eighth of the dataset's quads plus the fuel charged so far, less the work of
  walks given up and of graph counts, shared by every evaluation of the execution under
  `GRAPH ?g`, `LATERAL`, `OPTIONAL`, forked workers and function bodies. The walk does not
  begin when the lookups at its objects exceed the allowance, the fuel that remains or the
  quads of the active graph. When it completes, its edges are charged to the query in one
  charge. A path without repetition whose own row order
  reaches the result, as when an inline table after it binds both ends, is walked forward
  from several objects, because the backward walk would reorder the derivations of one
  subject. The rows and their order do not change
  (`benches/path_range.rs`, group `path_endpoints`). The whole relation is still evaluated
  when a left solution leaves the endpoint unbound, when the path stands below a projection, a
  `LIMIT`, a grouping or in an `EXISTS`, and when the execution collects evidence.

- **Ordered subject joins.** Each dependent arm can offer a cursor
  over the driver's subject interval. If the view declines that range,
  the evaluator opens the arm for one driver subject at a time. This
  trades extra seeks for bounded reads on stores with selective access.
  Repeated driver keys replay the matching run in either case.
  A buffered view that reports available workspace uses the ordinary
  cost order before opening a driver. Reuse a prepared order when
  available. Each arm binds its original columns. This keeps a broad
  dependent read from replacing a selective driver. If the join cannot
  start, ordinary evaluation reuses the same plan.
  If the view reports available workspace, the planner estimates the
  concrete three-stream boxes, multiway probe array, active bindings
  and allocation controls before opening the driver. Streaming retains
  its projection before this estimate. After the driver opens, the
  planner checks again with cold transport data and the driver buffer
  already charged. A tight estimate selects ordinary evaluation before
  the first cursor box. Later result growth and concurrent reads still
  require admission. A failed source read stops the operation.

- **Interned evaluation.** Constants resolve to a dataset id once; solutions are compared as
  integers; a computed `FILTER`/`BIND` value that already exists in the dataset is promoted
  to its interned id.
- **Plan and join-order caches.** `NativeSparqlEngine::prepare_query` and `query` memoize
  parsed and admitted plans in a `PlanCache`, and BGP join orders in a separate bounded
  order cache. Both default to 4096 entries and 64 MiB of charged payload with LRU eviction.
- **Cost-based BGP ordering.** Basic graph patterns are ordered by estimated cost, not source
  order (`benches/cost_based_bgp_planner.rs`).
  Flat positions visit their slots directly. Quoted triples use an admitted traversal stack.
- **Planning mode over a view.** An execution with no caller ceiling orders
  joins by the view's `ranking_estimate`, which a `SegmentedStackQuery` answers
  from header statistics less its resident removals without reading a row. A
  ceiling on any resource but UDF depth selects `cardinality_estimate`, the
  counted rows, because a different join order then changes what is refused or
  where execution stops. A forecast from header statistics refuses nothing: one
  that passes the intermediate-cell ceiling is surveyed again from counted rows.
  On a layered stack the header figures save read requests: a three-pattern
  join takes 850 and 2,168 requests at 1,000 and 8,000 statements where
  counting takes 1,239 and 10,926. They count shadowed, reifier and annotation
  rows, and a row that several layers repeat once for each, which can mislead
  the order. With 8 cache slots, 1,000 rows held by 5 layers joined to 3,000
  rows take 2,776,729 requests in 4,096-byte blocks against 920,444 counted,
  and in 512-byte blocks exhaust a grant of 4,000,000 that counting fits with
  2,453,872; with 64 slots the same stacks take 17,192 against 17,015, and
  70,204 against 124,248. A caller with a tight read grant sets a ceiling and
  gets the counted plan. Where the two plans differ, a small difference in read
  requests may remain in either direction. Their solutions are equal as a
  multiset; the sequence of rows, `LIMIT` and `OFFSET` without `ORDER BY`,
  `SAMPLE`, `GROUP_CONCAT` and the last digits of a `SUM` or `AVG` over
  floating-point values may differ.
- **`EXISTS` decorrelation.** With `EvalOptions::exists_memo` (default `true`) the inner
  pattern of `FILTER (NOT) EXISTS` is evaluated and indexed once per site, then probed per
  outer row (`benches/exists_decorrelation.rs`).
- **`EXISTS` preparation in a reused execution.** Runs of a prepared execution that share
  one query tree keep the preparation of each `EXISTS` body of that tree. A body whose
  values are rewritten between runs is the exception: its preparation is built once in each run and held until that run ends,
  so its memory is held for the whole run and is not released after each use.
- **Ordered parallel fold.** Row loops fork over the `purrdf-par` pool with a chunk plan from
  `chunk_len_for_threads`; results keep a deterministic order. `EvalOptions::force_sequential`
  exists only as a measurement seam.
- **Lent term arena.** Workers of a row loop, a parallel `UNION` or a seeded
  `OPTIONAL` extend the evaluation's computed terms without copying them.
  The evaluation lends its arena until the last worker ends, then takes it
  back. A worker reads the evaluation's blank labels in place and keeps its
  own additions apart. Its cost does not grow with the terms, labels or
  `EXISTS` answers that earlier loops left, so a `FILTER` inside `GRAPH ?g` costs the same
  for each graph however many graphs there are.
- **Pre-binding fast path.** A query that only reads pre-bound variables from the seed row
  skips the expression walk (`benches/prebind_seed_fast_path.rs`).
- **Inline solution rows.** A solution row is a `SmallVec` with inline capacity 4, so the
  common query binds without a per-row heap allocation (`benches/solution_row.rs`).
  A direct variable alias on plain owned rows appends the source cell
  in place. A spill reserves up to one inline row of new capacity for
  consecutive aliases. Plain resident projections can reuse an identical
  column layout. Other resident
  projections and ordinary slices reserve their exact output length. A slice
  covering an unobserved resident bag passes the bag through unchanged.
- **Resident grouping and duplicate removal.** The grouping index hashes
  the selected cells of a borrowed input row. Only a new group owns a key.
  For a complete resident bag, `DISTINCT` and ordinary `REDUCED` index
  survivors by hash and output position. Collisions compare all cells.
  An application with adjacent reduction compares with the last survivor.
  Delivery across blocks keeps independent keys, and
  evidence coalescing retains the original survivor and workspace grants.
- **Counting bound arguments.** An ungoverned resident `COUNT(expr)` over an
  infallible view counts bound arguments after any `DISTINCT` check. This avoids
  copying RDF terms into the group. A scratch observer or a fallible source
  retains the materialization and charge schedule.
- **Streaming joins.** Indexed BGP sources and `VALUES` yield rows directly; `FILTER`, `BIND`,
  `UNION` and slices forward row units. A governed UNION cursor can forward committed
  rows before evaluating another arm. For basic graph patterns, property
  paths, joins, `GRAPH`, `OPTIONAL`, projections and `VALUES`, it counts each variable once across
  arms and applies a finite cell ceiling as rows arrive. The count includes
  columns hidden by an outer projection. `DISTINCT` and `REDUCED` strip
  shared blank columns from their own inputs. A sibling that emits the
  same column still contributes to the width. The cursor and empty
  result headers share an ordered walk that keeps one column index.
  Unprojected blocks put each value in its UNION column before
  delivery or duplicate comparison. When the next projection or
  enclosing UNION aligns the input, the inner UNION skips that copy.
  A direct `SERVICE` can receive its
  columns from the response, so a finite ceiling requires the runtime
  layout. Project the service in a subquery to fix its width before the
  request. A correlated right operand can contribute no columns when its
  driver is empty. The cursor aligns delivered rows to the declared
  SELECT header after accounting for the runtime width. A missing
  column has an unbound cell. Joins retain their factors and stream the
  product, checking a configured stop signal before admitting each Cartesian row.
  `buffering_report()` on a cursor lists the retaining operators selected so far.
- **Streaming order windows.** A finite slice above plain projections and
  `ORDER BY` can select directly from `VALUES` or the last expansion of a
  flat, single-graph basic graph pattern. The selector compares borrowed
  bindings against the worst retained row. A winner reuses that row's
  storage. Input position resolves ties, including when selecting from the
  end. Earlier join stages and the query's term arena keep their usual
  storage. The final expansion needs space proportional to the smaller
  of `OFFSET + LIMIT` and the certified population bound minus `OFFSET`.
  Only a single pattern or an inline table supplies a population bound.
  Without one, selection retains a prefix. For a forward page, a join
  driver can skip its extensions if its bound leading keys already lose.
  An unbound key ends that proof.

  Up to 16 retained rows use a sorted index. Longer streaming windows
  use a heap of row positions. Selection admits at most 16,384 positions
  and at most one eighth of a known population bound. Above 128 positions
  it requires a known bound at least 32 times the retained count.
  For a single pattern ordered by multiple direct columns, a window
  above 32 positions uses resident selection to avoid repeated heap
  repairs on improving runs. Only the actual row count determines
  the final page.

  Direct columns keep their original term identities beside compact ranks.
  A value outside the encoding uses the RDF comparator, and a literal
  retained as the worst row keeps its parsed projection for each column, so
  a run of losing candidates does not copy and parse it again. Two stored
  triple terms compare component identities: subject, predicate, then object,
  walking nested terms. Only a leaf pair that is not two IRIs is copied and
  projected. For a variable
  `?v`, `STR(?v)` borrows lexical text, `STRLEN(STR(?v))` counts Unicode
  scalar values and `SHA256(STR(?v))` compares fixed-length digests in
  byte order. These operations leave non-stringable terms unbound.
  Governed execution, observable evidence, fallible reads and general
  expressions retain the ordinary evaluation path.
- **Finite order windows.** An ordinary resident `ORDER BY` with a suitable finite
  slice selects ordinals with a heap or partitioning. It orders the visible page
  and keeps input order for equal keys. Partitioning needs one full ordinal array
  and merge scratch sized to the page. Page placement follows disjoint paths
  and cycles in linear time using the selected ordinals as scratch. Only
  the dense page reaches projection, even for a large offset. A page that
  fills less than half of the input's row buffer moves into a buffer of its
  own size, so the result does not keep the input's capacity. Ungoverned
  resident windows without row evidence can borrow
  computed key values from the query arena after expression evaluation.
  Small heap windows keep projected keys for a retained prefix or suffix and
  one candidate row. Resident input can keep its row buffer while evaluating
  keys. Eligible sole-variable keys read their linked column directly.
  Resident keys store computed term identifiers or owned RDF values.
  Key expressions run in input row and key order. Each expression borrows
  its linked program and row until a child request suspends it. Only a
  suspension moves the program and row into a continuation. The sparse heap
  projects through the first key that rejects a candidate and prepares
  the remaining keys of accepted candidates.
- **Compact order keys.** Up to eight direct dataset columns can use one word
  per key when each column holds integers of one datatype fitting `i64` or
  IRIs with a shared byte prefix and up to eight nonzero suffix bytes.
  Only infallible, unobserved variable reads qualify. Each candidate carries
  its original ordinal. A losing first key skips trailing reads. A required
  key outside the domain restarts ordinary ordering before any row moves.
  A single winner fits in the rejection boundary. Larger windows buffer up
  to twice the smaller prefix or suffix length, capped at the input length.
  Near-full pages can sort the whole buffer to avoid partitioning an
  almost complete result. The child bag
  remains resident. See `benches/order_window.rs` for timing and allocation
  workloads and `benches/order_window/selection.rs` for algorithm comparisons.
- **Triple sort keys.** Component comparison uses an inline work list and
  admits extra scratch space for deeper keys.

## Opt-in

- **Prepared plans.** `prepare_query` / `prepare_algebra` return `Arc<PreparedQuery>`;
  execute with `query_prepared` (or `query_prepared_view` over any `DatasetView`), passing
  per-call values as `substitutions: &[(String, TermValue)]`.
- **Row cursor.** `open_select_cursor` returns a `PreparedSelectCursor` over a
  `CursorDatasetView`; call `next_row()` until `None`, then `settle()`.
  `open_select_cursor_fallible_view` is the variant for backends whose reads can fail.
- **Governors.** `QueryGovernors` has no `Default`; name `UNBOUNDED` or `METERED`, then add
  `with_fuel`, `with_max_answers`, `with_max_intermediate_cells`, `with_max_scratch_bytes`,
  `with_max_remote_requests`, `with_max_live_bytes`, `with_max_udf_depth`, `with_stop_signal`. Run with
  `query_prepared_governed_view`; a trip is a `GovernedOutcome`, not an error, whose
  `PartialAnswers` is a certified lower bound (`Certain`), a certified upper bound (`AtMost`)
  or no rows (`Unknown`).
- **Cache sizing.** `with_plan_cache_limits(CacheLimits { entries, bytes })` and
  `with_order_cache_limits(..)`, observed through `plan_cache_stats`, `order_cache_stats` and
  `plan_memory_observer`.
- **Fixed coordinates.** `QueryOptions::with_now` and `with_entropy_seed` make runs
  reproducible.

```rust,ignore
use purrdf_sparql_eval::{NativeSparqlEngine, QueryOptions};

let engine = NativeSparqlEngine::new();
let plan = engine.prepare_query("SELECT ?s WHERE { ?s ?p ?o }", None)?;
let result = engine.query_prepared(&dataset, &plan, &[], &QueryOptions::EMPTY)?;
```

## Maximum throughput

- Prepare once and keep the `Arc<PreparedQuery>`; vary inputs through substitutions rather
  than formatting new query text. `benches/prepared_reuse.rs` separates cold preparation,
  cache hits and prepared execution.
- Keep one engine per worker thread: the engine holds its plan cache in a `RefCell`, so it is
  not `Sync`, while `Arc<PreparedQuery>` plans and a governor can be shared between
  worker-local engines.
- Leave `exists_memo` and `force_sequential` at their defaults.
- Raise the cache limits when the query corpus exceeds 4096 plans or 64 MiB, and watch
  `CacheStats` to confirm hits. A zero capacity or oversized plan recomputes.
- Evaluate over a frozen `RdfDataset` through `query_prepared`; the dataset's indexes serve
  BGP sources directly.
- Use `UNBOUNDED` for trusted queries; the typed governed carrier under `UNBOUNDED` is
  designed to take the same fast path, while `METERED` adds a receipt
  (`benches/governed_eval.rs` compares them).

## Minimum memory

- Read answers through `open_select_cursor` and settle early or at the end; the cursor holds
  a suspended execution instead of a materialized answer. `benches/select_cursor_memory.rs`
  compares completed and cursor modes by allocation (one process per mode).
- Write a SELECT answer as SPARQL Results JSON, XML, CSV or TSV with
  `PreparedSelectCursor::write_results` (and `FallibleSelectCursor::write_results` for
  segmented and out-of-core sources, which returns a source failure unchanged): each row is converted, encoded and dropped, so the
  serialization overhead stays at one row plus the sink window. On the measured
  single-pattern `SELECT` the peak working bytes were 78 KB against 65.2 MB resident for
  212,992 rows (`benches/select_cursor_memory.rs` modes `resident-json` and `stream-json`);
  an `ORDER BY`, aggregate or path still retains its own working set inside the cursor.
  It is not faster: it makes more allocation calls than the resident writer. A governor that
  ends the cursor returns `SelectStreamError::Incomplete`; the caller checks the result and
  discards the target, since CSV and TSV carry no tail that would mark the document cut short. See the [`purrdf-sparql-results` notes](../sparql-results/OPTIMIZATIONS.md) for the writer.
- Bound the answer and scratch with `with_max_answers` and `with_max_scratch_bytes`.
  For native prepared SELECT, set `with_max_live_bytes` to bound simultaneously
  admitted evaluator workspace. That ceiling uses the existing reservation,
  runs allocation-bearing work sequentially, and reports the granted peak.
  `METERED` alone leaves live workspace accounting disengaged.
- Shrink `CacheLimits` to cap retained plans; a plan held by a caller stays alive after
  eviction, so drop `Arc<PreparedQuery>` handles you do not need.
- `PreparedQuery::retained_size_bytes` and `PlanMemoryObserver` report admitted plan payload;
  neither is an RSS measurement.
- `ORDER BY`, aggregation, paths and stateful expressions retain their working sets regardless
  of the cursor.

## Trade-offs

Protocol refusals retain parser and IRI causes in fallibly allocated boxes.
The visitor borrows the causes and original request components. A storage
failure travels inline so reporting it needs no further allocation.

- **HTTP refusals.** Non-success `SERVICE` statuses retain their numeric
  code and the target IRI under the invocation's original workspace.
  `LOAD` redirect errors retain their header, status and resolution
  cause. Inspection borrows these fields without formatting a message.

- A backward path walk that is given up charges no fuel, but its time is spent. That time is
  bounded for the whole execution, not for each evaluation: walks given up and graph counts
  together spend at most an eighth of the dataset's quads plus the fuel the execution has
  been charged, and no walk begins once that credit is spent. A governed execution keeps
  the credit in its governor state; one without a governor makes it with its first record.
  A completed walk charges its edges, which are no more than the quads of the active graph.
- A bound endpoint is recorded while its path runs: the distinct nodes, which the walk
  reads in place of the start set it would otherwise build. The record is collected with
  its duplicates removed whenever the array is full, so it never holds an id for each row,
  and it is copied to its exact size. It is taken only when the live-byte room holds three
  times its rows' ids and 4,096 bytes; otherwise the path is evaluated over the whole
  relation. A record taken is held from the census until the operand completes, and it
  raises the peak of the query by at most 336 bytes plus 4 bytes for each distinct bound
  node on a 64-bit target: 208 bytes of shared header and 128 of frame slot, and the nodes.
  Where the record takes the place of the start set, the peak can fall below the former
  one. A live-byte limit within the bound of the former peak can refuse a query that holds
  a record. A path with no bound end holds no record and needs no more live bytes than
  before. Measured peaks over the former peak, on x86_64 Linux with the gate's test
  profile (`opt-level = 3`, debug assertions and overflow checks on):

  | Query | n = 500 | n = 2,000 | n = 8,000 |
  |---|---|---|---|
  | No bound end | −40 | −40 | −40 |
  | `n` bound starts | +184 | +40 | −536 |
  | Cross product over `2 * isqrt(n)` bound objects | +472 | −40 | −40 |
  | One bound object, walk back given up | +300 | +300 | +300 |
- Each bound start is charged in every graph of the scope: at most two lookups, as subject
  and as object, for a path that can take a zero-length step, and at most one probe for any
  other. Where those charges would outnumber the quads of the active graph, or exceed the
  fuel that remains, the evaluator reads the graph instead and charges each quad, as the walk
  over the whole relation does. The quads of the active graph are counted only up to the
  number compared with them: once for the bound starts, where the fuel admits their charges,
  once before a backward walk begins, and once when it completes. Each count therefore
  reads no more quads than the charges or edges it decides on, enters what it reads in the
  execution's credit, and polls for cancellation every 1,024 quads.
- Larger caches buy repeat-query speed with retained memory; smaller caches recompute.
- A cursor lowers peak memory but keeps the dataset view borrowed and a suspended execution
  alive until dropped or settled; lazy execution charges only the work it performs, so cost
  counters can differ from a completed run.
- Governors add charging and checkpoints; finite governors can withdraw tentative rows at a
  later barrier.
- Parallel evaluation forks over the pool's worker threads; a single-threaded pool gets no gain.
- The parallel phases run on the calling `purrdf-par` pool; see [choosing the thread count and pool](../../docs/HOW_TO_OPTIMIZE.md#choosing-the-thread-count-and-pool).
