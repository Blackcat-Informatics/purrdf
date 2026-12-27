// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Running the declared calculus: [`calculus_program`](crate::calculus_program) evaluated
//! by `purrdf-datalog`.
//!
//! # The declaration IS the implementation
//!
//! [`crate::calculus`] renders every rule this crate fires as a [`DlClause`]. This module
//! does not re-state a single one of them: it seeds a [`RelationStore`] from the dataset's
//! default graph, hands `purrdf-datalog` the clauses the calculus declares, and reads the
//! answer back. There is therefore one statement of the calculus, and the digest a
//! [`ReasoningReport`](crate::ReasoningReport) carries is the digest of the very clauses
//! that ran.
//!
//! # The bridge is a lexical surface, and it is injective
//!
//! `purrdf-datalog` interns a term by its **lexical surface** (`&str`), while the RDF 1.2
//! IR identifies a term by a [`TermValue`]. [`surface_of`] is the one translation, and
//! [`Terms`] is the inverse: every surface that enters the store is recorded against the
//! value it came from, so materializing an answer never has to *parse* a surface back.
//!
//! Two properties make that sound, and both are load-bearing:
//!
//! * [`surface_of`] is INJECTIVE — distinct [`TermValue`]s render to distinct surfaces —
//!   so two terms can never collide into one store term. It is the repository's own
//!   canonical N-Quads term spelling (`purrdf_core::try_canonicalize`'s), with a blank node
//!   qualified by its scope because a scope is part of a blank node's identity (C0.2)
//!   and is not recoverable from a canonical label.
//! * The evaluator MINTS NO TERMS. Every clause is range-restricted (`compile` refuses
//!   one that is not) and none is existential, so every term in the answer is either a
//!   term this module seeded or a constant of the program itself. [`Terms`] records both
//!   before evaluation starts, which is what makes its lookup total.
//!
//! An IRI's surface is `<iri>`, which is exactly what
//! [`ClauseTerm::iri`](purrdf_datalog::clause::ClauseTerm::iri) renders to — so a clause
//! constant and a dataset term compare as the same bytes, without a second convention.
//!
//! # What the RDF 1.2 IR cannot hold
//!
//! The evaluator's term space is wider than RDF 1.2's: nothing there stops a literal
//! reaching subject position or a blank node reaching predicate position, because a
//! [`Fact`](purrdf_datalog::store::Fact) is four terms with no positional restriction.
//! Those conclusions are GENERALIZED-RDF triples, and the [`RdfDataset`] IR cannot
//! represent them. [`close`] therefore drops such a conclusion at the materialization
//! boundary rather than fabricating a term for it, counts the drop, and the count is what
//! raises the [`Construct::GeneralizedRdf`](crate::Construct::GeneralizedRdf) boundary.
//!
//! The drop is at the BOUNDARY, not in the calculus: the generalized fact stays in the
//! store and may still serve as a premise, so a conclusion that is itself representable is
//! not withheld merely because its derivation passed through one that was not.
//!
//! # A dataset is closed graph by graph, and that is a DEFINED choice
//!
//! RDF has no standard entailment relation for a *dataset*: RDF 1.2 Semantics defines
//! entailment over a graph, and SPARQL's entailment regimes are defined over the active
//! graph. A reasoner handed a dataset therefore has to choose, and the choice PurRDF makes
//! is stated here and reported as the [`Construct::NamedGraph`](crate::Construct::NamedGraph)
//! boundary on every run whose input has a named graph:
//!
//! * the DEFAULT graph is closed against itself;
//! * each NAMED graph is closed against the union of itself and the default graph;
//! * a conclusion lands in the graph that produced it — a conclusion the default graph
//!   already draws on its own is a default-graph conclusion and is not restated in the
//!   named graph that also reached it.
//!
//! That is what makes the layout every real dataset uses work: a terminology in the default
//! graph and instances in a named graph derive the expected triples INTO the named graph.
//! Two named graphs never join, because neither is ever in the other's seed.
//!
//! The declared clause program is untouched by this — every atom over specification
//! vocabulary still names
//! [`ClauseTerm::DefaultGraph`](purrdf_datalog::clause::ClauseTerm::DefaultGraph), which
//! `the_declared_programs_read_and_write_the_default_graph_only` still asserts. What varies
//! is the SEED: [`close_graph`] fills the store's default partition with the union it is
//! closing, runs the graph-agnostic program over it, and [`close`] routes the answer back
//! to the graph that produced it. One statement of the calculus, `1 + n` evaluations of it.
//!
//! # Determinism
//!
//! Derivations arrive in `purrdf-datalog`'s total order — lexical by `(fact, rule,
//! sources)` — and are emitted in that order, so the derived quads reach the builder in a
//! sequence that is a function of the fact set alone. [`Terms`] is a `BTreeMap`, so no
//! hash iteration reaches anything either. The named graphs are visited in ascending
//! [`surface_of`] order — a total order over term VALUES, not over interned ids — so the
//! emission sequence is a function of the dataset's content alone.

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::fmt::Write as _;
use std::sync::Arc;

use purrdf_core::{DatasetView, RdfDataset, RdfDatasetBuilder, TermId, TermRef, TermValue};
use purrdf_datalog::cache::PlanCache;
use purrdf_datalog::chase::{ChaseError, ChaseOutcome, chase_with};
use purrdf_datalog::clause::{ClauseTerm, DlClause, HeadForm};
use purrdf_datalog::dictionary::{DictionaryTerm, TermDictionary};
use purrdf_datalog::guard::NoGuards;
use purrdf_datalog::id::TermId as NativeTermId;
use purrdf_datalog::maintenance::ChangeBatch;
use purrdf_datalog::seminaive::{
    Derivation, DerivationMode, EvalError, EvalOptions, Executable, Maintained, ResumeProgress,
    SessionContext, evaluate_guarded,
};
use purrdf_datalog::stop::StopSignal;
use purrdf_datalog::store::{ReclaimingInterner, RelationStore, ShapeFact, TermExpired};

use crate::axioms::axioms_for;
use crate::calculus::{ChaseRule, calculus_contract_hash, clash_rule, program_with_attribution};
use crate::datatypes::LiteralIndex;
use crate::interner::intern_into;
use crate::lists::{CLASH_RELATION, InternalFact, LIST_VALUED, ListIndex, is_internal};
use crate::report::{InconsistencyWitness, InconsistentRun, ReasoningReport, WitnessTriple};
use crate::report::{RunStats, TerminationCertificate};
use crate::surrogates::SurrogateIndex;
use crate::vocab::{OWL_SAMEAS, XSD_NONNEGATIVEINTEGER};
use crate::{EntailError, Regime};
use purrdf_hash::{Domain, blake3::Hasher, frame::frame_le_into, hex::Digest32};
use purrdf_lex::allocation::Resident;
use purrdf_lex::term_syntax::{write_iri, write_literal};

pub(crate) mod rdfs;

/// Every LITERAL constant the declared calculus names, as `(lexical form, datatype IRI)`.
///
/// Two, and both are OWL 2 Profiles §4.3 Table 6's own: `cls-maxc1`, `cls-maxc2` and the
/// four `cls-maxqc*` rules match a cardinality against `"0"^^xsd:nonNegativeInteger` or
/// `"1"^^xsd:nonNegativeInteger`. They are declared here rather than in the family module
/// because [`Terms`] has to be able to read a surface BACK as a [`TermValue`], and a
/// [`ClauseTerm::Literal`] carries a rendered surface with no structure to recover one
/// from. One table, two consumers: [`literal_surface`] renders the clause constant and
/// [`Terms::record_literals`] records the value it reads back as, so the two cannot drift.
const DECLARED_LITERALS: [(&str, &str); 2] =
    [("0", XSD_NONNEGATIVEINTEGER), ("1", XSD_NONNEGATIVEINTEGER)];

/// The store surface of the typed literal `"lexical"^^<datatype>`.
///
/// The one rendering convention, shared by the clause constants of
/// [`crate::calculus::cls`] and by the dataset literals they must compare equal to.
pub(crate) fn literal_surface(lexical: &str, datatype: &str) -> String {
    surface_of(&TermValue::typed_literal(lexical, datatype))
}

/// A faithful copy of `ds` (the identity closure for `Simple`).
pub(crate) fn copy_of<D: DatasetView>(
    ds: &D,
) -> Result<Arc<RdfDataset>, EntailError<D::ReadError>> {
    let mut b = RdfDatasetBuilder::new();
    copy_into(&mut b, ds)?;
    b.freeze().map_err(EntailError::from)
}

/// Copy every quad, side-table row and graph declaration of `ds` into `b`, PRESERVING
/// blank-node scopes.
///
/// # Why not `push_dataset`
///
/// [`RdfDatasetBuilder::push_dataset`] is the standardize-apart primitive: it allocates a
/// FRESH [`BlankScope`](purrdf_core::BlankScope) for the dataset it merges, so `_:b` from
/// two sources cannot collide. That is exactly right for a MERGE and exactly wrong here,
/// because a closure is not a merge of two datasets — it is one dataset plus conclusions
/// ABOUT it, and those conclusions name the very blank nodes the copy just re-scoped.
/// Interning a conclusion's `_:b` through [`intern_into`] would then mint a SECOND node with
/// the same label and the original scope, so the closure would carry two blank nodes where
/// the input had one: the copied triples about the first, the inferred triples about the
/// second, and nothing joining them. A blank-node GRAPH NAME is the sharpest case — the
/// conclusions of a named graph's own closure would land in a graph the input does not have
/// — and `a_blank_node_graph_name_survives_the_closure` is the assertion that they do not.
///
/// There is nothing to standardize apart from: one source dataset, whose scopes are already
/// internally consistent, and a set of conclusions drawn over its own terms.
///
/// The reifier and annotation SIDE TABLES ride along, because a closure that silently
/// dropped them would delete every reifier in a caller's data the moment they asked for
/// entailment, and no assertion about the quads would notice.
pub(crate) fn copy_into<D: DatasetView>(
    b: &mut RdfDatasetBuilder,
    ds: &D,
) -> Result<(), EntailError<D::ReadError>> {
    ds.checked_read(|ds| {
        for quad in ds.quads() {
            let s = intern_into(b, &ds.term_value(quad.s)?)?;
            let p = intern_into(b, &ds.term_value(quad.p)?)?;
            let o = intern_into(b, &ds.term_value(quad.o)?)?;
            let g = quad
                .g
                .map(|g| -> Result<_, EntailError<D::ReadError>> {
                    Ok(intern_into(b, &ds.term_value(g)?)?)
                })
                .transpose()?;
            b.push_quad(s, p, o, g)?;
        }
        // Each reifier row projects as `(s = reifier, p = rdf:reifies, o = triple-term, g)`, so
        // the reifier is the quad's subject and the reified triple term its object.
        for quad in ds.reifier_quads() {
            let reifier = intern_into(b, &ds.term_value(quad.s)?)?;
            let triple = intern_into(b, &ds.term_value(quad.o)?)?;
            let graph = quad
                .g
                .map(|g| -> Result<_, EntailError<D::ReadError>> {
                    Ok(intern_into(b, &ds.term_value(g)?)?)
                })
                .transpose()?;
            b.push_reifier_in_graph(reifier, triple, graph)?;
        }
        // Each annotation row projects as `(s = reifier, p = predicate, o = object, g)`.
        for quad in ds.annotation_quads() {
            let reifier = intern_into(b, &ds.term_value(quad.s)?)?;
            let predicate = intern_into(b, &ds.term_value(quad.p)?)?;
            let object = intern_into(b, &ds.term_value(quad.o)?)?;
            let graph = quad
                .g
                .map(|g| -> Result<_, EntailError<D::ReadError>> {
                    Ok(intern_into(b, &ds.term_value(g)?)?)
                })
                .transpose()?;
            b.push_annotation_in_graph(reifier, predicate, object, graph)?;
        }
        // A named graph a dataset DECLARES but puts no quad in is part of its content, and a
        // closure that dropped the declaration would answer a different question about which
        // graphs exist.
        for graph in ds.named_graphs() {
            let graph = intern_into(b, &ds.term_value(graph)?)?;
            b.declare_named_graph(graph)?;
        }
        Ok(())
    })
    .map_err(EntailError::source_read)?
}

/// Every term id `ds` holds, in EVERY position [`copy_into`] writes.
///
/// # Why this is one function and not a survey per caller
///
/// A dataset's content is not its quads. A reifier, an annotation and a declared named
/// graph each name terms that occur in no quad at all, and [`copy_into`] carries all four
/// tables because dropping any of them would silently delete part of a caller's data.
///
/// Anything that has to REASON about the whole term space — "what is the highest blank-node
/// scope in here", "which blank-node labels are taken" — has to survey the same four
/// tables, and a survey that read only `quads()` would be right about every dataset whose
/// side tables happen to mention nothing new and wrong about the ones that do. Both such
/// surveys previously carried that bug independently, so the enumeration lives HERE, beside
/// the copy whose coverage it has to match: a position added to [`copy_into`] and not to
/// this iterator is a visible omission in one file rather than a silent one in three.
///
/// Ids repeat (the same term occurs in many positions) and triple terms are NOT unfolded —
/// a caller that cares about nesting resolves the id and walks the [`TermValue`] itself.
pub(crate) fn term_positions<D: DatasetView>(ds: &D) -> impl Iterator<Item = D::Id> + '_ {
    let quads = ds.quads().flat_map(|quad| {
        [Some(quad.s), Some(quad.p), Some(quad.o), quad.g]
            .into_iter()
            .flatten()
    });
    // The `rdf:reifies` predicate slot (`quad.p`) of a reifier row is a fixed vocabulary
    // constant, not a term the reifier declaration NAMES, so — as before the view seam —
    // only `(reifier = s, triple = o, graph = g)` are surveyed.
    let reifiers = ds
        .reifier_quads()
        .flat_map(|quad| [Some(quad.s), Some(quad.o), quad.g].into_iter().flatten());
    let annotations = ds.annotation_quads().flat_map(|quad| {
        [Some(quad.s), Some(quad.p), Some(quad.o), quad.g]
            .into_iter()
            .flatten()
    });
    quads
        .chain(reifiers)
        .chain(annotations)
        .chain(ds.named_graphs())
}

