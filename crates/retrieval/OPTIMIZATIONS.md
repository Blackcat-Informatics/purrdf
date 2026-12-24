<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing `purrdf-retrieval`

This crate plans, compiles, executes and fuses ranked retrieval over caller-registered
property-function producers. See the [README](README.md) for the pipeline and
[PRODUCER-CONTRACT.md](PRODUCER-CONTRACT.md) for what a producer owes. It owns no index; the
cost is mostly the producers' and the evaluator's.

## Automatic

- **Exclusion probes.** An alternative borrows each relation's modes
  while it looks for a qualifying call. The workspace admits the
  probe array and retains mode copies only for a rejected alternative.
  Missing column diagnostics keep the projected names in admitted order.

- **Producer failures.** A failure receipt charges both its canonical text
  and its native cause to the execution workspace. Cloned receipts share
  the cause. If the workspace refuses either charge, the stream stays
  stopped and returns the refusal on every later read or settlement.

- Admission keeps placement and rendering refusals inline. It boxes larger planner and
  evaluator failures through fallible resident storage on refusal, keeping successful
  search results compact. A failed allocation reports its own storage error.
- **The bound reaches the read.** `search` reads the `ReadBound` from the request, and the
  planner derives each stratum depth as `min(declared, statistics-narrowed, k)` when the
  producers declare pairwise disjoint candidate blocks. The work of a bounded search is then
  flat in the corpus size. With any overlap or any `Unrestricted` stratum the declared or
  measured depth stands, and the answer is identical either way.
- **One-row-per-pull reads.** `search` runs under `ReadSchedule::OnDemand`: an eligible
  property-function read (one call under row-for-row operators) produces one governed row per
  pull, and a fused top-k stops reading when it has enough, reporting a producer at the
  contribution it was read down to rather than draining it. Other query shapes materialize.
- **Stratum isolation.** A stratum that cannot run becomes its own `ProducerStatus` while
  others continue.
- **Exact fixed-point fusion.** Reciprocal-rank fusion uses integer arithmetic with an explicit
  `Precision`; there is no float path.
- **Cold-path certification.** `Plan::certify`, `depth_from` and `explain_depth` are off the
  admission path.

## Opt-in

- **Bound the request.** `RetrievalRequest::bounded(terms, TopK::new(k))` licenses depth
  narrowing; `RetrievalRequest::complete(terms)` licenses none. `ReadBound::CallerOrdered(k)`
  (with `FusionProfile::with_ordering` and `search_ordered`) keeps the declared stratum depths
  because leading keys and ties can select rows below rank `k`.
- **Supply statistics.** A caller type implementing `Statistics` lowers depths through exact
  cardinality and parts-per-million selectivity; one that measured nothing narrows nothing.
- **Stop between stages.** `plan`, `compile`, `execute`/`execute_within` and `fuse` are each a
  stopping and resuming point; `execute_within` takes a `ReadSchedule`
  (`Materialised` or `OnDemand`); resume fusion through `RankedStreamAdapter`.
- **Reuse a plan.** `Plan` is serializable data identified by `PlanId`; `compile` admits any
  plan, fresh or deserialized, against the registry.

```rust,ignore
use purrdf_retrieval::{RetrievalRequest, TopK, search};

let request = RetrievalRequest::bounded(terms, TopK::new(10));
let answer = purrdf_retrieval::block_on(
    search(&request, &registry, &statistics, &dataset, &env, &profile),
)?;
```

## Maximum throughput

- Always bound the request with `TopK` unless every row is needed; the bound stops reading, not
  only returning.
- Register producers with disjoint candidate blocks and an honest declared row bound, so the
  planner can cap each stratum at `k`.
- Provide `Statistics` (cardinality and selectivity) to shorten depths.
- Honour the producer ceiling for efficiency and keep each producer's memory bounded by its
  depth, as the producer contract requires.
- Plan once and reuse the `Plan` for repeated requests of the same shape; planning is pure and
  opens no store, but compile and execute are per run.
- One stratum takes one producer; merge shards or segments inside a single producer rather than
  as extra strata.

## Minimum memory

- Use `search` (on-demand) rather than the default `execute`, which materializes each stratum.
- A small `TopK` bounds the fused frontier. `benches/fusion_frontier_alloc.rs` reports
  peak allocated bytes and the resident-set change for the fusion working set over a grid of
  stream lengths, fused-row counts and strata counts; the bound itself is enforced by
  `tests/fusion_frontier_alloc.rs`, which compares two runs against each other.
- Fewer strata mean fewer per-stream duplicate sets.
- `CallerOrdered` retains the declared depths, so it can read more than a score-ordered
  `Bounded` request.

## Trade-offs

- The depth cap is sound only for disjoint declarations; declaring overlap gives up the cap and
  the flat cost.
- On-demand reads keep an invocation open between pulls; materialized reads hold every row.
- Statistics lower depth only; an inaccurate selectivity cannot raise it.
- Fidelity declarations (`fidelities`, `exactness`, `certain_prefix`) report degraded strata
  rather than hiding them, and the answer is not cheaper for being approximate.

## Plan documents

Request, plan and statistics readers index fixed fields once per object.
Each selected variant uses its own field list. The index borrows values
through validation. IRI-keyed maps still parse dynamic keys and the reader
still ignores unrecognized members of open records.
