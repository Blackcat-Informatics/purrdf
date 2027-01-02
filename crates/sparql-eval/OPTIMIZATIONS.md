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
  an inline table directly after it. Without a live-byte limit the table is evaluated first
  when it binds the subject, or binds the object in a single row, and the path first runs
  backward from the objects where the object is bound and the subject is unbound or bound to
  more nodes than the object. With a live-byte
  limit only the one-row table over a path of one predicate step is evaluated first, and
  no backward walk runs; every other form keeps its operand order and its forward walk. The
  backward walk runs on a context and storage of its own, enters
  every probe, machine step, edge and frontier entry in an account of its own, and gives
  way to the forward walk, at no charge to the query, once its edges exceed the fuel that
  remains. Its storage is released before the forward walk begins. When it completes, its
  edges are charged to the query in one charge. It takes one of two forms.
  - Certain: one bound object and a path of one predicate step, in either direction, bare
    or under `+`, `*` or `?`. The walk expands each node it reaches once, with one lookup
    in each graph of the scope, while the walk over the whole relation reads every quad of
    the scope and expands every node. So for `p` and `p+` it makes no more lookups and
    reads no more quads. For `p*` and `p?` the scope must cover two membership probes
    per graph. The walk first looks the object up as subject and as
    object in each graph of the scope until it finds it: at most two more lookups in each
    graph, each reading one quad at most, whatever the size of the graph, the dataset or
    the result. Measured from the object every node of a chain reaches, in one graph,
    `p*` makes one lookup more than the walk over the whole relation (1,003 against 1,002
    for a chain of 1,000, and 10,003 against 10,002 for one of 10,000) and reads half its
    quads. The walk has no work allowance.
  - Speculative: several objects, or any longer path. The predecessors of a few objects
    can outnumber everything a forward walk visits, so the walk gives way in the middle of
    a traversal once its work passes an eighth of the active scope's quads, up to the fuel
    that remains, and a walk that completes is kept only if its edges do not outnumber
    those quads. It is begun only where the scope holds an eighth of the dataset's quads
    at least, by the view's size hint, because its lookups use an index built over the
    whole dataset (below). Speculation requires a size hint and exact indexed counts
    for each graph, which `RdfDataset` and `PackView` give. Every other view evaluates
    such a path forward. The work counts one unit for every 64 cells that an ordered set
    moves to take a new node, because those moves can grow with the square of the set. Quads outside the scope do not raise the allowance.
  For ordinary closures, the visited table admits each node once. Sorting those
  nodes once at the end keeps a large set of predecessors from moving the whole
  array on each insertion. Evidence collection retains ordered insertion because
  a later witness can change the evidence for an earlier node.
  A path without repetition whose own row order
  reaches the result, as when an inline table after it binds both ends, is walked forward
  from its bound subjects, or from the nodes of the graph, where several objects are
  bound, because the backward walk would reorder the derivations of one subject. The rows and their order do not change
  (`benches/path_range.rs`, group `path_endpoints`). The whole relation is still evaluated
  when a left solution leaves the endpoint unbound, when the path stands below a projection, a
  `LIMIT`, a grouping or in an `EXISTS`, and when the execution collects evidence.