/// Close `ds` under `regime`'s declared calculus and emit `original + inferred`.
///
/// # The axiomatic triples are seeded, not concluded
///
/// [`crate::axioms`]'s finite table is inserted into the fact store beside `ds`'s own
/// quads, because that is what the definition of RDFS entailment says it is: a premise
/// every interpretation satisfies, not something a rule derives. Its CONSEQUENCES are
/// derivations like any other and are credited to the rule that drew them —
/// `:a rdfs:subClassOf :b` reaches `:a rdfs:subClassOf :a` through `rdfs3` and then
/// `rdfs10`, and both firings appear in the report.
///
/// The axioms themselves are therefore NOT emitted: they are neither in `ds` nor
/// derivations, and inventing a rule id to credit them to would put a firing in the tally
/// that no rule of the specification's tables licenses. A closure that omits an entailed
/// triple is an incompleteness, so it is reported —
/// [`Construct::AxiomaticTriples`](crate::Construct::AxiomaticTriples) says both this and
/// the unbounded `rdf:_n` family in one boundary.
///
/// # A dataset is closed graph by graph
///
/// See the [module docs](self) for the defined semantics and for why it has to BE a defined
/// choice: the default graph is closed against itself, each named graph against the union
/// of itself and the default graph, and a conclusion lands in the graph that produced it.
/// A dataset holding `n` named graphs therefore costs `1 + n` evaluations of the same
/// declared program, which is a real multiplication of the work and is REPORTED —
/// [`RunStats::absorb`] sums the join steps across the runs and takes the peak of the two
/// occupancy coordinates, so a caller reads the total enumeration and the worst single
/// store rather than one lane's slice of either.
///
/// It is `1 + n` EVALUATIONS and exactly ONE compilation. The plan those clauses compile
/// to is a pure function of the clauses, so a `PlanCache` built here and threaded through
/// every [`close_graph`] call turns `1 + n` planning passes over a ~200-clause calculus
/// into one. The cache is scoped to this call and passed by `&mut`: a longer-lived one
/// would make what a run costs — and what it computes, if a compile were ever a function
/// of anything but the clauses — depend on which runs came before it.
///
/// The clause program itself is graph-agnostic: every atom over SPEC vocabulary names
/// [`ClauseTerm::DefaultGraph`](purrdf_datalog::clause::ClauseTerm::DefaultGraph), which
/// `the_declared_programs_read_and_write_the_default_graph_only` asserts, and each run
/// seeds that one partition with the union it is closing. The atoms of the INTERNAL
/// relations ([`crate::lists`]) use that fourth position for the relation's third argument
/// instead, which is not a graph at all and never reaches the answer.
///
/// # The collections are walked before the clauses run
///
/// The `OWL-RL` lane's rule table writes `LIST[…]`, a meta-notation no clause has, so each
/// run walks each RDF collection an OWL axiom points at into an internal relation before
/// evaluating. A malformed or cyclic collection is [`EntailError::MalformedList`] rather
/// than a closure over its well-formed prefix.
pub(crate) fn close<D: DatasetView>(
    ds: &D,
    regime: Regime,
    options: &EvalOptions,
    stop: Option<&Arc<dyn StopSignal>>,
) -> Result<(Arc<RdfDataset>, RunStats), EntailError<D::ReadError>> {
    ds.checked_read(|ds| {
        let (program, attribution) = program_with_attribution(regime);

        // The named graphs, keyed by their canonical surface so the visit order is a function
        // of the dataset's CONTENT rather than of the order its quads happened to intern in.
        let mut named: BTreeMap<String, TermValue> = BTreeMap::new();
        for quad in ds.quads() {
            if let Some(graph) = quad.g {
                let value = ds.term_value(graph)?;
                named.entry(surface_of(&value)).or_insert(value);
            }
        }

        // ONE compilation per calculus per CALL. `close_graph` is invoked `1 + n` times for a
        // dataset with `n` named graphs, over the same declared program every time, so
        // compiling inside it made a run over a hundred named graphs plan the ~200-clause
        // OWL-RL calculus a hundred and one times for a plan that is a pure function of the
        // clauses. The cache is CALL-SCOPED and threaded by `&mut`: a longer-lived one would
        // make an answer's cost — and, if a compile ever became fallible on state, an answer —
        // depend on what some earlier evaluation happened to compile, which is exactly the
        // hidden history `purrdf-datalog` refuses to keep. Capacity two, because one call
        // presents exactly one program and the second slot is slack rather than a policy.
        let mut plans = PlanCache::new(2);
        let mut stats = RunStats::none(*options);
        let run = GraphRunInput {
            regime,
            program: &program,
            attribution: &attribution,
            options,
            stop,
        };
        let default_run = close_graph(ds, run, None, &mut plans)?;
        // What the DEFAULT graph draws on its own. A named-graph run re-derives every one of
        // these — the default graph is in its seed — and restating them inside the named graph
        // would put a conclusion in a graph that did not produce it.
        let mut default_conclusions: BTreeSet<(String, String, String)> = BTreeSet::new();
        let mut b = emit_default_run(ds, regime, default_run, &mut stats, |conclusion| {
            default_conclusions.insert(conclusion.key());
        })?;
        for graph in named.values() {
            // A dataset is closed graph by graph, so the loop over the named graphs is a
            // boundary of the CLOSURE just as a fixpoint round is — and it is the only one that
            // sees the copying and emission between two evaluations. Polling here is what stops
            // a hundred-graph dataset from having ninety-nine unpollable seams.
            if stop.is_some_and(|stop| stop.stopped()) {
                return Err(EntailError::Stopped);
            }
            let run = close_graph(ds, run, Some(graph), &mut plans)?;
            stats.absorb(run.budget);
            stats.drop_generalized(run.generalized_rdf_drops);
            stats.drop_surrogate(run.surrogate_drops);
            stats.certify(run.termination);
            if let Some(witness) = run.clash {
                return Err(refuse(ds, regime, &stats, witness));
            }
            let g = intern_into(&mut b, graph)?;
            for conclusion in &run.conclusions {
                if default_conclusions.contains(&conclusion.key()) {
                    continue;
                }
                stats.commit(conclusion.rule);
                emit(&mut b, conclusion, Some(g)).map_err(EntailError::with_read_error)?;
            }
        }
        let dataset = b.freeze().map_err(EntailError::from)?;
        Ok((dataset, stats))
    })
    .map_err(EntailError::source_read)?
}

/// The semi-naive evaluator's refusal, wrapped in this crate's vocabulary.
///
/// A STOPPED run is not an evaluation failure and is not reported as one: it says the host
/// ended the run, which is a fact about the caller rather than about the program or the
/// data, so it keeps its own variant all the way out. Every other refusal is what
/// [`EntailError::Evaluate`] has always meant.
pub(crate) fn evaluate_error<E>(error: EvalError) -> EntailError<E> {
    match error {
        EvalError::Stopped { .. } => EntailError::Stopped,
        other => EntailError::Evaluate(other),
    }
}

fn maintenance_evaluate_error<E>(error: EvalError<TermExpired>) -> EntailError<E> {
    match error.try_map_source(Err::<Infallible, _>) {
        Ok(error) => evaluate_error(error),
        Err(error) => EntailError::from(purrdf_datalog::seminaive::MaintenanceError::Failed(
            EvalError::Source(error),
        )),
    }
}

fn maintenance_source_error<E>(error: TermExpired) -> EntailError<E> {
    maintenance_evaluate_error(EvalError::Source(error))
}

/// The restricted chase's refusal, wrapped in this crate's vocabulary. See
/// [`evaluate_error`] for why a stop keeps its own variant.
pub(super) fn chase_error<E>(error: ChaseError) -> EntailError<E> {
    match error {
        ChaseError::Stopped { .. }
        | ChaseError::Termination(purrdf_datalog::chase::TerminationError::Stopped { .. }) => {
            EntailError::Stopped
        }
        other => EntailError::Chase(other),
    }
}

/// The refusal an inconsistent run owes its caller: the witness AND the run's report.
///
/// `stats` is everything the run had measured when it stopped — the graphs already closed
/// plus the budget of the one that clashed — so the report is a description of work that
/// actually happened rather than a placeholder shaped like one. A dataset is closed graph by
/// graph, so a clash in the second named graph leaves the default graph's conclusions
/// tallied in `rules_fired` and both evaluations' join steps summed into the budget.
fn refuse<D: DatasetView>(
    ds: &D,
    regime: Regime,
    stats: &RunStats,
    witness: InconsistencyWitness,
) -> EntailError<D::ReadError> {
    match ReasoningReport::of_inconsistent_run(ds, regime, stats, witness.clone()) {
        Ok(report) => EntailError::Inconsistent(Box::new(InconsistentRun::new(witness, report))),
        Err(error) => error,
    }
}

/// What every graph's evaluation of one [`close`] call shares: the lane, its declared
/// program and attribution, the caller's evaluation limits and the stop signal.
#[derive(Clone, Copy)]
struct GraphRunInput<'a> {
    /// The lane.
    regime: Regime,
    /// The lane's declared clause program.
    program: &'a [DlClause],
    /// The specification rule each clause is credited to.
    attribution: &'a [ChaseRule],
    /// The caller's stored-fact and join-step limits.
    options: &'a EvalOptions,
    /// The caller's stop signal.
    stop: Option<&'a Arc<dyn StopSignal>>,
}

/// One conclusion a graph's run drew, already known representable in RDF 1.2.
#[derive(Debug, Clone)]
struct Conclusion {
    /// The rule the derivation is credited to.
    rule: ChaseRule,
    /// The subject term.
    subject: TermValue,
    /// The predicate term.
    predicate: TermValue,
    /// The object term.
    object: TermValue,
}

impl Conclusion {
    /// The triple's identity, as the three canonical surfaces.
    ///
    /// A surface triple rather than the [`TermValue`]s themselves because [`surface_of`] is
    /// injective (see its own documentation) and a `String` triple is `Ord` without asking
    /// `TermValue` to be.
    fn key(&self) -> (String, String, String) {
        (
            surface_of(&self.subject),
            surface_of(&self.predicate),
            surface_of(&self.object),
        )
    }
}

/// A recorded conclusion projected through the materializer's RDF boundary.
enum ProjectedDerivation<'a> {
    Internal,
    Surrogate,
    GeneralizedRdf,
    Conclusion(ConclusionRef<'a>),
}

struct ConclusionRef<'a> {
    rule: ChaseRule,
    subject: &'a TermValue,
    predicate: &'a TermValue,
    object: &'a TermValue,
}

impl From<ConclusionRef<'_>> for Conclusion {
    fn from(value: ConclusionRef<'_>) -> Self {
        Self {
            rule: value.rule,
            subject: value.subject.clone(),
            predicate: value.predicate.clone(),
            object: value.object.clone(),
        }
    }
}

fn project_derivation<'a>(
    fact: &ShapeFact<4>,
    rule: ChaseRule,
    terms: &'a Terms,
    is_witness: impl Fn(&str) -> bool,
) -> ProjectedDerivation<'a> {
    // Internal bookkeeping is neither a conclusion nor a generalized RDF drop.
    if is_internal(&fact.predicate) {
        return ProjectedDerivation::Internal;
    }
    // Witnesses are never looked up in the RDF term dictionary.
    if [&fact.subject, &fact.predicate, &fact.object, &fact.graph]
        .into_iter()
        .any(|surface| is_witness(surface))
    {
        return ProjectedDerivation::Surrogate;
    }
    let subject = terms.value(&fact.subject);
    let predicate = terms.value(&fact.predicate);
    if !admits_subject(subject) || !admits_predicate(predicate) {
        return ProjectedDerivation::GeneralizedRdf;
    }
    ProjectedDerivation::Conclusion(ConclusionRef {
        rule,
        subject,
        predicate,
        object: terms.value(&fact.object),
    })
}

/// What closing one graph produced and consumed.
#[derive(Debug)]
struct GraphRun {
    /// The conclusions, in the evaluator's own total derivation order.
    conclusions: Vec<Conclusion>,
    /// What this evaluation consumed, against the limits it ran under.
    budget: purrdf_datalog::seminaive::BudgetReport,
    /// Conclusions this run abandoned because the RDF 1.2 IR cannot hold them.
    generalized_rdf_drops: u64,
    /// Conclusions this run withheld because they mention a surrogate blank node.
    surrogate_drops: u64,
    /// The clash this graph's evaluation witnessed, if it witnessed one.
    ///
    /// A refusal carried as a VALUE rather than raised on the spot, because the report the
    /// caller is owed is assembled by [`close`] out of every graph's measurements and this
    /// graph's budget is one of them. Raising from here would hand the one caller who most
    /// needs the certificate — the one whose data is inconsistent — a bare witness and no
    /// run. `conclusions` is empty when this is `Some`: an inconsistent knowledge base
    /// entails every triple, so nothing the evaluation derived is an answer.
    clash: Option<InconsistencyWitness>,
    /// The proof that admitted the program, when the restricted chase evaluated it.
    ///
    /// `None` on the semi-naive path, which invents no term and therefore has no
    /// termination obligation to discharge. `Some` on the chase path, where the analysis
    /// runs before the first round and refusing it is the only reason a program is
    /// rejected for termination — so a `GraphRun` that exists always carries a certificate
    /// that says the program is weakly acyclic.
    termination: Option<TerminationCertificate>,
}

impl GraphRun {
    fn record(&mut self, projection: ProjectedDerivation<'_>) {
        match projection {
            ProjectedDerivation::Internal => {}
            ProjectedDerivation::Surrogate => self.surrogate_drops += 1,
            ProjectedDerivation::GeneralizedRdf => self.generalized_rdf_drops += 1,
            ProjectedDerivation::Conclusion(conclusion) => {
                self.conclusions.push(conclusion.into());
            }
        }
    }
}

/// Push `conclusion` into `b`, in `graph`.
fn emit(
    b: &mut RdfDatasetBuilder,
    conclusion: &Conclusion,
    graph: Option<TermId>,
) -> Result<(), EntailError> {
    let s = intern_into(b, &conclusion.subject)?;
    let p = intern_into(b, &conclusion.predicate)?;
    let o = intern_into(b, &conclusion.object)?;
    b.push_quad(s, p, o, graph)?;
    Ok(())
}

fn emit_default_run<D: DatasetView>(
    ds: &D,
    regime: Regime,
    run: GraphRun,
    stats: &mut RunStats,
    mut on_conclusion: impl FnMut(&Conclusion),
) -> Result<RdfDatasetBuilder, EntailError<D::ReadError>> {
    stats.absorb(run.budget);
    stats.drop_generalized(run.generalized_rdf_drops);
    stats.drop_surrogate(run.surrogate_drops);
    stats.certify(run.termination);
    if let Some(witness) = run.clash {
        return Err(refuse(ds, regime, stats, witness));
    }
    let mut builder = RdfDatasetBuilder::new();
    copy_into(&mut builder, ds)?;
    for conclusion in &run.conclusions {
        on_conclusion(conclusion);
        stats.commit(conclusion.rule);
        emit(&mut builder, conclusion, None).map_err(EntailError::with_read_error)?;
    }
    Ok(builder)
}

/// Close ONE graph of `ds` under `regime`'s declared calculus.
///
/// `graph` is the graph being closed: `None` is the default graph, closed against itself;
/// `Some(g)` is the named graph `g`, closed against the union of itself and the default
/// graph. The union is what is SEEDED — the store's default partition holds it — so the
/// graph-agnostic program is evaluated unchanged and [`close`] routes the answer back.
///
/// # The axiomatic triples are seeded, not concluded
///
/// [`crate::axioms`]'s finite table is inserted into the fact store beside the graph's own
/// quads, because that is what the definition of RDFS entailment says it is: a premise
/// every interpretation satisfies, not something a rule derives. Its CONSEQUENCES are
/// derivations like any other and are credited to the rule that drew them —
/// `:a rdfs:subClassOf :b` reaches `:a rdfs:subClassOf :a` through `rdfs3` and then
/// `rdfs10`, and both firings appear in the report.
///
/// The axioms themselves are therefore NOT emitted: they are neither in `ds` nor
/// derivations, and inventing a rule id to credit them to would put a firing in the tally
/// that no rule of the specification's tables licenses. A closure that omits an entailed
/// triple is an incompleteness, so it is reported —
/// [`Construct::AxiomaticTriples`](crate::Construct::AxiomaticTriples) says both this and
/// the unbounded `rdf:_n` family in one boundary.
fn close_graph<D: DatasetView>(
    ds: &D,
    input: GraphRunInput<'_>,
    graph: Option<&TermValue>,
    plans: &mut PlanCache,
) -> Result<GraphRun, EntailError<D::ReadError>> {
    let GraphRunInput {
        regime,
        program,
        attribution,
        options,
        stop,
    } = input;
    let (edb, terms, literals) = seed(ds, regime, program, graph)?;

    // A lane whose calculus states an EXISTENTIAL rule is evaluated by the restricted
    // chase; every other lane keeps the semi-naive evaluator, which refuses a non-atomic
    // head by name. The routing is a property of the PROGRAM rather than a lane list, so a
    // rule that later becomes existential moves its own lane without a second edit here.
    if program
        .iter()
        .any(|clause| clause.head_form() == HeadForm::Existential)
    {
        return chase_graph(program, attribution, edb, &terms, options, stop)
            .map_err(EntailError::with_read_error);
    }

    // The plan is a pure function of the clause program, and `close` hands every graph of
    // one call the SAME program — so the second graph onward reads the compiled plan back
    // instead of planning it again. The key is the calculus's own contract hash, which is
    // what the report already publishes as the identity of the rule set that ran, so the
    // cache cannot answer with a plan for a different calculus.
    let executable = plans
        .get_or_compile(&calculus_contract_hash(regime).to_hex(), program.to_vec())
        .into_plan()
        .map_err(EntailError::Evaluate)?;
    let separated = evaluate_separating(
        &literals,
        edb,
        &options.with_derivation_mode(DerivationMode::Record),
        |edb, options| {
            evaluate_guarded(
                &executable,
                edb,
                &NoGuards,
                options,
                stop.map(|stop| &**stop as &dyn StopSignal),
            )
        },
        evaluate_error,
        |differences| {
            // Seeding again costs an inconsistent run a second pass over the dataset. The
            // alternative, a copy of the seed, would cost every consistent run its size.
            let (mut edb, _, _) = seed(ds, regime, program, graph)?;
            insert_internal(&mut edb, differences).map_err(EntailError::Storage)?;
            Ok(edb)
        },
    )?;

    let mut run = project_seminaive_run(&separated.evaluation, attribution, &terms, regime, graph);
    run.budget = run
        .budget
        .with_earlier_join_steps(separated.earlier_join_steps);
    Ok(run)
}

