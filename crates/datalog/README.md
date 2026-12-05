<!--
SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
SPDX-License-Identifier: CC-BY-4.0
-->

<p align="center">
  <a href="https://github.com/Blackcat-Informatics/purrdf">
    <img src="https://raw.githubusercontent.com/Blackcat-Informatics/purrdf/main/docs/purrdf-logo.svg" alt="PurRDF logo" width="120" height="120">
  </a>
</p>

# `purrdf-datalog` — Deterministic Datalog Evaluation

[![crates.io](https://img.shields.io/crates/v/purrdf-datalog.svg)](https://crates.io/crates/purrdf-datalog)
[![docs.rs](https://docs.rs/purrdf-datalog/badge.svg)](https://docs.rs/purrdf-datalog)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0%20OR%20MulanPSL--2.0-blue.svg)](https://github.com/Blackcat-Informatics/purrdf/blob/main/LICENSE-MIT)
[![Repository](https://img.shields.io/badge/repo-Blackcat--Informatics%2Fpurrdf-181717.svg)](https://github.com/Blackcat-Informatics/purrdf)

Deterministic, wasm-clean Datalog evaluation: a columnar relation store and a
stratified semi-naive fixpoint, carrying no ambient I/O, no wall clock and no
RNG.

A rule set is *data* — a table of clauses over a relation store — rather than a
hand-written loop. Its consumers are
[`purrdf-entail`](https://crates.io/crates/purrdf-entail) — the RDF, RDFS, OWL 2
RL and D calculi are declared as DL-clause programs and evaluated here, which is
what lets a reasoning report carry a *contract hash* of the exact program that
ran instead of a claim about which rules were meant to — and
[`purrdf-shapes`](https://crates.io/crates/purrdf-shapes), whose SHACL rules
and SPARQL 1.2 RL rule sets run on this crate's ordered schedule.

## Static triple and quad shapes

The default arity-four API retains its graph term and predicate/graph partition
keys. `ClauseAtom<3>` and `RelationStore<_, 3>` select three physical term
positions and predicate-only keys. They share the original compiler,
semi-naive joins, schedule, chase and proof implementation; no fourth default
graph term is manufactured.

Scheduled triple programs can read an admitted immutable Base snapshot through
explicit source metadata. Its original term identities survive evaluation
growth and layer retraction. A legal empty rule head uses `NoOutput`, which
executes its body without publishing a fact; it is distinct from an empty
disjunction meaning inconsistency. These source and head laws participate in
triple program identity. Existing quad program identities retain their original
encoding.

## Prepared demand queries

`demand::prepare_demanded` compiles one triple or quad goal and
its rules into a reusable `PreparedDemand`. Positive recursion and stratified
negation, with fixed or variable predicates, use the existing native transformation
and evaluator. Call
`prepared.evaluate(source, &options, stop)` for each original source store;
execution preserves its dictionary IDs and applies the supplied governors and
stop signal. The returned answer owns its dictionary independently of the
prepared program. `demand::evaluate_demanded` prepares and executes through this
same path when reuse is unnecessary.

Preparation reads the supplied dictionary to choose collision-free internal
names. Execution checks compatibility before modifying a source. If a later
source contains a generated name, including an unused dictionary term,
`PreparedNamespaceCollision` names it. Call `prepared.check_compatibility(source.interner())`
before moving a source into execution to retain that owner when re-preparation
is needed. Prepare again against the same source to choose a fresh namespace
and accept the legitimate input. Execution checks compatibility again; a prepared artifact
does not reserve caller vocabulary or claim snapshot continuity.

For an admitted triple or quad program, `prepared.maintain` creates
a `MaintainedDemand` borrowing that artifact and owning the original source.
`maintain_in` also accepts supplemental native storage admission. Resume initial
evaluation with `resume_until`; then admit input terms, construct an original
signed `ChangeBatch`, call `begin`, and resume that transaction. The native engine
retains its original watermark and admission through work, storage and stop pauses.
`answers` and `delta` publish only complete matching goal rows and net membership
changes. The transformed model stays private. Output vectors use resident storage.
Variable predicates preserve original dictionary identity through private mapping
relations. Negative support and its mapping dependencies participate in the same
native stratification and transaction maintenance as the authored rules.

Private projection runs under the execution governors. `preparation()` reports
original input rows and terms plus additional private mapping and shadow rows
and terms. New private terms count against the original dictionary baseline.

Generated transformation names are refused in every host-input position, by
spelling or existing ID. A namespace refusal during transaction preparation leaves
the preceding complete answers, delta and applied watermark available. All term
positions are checked before `admit_terms` can intern any fresh spelling.

## Source-bound chase storage

`prepare_source_chase` takes ownership of one exact source snapshot. During
admission, a fixed-object support scan can filter the existing subject order
without building a secondary index. Repeated cold scans can justify a
temporary permutation. Native immutable-selector joins can also build a
temporary order when they need indexed access. These layouts use the original
analysis account. Analysis charges the physical work and releases its
temporary orders before returning the prepared source. It does not replace
inherited resident orders.

`start_owned` and `start_recorded_owned` keep the original account through
execution, suspension and the completed model. A native binary join, cyclic
join or general head probe can build a secondary object order on demand.
It admits the new permutation before allocation and shares the published
order with subsequent probes. Existing resident rows, spellings and
permutations keep their existing ownership. Retirement of a model-owned
permutation releases its original grant.

When there is neither a stop signal nor an admission progress callback,
construction sorts directly in the final allocation. Otherwise, it retains
the unfinished order and resumes without changing the row sequence or
charging another logical join candidate. Physical construction reports
progress through the original callback. A refusal leaves no completed model.

Order preparation is currently partition-wide once a native probe needs the
secondary arrangement. A head probe can stop after the first successful
match, so such a probe can prepare batches it never scans. Analysis-only
orders do not transfer into the execution account. A later owned probe can
therefore rebuild an order used earlier by analysis. The native account does
not extend to a caller's separately materialized host output.

## Design commitments

`seminaive::Maintained` owns a materialized model across signed base transactions.
It retains original row and dictionary identities, removes unsupported cycles,
repairs chosen finite witnesses and propagates stratified negation. `begin` takes
an original `ChangeBatch`; `resume_until` admits cumulative native work, including
preparation, joins, sorting, merging and replacement storage layouts. A pause
retains its current frames. `model_delta` exposes exact net membership changes
only after the original host watermark is acknowledged.

Initialization uses the same retained native execution loop. `new_in` and
`new_reclaiming_in` accept the supplemental storage admission; original sealed
buffers keep their original owners. `initialization_work` counts the initial
grant independently of later transactions. `new_reclaiming` additionally retires
unused owned dictionary terms after rows, proofs and the latest result release
them. No raw identity is reassigned. Independent proof checking re-decides native
filters and grouped negation; caller-defined callbacks require their own meaning
and are explicitly refused by that checker.

* **One rule IR: the DL-clause.** Every rule is
  `U₁ ∧ … ∧ Uₙ → ∃ȳ. (C₁ ∨ … ∨ Cₘ)`, where each disjunct `Cᵢ` is itself a
  conjunction of head atoms — so `A ⊑ ∃r.C`, which lowers to
  `∃y. (r(x, y) ∧ C(y))` with one *shared* witness, is a single rule rather
  than two unrelated ones. That single shape holds all five head forms —
  atomic (a Datalog rule), existential, disjunctive, conjunctive and empty
  (`false`) — so a consumer of any of them needs no second representation.
  The semi-naive evaluator runs the atomic form; the chase consumes the
  existential and conjunctive forms; the disjunctive and inconsistency forms
  are refused **by name** at the plan pipeline's entrance: never silently
  accepted, never silently dropped. No evaluator here case-splits — a case
  split is not a least fixpoint — and the consumer of the disjunctive form is
  [`purrdf-entail`](https://crates.io/crates/purrdf-entail)'s OWL-Direct
  hypertableau, which classifies its own `SHOIQ(D)` DL-clauses through this
  crate's `HeadForm` and branches on exactly that form.
* **Prepared existential chase.** Weak acyclicity remains the default
  admission law. Use `chase::prepare_acyclic` to try weak, joint, and restricted
  joint acyclicity for a positive program whose rules each have one head
  conjunction. The certificate binds the full authored program and checks
  the ranks of its existential dependencies. A failed sufficient criterion
  leaves termination undecided. Restricted certificates require Datalog-first
  execution and reject interleaved execution. Use
  `PreparedChase::start_session_with_schedule` to select
  `ChaseSchedule::DatalogFirstV1`. This schedule closes witness-free rules
  before each generative pass and retains both append-log positions across
  pauses. It checks a witness against the full closed head, even when only
  some body rows were new. The original interleaved schedule remains available.
  Use `chase::prepare_source_chase` to transfer one exact snapshot into
  source-bound admission. It derives reachable writer envelopes before
  discharging immutable selector joins over the original rows. It executes the
  authored rules, not the specialized analysis program, so rule and witness
  addresses remain unchanged.
* **Guards and an ordered schedule, still one evaluator.** A guard literal is a
  body literal whose meaning a caller supplies at evaluation time — a SPARQL
  `FILTER` or assignment, a SHACL node expression, a CONSTRUCT query — so a rule
  language with an expression sublanguage lowers onto the same join, commit and
  budgets as a pure Datalog program. The ordered schedule runs such a program in
  the layers, run-once rules and concurrently evaluated groups SHACL 1.2 Inference
  Rules and SPARQL 1.2 RL define; the SPARQL 1.2 RL rule-level stratifier builds
  that schedule, or names the cycle that makes one impossible.
* **Native comparison guards.** `Guard::not_equal` compares term identity.
  `Guard::compare_literals` tests `<`, `<=` or `=` over original RDF
  literal values from the term dictionary. Supply the original literal table
  with `IntegerDictionary::with_rdf_literals` or implement
  `TermDictionary::literal_operand` for a typed RDF source. A dictionary with
  only rendered spellings cannot run the guard. Use it in a rule or in a constraint
  lowered with `DlClause::with_constraint_witness`. Times with timezones compare
  by instant, and two timezone-less times compare as local values. Both types
  apply XML whitespace collapse for value reading. A mixed timezone pair is
  incomparable. Caller-declared BLAKE3 and SHA-256 datatypes
  admit exactly 32 bytes as hexadecimal and compare by byte order within the
  same algorithm. Invalid, unsupported and incomparable operands are
  distinguished in typed undetermined evidence with the original literal
  components. Negation does not turn refusal into success or evidence of
  absence. `evaluate_evidenced_outcome` retains an undetermined search record
  and the typed cause without publishing a fact, a violation or a completed model.
  Complete-only execution returns `EvalError::ComparisonUndetermined` instead.
  The lexical proof checker cannot replay this guard without a typed source and
  refuses such steps.
* **Plans are content-addressed.** A compiled program is keyed by a BLAKE3
  digest over the planner version, the caller's contract hash and a canonical
  digest of the clause program. The cache is owned by the caller, never a
  process global — a global would make an answer depend on evaluation history.
* **Deterministic by construction.** Per-key rows keep insertion order, the
  arrangement is sorted, and no map iteration order reaches an output path.
  Identical input yields byte-identical output, on every target.
* **Limits refuse; they never truncate.** The STORED-FACT and JOIN-STEP limits
  are the caller's (`EvalOptions::with_max_stored_facts`,
  `EvalOptions::with_max_join_steps`). Unstated fact, join and term-arena
  settings impose no logical ceiling on any target. Callers select an arena
  ceiling with `EvalOptions::with_max_term_arena_bytes` and remove selected
  ceilings with `without_stored_fact_limit`, `without_join_step_limit` and
  `without_term_arena_limit`. Physical admission and counter representation
  still apply.
  A limit can only refuse: a run
  inside its limits returns the least model, the same under every limit that
  admits it, and a run past one returns `EvalError::BudgetExhausted` naming the
  limit, the numbers and the knob that raises it — never a truncated model.
  Every caller passing the same options gets the same answer or the same
  refusal, and the effective limits are folded into every program's contract
  hash, so a result computed under one set of limits never claims another's
  identity. A join-step count is also a property of the plan, so a limit sized
  tightly against one release can refuse under the next; headroom cannot change
  a completed answer. The limits on term generation by a guarded program are the
  caller's too: whether such a program terminates is undecidable, so any fixed
  limit refuses some program that terminates (`EvalOptions`). The
  TERM-GENERATING ROUND limit defaults to `DEFAULT_MAX_TERM_GENERATING_ROUNDS`
  (16,384). The GENERATED-TERM budget, the terms added beyond the seeded store's
  `N`, defaults to `max(65,536, 4 × N)`. A run past either is refused as
  `EvalError::TermLimitExceeded`, naming the limit, the numbers and the rules
  that generated a term in the last round, and never as divergent. The limits
  count rounds and terms rather than pricing work, only ever refuse, cannot bind
  a guard-free program, and are folded into the program's contract hash.
* **A stop signal is admitted, because it is answer-blind.** `StopSignal` is a
  two-line trait polled at round boundaries the fixpoint was going to reach
  anyway. It carries no number and cannot be asked *where* to stop, only whether
  to: an unstopped run returns exactly what it would have with no signal, and a
  stopped one returns a typed refusal and **no model at all**. There is no third
  outcome, so there is no schedule to version and no partial closure to mistake
  for a complete one. This crate still reads no clock — a host's wall deadline
  arrives already reduced to a yes/no question, which is what keeps the
  nondeterministic input outside the crate.
* **wasm-clean.** No threads-only constructs, no filesystem, no clock, no RNG.
  Where work is parallelised it uses indexed `par_chunks`/`par_iter` reduced in
  source order — never `par_sort` or `par_bridge`, which are not order-stable —
  and degrades to inline-sequential on `wasm32-unknown-unknown`.
* **No optionality.** No Cargo features; no conditional compilation selecting
  between semantics.

## Part of PurRDF

This crate is one member of the [PurRDF](https://github.com/Blackcat-Informatics/purrdf)
workspace — an RDF 1.2 toolkit with native codecs, SPARQL, SHACL, ShEx,
entailment, and the GTS graph transport, carried into Python, WebAssembly, and
C (the GTS container itself reaches Python and C, not the wasm package). It is the evaluator beneath
[`purrdf-entail`](https://crates.io/crates/purrdf-entail) and
[`purrdf-shapes`](https://crates.io/crates/purrdf-shapes)'s rules engine, and is published
separately so a caller can depend on the fixpoint alone. Note that it is not
re-exported by the umbrella [`purrdf`](https://crates.io/crates/purrdf) crate.

There are deliberately no Cargo feature flags anywhere in the workspace. MSRV
follows the workspace `rust-version` (currently 1.98, stable toolchain only).

## License

Licensed under any one of the following, at your option:

- [MIT license](https://github.com/Blackcat-Informatics/purrdf/blob/main/LICENSE-MIT)
- [Apache License, Version 2.0](https://github.com/Blackcat-Informatics/purrdf/blob/main/LICENSE-APACHE)
- [Mulan Permissive Software License, Version 2 (MulanPSL-2.0)](https://github.com/Blackcat-Informatics/purrdf/blob/main/LICENSE-MULAN)

## Assessor-only predicates

`admission::NeverDeriveDeclarations` is a caller-supplied union of predicate
IRIs and ontology, store-profile and rule-set sources. Repeated declarations
retain every source. Its API adds obligations and cannot remove another
authority's contribution. PurRDF supplies no ontology namespace or policy.

Use `seminaive::compile_with_declarations`,
`schedule::compile_scheduled_with_declarations`,
`chase::chase_with_declarations`, or `plan::Parsed::with_declarations` at
registration or execution. Admission inspects every head atom in the full
DL-clause IR before an executor's ordinary fragment restrictions. Protected
heads produce a typed refusal with the predicate, sources and deterministic
authored rule chain. A predicate-variable head that cannot be proved safe
produces an explicit undecidable refusal; guards are never invoked to supply
a safety proof. Reading an asserted protected predicate is allowed. An empty
head derives no predicate.

Compiled and scheduled programs retain immutable certificates. Their
`admit_declarations` method unions additional profile obligations with the
original sources before reusing a program; an empty later profile cannot
withdraw prior obligations. `PlanCache::get_or_compile_with_declarations`
binds successes and refusals to the rules, planner, caller contract and
complete declaration/source identity. An empty effective set preserves the
ordinary execution and cache identity.