- **Patterns beside a fixed path end.** The parser joins the paths of a block after its
  triple patterns, wherever they were written. In `ex:part ex:partOf+ ?x . ?x ex:mass ?m`
  the patterns on their own read every mass of the graph. Where one end of the path is an
  IRI or a literal, or its start is an inline table of one term, and a pattern holds the
  variable at the other end, the path is walked first. That walk takes the same work in
  either order. The patterns are then looked up at the nodes it reached, unless the nodes
  outnumber the estimated rows of the most selective pattern that shared variables connect
  to the path. In that case the patterns are evaluated on their own and joined as before.
  A variable bound before the evaluation, such as `$this` in a SHACL constraint, fixes an
  end as well. Pre-binding joins each leaf with a table of one row that restores the
  variable; the table beside the patterns is left out where the path side already holds its
  values or a projection hides them.
  The choice changes the sequence of rows, and with it `LIMIT` and `OFFSET` without `ORDER
  BY`, as a different join order does; the solutions are equal as a multiset. An
  order-sensitive aggregate (`SUM`, `AVG`, `SAMPLE`, `GROUP_CONCAT`) over the rows can differ,
  because a query-level `ORDER BY` does not fix its input order; an `ORDER BY` inside `FOLD`
  fixes it only where its keys leave no ties. An execution
  that collects evidence or has a live-byte limit keeps the patterns first
  (`benches/path_range.rs`, group `path_endpoints`).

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
- **Answers that the first rows settle.** `ASK` stops at its first solution. A `SELECT` that
  ends in a `LIMIT` stops at its last row, where the pattern needs no order, grouping or
  duplicate check. `FILTER`, `BIND`, `UNION` and the last expansion of a basic graph pattern
  pass rows on as they are found. Each block is at most as long as all the earlier ones, so
  the first row costs one row, and a search without a result costs about what the whole
  evaluation does. A driving row of a join that fills a block is looked up again for the next
  one, past the candidates already read. An error in the block that settles the answer is
  raised, and one in a later block is not met. Measured on 400,000 triples, in millions of
  user instructions: `ASK { ?s ?p ?o }` 0.1, from 311; with `FILTER(isIRI(?s))` 0.1, from 1,429; with a filter that no row passes
  1,166, from 1,293. Earlier patterns of a join, an `OPTIONAL` and a negation are still
  evaluated in full. So is a query that collects evidence, one over a view that does not
  override `DatasetView::with_cursor_reads`, and any `SELECT` under a live-byte ceiling,
  because passing rows on holds more live bytes than the whole evaluation. Counters, other
  ceilings and stop signals do not change where a query stops: its metered fuel is the smallest ceiling under which it
  completes. Under a fuel ceiling each candidate is charged as it is read.
  The first probe with a bound predicate or object still builds the index it reads.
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

- A speculative walk back that is given up charges no fuel, but its time is spent. Its
  work belongs to one evaluation of the path and is at most an eighth of the active
  scope's quads, up to the fuel that remains. Where the subject is unbound, the walk over
  the whole relation reads and charges each of those quads in the same evaluation. Where
  more subjects than objects are bound, the forward walk charges only the lookups of the
  subjects and the edges it follows. A function or a `LATERAL` body evaluated many times
  can then spend up to that eighth in each evaluation with no fuel charged for it, and no
  limit adds those evaluations up. A deadline or a cancellation still ends the query. Measured, a walk that was begun and
  given up cost 1.3% more instructions in a tree and 2.5% more in a chain, with 2.4% more
  lookups and reads in the chain
  (`a_speculative_walk_back_adds_an_eighth_at_most_and_is_not_begun_beside_a_larger_dataset`).
  A certain walk is not given up for its work
  (`a_single_end_is_walked_backward_over_the_whole_dataset`,
  `one_bound_object_in_a_named_graph_is_walked_back_however_large_the_dataset`).
- `RdfDataset` sorts an ordinal array over all quads on the first use of each index,
  even for a small named graph. Each order stays resident at 4 bytes per quad.
  Scope sizing and subject membership use graph and subject order. For `*` and `?`,
  a bound start or end absent as a subject also needs graph and object order.
  A reverse predicate step can add graph, predicate and object order. A constant
  endpoint needs no membership check. On a chain of 1,500 edges in a named
  graph beside 400,000 other quads, `VALUES ?x { ex:n1500 } GRAPH ex:small {
  ?s ex:next? ?x }` built all three orders. The first query retained 4,824,628
  bytes and took 87.1 ms in a native release build. The whole-relation scan
  needed one order and took 27.1 ms. Binding the same node as the start of
  `ex:next*` built two orders, about 8 bytes a quad.