/// What [`evaluate_separating`] found.
pub(crate) struct Separated {
    /// The last evaluation, whose fixpoint calls for no further row.
    pub(crate) evaluation: purrdf_datalog::seminaive::Evaluation,
    /// The `DT_DIFFERENT` rows its seed was given.
    pub(crate) differences: BTreeSet<InternalFact>,
    /// The join steps of the evaluations before the last one. A budget measures the work
    /// that was done, so whoever reports the last evaluation's adds these.
    pub(crate) earlier_join_steps: u64,
}

/// Evaluate a seed, and evaluate again while the fixpoint equates literals that denote
/// different values and whose `DT_DIFFERENT` row the seed did not hold.
///
/// The last evaluation is the one the full relation gives: `dt-diff` is the relation's only
/// reader and requires `T(?lt1, owl:sameAs, ?lt2)`, so a row that is still absent matches
/// nothing. The loop ends because each turn adds at least one pair out of finitely many.
///
/// A consistent graph takes one turn. A second needs two equated literals with different
/// values, and `eq-diff1` refuses a graph that has them. How many turns an inconsistent
/// graph takes is up to its schema: a rule over `owl:differentFrom` can turn one difference
/// into the next equation. The join-step limit of `options` therefore bounds all of them
/// together, and `evaluate` is given what the turns before left of it.
///
/// `reseed` receives every row found so far. The superseded evaluation is dropped before
/// it is called, so that the two stores are never held together.
///
/// # Errors
///
/// Whatever `reseed` returns, and the refusal of an evaluation as `refuse` wraps it. A
/// refusal that carries a budget counts the join steps of the evaluations before it, and
/// states the limit of `options`.
pub(crate) fn evaluate_separating<E>(
    literals: &LiteralIndex,
    seeded: RelationStore,
    options: &EvalOptions,
    mut evaluate: impl FnMut(
        RelationStore,
        &EvalOptions,
    ) -> Result<purrdf_datalog::seminaive::Evaluation, EvalError>,
    refuse: impl Fn(EvalError) -> E,
    mut reseed: impl FnMut(&BTreeSet<InternalFact>) -> Result<RelationStore, E>,
) -> Result<Separated, E> {
    let mut evaluation = evaluate(seeded, options).map_err(&refuse)?;
    let mut differences = BTreeSet::new();
    let mut earlier_join_steps = 0_u64;
    loop {
        let known = differences.len();
        let facts = evaluation.facts();
        if !literals.has_no_pair()
            && let Some(same_as) = facts.term_id(&surface_of(&TermValue::iri(OWL_SAMEAS)))
        {
            for (_, [one, _, other, _]) in facts.rows_for_predicate(same_as) {
                // `eq-ref` equates every term with itself, which is most of the relation.
                if one != other {
                    let resolve = |term| facts.interner().resolve(term);
                    differences.extend(literals.difference(resolve(one), resolve(other)));
                }
            }
        }
        if differences.len() == known {
            return Ok(Separated {
                evaluation,
                differences,
                earlier_join_steps,
            });
        }
        earlier_join_steps = earlier_join_steps.saturating_add(evaluation.budget().join_steps());
        drop(evaluation);
        // An unstated limit stays unstated, and an unlimited run stays unlimited.
        let remaining = match options.stated_max_join_steps() {
            None | Some(u64::MAX) => *options,
            Some(limit) => options.with_max_join_steps(limit.saturating_sub(earlier_join_steps)),
        };
        evaluation = evaluate(reseed(&differences)?, &remaining)
            .map_err(|error| refuse(error.with_earlier_join_steps(earlier_join_steps)))?;
    }
}

/// Insert rows of this crate's own relations into a seed.
pub(crate) fn insert_internal<'a>(
    store: &mut RelationStore,
    facts: impl IntoIterator<Item = &'a InternalFact>,
) -> Result<(), purrdf_lex::allocation::StorageError> {
    for fact in facts {
        store.insert(&fact.subject, fact.predicate, &fact.object, &fact.graph)?;
    }
    Ok(())
}

fn project_seminaive_run(
    evaluation: &purrdf_datalog::seminaive::Evaluation,
    attribution: &[ChaseRule],
    terms: &Terms,
    regime: Regime,
    graph: Option<&TermValue>,
) -> GraphRun {
    // AN INCONSISTENCY IS DECIDED BEFORE AN ANSWER IS BUILT. Seventeen OWL 2 RL rules
    // conclude `false`, and a match on one of them says the knowledge base entails
    // everything — so there is no closure to hand back, only evidence. The first clash in
    // the evaluation's own total derivation order is the witness, which makes the choice a
    // function of the program and the data rather than of the round a rule happened to
    // fire in. The budget is still carried out, because the report the refusal owes its
    // caller is measured rather than stubbed.
    if let Some(witness) = first_clash(evaluation, attribution, terms, regime, graph) {
        return GraphRun {
            conclusions: Vec::new(),
            budget: evaluation.budget(),
            generalized_rdf_drops: 0,
            surrogate_drops: 0,
            clash: Some(witness),
            termination: None,
        };
    }

    // The budget is the evaluator's own measurement, not a second tally kept alongside it.
    // The semi-naive path states no existential rule and so invents no term: its fixpoint
    // is bounded by the active domain and there is no acyclicity analysis to report.
    let mut run = GraphRun {
        conclusions: Vec::new(),
        budget: evaluation.budget(),
        generalized_rdf_drops: 0,
        surrogate_drops: 0,
        clash: None,
        termination: None,
    };
    for derivation in evaluation
        .derivations()
        .expect("entailment requested derivation recording")
    {
        run.record(project_derivation(
            derivation.fact(),
            attribution[derivation.rule()],
            terms,
            |_| false,
        ));
    }
    run
}

/// Fill a fresh [`RelationStore`] with everything one graph's run reasons FROM, the
/// surface dictionary that reads its answers back, and the index of its literals.
///
/// The store holds no `DT_DIFFERENT` row. [`evaluate_separating`] asks the literal index
/// for the rows a fixpoint turns out to need; see [`crate::datatypes`].
///
/// The seed is the union being closed — the default graph always, plus `graph` when there
/// is one — together with `regime`'s axiomatic triples and the three pre-passes whose
/// premises no clause can express. It is a function of `(ds, regime, program, graph)` and
/// nothing else, which is what lets [`crate::explain`] rebuild the very store an answer was
/// produced from and re-derive a conclusion against it.
///
/// # Errors
///
/// [`EntailError::MalformedList`] if an RDF collection an OWL 2 axiom points at is not a
/// well-formed collection.
pub(crate) fn seed<D: DatasetView>(
    ds: &D,
    regime: Regime,
    program: &[DlClause],
    graph: Option<&TermValue>,
) -> Result<(RelationStore, Terms, LiteralIndex), EntailError<D::ReadError>> {
    ds.checked_read(|ds| {
        let mut terms = Terms::default();
        terms.record_program(program);
        terms.record_literals();
        let mut edb = RelationStore::new();
        // The axiomatic triples are PREMISES, not conclusions: `S RDFS entails E` is defined
        // over the interpretations satisfying S *and* the axioms, and no rule of §9.2.1
        // concludes one. Seeding them beside the graph's own quads is that definition,
        // written down. See `crate::axioms` for the table and for which lanes assert it.
        for &(subject, predicate, object) in axioms_for(regime) {
            let subject = terms.record(&TermValue::iri(subject));
            let predicate = terms.record(&TermValue::iri(predicate));
            let object = terms.record(&TermValue::iri(object));
            edb.insert(&subject, &predicate, &object, RelationStore::DEFAULT_GRAPH)
                .map_err(EntailError::Storage)?;
        }
        let mut lists = ListIndex::default();
        let mut literals = LiteralIndex::default();
        let mut surrogates = SurrogateIndex::default();
        for quad in ds.quads() {
            // The seed is the union this run closes: the default graph always, plus the named
            // graph when there is one. Every OTHER named graph is left out, which is what makes
            // a cross-graph join impossible rather than merely unobserved.
            let in_seed = match (quad.g, graph) {
                (None, _) => true,
                (Some(g), Some(target)) => ds.term_value(g)? == *target,
                (Some(_), None) => false,
            };
            if !in_seed {
                continue;
            }
            // Resolve each position's value ONCE and reuse it: `record` interns it, and the
            // datatype/surrogate observers below read the very same value. Resolving again
            // per observer would re-walk the view and re-allocate the term for every quad on
            // the seeding hot path.
            let s_val = ds.term_value(quad.s)?;
            let p_val = ds.term_value(quad.p)?;
            let o_val = ds.term_value(quad.o)?;
            let subject = terms.record(&s_val);
            let predicate = terms.record(&p_val);
            let object = terms.record(&o_val);
            if walks_collections(regime) {
                lists.observe(&subject, &predicate, &object);
            }
            if decides_datatypes(regime) {
                for (surface, value) in
                    [(&subject, &s_val), (&predicate, &p_val), (&object, &o_val)]
                {
                    observe_literal(&mut literals, surface, value);
                }
            }
            if mints_surrogates(regime) {
                for (surface, value) in
                    [(&subject, &s_val), (&predicate, &p_val), (&object, &o_val)]
                {
                    surrogates.observe(surface, value);
                }
            }
            edb.insert(&subject, &predicate, &object, RelationStore::DEFAULT_GRAPH)
                .map_err(EntailError::Storage)?;
        }
        // The RDF collections the OWL 2 axioms point at, walked ONCE into the internal
        // relations the `LIST[…]` rules join against. A malformed or cyclic collection stops
        // the run here rather than producing a closure over the well-formed prefix of it.
        if walks_collections(regime) {
            for fact in lists.materialize().map_err(|error| {
                EntailError::Collection(Box::new(crate::CollectionError {
                    phase: crate::CollectionPhase::OwlRl,
                    head: terms.value(&error.head).clone(),
                    original: error.original.map(|surface| terms.value(&surface).clone()),
                }))
            })? {
                terms.record_internal(&fact);
                edb.insert(&fact.subject, fact.predicate, &fact.object, &fact.graph)
                    .map_err(EntailError::Storage)?;
            }
        }
        // The XSD value spaces OWL 2 Profiles Table 8 quantifies over, decided ONCE over the
        // literals this run's seed holds. See [`crate::datatypes`] for why an infinite premise
        // is a boundary rather than a loop, and why an unmodelled datatype is not judged.
        if decides_datatypes(regime) {
            // A datatype the pre-pass names is a TERM of the store, and `dt-type2` writes it
            // into an `rdf:type` object, so the dictionary has to be able to read it back —
            // including the datatype of an ILL-TYPED literal, which need not be one of the
            // thirty-two the program's own constants already cover.
            let datatypes: Vec<String> = literals.datatypes().map(str::to_owned).collect();
            for datatype in datatypes {
                let _ = terms.record(&TermValue::iri(datatype));
            }
            for fact in literals.materialize() {
                terms.record_internal(&fact);
                edb.insert(&fact.subject, fact.predicate, &fact.object, &fact.graph)
                    .map_err(EntailError::Storage)?;
            }
        }

        // What `rdfD1` and `rdfs14` OBSERVE — a datatyped literal, a triple term — decided
        // once over the seed's own terms. The clause language has no term-kind test, so
        // neither premise is expressible as a clause; see [`crate::surrogates`].
        if mints_surrogates(regime) {
            let iris: Vec<String> = surrogates.iris().map(str::to_owned).collect();
            for iri in iris {
                let _ = terms.record(&TermValue::iri(iri));
            }
            for fact in surrogates.materialize() {
                terms.record_internal(&fact);
                edb.insert(&fact.subject, fact.predicate, &fact.object, &fact.graph)
                    .map_err(EntailError::Storage)?;
            }
        }

        Ok((edb, terms, literals))
    })
    .map_err(EntailError::source_read)?
}

/// Evaluate an EXISTENTIAL calculus with the restricted chase and read its answer.
///
/// # Why a second evaluation path, and what it does NOT change
///
/// A least-fixpoint evaluator over definite clauses has no semantics for `∃ȳ. …`, so
/// `compile` refuses one by name; the chase is the consumer that head form was represented
/// for. The two agree on everything else: the chase fires an atomic clause exactly as the
/// semi-naive evaluator does, over the same seeded store, to the same least fixpoint. What
/// differs is that it INVENTS terms, and the two consequences of that are handled here.
///
/// # Termination is COMPUTED, and the certificate is the admission
///
/// `purrdf_datalog::chase::chase` certifies the clause set by constant-refined weak
/// acyclicity before it runs a round: an existential edge of the position dependency graph
/// that lies in a cycle is [`ChaseError::Termination`], and nothing else is refused for
/// termination. A caller cannot assert acyclicity: fallible source-bound evidence is
/// independently checked before execution. The analysis reads the declared clauses, and `every_declared_program_is_admissible_to_the_engine_that_runs_it`
/// asserts that both lanes that reach here are certified.
///
/// # The surrogates do not reach the answer, and that is REQUIRED
///
/// Every conclusion mentioning a witness the chase invented is dropped at the
/// materialization boundary and counted, which raises the
/// [`Construct::Surrogate`](crate::Construct::Surrogate) boundary. See that construct's
/// reason for the W3C case that makes the exclusion mandatory rather than merely
/// convenient, and for why nothing surrogate-free is lost by it.
///
/// It is also what keeps [`Terms::value`] total. The dictionary is exhaustive over the
/// terms the store was SEEDED with plus the program's own constants, and a witness is
/// neither — so a witness surface is never looked up, because the fact carrying it was
/// already dropped.
fn chase_graph(
    program: &[DlClause],
    attribution: &[ChaseRule],
    edb: RelationStore,
    terms: &Terms,
    options: &EvalOptions,
    stop: Option<&Arc<dyn StopSignal>>,
) -> Result<GraphRun, EntailError> {
    let outcome = chase_with(
        program,
        edb,
        options,
        stop.map(|stop| &**stop as &dyn StopSignal),
    )
    .map_err(chase_error)?;
    Ok(project_chase_run(&outcome, attribution, terms))
}

fn project_chase_run(outcome: &ChaseOutcome, attribution: &[ChaseRule], terms: &Terms) -> GraphRun {
    let witnesses: BTreeSet<&str> = outcome.witnesses().witnesses().collect();
    let mut run = GraphRun {
        conclusions: Vec::new(),
        budget: outcome.budget(),
        generalized_rdf_drops: 0,
        surrogate_drops: 0,
        // The two chased lanes (`RDF`, `RDFS`) state no rule whose conclusion is `false`,
        // so a chase evaluation has nothing to clash on. That is a property of their rule
        // tables, not an omission here.
        clash: None,
        // THE PROOF IS CARRIED OUT, NOT DISCARDED. `chase` certifies the clause set before
        // it runs a round, and this is that verdict — the reason this evaluation was
        // admitted at all — travelling with the facts it justifies.
        termination: TerminationCertificate::of_chase(outcome.termination()),
    };
    for derivation in outcome.derivations() {
        run.record(project_derivation(
            derivation.fact(),
            attribution[derivation.clause()],
            terms,
            |surface| witnesses.contains(surface),
        ));
    }
    run
}

/// Whether `regime`'s lane walks the RDF collections its axioms point at.
///
/// `OWL-RL` alone: it is the only lane whose rule table writes `LIST[…]`, and it is the
/// only calculus that REQUIRES those objects to be well-formed collections. An `RDFS` run
/// over a cyclic `owl:members` list is not an error, because RDFS says nothing about
/// `owl:members` and the cycle is ordinary data there.
const fn walks_collections(regime: Regime) -> bool {
    matches!(regime, Regime::OwlRl)
}

/// Whether `regime`'s lane states a rule that INVENTS a surrogate blank node.
///
/// The two lanes whose rule tables hold `rdfD1` / `rdfD1a` (`RDF`, and `RDFS` because RDFS
/// entailment subsumes RDF entailment) and `rdfs14` / `rdfs14a` (`RDFS`). `OWL-RL` states
/// none of the four — OWL 2 RL/RDF omits the RDF and RDFS axiomatic material — and `D`
/// states OWL 2 Profiles Table 8 alone, so neither pays for the pre-pass or the chase.
const fn mints_surrogates(regime: Regime) -> bool {
    matches!(regime, Regime::Rdf | Regime::Rdfs)
}

