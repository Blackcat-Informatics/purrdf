<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing `purrdf-entail`

This crate closes an `RdfDataset` to its entailment fixpoint (`materialize`) and provides the
OWL-Direct description-logic services (`Reasoner`). See the [README](README.md) for regimes
and reports. The Datalog substrate has its own [notes](../datalog/OPTIMIZATIONS.md).

## Automatic

- **Answer binding.** A mismatch retains the compared subjects and
  verdicts through fallible term copies. Certificate checks compare
  typed readings directly and retain the first disagreement.

- **Proof inspection.** An unclosed causal run moves its replay counts
  and trust entries into the refusal. Reading these fields borrows the
  original report without replaying the proof.

- **Interned fixpoint.** `materialize` evaluates `calculus_program(regime)` through
  `purrdf-datalog` in interned `TermId` space, with no string round-trip: the restricted
  chase for RDF and RDFS, the semi-naive fixpoint for OWL-RL and D.
- **Literal comparison.** The OWL-RL and D closures sort a graph's literals by value to find
  the equal ones, and store a pair of different literals only if the closure equates them.
  Only an inconsistent graph equates such a pair. It is evaluated again with the pairs
  found until no further one turns up, at most once for each pair, and its evaluations
  share one join-step limit.
  `benches/chase.rs` measures a graph of distinct literals and one with a clash.
- **Reflexive equality.** `eq-ref` equates every term with itself. `eq-sym`, `eq-trans` and
  `eq-rep-*` skip those assertions, because they only restate a known triple from them. A
  graph pays for the congruence in proportion to the terms it really equates.
  `benches/chase.rs` measures a graph without `owl:sameAs` and one with it.
- **RIF output assembly.** Materialization reads live Datalog row IDs,
  borrows their dictionary spellings, and sorts only added triples by
  first-seen RDF term ID. `benches/rif_materialization.rs` measures allocations
  over a source and one copying rule.
- **Schema preparation shared across instances.** `Reasoner` prepares schema-invariant class
  cardinality contradictions with its ontology once; instances sharing a class reuse that
  entry, and a healthy entry holds no copied bound-proof tree.
- **Hypertableau indexing.** OWL-Direct absorbs inclusions into guarded clauses indexed by
  concept; `benches/schema_scan.rs` and `benches/consistency.rs` measure the two cost axes
  (schema axioms consulted per node, and case splits).
- **Determinism.** A given input and regime yield the same closure and the same report.

## Opt-in

- `materialize_with(ds, plan, &EvalOptions, stop)` states the stored-fact and join-step
  limits and a stop signal (`Option<&Arc<dyn StopSignal>>`). `materialize` runs under
  `EvalOptions::default()`, which imposes no logical ceiling on any target; physical storage
  admission still applies. The fact, join and term-arena limits govern RDF, RDFS,
  OWL-RL, D and RIF. `OwlDirect` uses its own step and work caps.
- `Reasoner::new(&ds)` is the cheap constructor. `Reasoner::with_proofs(&ds, &mut control)`
  additionally records proofs; it costs a canonicalization of the dataset, a clausification
  contract per call and one instrumented tableau trace per run, with identical verdicts.
- `Reasoner::with_preparation_budget(&ds, SchemaPreparationBudget)` caps schema preparation
  work and storage; refusal leaves services undecided and `retry_schema_preparation` resumes.
- `prepare_explanations(ds, regime, graph, &options, stop)` evaluates a regime once and
  returns a `PreparedExplanations`; `session()` borrows it and `into_session()` owns it, both
  extracting proof subtrees through one reusable index.
- `RdfsSession::start` gives a resumable RDFS closure with cumulative limits and a fresh stop
  signal on each resume.
- `reasoner::PositiveWorld` retains a source and its native preparation across append-only
  assertion updates (`advance`); it requires explicit `PositiveWorldLimits`.
- `extract_module(ds, signature, method, &mut control)` shrinks an ontology to a syntactic locality module
  before reasoning; `profile(ds)` certifies EL, QL, RL, DL or Full membership.

```rust,ignore
use purrdf_entail::{materialize, Materialization};

let (closure, report) = materialize(&dataset, Materialization::Rdfs)?;
```

## Maximum throughput

- Pick the cheapest regime that answers the question: RDF (3 rules) and RDFS (18) are far
  smaller programs than OWL-RL (78) or OWL-Direct.
- Reuse one `Reasoner` for many services over the same ontology; do not rebuild it per query.
- For repeated explanations over one regime and graph, use `prepare_explanations`, or
  `purrdf_validate::regime::ReasonerSession::explain_conclusion`, which reuses the active
  evaluation and index for the same regime and exact graph. The free function
  `explain_conclusion` prepares afresh on every call.
- For OWL-Direct, keep ontologies out of the shape that forces case splits: an
  `owl:equivalentClass` over untyped restrictions branches per node, while the same
  restrictions stated as `rdfs:subClassOf` absorb into guarded clauses that never branch
  (`benches/consistency.rs` benches both).
- Classification cost is superlinear in the signature (class count), not in axiom count
  (`benches/classify.rs`); extract a module first when only part of the signature matters.
- Multi-graph closure is `1 + g` evaluations of one program, so cost grows with the number of
  named graphs (`benches/chase.rs`).
- Do not turn on proofs unless a consumer replays them.

## Minimum memory

- Set `EvalOptions` stored-fact and join-step limits with `materialize_with`; a run past a
  limit refuses and never truncates. Without them the rule-table lanes have no logical
  ceiling.
- Use `Reasoner::new` rather than `with_proofs` unless proofs are needed; recording retains
  traces.
- Use `with_preparation_budget` to bound schema-preparation storage; `schema_preparation()`
  reports retained capacity bytes and the admitted temporary peak.
- `extract_module` reduces the input before a costly reasoner is built.
- `PositiveWorld` retains old assertion payloads in their original owners and copies step
  handles, not the ABox, into later proofs.
- `ReasonerSession::explain_conclusion` retains one active explanation context; replacement
  briefly holds both old and new.

## Trade-offs

- Proof recording and explanation indexes trade memory and canonicalization time for
  replayable evidence.
- A wider regime (OWL-RL, OWL-Direct) derives more and costs more; `materialize` reports
  boundaries rather than claiming `Exact`.
- Limits turn an expensive run into a typed refusal.
- `PositiveWorld` still reads the complete frontier on every advance, even though it avoids
  repeating semantic lowering for an unchanged snapshot.