- With a live-byte limit, a one-row inline table written after a path is evaluated first
  only where the path is one predicate step. No walk
  back is begun under the limit: its retained pairs cannot be bounded before it runs, so every
  path is evaluated forward and a larger limit never stops a query that a smaller one
  completes (`a_larger_live_byte_limit_never_stops_a_query_a_smaller_one_completes`). A path that is the whole body of a `LATERAL` is joined with
  such a table for each outer row. Every other table keeps its place and is evaluated
  after the path, and every other path is evaluated forward. Without a limit the table is
  evaluated first, so its rows are held while the path runs, and a completed walk back is
  kept, so its pairs are held while the forward evaluation reads them; both save work and
  cost memory that grows with the table or the pairs.
- A bound endpoint is recorded while its path runs: the distinct nodes, which the walk
  reads in place of the start set it would otherwise build. The record is collected with
  its duplicates removed whenever the array fills. If more than half the slots
  remain occupied, the array doubles up to the row count. The final record is
  copied to its exact size. It is taken only when the live-byte room holds three
  times its rows' ids and 4,096 bytes; otherwise the path is evaluated over the whole
  relation. A record taken is held from the census until the operand completes, and each
  holds about 272 bytes on a 64-bit target plus one node id for each distinct node it
  records, which is 4 bytes for `RdfDataset` and 8 bytes for a view with global ids:
  its shared node array with its header, and its frame slot. The peak of a query that
  evaluates a path from bound nodes is not bounded by its records alone. One pinned query
  completes within 23,524 bytes, where the evaluator that read the whole relation needed
  20,376. That is one measurement, not a bound, and a limit within a few kilobytes of the
  earlier peak can refuse such a query
  (`the_least_live_byte_limit_of_a_recorded_query_does_not_rise`). Where
  a record takes the place of the start set, the peak can fall. A query whose paths have no
  bound end holds no record and needs no more live bytes than before; a query without a
  path needs the same.
  Measured least live-byte limits against those without bound path ends, on x86_64 Linux
  with the gate's test profile (`opt-level = 3`, debug assertions and overflow checks on):

  | Query | n = 500 | n = 2,000 | n = 8,000 |
  |---|---|---|---|
  | No bound end | −64 | −64 | −64 |
  | `n` bound starts, one record | +160 | +16 | −560 |
  | Cross product over `2 * isqrt(n)` bound objects | +448 | −64 | −64 |
  | One bound object, not walked back under the limit | +276 | +276 | +276 |
  | `k` records of one bound node held at once | +276 × `k` | +276 × `k` | |
  | Four `UNION` arms, four records of `n` nodes | +6,944 | +25,016 | |
  | Inline table of `n` starts after the path | 0 | 0 | |
- Each bound start is charged in every graph of the scope: at most two lookups, as subject
  and as object, for a path that can take a zero-length step, and at most one probe for any
  other. Where those charges would outnumber the quads of the active graph, or exceed the
  fuel that remains, the evaluator reads the graph instead and charges each quad, as the walk
  over the whole relation does. `RdfDataset` compares the charges with indexed graph
  counts. On views without them, the forward start check and the single-object
  zero-length check count at most the quads the fuel admits for the probes, polling
  for cancellation every 1,024 quads. If the scope is smaller, the forward walk
  scans it again to collect its nodes. Where each lookup reads every quad of the view
  (`DatasetView::lookup_reads_every_quad`), two or more bound starts of a path that can take
  a zero-length step are found in one read of the graph, which charges each quad and is not
  sized first. A fuel limit that admits the lookups and not the graph stops such a query,
  as it stops the walk over the whole relation. In every case the read keeps only the bound nodes it meets, so it holds no
  more nodes than their record. Following the edges of a path in such a view still reads
  every quad for each node expanded.
- Larger caches buy repeat-query speed with retained memory; smaller caches recompute.
- A cursor lowers peak memory but keeps the dataset view borrowed and a suspended execution
  alive until dropped or settled; lazy execution charges only the work it performs, so cost
  counters can differ from a completed run.
- Governors add charging and checkpoints; finite governors can withdraw tentative rows at a
  later barrier.
- Parallel evaluation forks over the pool's worker threads; a single-threaded pool gets no gain.
- The parallel phases run on the calling `purrdf-par` pool; see [choosing the thread count and pool](../../docs/HOW_TO_OPTIMIZE.md#choosing-the-thread-count-and-pool).