/// Whether `regime`'s lane decides XSD value spaces before it evaluates.
///
/// The two lanes that fire OWL 2 Profiles §4.3 Table 8: `OWL-RL`, which owns the table,
/// and `D`, which IS that table (see [`crate::rules::rules`]). No other lane looks inside
/// a literal at all — RDFS entailment compares a literal by its lexical form and datatype
/// IRI, never by its data value, which is what its own
/// [`Construct::DatatypeValueSpace`](crate::Construct::DatatypeValueSpace) boundary says.
const fn decides_datatypes(regime: Regime) -> bool {
    matches!(regime, Regime::OwlRl | Regime::D)
}

/// Record `value` in the datatype pre-pass's index, if it is a literal.
fn observe_literal(literals: &mut LiteralIndex, surface: &str, value: &TermValue) {
    if let TermValue::Literal {
        lexical_form,
        datatype,
        language,
        ..
    } = value
    {
        literals.observe(surface, lexical_form, datatype, language.is_some());
    }
}

/// The FIRST inconsistency the evaluation witnessed, in its own total derivation order.
///
/// A [`CLASH_RELATION`] row is what a `false`-headed rule's lowering
/// ([`crate::calculus::constraint_clause`]) derives, and its subject names the rule. The
/// derivation's sources are the matched body facts in the rule's AUTHORED body order, so
/// the witness's premises line up against the specification's own rule-table entry.
///
/// An INTERNAL source is dropped from the witness rather than rendered: `prp-adp`,
/// `cax-adc`, `eq-diff2`, `eq-diff3` and `dt-not-type` all match rows of this crate's
/// bookkeeping relations, and a row of `LIST(head, index, member)` is not an asserted
/// triple a caller can look for in their data. What remains is exactly the triples that
/// are.
fn first_clash(
    evaluation: &purrdf_datalog::seminaive::Evaluation,
    attribution: &[ChaseRule],
    terms: &Terms,
    regime: Regime,
    graph: Option<&TermValue>,
) -> Option<InconsistencyWitness> {
    let owl = matches!(regime, Regime::OwlRl);
    evaluation
        .derivations()
        .expect("entailment requested derivation recording")
        .iter()
        .find(|derivation| derivation.fact().predicate == CLASH_RELATION)
        .map(|derivation| witness_of(derivation, attribution, terms, owl, graph))
}

/// The witness a clash derivation carries.
fn witness_of(
    derivation: &Derivation,
    attribution: &[ChaseRule],
    terms: &Terms,
    owl: bool,
    graph: Option<&TermValue>,
) -> InconsistencyWitness {
    // The rule is read from the clash row's own subject where it names one, and from the
    // clause attribution otherwise; the two agree, and `a_clash_row_names_its_own_rule`
    // asserts so. Reading the marker first is what keeps the witness right even for a
    // rule stated as more than one clause.
    let rule = clash_rule(&derivation.fact().subject)
        .unwrap_or_else(|| attribution[derivation.rule()])
        .rule_id(owl);
    let premises = derivation
        .sources()
        .iter()
        .filter(|source| !is_internal(&source.predicate))
        .map(|source| {
            WitnessTriple::new(
                terms.value(&source.subject).clone(),
                terms.value(&source.predicate).clone(),
                terms.value(&source.object).clone(),
            )
        })
        .collect();
    // The graph whose CLOSURE found the clash. A named-graph run is seeded with the union
    // of that graph and the default graph, so its premises may come from either — naming
    // the graph being closed is therefore the honest answer, because it is the run that
    // refused rather than a claim that every premise is asserted there. `None` IS the
    // default graph, which is closed against itself, so for it the two coincide.
    InconsistencyWitness::new(rule, premises, graph.cloned())
}

// ── Refutation: one native model across signed assertion scenarios ───────────────

/// One immutable compiled calculus shared by independently owned premise models.
/// Every scenario retracts the preceding additions and inserts its own through
/// native signed maintenance. Neither the seed store nor its witness table is
/// rebuilt for a scenario.
pub(crate) struct Refuter {
    regime: Regime,
    program: Executable,
    attribution: Vec<ChaseRule>,
    options: EvalOptions,
}

/// One original premise, dictionary and native maintained least model.
/// The pre-pass whitelist binds every scenario: only sameAs and named-class
/// type assertions, without literals or collection predicates, may be added.
pub(crate) struct Seeded<'r> {
    model: Maintained<'r, Digest32, Resident, ReclaimingInterner>,
    terms: Terms,
    regime: Regime,
    attribution: &'r [ChaseRule],
    options: EvalOptions,
    /// The model's join steps, which add up over its lifetime, when the current trial began.
    /// Every transaction of one trial draws on the same allowance from there.
    trial_start: u64,
    additions: Vec<[purrdf_datalog::id::TermId; 4]>,
    premise: Digest32,
    transient_terms: BTreeSet<String>,
    literals: LiteralIndex,
    /// The `DT_DIFFERENT` rows the model holds. They are facts about the premise's
    /// literals, so they stay when the scenario that needed them is retracted.
    differences: BTreeSet<InternalFact>,
}

/// What one refutation run found: the clash, and everything the run derived.
#[derive(Debug)]
pub(crate) struct Clash {
    /// The rule whose premises were all satisfied, and the triples that satisfied them.
    pub(crate) witness: InconsistencyWitness,
    /// Every RDF-1.2-representable triple the run DERIVED, in the evaluator's own total
    /// derivation order.
    ///
    /// The seeded facts are not repeated here: the caller already holds them (they are the
    /// premise subset and the assertion it handed in), so restating them would be a second
    /// copy that could disagree with the first.
    pub(crate) derived: Vec<[TermValue; 3]>,
}

/// What one re-closure over `premise ∪ added` produced: the derived triples, and whether a
/// `false`-headed rule fired on the way.
///
/// The difference from [`Clash`] is which question the caller is asking. A refutation asks
/// "did this clash?" and needs the derivation only when the answer is yes, so
/// [`Seeded::refute`] returns early when nothing clashed and never pays to read the
/// derivations back. [`crate::entails::freeze`] asks "what does this entail?", which needs
/// the derivations in BOTH outcomes — the head it is looking for when the run is consistent,
/// and the body instances of the clash when it is not, because an inconsistent frozen
/// instance establishes the implication VACUOUSLY and still owes evidence for it.
#[derive(Debug)]
pub(crate) struct Closed {
    /// The first `false`-headed rule that fired, if any.
    pub(crate) clash: Option<InconsistencyWitness>,
    /// Every RDF-1.2-representable triple the run DERIVED, in the evaluator's own total
    /// derivation order. As [`Clash::derived`], the seeded facts are not repeated.
    pub(crate) derived: Vec<[TermValue; 3]>,
}

const REFUTATION_SOURCE: Domain = Domain::new(b"purrdf-entail-refutation-source-v1");
const REFUTATION_SCENARIO: Domain = Domain::new(b"purrdf-entail-refutation-scenario-v1");
const REFUTATION_SOURCE_TRIAL: Domain = Domain::new(b"purrdf-entail-refutation-source-trial-v1");
const REFUTATION_DIFFERENCES: Domain = Domain::new(b"purrdf-entail-refutation-differences-v1");
const REFUTATION_GUARDS: Domain = Domain::new(b"purrdf-entail-refutation-no-guards-v1");
const REFUTATION_EVIDENCE: Domain =
    Domain::new(b"purrdf-entail-refutation-native-canonical-proof-v1");

impl Refuter {
    /// Compile the original declared calculus once, preserving a real refusal.
    pub(crate) fn new(regime: Regime) -> Result<Self, EntailError> {
        let (program, attribution) = program_with_attribution(regime);
        Ok(Self {
            regime,
            program: purrdf_datalog::seminaive::compile(program).map_err(evaluate_error)?,
            attribution,
            options: EvalOptions::default(),
        })
    }

    pub(crate) const fn under(mut self, options: EvalOptions) -> Self {
        self.options = options;
        self
    }

    /// Admit premises whose default-world seed is exactly their independent
    /// default-graph asserted rows.
    pub(crate) fn admits_source_trials(&self, ds: &RdfDataset) -> bool {
        self.regime == Regime::OwlRl
            && axioms_for(self.regime).is_empty()
            // A fresh solve and a signed revision charge different physical
            // work. Keep explicit logical ceilings on their original path.
            && self.options.max_join_steps() == u64::MAX
            && self.options.max_stored_facts() == u64::MAX
            && self.options.max_term_arena_bytes() == u64::MAX
            && self.options.stated_max_term_generating_rounds().is_none()
            && self.options.stated_max_generated_terms().is_none()
            // The refutation seed and source shrinker both select only the
            // default graph. Unselected rows cannot contribute a trial source.
            && ds.quads().filter(|quad| quad.g.is_none()).all(|quad| {
                let TermRef::Iri(predicate) = ds.resolve(quad.p) else {
                    return false;
                };
                // No datatype or surrogate inputs and no list heads. Each
                // remaining source quad has one unique native asserted row.
                !LIST_VALUED.contains(&predicate)
                    && matches!(ds.resolve(quad.s), TermRef::Iri(_))
                    && matches!(ds.resolve(quad.o), TermRef::Iri(_))
            })
    }

    /// Seed and close one premise once, retaining original native owners.
    pub(crate) fn seed<D: DatasetView>(
        &self,
        ds: &D,
    ) -> Result<Seeded<'_>, EntailError<D::ReadError>> {
        let (edb, terms, literals) = seed(ds, self.regime, self.program.rules(), None)?;
        let mut source = Hasher::new();
        source.update(REFUTATION_SOURCE.as_bytes());
        frame_le_into(&mut source, calculus_contract_hash(self.regime).digest());
        for fact in edb.facts_sorted() {
            for surface in [&fact.subject, &fact.predicate, &fact.object, &fact.graph] {
                frame_le_into(&mut source, surface.as_bytes());
            }
        }
        let premise = Digest32::new(*source.finalize().as_bytes());
        let mut guard = Hasher::new();
        guard.update(REFUTATION_GUARDS.as_bytes());
        let mut evidence = Hasher::new();
        evidence.update(REFUTATION_EVIDENCE.as_bytes());
        let mut model = Maintained::new_reclaiming(
            &self.program,
            edb.into_reclaiming().map_err(EntailError::from)?,
            &NoGuards,
            SessionContext {
                snapshot: premise,
                guards: Digest32::new(*guard.finalize().as_bytes()),
                evidence: Digest32::new(*evidence.finalize().as_bytes()),
            },
            self.options,
        )
        .map_err(maintenance_evaluate_error)?;
        if let ResumeProgress::Paused(error) = model
            .resume(self.options, None)
            .map_err(EntailError::from)?
        {
            return Err(maintenance_evaluate_error(error));
        }
        let mut seeded = Seeded {
            model,
            terms,
            regime: self.regime,
            attribution: &self.attribution,
            options: self.options,
            trial_start: 0,
            additions: Vec::new(),
            premise,
            transient_terms: BTreeSet::new(),
            literals,
            differences: BTreeSet::new(),
        };
        seeded
            .separate_literals()
            .map_err(EntailError::with_read_error)?;
        Ok(seeded)
    }
}

