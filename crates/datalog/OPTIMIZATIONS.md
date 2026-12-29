<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing `purrdf-datalog`

This crate compiles DL-clause programs and evaluates them to a least model by stratified
semi-naive fixpoint, chase and maintenance. See the [README](README.md) for the contract.

## Automatic

- **Semi-naive rounds.** Each round joins against the delta, not the whole store; recursion
  such as transitive closure runs many rounds without rejoining everything
  (`benches/seminaive.rs`: `fanout`, `frame_width`, `recursion`).
- **Guard budgets.** `GuardEvaluator::evaluate_with_charge` lets a model
  reader reserve join steps for candidates it visits inside one invocation.
  A refusal discards the incomplete batch before output admission.
- **Planned joins.** `evaluate`, `evaluate_until` and `evaluate_guarded` use
  `JoinStrategy::Planned`.
- **Restatements left out.** A match that makes a rule conclude one of its own premises
  derives nothing. The plan finds the term positions that cause it, as with
  `same(?y, ?x) <- same(?x, ?y)` for a term equal to itself, and the atom scan drops such a
  row before it is counted or joined further. This holds for the least fixpoint and its
  maintenance. An ordered schedule, the chase, a rule with a guard or a negation, an
  evaluation that captures evidence and a public head probe visit every match.
- **Parallel rounds, ordered merge.** `evaluate` runs `RoundExecution::Parallel`: rules are
  evaluated into independent buffers and merged in program order. It degrades to the in-order
  path for a single-rule round, a round with a guarded rule and a one-worker pool (every
  `wasm32` build). Scheduling cannot change an answer.
- **Triple carrier.** `ClauseAtom<3>` with `RelationStore<_, 3>` uses three physical term
  positions and predicate-only keys rather than manufacturing a graph term.
- **Deterministic layout.** Per-key rows keep insertion order and no map iteration order
  reaches output.
- **On-demand secondary orders.** A source-bound chase builds a secondary object order only
  when a native binary join, cyclic join or head probe needs it, admits it before allocation
  and shares it among later probes.

## Opt-in

- **Compile once, evaluate many.** `seminaive::compile(rules)` yields an `Executable`; pass it
  to `evaluate(&exe, edb)`. A caller-owned `PlanCache::new(capacity)` with `get_or_compile`
  keys compiled programs by BLAKE3 content address, LRU-evicted; a refusal is cached too.
  Capacity must be non-zero (it panics otherwise).
- **Withheld facts.** `RelationStore::with_withheld` leaves facts no rule body reads with their
  owner, a `WithheldFacts` implementation. The evaluation derives none of them again, and
  counts their rows, terms and term bytes against the limits. The caller must number the
  loaded terms as a full load would when the enumeration order is observable. Each candidate
  with no row in the store asks the owner once, so `contains_row` has to be cheap
  (`crates/shapes/benches/rules_base_load.rs`: `derive_new`, `derive_known`).
- **Limits.** `EvalOptions::with_max_stored_facts`, `with_max_join_steps`,
  `with_max_term_arena_bytes`; `without_stored_fact_limit`, `without_join_step_limit`,
  `without_term_arena_limit` remove them. Defaults impose no logical ceiling. A limit only
  refuses (`EvalError::BudgetExhausted`), it never truncates. `evaluate` and `evaluate_until`
  always run under `EvalOptions::default()`; pass limits through
  `evaluate_guarded(&exe, edb, &guard::NoGuards, &options, stop)` or the demand, maintenance
  and chase entry points that take `EvalOptions`.
- **Stop.** `evaluate_until(&exe, edb, Some(&stop))` polls a `StopSignal` once per round.
- **Demand-driven.** `demand::prepare_demanded` compiles one goal with its rules into a
  reusable `PreparedDemand`; `prepared.evaluate(source, &options, stop)` evaluates only what the
  goal needs. Preparation expands each reachable predicate and binding pattern once, then
  selects the nonredundant patterns in sorted order. `benches/demand_preparation.rs` measures
  preparation and namespace checks along a chain of predicates, plus variable-predicate
  answer collection. Compatibility checks reuse a spelling buffer across lookups.
  Variable-predicate answers skip private partitions before opening row cursors.
  `demand::evaluate_demanded` is the one-shot form.
- **Incremental maintenance.** `seminaive::Maintained` keeps a materialized model across
  signed `ChangeBatch` transactions (`begin`, `resume_until`, `model_delta`); `prepared.maintain`
  does the same for a demand goal.
- **Chase.** `chase::prepare_acyclic` certifies termination (weak, joint, restricted joint);
  `PreparedChase::start_session_with_schedule` with `ChaseSchedule::DatalogFirstV1` closes
  witness-free rules before each generative pass. `chase::prepare_source_chase` takes one
  source snapshot for source-bound admission.

```rust,ignore
use purrdf_datalog::seminaive::{compile, evaluate};

let exe = compile(rules)?;           // once
let evaluation = evaluate(&exe, edb)?; // per source store
```

## Maximum throughput

- Compile once and reuse the `Executable`; use `PlanCache` when programs come from a stream
  of contracts.
- Seed the store with the full base facts before evaluating. `evaluate` consumes the store
  and returns it saturated.
- For a repeated goal over changing data, use `prepare_demanded` (touches only goal-relevant
  rows) or `Maintained` (applies deltas instead of recomputing).
- Prefer the arity-3 triple store when no graph term is needed.
- Write rules whose join intermediate stays small. The planner already reorders an acyclic
  positive body (connected, bound and constant positions first, then statistics, with
  authored position as the last tie break), so atom order matters only between equally
  ranked atoms. `benches/seminaive.rs` shows the cost splits into the count of intermediate
  solutions (`fanout`) and the per-solution frame width (`frame_width`), which grows with
  chain length.
- Leave `RoundExecution` at its default; guarded rules run on the calling thread.

## Minimum memory

- Set `with_max_stored_facts` and `with_max_term_arena_bytes` so a runaway program refuses
  instead of growing. A run inside the limits returns the same least model under any limit.
- Use `prepare_demanded` so unrelated derivations are never materialized.
- `Maintained::new_reclaiming` / `new_reclaiming_in` retire unused owned dictionary terms
  after rows, proofs and the latest result release them.
- Pass an `Admission` (`new_in`, `maintain_in`, `start_owned`) to charge native storage to the
  caller's account. Analysis-only orders are released before the prepared source is returned.
- Term-generating guarded programs are bounded by `DEFAULT_MAX_TERM_GENERATING_ROUNDS`
  (16,384) and a generated-term budget of `max(65,536, 4 * N)`.

## Trade-offs

- Prepared demand and maintenance spend extra private mapping and shadow rows and terms
  (`preparation()` reports them) to save work per query or per change.
- Tight limits are plan-dependent: a join-step ceiling sized for one release can refuse under
  the next, and the effective limits fold into the contract hash.
- A secondary order prepared for a head probe is partition-wide and can be built for batches
  the probe never scans, and a later owned probe can rebuild an order analysis used earlier.
- A stop returns no model at all, never a partial closure.