impl Seeded<'_> {
    /// Refute one whitelisted scenario through the same native maintained model.
    pub(crate) fn refute(
        &mut self,
        added: &[[TermValue; 3]],
    ) -> Result<Option<Clash>, EntailError> {
        self.evaluate_with(added)?;
        let Some(witness) = self.first_clash()? else {
            return Ok(None);
        };
        Ok(Some(Clash {
            witness,
            derived: self.derived()?,
        }))
    }

    /// Read the complete scenario closure, including a vacuous implication's clash.
    pub(crate) fn close(&mut self, added: &[[TermValue; 3]]) -> Result<Closed, EntailError> {
        self.evaluate_with(added)?;
        Ok(Closed {
            clash: self.first_clash()?,
            derived: self.derived()?,
        })
    }

    pub(crate) fn evaluate_with(&mut self, added: &[[TermValue; 3]]) -> Result<(), EntailError> {
        let mut additions = Vec::new();
        additions.try_reserve_exact(added.len()).map_err(|_| {
            EntailError::Storage(purrdf_lex::allocation::StorageError::AllocationFailed)
        })?;
        let mut surfaces = Vec::new();
        surfaces.try_reserve_exact(added.len()).map_err(|_| {
            EntailError::Storage(purrdf_lex::allocation::StorageError::AllocationFailed)
        })?;
        for [subject, predicate, object] in added {
            let mut row = core::array::from_fn(|_| String::new());
            for (slot, value) in row.iter_mut().zip([subject, predicate, object]) {
                let (surface, fresh) = self.terms.record_entry(value);
                if fresh {
                    self.transient_terms.insert(surface.clone());
                }
                *slot = surface;
            }
            RelationStore::DEFAULT_GRAPH.clone_into(&mut row[3]);
            additions.push(
                self.model
                    .admit_terms(
                        row.each_ref()
                            .map(|term| DictionaryTerm::Surface(term.as_str())),
                    )
                    .map_err(EntailError::from)?,
            );
            surfaces.push(row);
        }
        // Runtime identity order consolidates lookup keys only. Persistent identity
        // below uses the actual canonical lexical assertion content.
        additions.sort_unstable();
        additions.dedup();
        surfaces.sort_unstable();
        surfaces.dedup();
        let mut scenario = Hasher::new();
        scenario.update(REFUTATION_SCENARIO.as_bytes());
        frame_le_into(&mut scenario, self.premise.as_bytes());
        for row in surfaces {
            for surface in row {
                frame_le_into(&mut scenario, surface.as_bytes());
            }
        }
        let batch = ChangeBatch::new(
            Digest32::new(*scenario.finalize().as_bytes()),
            self.additions
                .iter()
                .copied()
                .map(|row| (row, -1))
                .chain(additions.iter().copied().map(|row| (row, 1))),
            Resident,
        )
        .map_err(|cause| {
            EntailError::from(purrdf_datalog::seminaive::MaintenanceError::Change(cause))
        })?;
        self.apply_trial(batch)?;
        self.additions = additions;
        self.release_expired_terms()
    }

    /// Keep the selected row removed exactly when its absence still permits a clash.
    /// The caller has established that each source contributes one native row.
    pub(crate) fn try_source_removal(
        &mut self,
        source: [&TermValue; 3],
    ) -> Result<Option<InconsistencyWitness>, EntailError> {
        self.change_source_row(source, -1)?;
        let witness = self.first_clash()?;
        if witness.is_none() {
            self.change_source_row(source, 1)?;
        }
        Ok(witness)
    }

    /// Restore the original premise before considering a different target.
    pub(crate) fn restore_sources(
        &mut self,
        sources: &[[&TermValue; 3]],
    ) -> Result<(), EntailError> {
        if sources.is_empty() {
            return Ok(());
        }
        let mut identity = self.source_trial_identity(1);
        let mut changes = Vec::new();
        changes.try_reserve_exact(sources.len()).map_err(|_| {
            EntailError::Storage(purrdf_lex::allocation::StorageError::AllocationFailed)
        })?;
        for &source in sources {
            changes.push((self.admit_source_row(source, &mut identity)?, 1));
        }
        self.apply_source_changes(&identity, changes)
    }

    fn change_source_row(
        &mut self,
        source: [&TermValue; 3],
        delta: i64,
    ) -> Result<(), EntailError> {
        let mut identity = self.source_trial_identity(delta);
        let ids = self.admit_source_row(source, &mut identity)?;
        self.apply_source_changes(&identity, [(ids, delta)])
    }

    fn source_trial_identity(&self, delta: i64) -> Hasher {
        let mut identity = Hasher::new();
        identity.update(REFUTATION_SOURCE_TRIAL.as_bytes());
        frame_le_into(&mut identity, self.premise.as_bytes());
        identity.update(&delta.to_le_bytes());
        identity
    }

    fn admit_source_row(
        &mut self,
        source: [&TermValue; 3],
        identity: &mut Hasher,
    ) -> Result<[NativeTermId; 4], EntailError> {
        let surfaces = source.map(surface_of);
        let [s, p, o] = surfaces.each_ref().map(String::as_str);
        let row = [s, p, o, RelationStore::DEFAULT_GRAPH];
        for term in row {
            frame_le_into(identity, term.as_bytes());
        }
        // A previously removed row can lose its term handles. Resolve against
        // this model for each signed revision rather than retaining those IDs.
        self.model
            .admit_terms(row.map(DictionaryTerm::Surface))
            .map_err(EntailError::from)
    }

    fn apply_source_changes(
        &mut self,
        identity: &Hasher,
        changes: impl IntoIterator<Item = ([NativeTermId; 4], i64)>,
    ) -> Result<(), EntailError> {
        let batch = ChangeBatch::new(
            Digest32::new(*identity.finalize().as_bytes()),
            changes,
            Resident,
        )
        .map_err(|cause| {
            EntailError::from(purrdf_datalog::seminaive::MaintenanceError::Change(cause))
        })?;
        self.apply_trial(batch)
    }

    fn apply_trial(&mut self, batch: ChangeBatch<Digest32, Resident>) -> Result<(), EntailError> {
        self.trial_start = self.model.budget().join_steps();
        self.commit(batch)?;
        self.separate_literals()
    }

    /// Insert the `DT_DIFFERENT` rows of the literals the last transaction equated, until a
    /// transaction equates no further pair with different values.
    ///
    /// The maintained counterpart of [`evaluate_separating`]. After a transaction only its
    /// net changes are read, so a scenario costs what it changed rather than the size of
    /// the model.
    fn separate_literals(&mut self) -> Result<(), EntailError> {
        if self.literals.has_no_pair() {
            return Ok(());
        }
        loop {
            let fresh = self.unseparated()?;
            if fresh.is_empty() {
                return Ok(());
            }
            self.insert_differences(fresh)?;
        }
    }

    /// Add `DT_DIFFERENT` rows the model does not hold yet, in a transaction of their own.
    fn insert_differences(&mut self, fresh: BTreeSet<InternalFact>) -> Result<(), EntailError> {
        let mut identity = Hasher::new();
        identity.update(REFUTATION_DIFFERENCES.as_bytes());
        frame_le_into(&mut identity, self.premise.as_bytes());
        let mut rows = Vec::new();
        rows.try_reserve_exact(fresh.len()).map_err(|_| {
            EntailError::Storage(purrdf_lex::allocation::StorageError::AllocationFailed)
        })?;
        for fact in &fresh {
            let row = [
                fact.subject.as_str(),
                fact.predicate,
                &fact.object,
                &fact.graph,
            ];
            for term in row {
                frame_le_into(&mut identity, term.as_bytes());
            }
            self.terms.record_internal(fact);
            let ids = self
                .model
                .admit_terms(row.map(DictionaryTerm::Surface))
                .map_err(EntailError::from)?;
            rows.push((ids, 1));
        }
        let batch = ChangeBatch::new(
            Digest32::new(*identity.finalize().as_bytes()),
            rows,
            Resident,
        )
        .map_err(|cause| {
            EntailError::from(purrdf_datalog::seminaive::MaintenanceError::Change(cause))
        })?;
        self.commit(batch)?;
        self.differences.extend(fresh);
        Ok(())
    }

    /// The `DT_DIFFERENT` rows the last transaction calls for and the model does not hold.
    /// Before the first transaction the whole model is what is new.
    fn unseparated(&self) -> Result<BTreeSet<InternalFact>, EntailError> {
        let mut fresh = BTreeSet::new();
        let model = self.model.facts().map_err(EntailError::from)?;
        let dictionary = model.interner();
        let Some(same_as) = dictionary
            .lookup_term(&surface_of(&TermValue::iri(OWL_SAMEAS)))
            .map_err(maintenance_source_error)?
        else {
            return Ok(fresh);
        };
        let mut separate = |[one, predicate, other, _]: [NativeTermId; 4]| {
            if predicate == same_as && one != other {
                let one = dictionary
                    .resolve_term(one)
                    .map_err(maintenance_source_error)?;
                let other = dictionary
                    .resolve_term(other)
                    .map_err(maintenance_source_error)?;
                fresh.extend(
                    self.literals
                        .difference(one, other)
                        .filter(|fact| !self.differences.contains(fact)),
                );
            }
            Ok::<_, EntailError>(())
        };
        if let Some(delta) = self.model.model_delta().map_err(EntailError::from)? {
            for &(row, change) in delta.changes() {
                if change > 0 {
                    separate(row)?;
                }
            }
        } else {
            for (_, row) in model.rows_for_predicate(same_as) {
                separate(row)?;
            }
        }
        Ok(fresh)
    }

    fn commit(&mut self, batch: ChangeBatch<Digest32, Resident>) -> Result<(), EntailError> {
        self.model.apply(batch).map_err(EntailError::from)?;
        let options = self.options.with_max_join_steps(
            self.trial_start
                .saturating_add(self.options.max_join_steps()),
        );
        if let ResumeProgress::Paused(error) = self
            .model
            .resume(options, None)
            .map_err(EntailError::from)?
        {
            // The caller's limits and the work of this trial, not the lifetime counts.
            return Err(maintenance_evaluate_error(error.map_report(|report| {
                report
                    .since_join_step(self.trial_start)
                    .governed_by(&self.options)
            })));
        }
        Ok(())
    }

    fn release_expired_terms(&mut self) -> Result<(), EntailError> {
        let dictionary = self.model.facts().map_err(EntailError::from)?.interner();
        let mut expired = Vec::new();
        expired
            .try_reserve(self.transient_terms.len())
            .map_err(|_| {
                EntailError::Storage(purrdf_lex::allocation::StorageError::AllocationFailed)
            })?;
        for surface in &self.transient_terms {
            if dictionary
                .lookup_term(surface)
                .map_err(maintenance_source_error)?
                .is_none()
            {
                expired.push(surface.clone());
            }
        }
        for surface in expired {
            self.transient_terms.remove(&surface);
            self.terms.by_surface.remove(&surface);
        }
        Ok(())
    }

    fn first_clash(&self) -> Result<Option<InconsistencyWitness>, EntailError> {
        let model = self.model.facts().map_err(EntailError::from)?;
        let Some(predicate) = model
            .interner()
            .lookup_term(CLASH_RELATION)
            .map_err(maintenance_source_error)?
        else {
            return Ok(None);
        };
        let mut first = None;
        for (_, row) in model.rows_for_predicate(predicate) {
            if let Some(witness) = self.model.witness(row).map_err(EntailError::from)? {
                let derivation = witness.derivation().map_err(maintenance_source_error)?;
                if first.as_ref().is_none_or(|previous| derivation < *previous) {
                    first = Some(derivation);
                }
            }
        }
        Ok(first.as_ref().map(|proof| {
            witness_of(
                proof,
                self.attribution,
                &self.terms,
                self.regime == Regime::OwlRl,
                None,
            )
        }))
    }

    pub(crate) fn derived(&self) -> Result<Vec<[TermValue; 3]>, EntailError> {
        // Order the requested native conclusions; no lexical witness table or
        // premise copies are needed to return RDF output.
        let model = self.model.facts().map_err(EntailError::from)?;
        let dictionary = model.interner();
        let witnesses = self.model.witnesses().map_err(EntailError::from)?;
        let mut facts = Vec::new();
        facts.try_reserve(witnesses.len()).map_err(|_| {
            EntailError::Storage(purrdf_lex::allocation::StorageError::AllocationFailed)
        })?;
        for witness in witnesses {
            let row = witness.terms();
            let predicate = dictionary
                .resolve_term(row[1])
                .map_err(maintenance_source_error)?;
            if !is_internal(predicate) {
                facts.push([
                    dictionary
                        .resolve_term(row[0])
                        .map_err(maintenance_source_error)?,
                    predicate,
                    dictionary
                        .resolve_term(row[2])
                        .map_err(maintenance_source_error)?,
                ]);
            }
        }
        facts.sort_unstable();
        Ok(facts
            .iter()
            .filter_map(|fact| derived_triple([fact[0], fact[1], fact[2]], &self.terms))
            .collect())
    }
}

/// Read one RDF-representable conclusion through the original term-value owner.
fn derived_triple(fact: [&str; 3], terms: &Terms) -> Option<[TermValue; 3]> {
    let subject = terms.value(fact[0]);
    let predicate = terms.value(fact[1]);
    if !admits_subject(subject) || !admits_predicate(predicate) {
        return None;
    }
    Some([
        subject.clone(),
        predicate.clone(),
        terms.value(fact[2]).clone(),
    ])
}

/// Whether `value` may occupy a triple SUBJECT position in RDF 1.2 — an IRI or a blank
/// node, never a literal and never a triple term.
fn admits_subject(value: &TermValue) -> bool {
    matches!(value, TermValue::Iri(_) | TermValue::Blank { .. })
}

/// Whether `value` may occupy a triple PREDICATE position in RDF 1.2 — an IRI, and
/// nothing else.
///
/// Checked as well as the subject because a rule may conclude into predicate position
/// too: `rdfs7` / `prp-spo1` writes the OBJECT of a `rdfs:subPropertyOf` triple there, and
/// `prp-inv1` / `prp-inv2` write the object of an `owl:inverseOf` triple. Neither
/// specification requires that object to be an IRI, so a graph that declares
/// `p rdfs:subPropertyOf "cat"` licenses a conclusion the IR cannot hold, in exactly the
/// way a literal subject does.
fn admits_predicate(value: &TermValue) -> bool {
    value.is_iri()
}

/// The surface → value dictionary that lets an answer be read back as RDF 1.2 terms.
///
/// RDF surfaces retain the original values recorded from the program and seeded
/// facts. Internal identities are recorded separately for backward lowering;
/// they never acquire invented RDF values or enter materialized output.
#[derive(Debug, Default)]
pub(crate) struct Terms {
    /// Surfaces to the values they were rendered from, in lexical surface order.
    by_surface: BTreeMap<String, TermValue>,
    /// Exact internal constants named by the program or its seeded facts.
    opaque_transport: BTreeSet<String>,
}

impl purrdf_datalog::resolve_fol::FolRdfSource for Terms {
    fn resolve(&self, original_identity: &str) -> Option<&TermValue> {
        self.by_surface.get(original_identity)
    }

    fn is_opaque_transport(&self, original_identity: &str) -> bool {
        self.opaque_transport.contains(original_identity)
    }
}

impl Terms {
    /// Record `value` and return its surface.
    pub(crate) fn record(&mut self, value: &TermValue) -> String {
        self.record_entry(value).0
    }

    fn record_entry(&mut self, value: &TermValue) -> (String, bool) {
        let surface = surface_of(value);
        let fresh = !self.by_surface.contains_key(&surface);
        if fresh {
            self.by_surface.insert(surface.clone(), value.clone());
        }
        (surface, fresh)
    }

    /// Record every constant term of `program`.
    ///
    /// IRI constants retain native RDF values. A [`ClauseTerm::Literal`] holds
    /// transport bytes rather than components from which to recover a value:
    /// [`Self::record_literals`] records the declared RDF literals, while this
    /// walk inventories internal constants without inventing RDF counterparts.
    fn record_program(&mut self, program: &[DlClause]) {
        for clause in program {
            for atom in clause.body().iter().chain(clause.head_atoms()) {
                for term in atom.terms() {
                    match term {
                        ClauseTerm::Iri(iri) => {
                            let _ = self.record(&TermValue::iri(iri.clone()));
                        }
                        ClauseTerm::Literal(surface) => self.record_opaque(surface),
                        _ => {}
                    }
                }
            }
        }
    }

    /// Register only internal identities actually named by this source.
    fn record_opaque(&mut self, surface: &str) {
        if is_internal(surface) && !self.opaque_transport.contains(surface) {
            self.opaque_transport.insert(surface.to_owned());
        }
    }

    /// Preserve internal relations and coordinates from every seeded position.
    fn record_internal(&mut self, fact: &InternalFact) {
        for surface in [
            fact.subject.as_str(),
            fact.predicate,
            &fact.object,
            &fact.graph,
        ] {
            self.record_opaque(surface);
        }
    }

    /// Record every LITERAL constant the declared calculus names.
    ///
    /// [`DECLARED_LITERALS`] is the table, and it is a table rather than a walk over the
    /// program for the reason [`Self::record_program`] documents: a
    /// [`ClauseTerm::Literal`] is an already-rendered surface with no structure to recover
    /// a [`TermValue`] from, so the value has to be stated beside the rendering rather than
    /// guessed from it. `every_clause_literal_is_declared_or_internal` is what keeps the
    /// table exhaustive.
    fn record_literals(&mut self) {
        for (lexical, datatype) in DECLARED_LITERALS {
            let _ = self.record(&TermValue::typed_literal(lexical, datatype));
        }
    }

    /// The value behind a surface the store produced.
    ///
    /// # Panics
    ///
    /// Panics if the surface was never recorded. That is unreachable rather than merely
    /// unlikely: `compile` refuses a clause whose head carries a variable no positive body
    /// atom binds, and no declared clause is existential, so every term of every derived
    /// fact came from a seeded fact or from a program constant — and both were recorded
    /// before evaluation started.
    pub(crate) fn value(&self, surface: &str) -> &TermValue {
        self.by_surface.get(surface).unwrap_or_else(|| {
            panic!("the evaluator mints no terms, so {surface} must have been recorded")
        })
    }
}

/// The lexical surface `purrdf-datalog` interns `value` under.
///
/// This is the repository's canonical N-Quads term spelling — the same bytes
/// `purrdf_core::try_canonicalize` writes — with one deliberate difference: a blank node is
/// qualified by its scope ordinal, because C0.2 makes the scope part of the node's
/// identity while a canonical label is assigned by the canonicalization algorithm rather
/// than carried by the term.
///
/// # Injectivity
///
/// Distinct [`TermValue`]s render to distinct surfaces, which is what stops two terms
/// collapsing into one store term:
///
/// * the four kinds are told apart by their first byte — `<` for an IRI, `_` for a blank
///   node, `"` for a literal, and `<<(` for a triple term, whose second byte is a `<` no
///   IRI surface can carry because [`write_iri`] escapes `<` and `>`;
/// * an IRI's surface is its escaped text bracketed once, and the escape is injective;
/// * a blank node's scope is decimal digits terminated by the `.` that no digit can be,
///   and the label is the verbatim remainder;
/// * a literal's lexical form is escaped so it carries no bare `"`, so the closing quote
///   is unambiguous, and what follows is either `@` (a language tag, hence the datatype
///   `rdf:langString` or `rdf:dirLangString` by C0.1) or `^^<` (a datatype IRI) or nothing (`xsd:string`);
/// * a triple term's three components are separated by the spaces its delimiters reserve,
///   and each is spelled by the same argument.
pub(crate) fn surface_of(value: &TermValue) -> String {
    let mut out = String::new();
    write_surface(value, &mut out);
    out
}

/// Render the same keys, admitting text conversion before every leaf.
pub(crate) fn surface_of_with_work<E>(
    value: &TermValue,
    mut charge: impl FnMut(u64) -> Result<(), E>,
) -> Result<String, E> {
    let mut output = String::new();
    write_surface_with(value, &mut output, |leaf, text| {
        let text_bytes = match leaf {
            Some(TermValue::Iri(iri)) => iri.len(),
            Some(TermValue::Blank { label, .. }) => label.len(),
            Some(TermValue::Literal {
                lexical_form,
                datatype,
                language,
                ..
            }) => lexical_form
                .len()
                .saturating_add(datatype.len())
                .saturating_add(language.as_deref().map_or(0, str::len)),
            Some(TermValue::Triple { .. }) => {
                unreachable!("a triple term is written from its parts")
            }
            None => return charge(text as u64),
        };
        // A UTF-8 byte can emit at most one fixed-width Unicode escape. Include
        // delimiters and the decimal blank scope before starting the write.
        charge((text_bytes as u64).saturating_mul(10).saturating_add(32))
    })?;
    Ok(output)
}

/// Append [`surface_of`]'s rendering of `value` to `out`, each triple term spelled
/// `<<( s p o )>>` over [`TermValue::try_write_nested`]'s work list.
fn write_surface(value: &TermValue, out: &mut String) {
    let written = write_surface_with(value, out, |_, _| Ok::<(), Infallible>(()));
    match written {
        Ok(()) => {}
    }
}

fn write_surface_with<E>(
    value: &TermValue,
    out: &mut String,
    charge: impl FnMut(Option<&TermValue>, usize) -> Result<(), E>,
) -> Result<(), E> {
    value.try_write_nested(
        &mut (out, charge),
        "<<( ",
        " ",
        " )>>",
        |(out, charge), leaf| {
            charge(Some(leaf), 0)?;
            write_leaf_surface(leaf, out);
            Ok(())
        },
        |(out, charge), text| {
            charge(None, text.len())?;
            out.push_str(text);
            Ok(())
        },
    )
}

/// Append the surface of a term that is not a triple term to `out`.
///
/// An IRI and a literal are [`purrdf_lex::term_syntax`]'s canonical spelling, the
/// bytes canonical N-Quads writes; only a blank node differs (see [`surface_of`]).
#[inline(never)]
fn write_leaf_surface(value: &TermValue, out: &mut String) {
    match value {
        TermValue::Iri(iri) => write_iri(iri, out),
        TermValue::Blank { label, scope } => {
            // Internal store-surface identity key (scope-first form; injective
            // because the digit-only scope ends at the first dot) plus the
            // diagnostics built on it — never RDF document egress, so label
            // syntax is not enforced here.
            let _ = write!(out, "_:{}.{label}", scope.ordinal());
        }
        TermValue::Literal {
            lexical_form,
            datatype,
            language,
            direction,
        } => write_literal(
            lexical_form,
            datatype,
            language.as_deref(),
            direction.map(purrdf_core::RdfTextDirection::as_str),
            out,
        ),
        TermValue::Triple { .. } => unreachable!("a triple term is written from its parts"),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Conclusion, EvalOptions, GraphRunInput, admits_predicate, admits_subject, close,
        close_graph, surface_of,
    };
    use crate::Regime;
    use crate::calculus::{ALL_REGIMES, calculus_contract_hash, program_with_attribution};
    use crate::calculus_program;
    use crate::lists::CLASH_RELATION;
    use crate::vocab::{
        OWL_HASKEY, OWL_INTERSECTIONOF, OWL_PROPERTYCHAINAXIOM, OWL_UNIONOF, RDF_FIRST, RDF_NIL,
        RDF_REST, RDF_TYPE, RDFS_SUBCLASSOF, XSD_STRING,
    };
    use purrdf_core::TermBox;
    use purrdf_core::{BlankScope, RdfDatasetBuilder, RdfTextDirection, TermValue};
    use purrdf_datalog::cache::PlanCache;
    use purrdf_datalog::clause::{ClauseTerm, DlClause};
    use purrdf_datalog::store::RelationStore;
    use std::collections::BTreeSet;

    /// A fixture IRI. PurRDF mints no vocabulary, so every fixture term is `example.org`.
    const EX_S: &str = "http://example.org/s";
    /// A fixture predicate IRI.
    const EX_P: &str = "http://example.org/p";
    /// A fixture object IRI.
    const EX_O: &str = "http://example.org/o";
    /// A fixture class, and the subject of the intersection axiom.
    const EX_C: &str = "http://example.org/C";
    /// A fixture class, and the first member of both collections.
    const EX_A: &str = "http://example.org/A";
    /// A fixture class, and the second member of both collections.
    const EX_B: &str = "http://example.org/B";
    /// A fixture class, and the subject of the union axiom.
    const EX_D: &str = "http://example.org/D";
    /// The first collection cell.
    const EX_L0: &str = "http://example.org/l0";
    /// The second collection cell.
    const EX_L1: &str = "http://example.org/l1";
    /// The first cell of the chain list.
    const EX_L2: &str = "http://example.org/l2";
    /// The second cell of the chain list.
    const EX_L3: &str = "http://example.org/l3";
    /// The single cell of the key list.
    const EX_L4: &str = "http://example.org/l4";
    /// The property a chain axiom composes into.
    const EX_CHAINED: &str = "http://example.org/chained";
    /// The first property of the chain.
    const EX_Q: &str = "http://example.org/q";
    /// The second property of the chain.
    const EX_R: &str = "http://example.org/r";
    /// A fixture individual.
    const EX_X: &str = "http://example.org/x";
    /// A fixture individual.
    const EX_Y: &str = "http://example.org/y";
    /// A fixture individual.
    const EX_Z: &str = "http://example.org/z";
    /// A fixture named graph.
    const EX_G: &str = "http://example.org/g";
    /// A SECOND fixture named graph — two are what make a `1 + n` run more than `1 + 1`.
    const EX_H: &str = "http://example.org/h";
    /// A fixture individual.
    const EX_W: &str = "http://example.org/w";
    /// A fixture individual.
    const EX_V: &str = "http://example.org/v";

    /// Freeze `triples` into a default-graph dataset.
    fn dataset_of(triples: &[(&str, &str, &str)]) -> std::sync::Arc<purrdf_core::RdfDataset> {
        let mut b = RdfDatasetBuilder::new();
        for &(s, p, o) in triples {
            let s = b.intern_iri(s).unwrap();
            let p = b.intern_iri(p).unwrap();
            let o = b.intern_iri(o).unwrap();
            b.push_quad(s, p, o, None).unwrap();
        }
        b.freeze().expect("the fixture freezes")
    }

    #[test]
    fn refutation_scenarios_release_fresh_native_and_rdf_term_owners() {
        use purrdf_datalog::dictionary::TermDictionary;
        let premise = dataset_of(&[(EX_X, RDF_TYPE, EX_C)]);
        let refuter = super::Refuter::new(Regime::OwlRl).unwrap();
        let mut seeded = refuter.seed(premise.as_ref()).unwrap();
        let baseline = seeded.terms.by_surface.len();
        let native = seeded.model.facts().unwrap().interner().term_count();
        let rows = seeded.model.facts().unwrap().row_count();
        for index in 0..64 {
            let fresh = TermValue::iri(format!("http://example.org/fresh/{index}"));
            let surface = surface_of(&fresh);
            let closed = seeded
                .close(&[[fresh, TermValue::iri(RDF_TYPE), TermValue::iri(EX_C)]])
                .unwrap();
            assert!(closed.clash.is_none());
            assert!(seeded.terms.by_surface.contains_key(&surface));
            assert!(seeded.close(&[]).unwrap().clash.is_none());
            assert!(seeded.close(&[]).unwrap().clash.is_none());
            assert_eq!(seeded.terms.by_surface.len(), baseline);
            assert_eq!(seeded.transient_terms, BTreeSet::new());
            let facts = seeded.model.facts().unwrap();
            assert_eq!(facts.interner().term_count(), native);
            assert_eq!(facts.row_count(), rows);
            assert_eq!(facts.interner().lookup_term(&surface).unwrap(), None);
        }
    }

    /// A small deterministic generator, so a failing case is reproducible by its number.
    struct Draw(u64);

    impl Draw {
        fn below(&mut self, bound: usize) -> usize {
            // The constants of Knuth's MMIX generator; its high bits are the good ones.
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            usize::try_from(self.0 >> 33).unwrap() % bound
        }
    }

    /// Individuals with values of a functional and of a plain property, some of them
    /// equated. Whether two different values of the functional one meet is left to chance.
    fn valued_individuals(case: u64) -> std::sync::Arc<purrdf_core::RdfDataset> {
        use purrdf_iri::vocab::owl::{FUNCTIONAL_PROPERTY, SAME_AS};
        use purrdf_xsd::datatype::{XSD_DATE_TIME, XSD_DECIMAL, XSD_DOUBLE, XSD_STRING};
        const VALUES: [(&str, &str); 14] = [
            ("1", crate::vocab::XSD_INTEGER),
            ("01", crate::vocab::XSD_INTEGER),
            ("1.0", XSD_DECIMAL),
            ("1.0E0", XSD_DOUBLE),
            ("2", crate::vocab::XSD_INTEGER),
            ("NaN", XSD_DOUBLE),
            ("NaN", XSD_DOUBLE),
            ("1", XSD_STRING),
            ("a", XSD_STRING),
            ("b", XSD_STRING),
            ("2000-01-01T12:00:00Z", XSD_DATE_TIME),
            ("2000-01-01T13:00:00+01:00", XSD_DATE_TIME),
            ("2000-01-01T12:00:00", XSD_DATE_TIME),
            (
                "<b/>",
                "http://www.w3.org/1999/02/22-rdf-syntax-ns#XMLLiteral",
            ),
        ];
        let mut draw = Draw(case);
        let mut b = RdfDatasetBuilder::new();
        let mut push = |s: &TermValue, p: &str, o: &TermValue| {
            let s = crate::interner::intern_into(&mut b, s).unwrap();
            let p = b.intern_iri(p).unwrap();
            let o = crate::interner::intern_into(&mut b, o).unwrap();
            b.push_quad(s, p, o, None).unwrap();
        };
        push(
            &TermValue::iri(EX_Q),
            RDF_TYPE,
            &TermValue::iri(FUNCTIONAL_PROPERTY),
        );
        let individual = |n: usize| TermValue::iri(format!("http://example.org/i{n}"));
        for _ in 0..3 + draw.below(5) {
            let (lexical, datatype) = VALUES[draw.below(VALUES.len())];
            let property = [EX_Q, EX_R][draw.below(2)];
            push(
                &individual(draw.below(5)),
                property,
                &TermValue::typed_literal(lexical, datatype),
            );
        }
        for _ in 0..draw.below(3) {
            push(
                &individual(draw.below(5)),
                SAME_AS,
                &individual(draw.below(5)),
            );
        }
        b.freeze().expect("the fixture freezes")
    }

    /// A graph in which the difference of two literals leads to the next pair to compare.
    ///
    /// `value` and `next` are functional. Each level `n` takes these steps:
    ///
    /// 1. `i<n>` has two different literals as its `value`, so the closure equates them.
    /// 2. Their `DT_DIFFERENT` row, which the next evaluation holds, makes them
    ///    `owl:differentFrom` each other.
    /// 3. The chain `reads / owl:differentFrom / readBy`, a subproperty of `next`, leads
    ///    from `i<n>` over the two literals to `i<n+1>`.
    /// 4. `twin<n+1>` is stated as the `next` of `i<n>`, so it equals `i<n+1>`. Each of the
    ///    two has one `value`, and together they start the next level.
    ///
    /// With `started` unset, `twin0` holds the second `value` of level 0, and nothing
    /// happens until it is equated with `i0`.
    fn cascading_differences(
        levels: usize,
        started: bool,
    ) -> std::sync::Arc<purrdf_core::RdfDataset> {
        use purrdf_iri::vocab::owl::{DIFFERENT_FROM, FUNCTIONAL_PROPERTY, INVERSE_OF};
        let mut b = RdfDatasetBuilder::new();
        let mut push = |s: &str, p: &str, o: &str| {
            let [s, p] = [s, p].map(|term| b.intern_iri(term).unwrap());
            let o = match o.strip_prefix("value:") {
                Some(value) => crate::interner::intern_into(
                    &mut b,
                    &TermValue::typed_literal(value, XSD_STRING),
                )
                .unwrap(),
                None => b.intern_iri(o).unwrap(),
            };
            b.push_quad(s, p, o, None).unwrap();
        };
        let ex = |name: &str| format!("http://example.org/{name}");
        let [value, next, reads, read_by, reader] =
            ["value", "next", "reads", "readBy", "reader"].map(ex);
        for property in [&value, &next] {
            push(property, RDF_TYPE, FUNCTIONAL_PROPERTY);
        }
        push(&read_by, INVERSE_OF, &reader);
        let list = [EX_L0, EX_L1, EX_L2, RDF_NIL];
        push(&next, OWL_PROPERTYCHAINAXIOM, EX_L0);
        for (at, member) in [reads.as_str(), DIFFERENT_FROM, &read_by]
            .into_iter()
            .enumerate()
        {
            push(list[at], RDF_FIRST, member);
            push(list[at], RDF_REST, list[at + 1]);
        }
        for level in 0..levels {
            let individual = ex(&format!("i{level}"));
            let twin = ex(&format!("twin{level}"));
            let after = ex(&format!("i{}", level + 1));
            let [one, other] = ["one", "other"].map(|name| format!("value:{name} {level}"));
            push(&individual, &value, &one);
            let holder = if level == 0 && started {
                &individual
            } else {
                &twin
            };
            push(holder, &value, &other);
            push(&individual, &reads, &one);
            push(&after, &reader, &other);
            push(&individual, &next, &ex(&format!("twin{}", level + 1)));
        }
        b.freeze().expect("the fixture freezes")
    }

    /// However many evaluations one graph takes, they share the join-step limit: the steps
    /// a run reports are the smallest limit it completes under, and one less is refused.
    #[test]
    fn a_join_step_limit_bounds_every_evaluation_together() {
        use crate::EntailError;
        use purrdf_datalog::seminaive::{BudgetResource, EvalError};
        for levels in 1..=4 {
            let ds = cascading_differences(levels, true);
            let explained = |options: &EvalOptions| {
                crate::explain::prepare_explanations(&ds, Regime::OwlRl, None, options, None)
                    .map(|prepared| prepared.budget())
            };
            let closed = |options: &EvalOptions| {
                crate::materialize_with(&*ds, crate::Materialization::OwlRl, options, None)
                    .unwrap_err()
            };
            let options = EvalOptions::default();
            let steps = explained(&options).unwrap().join_steps();

            let enough = options.with_max_join_steps(steps);
            let report = explained(&enough).unwrap();
            assert_eq!(report.join_steps(), steps);
            assert_eq!(report.join_step_limit(), steps);
            assert!(matches!(closed(&enough), EntailError::Inconsistent(_)));

            let short = options.with_max_join_steps(steps - 1);
            let Err(crate::explain::ExplainError::Entail(refusal)) = explained(&short) else {
                panic!("{levels} levels: the last evaluation passes the limit");
            };
            for refusal in [*refusal, closed(&short)] {
                let EntailError::Evaluate(EvalError::BudgetExhausted { resource, report }) =
                    refusal
                else {
                    panic!("expected the join-step limit, found {refusal:?}");
                };
                assert_eq!(resource, BudgetResource::JoinSteps);
                assert_eq!(report.join_steps(), steps);
                assert_eq!(report.join_step_limit(), steps - 1);
            }
        }
    }

    /// The transactions of one refutation trial share the join-step limit as well, and the
    /// next trial has it whole again.
    #[test]
    fn a_join_step_limit_bounds_every_transaction_of_a_trial() {
        use crate::EntailError;
        use purrdf_datalog::seminaive::{BudgetResource, EvalError};
        use purrdf_iri::vocab::owl::SAME_AS;
        let refuter = super::Refuter::new(Regime::OwlRl).unwrap();
        let ds = cascading_differences(3, false);
        let ex = |name: &str| TermValue::iri(format!("http://example.org/{name}"));
        let trial = [[ex("i0"), TermValue::iri(SAME_AS), ex("twin0")]];
        let run = |limit: Option<u64>| {
            let mut seeded = refuter.seed(ds.as_ref()).unwrap();
            assert!(seeded.close(&[]).unwrap().clash.is_none());
            let (before, pairs) = (seeded.model.budget().join_steps(), seeded.differences.len());
            if let Some(limit) = limit {
                seeded.options = seeded.options.with_max_join_steps(limit);
            }
            seeded.close(&trial).map(|closed| {
                assert!(closed.clash.is_some());
                assert!(seeded.differences.len() >= pairs + 3);
                let steps = seeded.model.budget().join_steps() - before;
                let retracted = seeded.close(&[]);
                assert!(retracted.is_ok_and(|closed| closed.clash.is_none()));
                steps
            })
        };
        let steps = run(None).unwrap();
        assert_eq!(run(Some(steps)).unwrap(), steps);
        let refusal = run(Some(steps - 1)).unwrap_err();
        let EntailError::Evaluate(EvalError::BudgetExhausted { resource, report }) = refusal else {
            panic!("expected the join-step limit, found {refusal:?}");
        };
        // The report is about this trial, although the model has worked before.
        assert_eq!(resource, BudgetResource::JoinSteps);
        assert_eq!(report.join_steps(), steps);
        assert_eq!(report.join_step_limit(), steps - 1);
    }

    /// The rows found on demand give the evaluation the full relation gives: the same
    /// derivations, rule by rule, and so the same first clash.
    #[test]
    fn differences_on_demand_agree_with_the_full_relation() {
        use purrdf_datalog::seminaive::{DerivationMode, compile, evaluate_guarded};
        let (mut consistent, mut separated) = (0, 0);
        for regime in [Regime::OwlRl, Regime::D] {
            let program = calculus_program(regime);
            let executable = compile(program.clone()).unwrap();
            let options = EvalOptions::default().with_derivation_mode(DerivationMode::Record);
            let turns = core::cell::Cell::new(0);
            let evaluate = |edb: RelationStore, options: &EvalOptions| {
                turns.set(turns.get() + 1);
                evaluate_guarded(
                    &executable,
                    edb,
                    &purrdf_datalog::guard::NoGuards,
                    options,
                    None,
                )
            };
            // The last three need several turns, which the drawn graphs never do.
            for case in 0..123 {
                let ds = if case < 120 {
                    valued_individuals(case)
                } else {
                    cascading_differences(case as usize - 118, true)
                };
                let (edb, _, literals) = super::seed(ds.as_ref(), regime, &program, None).unwrap();
                let mut full = edb.clone();
                super::insert_internal(&mut full, &literals.every_difference()).unwrap();
                let full = evaluate(full, &options).unwrap();
                turns.set(0);
                let super::Separated {
                    evaluation: found,
                    differences,
                    ..
                } = super::evaluate_separating(
                    &literals,
                    edb.clone(),
                    &options,
                    evaluate,
                    core::convert::identity,
                    |differences| {
                        let mut edb = edb.clone();
                        super::insert_internal(&mut edb, differences).unwrap();
                        Ok(edb)
                    },
                )
                .unwrap();
                assert_eq!(
                    found.derivations(),
                    full.derivations(),
                    "{regime:?}, case {case}"
                );
                if regime == Regime::OwlRl {
                    // One turn for each level, and one that finds nothing further.
                    assert!(case < 120 || turns.get() == case - 117, "case {case}");
                    // Both outcomes have to occur, or the comparison above shows little.
                    let clashed = found
                        .derivations()
                        .unwrap()
                        .iter()
                        .any(|derivation| derivation.fact().predicate == CLASH_RELATION);
                    assert_eq!(clashed, !differences.is_empty(), "case {case}");
                    if clashed {
                        separated += 1;
                    } else {
                        consistent += 1;
                    }
                }
            }
        }
        assert!(
            consistent > 20 && separated > 20,
            "{consistent} consistent, {separated} separated"
        );
    }

    /// The maintained model finds the rows a scenario calls for, and answers every scenario
    /// as a model that holds the full relation from the start.
    #[test]
    fn a_refutation_scenario_finds_the_differences_it_calls_for() {
        use purrdf_iri::vocab::owl::SAME_AS;
        let refuter = super::Refuter::new(Regime::OwlRl).unwrap();
        let (mut consistent, mut clashed, mut by_scenario) = (0, 0, 0);
        for case in 0..40 {
            let premise = valued_individuals(case);
            let mut on_demand = refuter.seed(premise.as_ref()).unwrap();
            let mut full = refuter.seed(premise.as_ref()).unwrap();
            let rest = full
                .literals
                .every_difference()
                .into_iter()
                .filter(|fact| !full.differences.contains(fact))
                .collect::<BTreeSet<_>>();
            if !rest.is_empty() {
                full.insert_differences(rest).unwrap();
            }
            let alone = on_demand.close(&[]).unwrap().clash.is_some();
            for (one, other) in [(0, 1), (1, 2), (3, 4), (0, 1), (0, 4)] {
                let individual = |n: usize| TermValue::iri(format!("http://example.org/i{n}"));
                let added = [[individual(one), TermValue::iri(SAME_AS), individual(other)]];
                let found = on_demand.close(&added).unwrap();
                let expected = full.close(&added).unwrap();
                assert_eq!(
                    format!("{:?}", found.clash),
                    format!("{:?}", expected.clash),
                    "case {case}, {one} = {other}"
                );
                assert_eq!(
                    found.derived, expected.derived,
                    "case {case}, {one} = {other}"
                );
                if found.clash.is_some() {
                    clashed += 1;
                    by_scenario += usize::from(!alone);
                } else {
                    consistent += 1;
                }
            }
            // A scenario leaves nothing behind that changes the premise's own answer.
            assert_eq!(on_demand.close(&[]).unwrap().clash.is_some(), alone);
        }
        assert!(
            consistent > 20 && clashed > 20 && by_scenario > 5,
            "{consistent} consistent, {clashed} clashed, {by_scenario} by the scenario alone"
        );
    }

    /// A dataset that reaches every internal relation this crate has: an intersection and
    /// a union list (`scm-int`, `scm-uni` — the `LIST` relation), a property chain
    /// (`prp-spo2` — `CHAIN`) and a key (`prp-key` — `AGREE`).
    fn collection_fixture() -> std::sync::Arc<purrdf_core::RdfDataset> {
        dataset_of(&[
            // C owl:intersectionOf (A B) and D owl:unionOf (A B), sharing one list.
            (EX_C, OWL_INTERSECTIONOF, EX_L0),
            (EX_D, OWL_UNIONOF, EX_L0),
            (EX_L0, RDF_FIRST, EX_A),
            (EX_L0, RDF_REST, EX_L1),
            (EX_L1, RDF_FIRST, EX_B),
            (EX_L1, RDF_REST, RDF_NIL),
            // chained owl:propertyChainAxiom (q r), with the path x q y r z.
            (EX_CHAINED, OWL_PROPERTYCHAINAXIOM, EX_L2),
            (EX_L2, RDF_FIRST, EX_Q),
            (EX_L2, RDF_REST, EX_L3),
            (EX_L3, RDF_FIRST, EX_R),
            (EX_L3, RDF_REST, RDF_NIL),
            (EX_X, EX_Q, EX_Y),
            (EX_Y, EX_R, EX_Z),
            // C owl:hasKey (r), with two C-instances agreeing on r.
            (EX_C, OWL_HASKEY, EX_L4),
            (EX_L4, RDF_FIRST, EX_R),
            (EX_L4, RDF_REST, RDF_NIL),
            (EX_X, RDF_TYPE, EX_C),
            (EX_W, RDF_TYPE, EX_C),
            (EX_X, EX_R, EX_V),
            (EX_W, EX_R, EX_V),
        ])
    }

    /// A triple term over three IRIs, by value.
    fn quoted(s: &str, p: &str, o: &str) -> TermValue {
        TermValue::Triple {
            s: TermBox::new(TermValue::iri(s)),
            p: TermBox::new(TermValue::iri(p)),
            o: TermBox::new(TermValue::iri(o)),
        }
    }

    /// A clause constant IRI renders to the SAME surface the store will hold for the
    /// dataset term of that IRI — the property that lets a rule constant join against
    /// data at all.
    #[test]
    fn a_clause_constant_and_a_dataset_iri_share_one_surface() {
        assert_eq!(
            surface_of(&TermValue::iri(RDF_TYPE)),
            ClauseTerm::iri(RDF_TYPE)
                .surface()
                .expect("a constant has a surface")
        );
    }

    /// The default graph is the empty surface on both sides of the bridge, so a
    /// default-graph atom addresses the partition the seeded quads went into.
    #[test]
    fn the_default_graph_is_the_empty_surface_on_both_sides() {
        assert_eq!(RelationStore::DEFAULT_GRAPH, "");
        assert_eq!(
            ClauseTerm::DefaultGraph.surface().as_deref(),
            Some(RelationStore::DEFAULT_GRAPH)
        );
    }

    /// [`surface_of`] is injective over terms that differ in ANY identity coordinate,
    /// including the ones a careless rendering drops: a blank node's scope, a literal's
    /// datatype, its language tag and its base direction.
    #[test]
    fn distinct_terms_render_to_distinct_surfaces() {
        let terms = [
            TermValue::iri(EX_S),
            TermValue::iri(EX_O),
            // An IRI whose text is the surface of a triple term: the escape is what
            // stops it colliding with one.
            TermValue::iri("<<( a b c )>>"),
            TermValue::Blank {
                label: "b0".to_owned(),
                scope: BlankScope::DEFAULT,
            },
            TermValue::Blank {
                label: "b0".to_owned(),
                scope: BlankScope(7),
            },
            // A label that itself carries the scope separator.
            TermValue::Blank {
                label: "0.b0".to_owned(),
                scope: BlankScope::DEFAULT,
            },
            TermValue::simple_literal("cat"),
            TermValue::simple_literal("cat\"@en"),
            TermValue::typed_literal("cat", "http://example.org/dt"),
            TermValue::lang_literal("cat", "en"),
            TermValue::Literal {
                lexical_form: "cat".to_owned(),
                datatype: "http://www.w3.org/1999/02/22-rdf-syntax-ns#dirLangString".to_owned(),
                language: Some("en".to_owned()),
                direction: Some(RdfTextDirection::Ltr),
            },
            TermValue::Literal {
                lexical_form: "cat".to_owned(),
                datatype: "http://www.w3.org/1999/02/22-rdf-syntax-ns#dirLangString".to_owned(),
                language: Some("en".to_owned()),
                direction: Some(RdfTextDirection::Rtl),
            },
            quoted(EX_S, EX_P, EX_O),
            quoted(EX_O, EX_P, EX_S),
        ];
        let surfaces: BTreeSet<String> = terms.iter().map(surface_of).collect();
        assert_eq!(
            surfaces.len(),
            terms.len(),
            "two distinct terms share a surface: {surfaces:?}"
        );
        // A plain `xsd:string` literal carries no datatype suffix, exactly as canonical
        // N-Quads writes it — so `simple_literal` and an explicit `xsd:string` literal
        // are ONE term, which is what RDF 1.1 says they are.
        assert_eq!(
            surface_of(&TermValue::simple_literal("cat")),
            surface_of(&TermValue::typed_literal("cat", XSD_STRING))
        );
    }

    /// The positional guards admit exactly what RDF 1.2 admits.
    #[test]
    fn the_positional_guards_match_rdf_12() {
        let iri = TermValue::iri(EX_S);
        let blank = TermValue::blank("b0");
        let literal = TermValue::simple_literal("cat");
        let triple = quoted(EX_S, EX_P, EX_O);
        assert!(admits_subject(&iri) && admits_predicate(&iri));
        assert!(admits_subject(&blank), "a blank node is a legal subject");
        assert!(
            !admits_predicate(&blank),
            "a blank predicate is generalized"
        );
        assert!(!admits_subject(&literal) && !admits_predicate(&literal));
        assert!(!admits_subject(&triple) && !admits_predicate(&triple));
    }

    /// EVERY literal constant of EVERY declared clause is one the surface dictionary can
    /// read BACK, or an internal id that never has to be.
    ///
    /// [`super::Terms`] records IRI constants by walking the program and literal constants
    /// from [`DECLARED_LITERALS`], because a [`ClauseTerm::Literal`] is an already-rendered
    /// surface with no structure to recover a [`TermValue`] from. Two kinds of literal
    /// constant are legitimate and this asserts each against its own condition:
    ///
    /// * an INTERNAL id — a relation name of [`crate::lists`], a list index, a clash
    ///   marker — which is carried in a `ClauseTerm::Literal` because the IR has no fifth
    ///   term kind, and which is never read back at all: every conclusion whose predicate
    ///   is internal is dropped before materialization, and a clash refuses the run;
    /// * a SPECIFICATION literal — the two cardinality literals OWL 2 Profiles Table 6
    ///   writes — which IS read back, and must therefore be in the recorded dictionary.
    ///
    /// A rule that names any other literal fails here rather than panicking in
    /// [`super::Terms::value`] on some input that happens to reach it.
    #[test]
    fn every_clause_literal_is_declared_or_internal() {
        use purrdf_datalog::resolve_fol::FolRdfSource;

        let mut declared = 0_usize;
        let mut internal = 0_usize;
        for regime in ALL_REGIMES {
            let program = calculus_program(regime);
            let mut terms = super::Terms::default();
            terms.record_program(&program);
            terms.record_literals();
            for clause in program {
                for atom in clause.body().iter().chain(clause.head_atoms()) {
                    for term in atom.terms() {
                        let ClauseTerm::Literal(surface) = term else {
                            continue;
                        };
                        if crate::lists::is_internal(surface) {
                            assert!(
                                terms.is_opaque_transport(surface),
                                "{regime:?}: {surface:?}"
                            );
                            internal += 1;
                            continue;
                        }
                        assert!(
                            terms.by_surface.contains_key(surface),
                            "{regime:?}: a clause names the literal constant {surface:?}, \
                             which the surface dictionary cannot read back"
                        );
                        declared += 1;
                    }
                }
            }
        }
        assert!(internal > 0 && declared > 0, "both cases must be exercised");
        // Every declared literal is actually USED; an entry nothing names is a table that
        // has outlived its rule.
        for (lexical, datatype) in super::DECLARED_LITERALS {
            let surface = super::literal_surface(lexical, datatype);
            assert!(
                calculus_program(Regime::OwlRl).iter().any(|clause| {
                    clause.body().iter().chain(clause.head_atoms()).any(|atom| {
                        atom.terms()
                            .iter()
                            .any(|term| matches!(term, ClauseTerm::Literal(s) if *s == surface))
                    })
                }),
                "{surface:?} is declared and named by no rule"
            );
        }
    }

    /// EVERY atom over SPEC vocabulary names the default graph.
    ///
    /// The declared calculus is GRAPH-AGNOSTIC, and this is the statement that keeps it so.
    /// [`super::close_graph`] seeds the store's one default partition with the union it is
    /// closing — the default graph alone, or a named graph together with the default graph
    /// — evaluates the unchanged program over it, and [`super::close`] routes the answer
    /// back to the graph that produced it. That is what makes `1 + n` evaluations a faithful
    /// evaluation of ONE program rather than `1 + n` variants of it, and it is why the
    /// dataset semantics needed no clause to change.
    ///
    /// A rule that later names a graph of its own fails here, which is the signal that the
    /// per-graph seeding above can no longer stand in for it.
    ///
    /// An INTERNAL relation's atom is excluded, and the exclusion is the point rather than
    /// a hole: its fourth position is not a graph at all but the relation's third argument
    /// — a `ClauseAtom` is four terms and an internal ternary relation needs three of them
    /// beside the predicate. See [`crate::lists`] for the convention. The test still ranges
    /// over EVERY atom; it just asks the right question of each kind.
    #[test]
    fn the_declared_programs_read_and_write_the_default_graph_only() {
        let mut internal_atoms = 0_usize;
        for regime in ALL_REGIMES {
            let program: Vec<DlClause> = calculus_program(regime);
            for clause in &program {
                for atom in clause.body().iter().chain(clause.head_atoms()) {
                    let internal = atom
                        .predicate()
                        .surface()
                        .is_some_and(|surface| crate::lists::is_internal(&surface));
                    if internal {
                        internal_atoms += 1;
                        continue;
                    }
                    assert!(
                        atom.graph().is_default_graph(),
                        "{regime:?}: an atom names the graph {:?}",
                        atom.graph()
                    );
                }
            }
        }
        assert!(
            internal_atoms > 0,
            "the exclusion above must be exercised, or it is not a statement about \
             anything"
        );
    }

    /// NO INTERNAL ID REACHES A SERIALIZED CLOSURE.
    ///
    /// The list pre-pass and the two traversal rules put interner-local ids in the fact
    /// store — a relation name, a list index, and the rows the traversals accumulate — and
    /// none of them is an RDF term. This is the assertion that they cannot escape: an
    /// `OWL-RL` closure over a graph that exercises `scm-int`, `scm-uni`, `prp-spo2` and
    /// `prp-key` is canonicalized, and no byte of the result may carry the internal sigil
    /// or any internal relation's name.
    ///
    /// It is asserted over the SERIALIZED form rather than over the dataset's term table
    /// because that is what a caller sees; a term that reached the table but never a quad
    /// would still be a defect, and `no_term_of_the_closure_is_internal` below covers the
    /// table.
    #[test]
    fn no_internal_id_reaches_a_serialized_closure() {
        let closed = close(
            &collection_fixture(),
            Regime::OwlRl,
            &EvalOptions::default(),
            None,
        )
        .expect("the fixture's collections are well formed")
        .0;
        let nquads_owner = purrdf_core::try_canonicalize(
            &closed,
            &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
        )
        .unwrap();
        let nquads = nquads_owner.nquads();
        assert!(
            !nquads.contains(crate::lists::INTERNAL_SIGIL),
            "an internal id reached the serialized closure:\n{nquads}"
        );
        for relation in crate::lists::INTERNAL_RELATIONS {
            assert!(
                !nquads.contains(relation),
                "{relation:?} reached the output"
            );
        }
        // The fixture really does exercise the internal machinery: without these the test
        // would pass over a closure that never had an internal id to leak.
        assert!(
            nquads.contains(&format!("<{EX_C}> <{RDFS_SUBCLASSOF}> <{EX_A}> .")),
            "scm-int did not read the intersection list:\n{nquads}"
        );
        assert!(
            nquads.contains(&format!("<{EX_X}> <{EX_CHAINED}> <{EX_Z}> .")),
            "prp-spo2 did not walk the property chain:\n{nquads}"
        );
    }

    /// The same claim over the closure's TERM TABLE: not one term of the dataset is an
    /// internal id, whether or not a quad mentions it.
    #[test]
    fn no_term_of_the_closure_is_internal() {
        use purrdf_datalog::resolve_fol::FolRdfSource;

        let mut builder = RdfDatasetBuilder::new();
        super::copy_into(&mut builder, collection_fixture().as_ref()).unwrap();
        let subject = builder.intern_iri(EX_X).unwrap();
        let predicate = builder.intern_iri(EX_Q).unwrap();
        for value in [
            TermValue::typed_literal("01", crate::vocab::XSD_INTEGER),
            TermValue::simple_literal("text"),
            quoted(EX_X, EX_Q, EX_Y),
        ] {
            let object = crate::interner::intern_into(&mut builder, &value).unwrap();
            builder.push_quad(subject, predicate, object, None).unwrap();
        }
        let premise = builder.freeze().unwrap();
        for regime in [Regime::OwlRl, Regime::D, Regime::Rdf] {
            let (seeded, terms, _) =
                super::seed(premise.as_ref(), regime, &calculus_program(regime), None)
                    .expect("the source inventories every internal seed coordinate");
            let mut internal = 0;
            for fact in seeded.facts_sorted() {
                for surface in [&fact.subject, &fact.predicate, &fact.object, &fact.graph] {
                    if crate::lists::is_internal(surface) {
                        assert!(
                            terms.is_opaque_transport(surface),
                            "{regime:?}: {surface:?}"
                        );
                        internal += 1;
                    }
                }
            }
            assert!(internal > 0, "{regime:?}");
            assert!(!terms.is_opaque_transport("\0unregistered"));
        }
        let closed = close(&premise, Regime::OwlRl, &EvalOptions::default(), None)
            .expect("the fixture's collections are well formed")
            .0;
        for quad in closed.quads() {
            for term in [quad.s, quad.p, quad.o] {
                let surface = surface_of(&closed.term_value(term));
                assert!(!crate::lists::is_internal(&surface), "{surface:?}");
            }
        }
    }

    /// A malformed collection an OWL axiom points at is a HARD ERROR, not a partial answer.
    #[test]
    fn a_malformed_collection_refuses_the_run() {
        // …and no rdf:rest, so the cell is not a collection cell.
        let ds = dataset_of(&[(EX_C, OWL_INTERSECTIONOF, EX_L0), (EX_L0, RDF_FIRST, EX_A)]);
        let error = close(&ds, Regime::OwlRl, &EvalOptions::default(), None)
            .expect_err("a malformed collection is refused");
        let rendered = error.to_string();
        assert!(rendered.contains("has no rdf:rest"), "{rendered}");
        assert!(rendered.contains(EX_L0), "{rendered}");
        // The RDFS lane says nothing about `owl:intersectionOf`, so the same graph is
        // ordinary data there and closes without complaint.
        assert!(close(&ds, Regime::Rdfs, &EvalOptions::default(), None).is_ok());
    }

    /// A CYCLIC collection terminates with a refusal rather than hanging.
    #[test]
    fn a_cyclic_collection_refuses_the_run_rather_than_hanging() {
        let ds = dataset_of(&[
            (EX_C, OWL_INTERSECTIONOF, EX_L0),
            (EX_L0, RDF_FIRST, EX_A),
            (EX_L0, RDF_REST, EX_L1),
            (EX_L1, RDF_FIRST, EX_B),
            (EX_L1, RDF_REST, EX_L0),
        ]);
        let error = close(&ds, Regime::OwlRl, &EvalOptions::default(), None)
            .expect_err("a cycle is refused");
        assert!(
            error.to_string().contains("rdf:rest chain returns"),
            "{error}"
        );
    }

    /// A BLANK NODE IN THE INPUT IS ONE BLANK NODE IN THE CLOSURE, in every position —
    /// including the GRAPH NAME.
    ///
    /// [`super::copy_into`] exists for this. `push_dataset` would have re-scoped the input's
    /// blank nodes as though a merge were happening, and a conclusion re-interned through
    /// [`intern_into`] carries the ORIGINAL scope, so the closure would hold two blank nodes
    /// per input one: the copied triples about the first and the inferred triples about the
    /// second. With a blank-node graph name the split is starker still — the named graph's
    /// own conclusions would land in a graph the input does not have.
    ///
    /// Asserted over the CANONICAL form, because that is what a caller sees and because
    /// the canonical form assigns one label per distinct node: three labels here would be the defect,
    /// two is the answer.
    #[test]
    fn a_blank_node_graph_name_survives_the_closure() {
        let mut b = RdfDatasetBuilder::new();
        let graph = b.intern_blank("g", BlankScope::DEFAULT).unwrap();
        let subject = b.intern_blank("s", BlankScope::DEFAULT).unwrap();
        let sub = b.intern_iri(RDFS_SUBCLASSOF).unwrap();
        let object = b.intern_iri(EX_B).unwrap();
        b.push_quad(subject, sub, object, Some(graph)).unwrap();
        let ds = b.freeze().expect("the fixture freezes");

        let closed = close(&ds, Regime::OwlRl, &EvalOptions::default(), None)
            .expect("owl-rl closes it")
            .0;
        let nquads_owner = purrdf_core::try_canonicalize(
            &closed,
            &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
        )
        .unwrap();
        let nquads = nquads_owner.nquads();
        let labels: BTreeSet<&str> = nquads
            .split_whitespace()
            .filter(|token| token.starts_with("_:"))
            .collect();
        assert_eq!(
            labels.len(),
            2,
            "the input has exactly two blank nodes — the subject and the graph — and the \
             closure must not double either:\n{nquads}"
        );
        // The conclusions really did land in the input's own graph rather than beside it:
        // eq-ref types both blank nodes, and every one of its conclusions is in that graph.
        let derived: Vec<&str> = nquads
            .lines()
            .filter(|line| line.contains(crate::vocab::OWL_SAMEAS) && line.starts_with("_:"))
            .collect();
        assert!(!derived.is_empty(), "eq-ref drew nothing:\n{nquads}");
        for line in derived {
            let graph_token = line
                .split_whitespace()
                .rev()
                .nth(1)
                .expect("a quad has a graph slot before its terminator");
            assert!(
                graph_token.starts_with("_:"),
                "a conclusion left the blank-node graph it was drawn in: {line}"
            );
        }
    }

    /// ONE CALL COMPILES THE CALCULUS ONCE, HOWEVER MANY GRAPHS THE DATASET HOLDS.
    ///
    /// A dataset with `n` named graphs is `1 + n` evaluations of the SAME declared program
    /// — see [`close`] for why the semantics require that — and the plan those clauses
    /// compile to is a pure function of the clauses. Compiling inside [`close_graph`] made
    /// a hundred-graph OWL-RL run plan a ~200-clause calculus a hundred and one times.
    ///
    /// The measurement is the cache's own occupancy, which is honest because
    /// `PlanCache::insert` runs on a MISS and only on a miss: an entry appears exactly when
    /// a compile happened, so counting the calls after which the cache grew counts the
    /// compiles. Four graph closures, one compile.
    ///
    /// It is also what pins the cache to a CALL. `close` builds one and threads it by
    /// `&mut`; nothing here is reachable from a later call, so a run's answer and its cost
    /// cannot depend on what an earlier run happened to compile.
    #[test]
    fn one_call_compiles_the_calculus_once_however_many_graphs_it_holds() {
        let mut b = RdfDatasetBuilder::new();
        let sub = b.intern_iri(RDFS_SUBCLASSOF).unwrap();
        let a = b.intern_iri(EX_A).unwrap();
        let c = b.intern_iri(EX_B).unwrap();
        b.push_quad(a, sub, c, None).unwrap();
        let mut graphs: Vec<Option<TermValue>> = vec![None];
        for name in [EX_G, EX_H, EX_S] {
            let g = b.intern_iri(name).unwrap();
            let x = b.intern_iri(EX_X).unwrap();
            let ty = b.intern_iri(RDF_TYPE).unwrap();
            b.push_quad(x, ty, a, Some(g)).unwrap();
            graphs.push(Some(TermValue::iri(name)));
        }
        let ds = b.freeze().expect("the fixture freezes");

        let (program, attribution) = program_with_attribution(Regime::OwlRl);
        let mut plans = PlanCache::new(2);
        let mut compiles = 0_usize;
        for graph in &graphs {
            let before = plans.len();
            close_graph(
                &ds,
                GraphRunInput {
                    regime: Regime::OwlRl,
                    program: &program,
                    attribution: &attribution,
                    options: &EvalOptions::default(),
                    stop: None,
                },
                graph.as_ref(),
                &mut plans,
            )
            .expect("each graph closes");
            compiles += usize::from(plans.len() > before);
        }
        assert_eq!(graphs.len(), 4, "the default graph plus three named ones");
        assert_eq!(
            compiles, 1,
            "four graph closures over one declared program must compile it once"
        );
        assert_eq!(plans.len(), 1, "one program, one cached plan");

        // …and the entry is the CALCULUS's, keyed by the identity the report publishes, so
        // the cache cannot answer a lane with another lane's plan.
        let lookup = plans.get_or_compile(
            &calculus_contract_hash(Regime::OwlRl).to_hex(),
            program.clone(),
        );
        assert!(
            lookup.cache_hit(),
            "the plan the four closures shared is warm"
        );
        assert_eq!(lookup.plan_builds(), 0);
        let other = plans.get_or_compile(
            &calculus_contract_hash(Regime::D).to_hex(),
            calculus_program(Regime::D),
        );
        assert!(
            !other.cache_hit(),
            "a different calculus is a different entry"
        );
    }

    /// The cached plan changes NOTHING about the answer.
    ///
    /// The optimization is only worth having if it is invisible. The property at issue is
    /// narrow and is tested as such: closing one graph with a plan that was compiled for a
    /// DIFFERENT graph of the same dataset must give exactly what closing it with a plan
    /// compiled for itself gives. A plan that had absorbed anything from the store it was
    /// first evaluated against — a seeded term, a graph name, a partition — would show up
    /// here as two different conclusion lists for the same graph.
    #[test]
    fn a_warm_plan_and_a_cold_one_close_a_graph_identically() {
        let mut b = RdfDatasetBuilder::new();
        let sub = b.intern_iri(RDFS_SUBCLASSOF).unwrap();
        let ty = b.intern_iri(RDF_TYPE).unwrap();
        let a = b.intern_iri(EX_A).unwrap();
        let c = b.intern_iri(EX_B).unwrap();
        let x = b.intern_iri(EX_X).unwrap();
        let y = b.intern_iri(EX_Y).unwrap();
        let g = b.intern_iri(EX_G).unwrap();
        let h = b.intern_iri(EX_H).unwrap();
        b.push_quad(a, sub, c, None).unwrap();
        b.push_quad(x, ty, a, Some(g)).unwrap();
        b.push_quad(y, ty, c, Some(h)).unwrap();
        let ds = b.freeze().expect("the fixture freezes");

        let (program, attribution) = program_with_attribution(Regime::OwlRl);
        let conclusions = |plans: &mut PlanCache, graph: Option<&TermValue>| {
            close_graph(
                &ds,
                GraphRunInput {
                    regime: Regime::OwlRl,
                    program: &program,
                    attribution: &attribution,
                    options: &EvalOptions::default(),
                    stop: None,
                },
                graph,
                plans,
            )
            .expect("the graph closes")
            .conclusions
            .iter()
            .map(Conclusion::key)
            .collect::<Vec<_>>()
        };

        let target = TermValue::iri(EX_H);
        // COLD: a cache that has never seen this program.
        let mut fresh = PlanCache::new(2);
        let cold = conclusions(&mut fresh, Some(&target));
        // WARM: the very plan the default graph and ex:g already ran, reused.
        let mut shared = PlanCache::new(2);
        let _ = conclusions(&mut shared, None);
        let _ = conclusions(&mut shared, Some(&TermValue::iri(EX_G)));
        assert_eq!(shared.len(), 1, "the two earlier graphs left one plan");
        let warm = conclusions(&mut shared, Some(&target));

        assert!(!cold.is_empty(), "the fixture derived nothing");
        assert_eq!(
            warm, cold,
            "a reused plan produced a different answer than a freshly compiled one"
        );
    }
}

#[cfg(test)]
mod term_walk_tests {
    //! The value bridge and the store surface against their recursive references, and
    //! the surface at a hundred thousand levels on a 128 KiB thread.

    use purrdf_core::backend::TermFactory as _;
    use purrdf_core::{RdfDataset, RdfDatasetBuilder, TermBox, TermId, TermRef, TermValue};

    use super::surface_of;

    fn reference_value(ds: &RdfDataset, id: TermId) -> TermValue {
        match ds.resolve(id) {
            TermRef::Triple { s, p, o } => TermValue::Triple {
                s: TermBox::new(reference_value(ds, s)),
                p: TermBox::new(reference_value(ds, p)),
                o: TermBox::new(reference_value(ds, o)),
            },
            _ => ds.term_value(id),
        }
    }

    fn reference_surface(value: &TermValue) -> String {
        match value {
            TermValue::Triple { s, p, o } => format!(
                "<<( {} {} {} )>>",
                reference_surface(s),
                reference_surface(p),
                reference_surface(o)
            ),
            TermValue::Iri(iri) => {
                let mut out = String::new();
                purrdf_lex::term_syntax::write_iri(iri, &mut out);
                out
            }
            leaf => surface_of(leaf),
        }
    }

    /// The bridge resolves, and the surface spells, every generated term exactly as the
    /// recursive references do.
    #[test]
    fn the_bridge_and_the_surface_agree_with_their_recursive_references() {
        let mut nested = 0;
        for seed in 0..300_u64 {
            let mut state = seed;
            let mut budget = 8;
            let value = purrdf_core::term_fixture::term_value(
                &mut state,
                purrdf_testkit::rng::splitmix64_next,
                &mut budget,
                purrdf_core::term_fixture::TermShape::WellFormed,
            );
            nested += usize::from(budget < 7);
            assert_eq!(surface_of(&value), reference_surface(&value), "seed {seed}");
            let mut builder = RdfDatasetBuilder::new();
            let object = builder.intern_value(&value).unwrap();
            let holder = builder.intern_iri("http://example.org/holder").unwrap();
            builder.push_quad(holder, holder, object, None).unwrap();
            let ds = builder.freeze().expect("a generated term freezes");
            let object = ds.quads().next().expect("one quad").o;
            assert_eq!(
                purrdf_core::DatasetView::term_value(&*ds, object).unwrap(),
                reference_value(&ds, object),
                "seed {seed}"
            );
        }
        assert!(nested > 0, "some generated term nests a triple term in one");
    }

    /// A triple term a hundred thousand levels deep is spelled on a thread whose whole
    /// stack is 128 KiB.
    #[test]
    fn a_hundred_thousand_level_term_is_spelled_on_a_128_kib_thread() {
        const LEVELS: usize = 100_000;
        purrdf_stack::on_stack(128 * 1024, || {
            let value = purrdf_core::term_fixture::triple_chain(LEVELS);
            let level = "<<( <http://example.org/s> <http://example.org/p> ".len() + " )>>".len();
            assert_eq!(
                surface_of(&value).len(),
                LEVELS * level + "<http://example.org/o>".len()
            );
        })
        .expect("the thread starts");
    }
}
