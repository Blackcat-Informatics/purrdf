// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Evaluating a rule set: lower, schedule, run on `purrdf-datalog`, read the result back.
//!
//! # Terms in the store
//!
//! The datalog store keys every term by a lexical surface. Every term that enters it —
//! a base triple's, a data block's, a guard's output — passes through one [`Codec`],
//! which renders it with [`Term`]'s own N-Triples-shaped `Display` and remembers the
//! term under that surface, so every surface the store can hand back decodes to exactly
//! the term that produced it. The evaluation store starts with the base triples and
//! grows with inferred triples ("The evaluation graph is the union of the base graph
//! and the inference graph"). Quad execution uses its default graph for that model
//! and a separate base-graph mirror when a rule reads the base alone. Triple execution
//! has no graph position: an explicit Base read selects the retained immutable store,
//! whose original dictionary IDs are shared with the growing evaluation store.
//!
//! Where the base is a frozen dataset, the store holds only the base triples a rule body
//! can read ([`Lowered::base_reads`](lower::Lowered::base_reads)), and the dataset
//! answers for the others ([`base`]).
//!
//! # The graph a SHACL rule reads
//!
//! A SHACL rule is executed by the SHACL machinery over a frozen view of the evaluation
//! graph as it stands — "During execution of a rule, the evaluation graph is used as the
//! active query graph" — built anew only when the model has changed since the last one,
//! so every rule of one concurrently executed group reads one view.
//!
//! A view is the base graph, shared and never copied, with the triples the evaluation
//! added as a delta over it: a small dataset frozen on its own and read together with
//! the base. Within a layer the evaluation graph only grows, so a new view is the last
//! one with the triples committed since added to its delta. The delta is rebuilt from
//! the store, every added triple put in its layer again, when a retraction rebuilt the
//! store and when a new triple is a reifier declaration or mentions a blank node (a
//! reifier declaration moves the earlier triples about its subject into its
//! annotations). By the rent-or-buy rule, once the deltas frozen over one base have
//! cost, in term bytes, as much as the store holds, the base and the delta are frozen
//! together into the base of the deltas that follow. Every view reads the same triples
//! a graph rebuilt whole would; only what an iteration pays for it changes — the size
//! of what the evaluation added, not of the graph.
//!
//! The delta keeps the term numbering of the base graph, where a graph rebuilt whole
//! numbers its terms again, and the solutions of a query follow that numbering. So the
//! base graph is shared only when every SHACL rule of the set answers by the graph as a
//! set of triples ([`rules::answers_by_set`]). A rule set with a rule that answers by
//! the order of its solutions — it mints blank nodes, whose labels count the solutions,
//! selects by `LIMIT`, `SAMPLE` or another order the triples do not fix, folds a `SUM`,
//! `AVG`, `MIN` or `MAX` in that order, or checks a shape in a node expression, whose
//! constraints can do any of these — or with a shape that finds its focus nodes by a
//! query, a node expression or a condition, reads a frozen copy of the base graph and
//! the added triples at each rebuild, with the delta over that copy.
//!
//! # Re-executing a shape rule
//!
//! A shape rule — one linked to a shape, executed once per focus node — is re-executed
//! each iteration only for the focus nodes whose answer can have changed since it was
//! last executed for them: the new ones, and those a triple the iteration before added
//! is ABOUT, as the rule's read set ([`super::reads`]) says. A focus node whose inputs
//! gained nothing would yield exactly the triples it yielded before, all of them already
//! in the graph, because the answer is a function of the focus node, the rule's constants
//! and the graph. A gained triple the rule reads for every focus node — one a join step
//! away from `$this`, a variable-predicate or zero-length pattern — re-executes every
//! focus node, and a rule whose answer is not repeatable (fresh blank nodes, `RAND()`,
//! `NOW()`, an order-dependent selection, a function the analysis does not read) is
//! executed for every focus node every iteration, exactly as the specification reads.
//!
//! When the rule has no condition and its shape's targets only grow with the graph
//! (`sh:targetClass`, `sh:targetSubjectsOf`, `sh:targetObjectsOf`, `sh:targetNode`, an
//! implicit class), the new focus nodes themselves are found from the gained triples
//! rather than by resolving the targets again. Every focus node draws its execution
//! number (the label prefix of the blank nodes it mints) whether it is re-executed or
//! not, so the labels of every rule's blank nodes are the same either way.
//!
//! The re-execution is proven against the specification's reading — every focus node,
//! every iteration, over a view rebuilt whole — by comparing the two on the rules corpus
//! and on randomised rule sets: the same inferred triples, blank-node labels included,
//! the same proof, or the same refusal. What changes is the cost. A shape rule minting
//! one focus node per iteration costs one execution per iteration rather than one per
//! focus node so far, so a divergent one is refused by a term limit (or, when its
//! terms grow longer every iteration, by the term-arena ceiling) within seconds, rather
//! than running into the join-step limit — or, with that raised, for minutes.

use purrdf_lex::allocation::{Memory, Resident, StorageError};
use std::cell::{Cell, OnceCell, RefCell};
use std::fmt::Write as _;
use std::rc::Rc;
use std::sync::Arc;

use ::purrdf_rdf::{DatasetView, FastMap, FastSet, MutableDataset, RdfDataset, RdfDatasetBuilder};
use purrdf_core::{TripleDataset, TripleDatasetBuilder, TripleRead};
use purrdf_datalog::guard::{GuardCall, GuardEvaluator, GuardSite};
use purrdf_datalog::schedule::{self, Layer, LayerHooks, Schedule};
use purrdf_datalog::seminaive::{BudgetResource, EvalError};
use purrdf_datalog::store::{Arity, RelationStore, ShapeFact, StoreShape, TermInterner};

/// The native statically shaped rule store; Base source role is outside its terms.
type RuleStore<const N: usize> = RelationStore<TermInterner, N>;
/// An emitted fact in the selected physical rule shape.
type RuleFact<const N: usize> = ShapeFact<N>;

use super::ir::{IrRuleBody, RuleSet, Scheduling};
use super::lower::{self, GuardImpl, LoweredPosition, LoweredTriple, RuleShape};
use super::reads::{ReadPattern, RuleReads};
use crate::data::ShaclData;
use crate::data_view::ShaclDatasetView;
use crate::model::{rdf, sh};
use crate::rules;
use crate::shapes::Shapes;
use crate::shapes::link::GrammarAdmittedShapes;
use crate::term::{NamedNode, Term, Triple, term_id_to_native};

mod base;
mod group;

/// The explanation of one inferred triple: the rule that derived it and the facts its
/// body matched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Explanation {
    /// The rule that derived the triple.
    rule: Term,
    /// The facts the rule's triple patterns matched, in authored body order. A SHACL rule
    /// evaluated as one producer over the whole evaluation graph has none: its
    /// explanation is the rule alone. A global SPARQL rule read as rule elements
    /// ([`super::sparql_rule`]) has its triple patterns' matches.
    premises: Vec<[Term; 3]>,
}

impl Explanation {
    /// The rule that derived the triple.
    #[must_use]
    pub fn rule(&self) -> &Term {
        &self.rule
    }

    /// The facts the rule's body matched, in authored body order.
    #[must_use]
    pub fn premises(&self) -> &[[Term; 3]] {
        &self.premises
    }
}

/// A completed rule-set evaluation.
#[derive(Debug)]
pub struct Inference<D = RdfDataset> {
    /// Effective supplied inputs captured before any query consumes them.
    coordinates: rules::RuleCoordinates,
    /// Original deterministic resource accounting from the completed evaluator.
    usage: purrdf_datalog::seminaive::BudgetReport,
    /// The base graph plus every inferred triple.
    dataset: Arc<D>,
    /// The inferred triples, in canonical order.
    inferred: Vec<[Term; 3]>,
    /// The derivation of every inferred triple a rule derived.
    explanations: FastMap<[Term; 3], Explanation>,
    /// The identity of the evaluated program and schedule.
    contract: String,
}

impl<D> Clone for Inference<D> {
    fn clone(&self) -> Self {
        Self {
            coordinates: self.coordinates.clone(),
            usage: self.usage,
            dataset: Arc::clone(&self.dataset),
            inferred: self.inferred.clone(),
            explanations: self.explanations.clone(),
            contract: self.contract.clone(),
        }
    }
}

impl<D> Inference<D> {
    /// Supplied controls, actual nested contexts and certified execution identities.
    /// The clause program's [`Self::contract_hash`] remains a separate identity.
    #[must_use]
    pub const fn coordinates(&self) -> &rules::RuleCoordinates {
        &self.coordinates
    }

    /// The complete original resource report of the successful run.
    #[must_use]
    pub fn usage(&self) -> &purrdf_datalog::seminaive::BudgetReport {
        &self.usage
    }

    /// One classification/publication pass for either inferred-only carrier.
    fn publish_inferred<B: rules::RuleFactSink>(
        &self,
        builder: B,
    ) -> Result<Arc<B::Dataset>, crate::error::ShapesError> {
        let reifiers = rules::reifier_subjects(self.inferred.iter());
        rules::publish_inference(builder, &self.inferred, &[], &reifiers)
    }

    /// The base graph plus every inferred triple.
    #[must_use]
    pub fn dataset(&self) -> &Arc<D> {
        &self.dataset
    }

    /// The inferred triples — "The new triples that are produced by a rules engine are
    /// called the inferred triples" — in canonical order.
    #[must_use]
    pub fn inferred(&self) -> &[[Term; 3]] {
        &self.inferred
    }

    /// Why `triple` was inferred: the rule that derived it and the facts its body
    /// matched — the datalog derivation of the triple, with every surface decoded — or
    /// `None` when `triple` is not an inferred triple a rule derived (a base triple, or a
    /// data-block triple).
    #[must_use]
    pub fn explain_conclusion(&self, triple: &[Term; 3]) -> Option<&Explanation> {
        self.explanations.get(triple)
    }

    /// The content identity of the evaluated clause program and its schedule
    /// (`purrdf_datalog::cache::scheduled_contract_hash`), as lowercase hex.
    #[must_use]
    pub fn contract_hash(&self) -> &str {
        &self.contract
    }

    /// The inferred triples as N-Triples 1.2, one `S P O .` line each, in the canonical
    /// order of [`Self::inferred`]. Blank nodes keep the labels the evaluation gave
    /// them, so the lines match [`Self::proof_text`] term for term.
    #[must_use]
    pub fn inferred_ntriples(&self) -> String {
        let mut out = String::new();
        for [s, p, o] in &self.inferred {
            let _ = writeln!(out, "{s} {p} {o} .");
        }
        out
    }

    /// The proof of every inferred triple, as deterministic line-oriented text.
    ///
    /// One block per inferred triple, in the canonical order of [`Self::inferred`]:
    ///
    /// ```text
    /// derived S P O .
    ///   rule R
    ///   premise S P O .
    /// ```
    ///
    /// `derived` names the conclusion in N-Triples 1.2 term syntax. `rule` names the rule
    /// that derived it ([`Explanation::rule`]), followed by one `premise` line per fact
    /// its body matched, in authored body order ([`Explanation::premises`]); a SHACL rule
    /// executed as one producer over the whole evaluation graph lists none. A
    /// triple no rule derived — a SPARQL 1.2 RL data-block triple — carries the single
    /// line `  data-block` instead. Every line ends in `\n`; nothing depends on hash
    /// order, so the text is a pure function of the evaluation.
    #[must_use]
    pub fn proof_text(&self) -> String {
        let mut out = String::new();
        for triple in &self.inferred {
            let [s, p, o] = triple;
            let _ = writeln!(out, "derived {s} {p} {o} .");
            match self.explanations.get(triple) {
                Some(explanation) => {
                    let _ = writeln!(out, "  rule {}", explanation.rule);
                    for [s, p, o] in &explanation.premises {
                        let _ = writeln!(out, "  premise {s} {p} {o} .");
                    }
                }
                None => out.push_str("  data-block\n"),
            }
        }
        out
    }
}

/// Declare the same inferred-only operation with each concrete carrier's return type.
macro_rules! inference_dataset {
    ($carrier:ty, $builder:ty) => {
        impl Inference<$carrier> {
            /// The inference graph alone — the inferred triples, WITHOUT the base graph
            /// [`Self::dataset`] carries — as a dataset. A `r rdf:reifies <<( s p o )>>`
            /// triple is a reifier declaration and a triple whose subject is such a reifier
            /// its annotation, exactly as a parsed graph classifies them.
            ///
            /// # Errors
            ///
            /// An internal-invariant breach: an inferred triple with a non-IRI predicate,
            /// which the evaluation refuses before it returns.
            pub fn inferred_dataset(&self) -> Result<Arc<$carrier>, crate::error::ShapesError> {
                self.publish_inferred(<$builder>::default())
            }
        }
    };
}
inference_dataset!(RdfDataset, RdfDatasetBuilder);
inference_dataset!(TripleDataset, TripleDatasetBuilder);

/// Evaluate `set` over `data`. `shapes` supplies the shapes graph a SHACL rule reads and
/// the expected derived triples; `options` supplies the term-generating round limit and
/// whether to add `sh:sourceRule` reifiers (its processor and rule-set selections concern
/// only how a SHACL shapes graph is lowered to `set`, and are not read here).
///
/// # Errors
///
/// An ill-formed element rule, a rule set that is not stratifiable, a guard or producer
/// that fails, a rule-evaluation limit passed (naming the host's knob that raises it), or
/// the fixed term-arena ceiling passed — each named by the rule it concerns.
/// Refuses an incompatible retained SHACL model before any rule runs.
pub fn evaluate(
    set: &RuleSet<'_>,
    data: &ShaclData,
    shapes: &Shapes,
    options: &rules::RuleOptions,
) -> Result<Inference, rules::RulesError> {
    evaluate_with(set, data, shapes, options, Reexecution::Incremental, None)
}

/// How an iterating shape rule is re-executed ([module docs](self), "Re-executing a
/// shape rule").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reexecution {
    /// For the focus nodes that are new, or for every focus node once the graph gained a
    /// triple the rule reads — the production evaluation.
    Incremental,
    /// For every focus node, every iteration, over a graph rebuilt from the whole store
    /// whenever it grew — the SHACL execution read literally, which the incremental one
    /// is proven equal to.
    Full,
}

/// [`evaluate`], re-executing shape rules as `reexecution` says.
pub(crate) fn evaluate_with(
    set: &RuleSet<'_>,
    data: &ShaclData,
    shapes: &Shapes,
    options: &rules::RuleOptions,
    reexecution: Reexecution,
    stop: Option<&dyn purrdf_core::StopSignal>,
) -> Result<Inference, rules::RulesError> {
    let admitted = GrammarAdmittedShapes::admit(shapes).map_err(rules::RulesError::Shapes)?;
    crate::profile::Request::run_rules(shapes, || {
        match evaluate_from::<RdfDataset>(set, data, admitted, options, reexecution, stop, None) {
            // Give dated query and resource errors the original rule coordinates.
            Err(rules::RulesError::Execution(execution)) => {
                Err(crate::error::ShapesError::RuleExecution(execution).into())
            }
            Err(rules::RulesError::Shapes(error)) => Err(error.into()),
            result => Ok(result),
        }
    })
    .map_err(|error| match error.into_shapes() {
        crate::error::ShapesError::RuleExecution(execution) => {
            rules::RulesError::Execution(execution)
        }
        error => rules::RulesError::Shapes(error),
    })?
}

/// The prepared data supplies the growing default graph. A raw original, when
/// retained by the caller, is independent of that projection. The carrier `D` says
/// how the base graph and the inferred triples are published together.
pub(crate) fn evaluate_from<D: rules::Entailed>(
    set: &RuleSet<'_>,
    data: &ShaclData,
    admitted: GrammarAdmittedShapes<'_>,
    options: &rules::RuleOptions,
    reexecution: Reexecution,
    stop: Option<&dyn purrdf_core::StopSignal>,
    original: Option<&RdfDataset>,
) -> Result<Inference<D>, rules::RulesError> {
    evaluate_shape::<4, D, _, _>(set, admitted, options, reexecution, stop, || {
        let base = data.core_arc()?;
        Ok(PreparedRuleSource {
            data: Some(data),
            base: Some(Arc::clone(&base)),
            original: Some(original.map_or_else(
                || rules::OriginalRuleBase::View(data.core_view()),
                rules::OriginalRuleBase::Dataset,
            )),
            load: move |sink: Option<&mut BaseSink<'_>>| -> Result<_, rules::RulesError> {
                if let Some(sink) = sink {
                    for triple in base_triples(&base) {
                        sink(triple)?;
                    }
                }
                Ok(
                    move |inferred: &[[Term; 3]],
                          sources: &[[Term; 3]],
                          reifiers: &FastSet<Term>| {
                        D::entail(&base, inferred, sources, reifiers)
                    },
                )
            },
        })
    })
}

/// The base default-graph triples as owned terms — the RDF 1.2 statement layer
/// included, as `r rdf:reifies <<( s p o )>>` and annotation rows — in the dataset's
/// order, one at a time.
fn base_triples(base: &RdfDataset) -> impl Iterator<Item = [Term; 3]> + '_ {
    base::rows(base).map(|quad| [quad.s, quad.p, quad.o].map(|id| term_id_to_native(base, id)))
}

/// Evaluate a checked parsed RL program directly over its graph-free read owner.
///
/// Parsed RL documents contain Elements, never SHACL Producer guards or expected
/// predicates. Their expression guards use the existing empty expression context.
pub(crate) fn evaluate_triples(
    set: &RuleSet<'_>,
    base: &TripleRead<'_>,
    options: &rules::RuleOptions,
    stop: Option<&dyn purrdf_core::StopSignal>,
) -> Result<Inference<TripleDataset>, rules::RulesError> {
    let shapes = Shapes::default();
    let admitted = GrammarAdmittedShapes::admit(&shapes).map_err(rules::RulesError::Shapes)?;
    evaluate_shape::<3, TripleDataset, _, _>(
        set,
        admitted,
        options,
        Reexecution::Incremental,
        stop,
        || {
            Ok(PreparedRuleSource {
                data: None,
                base: None,
                original: None,
                load: move |mut sink: Option<&mut BaseSink<'_>>| -> Result<_, rules::RulesError> {
                    let mut builder = TripleDatasetBuilder::default();
                    let rows = base
                        .quads()
                        .map(|row| (rules::RuleRow::Triple, row))
                        .chain(
                            base.reifier_quads()
                                .map(|row| (rules::RuleRow::Reifier, row)),
                        )
                        .chain(
                            base.annotation_quads()
                                .map(|row| (rules::RuleRow::Annotation, row)),
                        );
                    for (role, row) in rows {
                        let convert = |id| {
                            crate::term::try_term_id_to_native(base, id).map_err(|error| {
                                crate::error::ShapesError::from(purrdf_core::RdfDiagnostic::from(
                                    error,
                                ))
                            })
                        };
                        let triple = [convert(row.s)?, convert(row.p)?, convert(row.o)?];
                        rules::push_rule_row(&mut builder, &triple, role)?;
                        if let Some(sink) = &mut sink {
                            sink(triple)?;
                        }
                    }
                    Ok(
                        move |inferred: &[[Term; 3]],
                              sources: &[[Term; 3]],
                              reifiers: &FastSet<Term>| {
                            rules::publish_inference(builder, inferred, sources, reifiers)
                        },
                    )
                },
            })
        },
    )
}

/// Where the load of a rule source hands each base triple.
type BaseSink<'s> = dyn FnMut([Term; 3]) -> Result<(), crate::error::ShapesError> + 's;

/// Input and publication owners prepared only after rule/program validation.
struct PreparedRuleSource<'a, L> {
    data: Option<&'a ShaclData>,
    base: Option<Arc<RdfDataset>>,
    original: Option<rules::OriginalRuleBase<'a>>,
    /// Hands every base triple to the sink, where there is one, in the source's order
    /// and one at a time, and returns the publication of the result.
    load: L,
}

/// Evaluate the selected physical carrier through the same rule and guard engine.
fn evaluate_shape<'a, const N: usize, D, L, F>(
    set: &RuleSet<'_>,
    admitted: GrammarAdmittedShapes<'_>,
    options: &rules::RuleOptions,
    reexecution: Reexecution,
    stop: Option<&dyn purrdf_core::StopSignal>,
    prepare: impl FnOnce() -> Result<PreparedRuleSource<'a, L>, rules::RulesError>,
) -> Result<Inference<D>, rules::RulesError>
where
    Arity<N>: RuleShape<N>,
    L: FnOnce(Option<&mut BaseSink<'_>>) -> Result<F, rules::RulesError>,
    F: FnOnce(
        &[[Term; 3]],
        &[[Term; 3]],
        &FastSet<Term>,
    ) -> Result<Arc<D>, crate::error::ShapesError>,
{
    let shapes = admitted.shapes();
    let _coordinates = options.coordinate_scope();
    let mut coordinates = crate::sparql::coordinates::snapshot();
    let recording = crate::sparql::coordinates::RecordingScope::enter();
    let coordinate_failure = |error| {
        let failure = match purrdf_lex::allocation::Shared::try_new(error) {
            Ok(cause) => crate::error::ShapesError::Processor(
                crate::error::ProcessorFailure::RuleCoordinates { cause },
            ),
            Err(cause) => crate::error::ShapesError::Processor(
                crate::error::ProcessorFailure::RuleCoordinateStorage(cause),
            ),
        };
        rules::RulesError::Shapes(failure)
    };
    let outcome = (|| {
        let dataset_law = options.dataset_law_for(shapes);
        let program_identity = super::identity::program(set, shapes, dataset_law)?;
        coordinates.program = Some(program_identity);
        recording
            .bind_implementation(program_identity)
            .map_err(coordinate_failure)?;
        let source_rules = options.source_rules();
        coordinates.source_rules = source_rules;
        let governors = options
            .eval_options()
            .with_derivation_mode(purrdf_datalog::seminaive::DerivationMode::Record);
        for rule in &set.rules {
            if let IrRuleBody::Elements(element_rule) = &rule.body {
                element_rule.check_well_formed().map_err(|cause| {
                    rules::RulesError::WellFormedness(cause.in_rule(rule.id.clone()))
                })?;
            }
        }
        let empty = empty_data()?;
        let now = if lower::uses_now(set) {
            Some(capture_now(&empty)?)
        } else {
            None
        };
        let lowered = lower::lower::<N>(set, now.as_ref())?;
        let base_reads = lowered
            .base_reads()
            .map_err(crate::error::ShapesError::Storage)?;
        let schedule = match set.scheduling {
            Scheduling::Declared => declared_schedule(set),
            Scheduling::Stratified => {
                super::depend::stratify(set).map_err(|e| schedule_failure(e, set))?
            }
        };
        let expectations: Vec<Vec<String>> = schedule
            .layers()
            .iter()
            .map(|layer| {
                let mut predicates: Vec<String> = layer
                    .once()
                    .iter()
                    .chain(layer.iterating())
                    .flatten()
                    .flat_map(|&index| set.rules[index].expected_predicates.iter())
                    .map(|p| p.as_str().to_owned())
                    .collect();
                predicates.sort();
                predicates.dedup();
                predicates
            })
            .collect();
        let program = match options.never_derive_declarations() {
            Some(declarations) => schedule::compile_scheduled_with_declarations(
                lowered.clauses,
                schedule,
                declarations,
            ),
            None => schedule::compile_scheduled(lowered.clauses, schedule),
        }
        .map_err(|e| schedule_failure(e, set))?;
        coordinates.contract = Some(purrdf_hash::hex::Digest32::from(
            *program.contract_hash(&governors).digest(),
        ));

        let PreparedRuleSource {
            data,
            base,
            original,
            load,
        } = prepare()?;

        let shapes_graph_iri = data
            .and_then(ShaclData::shapes_graph_iri)
            .map(ToOwned::to_owned)
            .or_else(|| shapes.shapes_graph.clone());
        if let Some(iri) = dataset_law.base_graph_iri() {
            if shapes_graph_iri.as_deref() == Some(iri) {
                return Err(rules::RulesError::Shapes(
                    crate::error::ShapesError::reserved_base_graph("shapes", iri),
                ));
            }
            if let Some(original) = original {
                original.check_name(dataset_law)?;
            }
        }
        let shapes_graph_iri = shapes_graph_iri.filter(|_| shapes.shapes_dataset.quad_count() > 0);
        // Every constant a clause mentions enters the store through its head or a probe, so
        // each is registered with the codec first.
        let codec = Codec::default();
        for rule in &set.rules {
            if let IrRuleBody::Elements(element_rule) = &rule.body {
                register_constants(&codec, element_rule)
                    .map_err(crate::error::ShapesError::Storage)?;
            }
        }
        let mut labels = LabelPrefixes::default();
        let mut base_reifies: FastMap<Term, bool> = FastMap::default();
        // The base rows no body can read stay in the frozen base graph, which answers for
        // them. A parsed RL program has no frozen base graph: its load consumes the rows
        // as it publishes them, so its store holds them all.
        let partial = match (&base, &base_reads) {
            (Some(base), Some(reads)) => base::selection(base, reads)
                .map_err(crate::error::ShapesError::Storage)?
                .map(|selection| (base, selection)),
            _ => None,
        };
        let (mut edb, finish) = if let Some((base, selection)) = partial {
            let edb = base::load::<N>(
                base,
                &selection,
                &set.data,
                &codec,
                &mut labels,
                &mut base_reifies,
            )?;
            (edb, load(None)?)
        } else {
            // The base graph enters the store one triple at a time: no second copy of it
            // is held, only what the store and the codec keep of each term.
            let mut edb = RuleStore::<N>::with_dictionary(TermInterner::default());
            let finish = load(Some(&mut |triple: [Term; 3]| {
                for term in &triple {
                    labels.see(term);
                }
                let [s, p, o] = codec
                    .triple(&triple)
                    .map_err(crate::error::ShapesError::Storage)?;
                edb.insert_row(Arity::<N>::surface_row([
                    s.as_str(),
                    p.as_str(),
                    o.as_str(),
                ]))
                .map_err(crate::error::ShapesError::from)?;
                if lowered.uses_base {
                    Arity::<N>::seed_base(&mut edb, [&s, &p, &o])
                        .map_err(crate::error::ShapesError::from)?;
                }
                let [subject, predicate, object] = triple;
                if matches!(&predicate, Term::NamedNode(p) if p.as_str() == rdf::REIFIES) {
                    *base_reifies.entry(subject).or_insert(false) |=
                        matches!(object, Term::Triple(_));
                }
                Ok(())
            }))?;
            (edb, finish)
        };
        if lowered.uses_base {
            edb = Arity::<N>::capture_base(edb).map_err(crate::error::ShapesError::from)?;
        }
        let base_rows = edb.row_slots();
        // Every label this evaluation mints — a head blank node, a blank node an assignment
        // computes, a data block's blank node standardized apart from the base graph ("rdf
        // merge") — starts with a prefix no base-graph or data-block label starts with.
        for term in set.data.iter().flatten() {
            labels.see(term);
        }
        let mint_prefix = labels.unused();
        let mut engine = Engine::<N> {
            shape: std::marker::PhantomData,
            codec,
            guards: lowered.guards,
            callback_failure: Cell::default(),
            base,
            original,
            sparql_base: OnceCell::new(),
            by_set: OnceCell::new(),
            base_rows,
            base_reifies,
            shapes: admitted,
            class_supplement: crate::engine::request_subclasses(shapes),
            shapes_graph_iri,
            dataset_law,
            empty,
            view: RefCell::new(None),
            generation: Cell::new(0),
            mints: Cell::new(0),
            mint_prefix,
            expectations,
            reexecution,
            records: RefCell::new(FastMap::default()),
        };
        for triple in &set.data {
            let triple = triple
                .each_ref()
                .map(|term| data_block_term(term, &engine.mint_prefix));
            let [s, p, o] = engine
                .codec
                .triple(&triple)
                .map_err(crate::error::ShapesError::Storage)?;
            edb.insert_row(Arity::<N>::surface_row([
                s.as_str(),
                p.as_str(),
                o.as_str(),
            ]))
            .map_err(crate::error::ShapesError::from)?;
        }

        let evaluation = schedule::evaluate_scheduled(
            &program,
            edb,
            &engine,
            &mut Hooks { engine: &engine },
            &governors,
            stop,
        )
        .map_err(|e| {
            engine.callback_failure.take().map_or_else(
                || refusal(e, set, options.limit_knobs()),
                rules::RulesError::Shapes,
            )
        })?;
        let usage = evaluation.budget();
        check_stop(stop, &usage)?;

        // The inference graph: every default-graph fact that is not a base triple.
        let mut inferred = engine.added_facts(evaluation.facts())?;
        inferred.sort_by_cached_key(|triple| triple.each_ref().map(ToString::to_string));

        let mut explanations: FastMap<[Term; 3], Explanation> = FastMap::default();
        for derivation in evaluation
            .derivations()
            .expect("SHACL rules requested derivation recording")
        {
            check_stop(stop, &usage)?;
            if !Arity::<N>::is_output(derivation.fact()) {
                continue;
            }
            let triple = engine.decode_fact(derivation.fact())?;
            let premises = derivation
                .sources()
                .iter()
                .map(|fact| engine.decode_fact(fact))
                .collect::<Result<Vec<_>, _>>()?;
            explanations.entry(triple).or_insert_with(|| Explanation {
                rule: set.rules[derivation.rule()].id.clone(),
                premises,
            });
        }

        // SPARQL 1.2 RL: "An inference graph is an RDF Graph". A head instantiated with a
        // literal subject or a non-IRI predicate, or a data-block triple spelled that way
        // (the data-block grammar admits "symmetric" literal subjects), is not an RDF triple,
        // and is refused by name rather than dropped from the graph.
        for triple in &inferred {
            check_stop(stop, &usage)?;
            if let Err(why) = rdf_triple_check(triple) {
                let origin = match explanations.get(triple) {
                    Some(explanation) => Origin::Rule(
                        explanation
                            .rule
                            .try_clone()
                            .map_err(crate::error::ShapesError::Storage)?,
                    ),
                    None => Origin::Data,
                };
                return Err(InvalidTriple::refusal(origin, triple, why).into());
            }
        }

        let mut sources: Vec<[Term; 3]> = Vec::new();
        if source_rules {
            for (index, triple) in inferred.iter().enumerate() {
                check_stop(stop, &usage)?;
                let Some(explanation) = explanations.get(triple) else {
                    continue;
                };
                let reifier = Term::blank(format!("s-x{index}_rule"));
                let [s, p, o] = triple.clone();
                let Term::NamedNode(predicate) = p else {
                    continue;
                };
                sources.push([
                    reifier.clone(),
                    Term::NamedNode(NamedNode::from(rdf::REIFIES)),
                    Term::Triple(Box::new(Triple {
                        subject: s,
                        predicate,
                        object: o,
                    })),
                ]);
                sources.push([
                    reifier,
                    Term::NamedNode(NamedNode::from(sh::SOURCE_RULE)),
                    explanation.rule.clone(),
                ]);
            }
        }
        // The reifiers of the whole graph: the base graph's and the inference graph's.
        let mut reifiers = rules::reifier_subjects(inferred.iter().chain(&sources));
        reifiers.extend(
            std::mem::take(&mut engine.base_reifies)
                .into_iter()
                .filter_map(|(reifier, quoted)| quoted.then_some(reifier)),
        );
        check_stop(stop, &usage)?;
        let dataset = finish(&inferred, &sources, &reifiers)?;
        check_stop(stop, &usage)?;
        Ok(Inference {
            coordinates: coordinates.clone(),
            usage,
            dataset,
            inferred,
            explanations,
            contract: program.contract_hash(&governors).to_hex(),
        })
    })();
    let coordinates = recording.finish(coordinates).map_err(coordinate_failure)?;
    outcome
        .map(|mut inference| {
            inference.coordinates = coordinates.clone();
            inference
        })
        .map_err(|cause| {
            let mut resident = Resident;
            let mut memory = Memory::new(&mut resident);
            memory
                .boxed(cause)
                .and_then(|cause| memory.boxed(rules::RuleExecutionError { cause, coordinates }))
                .map_or_else(
                    |error| crate::error::ShapesError::Storage(error).into(),
                    rules::RulesError::Execution,
                )
        })
}

fn stopped(error: EvalError) -> rules::RulesError {
    Memory::new(&mut Resident).boxed(error).map_or_else(
        |error| crate::error::ShapesError::Storage(error).into(),
        |cause| rules::RulesError::Stopped { cause },
    )
}

/// Keep publication cancellation on the same native stopped-error path.
fn check_stop(
    stop: Option<&dyn purrdf_core::StopSignal>,
    usage: &purrdf_datalog::seminaive::BudgetReport,
) -> Result<(), rules::RulesError> {
    if purrdf_core::governor::is_stopped(stop) {
        return Err(stopped(EvalError::Stopped { report: *usage }));
    }
    Ok(())
}

/// The schedule SHACL 1.2 Inference Rules declares: one layer per distinct `sh:layer`
/// value, ascending; in each, one run-once group per distinct `sh:order` value of its
/// run-once rules, ascending, then one iterating group per distinct `sh:order` value of
/// the rest. A group's rules are listed in rule-node order.
fn declared_schedule(set: &RuleSet<'_>) -> Schedule {
    let mut layers: Vec<(f64, Vec<usize>)> = Vec::new();
    for (index, rule) in set.rules.iter().enumerate() {
        let layer = rule.schedule.layer.value();
        match layers
            .iter_mut()
            .find(|(value, _)| value.total_cmp(&layer).is_eq())
        {
            Some((_, members)) => members.push(index),
            None => layers.push((layer, vec![index])),
        }
    }
    layers.sort_by(|(a, _), (b, _)| a.total_cmp(b));
    let groups = |members: &[usize], run_once: bool| -> Vec<Vec<usize>> {
        let mut groups: Vec<(f64, Vec<usize>)> = Vec::new();
        for &index in members {
            let rule = &set.rules[index];
            if rule.schedule.run_once != run_once {
                continue;
            }
            let order = rule.schedule.order.value();
            match groups
                .iter_mut()
                .find(|(value, _)| value.total_cmp(&order).is_eq())
            {
                Some((_, group)) => group.push(index),
                None => groups.push((order, vec![index])),
            }
        }
        groups.sort_by(|(a, _), (b, _)| a.total_cmp(b));
        groups
            .into_iter()
            .map(|(_, mut group)| {
                group.sort_by_cached_key(|&index| set.rules[index].id.to_string());
                group
            })
            .collect()
    };
    Schedule::new(
        layers
            .iter()
            .map(|(_, members)| Layer::new(groups(members, true), groups(members, false)))
            .collect(),
    )
}

/// Register every constant term of `rule` — in its head, its patterns and its negation
/// elements, triple terms included — with `codec`.
fn register_constants(codec: &Codec, rule: &super::ir::ElementRule) -> Result<(), StorageError> {
    fn position(codec: &Codec, term: &super::ir::PatternTerm) -> Result<(), StorageError> {
        match term {
            super::ir::PatternTerm::Term(term) => {
                codec.surface(term)?;
            }
            super::ir::PatternTerm::Triple(inner) => pattern(codec, inner)?,
            super::ir::PatternTerm::Variable(_) | super::ir::PatternTerm::BlankNode(_) => {}
        }
        Ok(())
    }
    fn pattern(codec: &Codec, triple: &super::ir::TriplePattern) -> Result<(), StorageError> {
        for term in triple.positions() {
            position(codec, term)?;
        }
        Ok(())
    }
    fn elements(codec: &Codec, sequence: &[super::ir::Element]) -> Result<(), StorageError> {
        for element in sequence {
            match element {
                super::ir::Element::Pattern(triple) => pattern(codec, triple)?,
                super::ir::Element::Group(group) => elements(codec, &group.pattern)?,
                super::ir::Element::Negation {
                    elements: inner, ..
                } => elements(codec, inner)?,
                super::ir::Element::Filter(_) | super::ir::Element::Assign { .. } => {}
            }
        }
        Ok(())
    }
    for template in &rule.head {
        pattern(codec, template)?;
    }
    elements(codec, &rule.body)
}

/// An evaluation refusal: a passed rule-evaluation limit naming its rules (for a term
/// limit) and the host's knob, or the described error.
fn refusal(error: EvalError, set: &RuleSet<'_>, knobs: &rules::LimitKnobs) -> rules::RulesError {
    match &error {
        EvalError::Stopped { .. } => stopped(error),
        EvalError::Storage(error) => crate::error::ShapesError::Storage(*error).into(),
        EvalError::BudgetExhausted {
            resource: resource @ (BudgetResource::StoredFacts | BudgetResource::JoinSteps),
            report,
        } => rules::RulesError::limit_exceeded(
            if *resource == BudgetResource::StoredFacts {
                rules::RuleLimit::StoredFacts
            } else {
                rules::RuleLimit::JoinSteps
            },
            Vec::new(),
            *report,
            knobs,
        ),
        EvalError::TermLimitExceeded {
            resource,
            rules: indices,
            report,
        } => rules::RulesError::limit_exceeded(
            match resource {
                BudgetResource::GeneratedTerms => rules::RuleLimit::GeneratedTerms,
                _ => rules::RuleLimit::TermGeneratingRounds,
            },
            indices
                .iter()
                .map(|&index| {
                    let name = set.rules.get(index).map_or_else(
                        || format!("rule {index}"),
                        |rule| format!("rule {}", rule.id),
                    );
                    (index, name)
                })
                .collect(),
            *report,
            knobs,
        ),
        _ => schedule_failure(error, set),
    }
}

fn schedule_failure(error: EvalError, set: &RuleSet<'_>) -> rules::RulesError {
    match Memory::new(&mut Resident).boxed(error) {
        Ok(cause) => rules::RulesError::Schedule {
            detail: describe(&cause, set),
            cause,
        },
        Err(error) => crate::error::ShapesError::Storage(error).into(),
    }
}

/// An evaluation error, with rule indices named by the rules they index.
fn describe(error: &EvalError, set: &RuleSet<'_>) -> String {
    let name = |index: usize| {
        set.rules.get(index).map_or_else(
            || format!("rule {index}"),
            |rule| format!("rule {}", rule.id),
        )
    };
    match error {
        EvalError::NonStratifiableRules {
            rule,
            depends_on,
            cycle,
        } => {
            let path: Vec<String> = cycle.iter().map(|&index| name(index)).collect();
            format!(
                "the rule set is not stratifiable: {} depends on {} through negation, grouping or a \
                 run-once rule, inside the cycle {} -> {} (SPARQL 1.2 RL: \"there is no \
                 recursive dependency involving a closed dependency\")",
                name(*rule),
                name(*depends_on),
                path.join(" -> "),
                name(*rule)
            )
        }
        EvalError::BudgetExhausted {
            resource: BudgetResource::TermArenaBytes,
            report,
        } => format!(
            "SHACL rules did not complete: {}",
            purrdf_datalog::seminaive::render_budget_refusal(
                BudgetResource::TermArenaBytes,
                *report,
                "reduce retained term sizes in the input or rules",
            )
        ),
        EvalError::Guard {
            rule,
            guard,
            message,
            ..
        } => format!(
            "{} failed during execution ({guard}): {message}",
            name(*rule)
        ),
        other => format!("SHACL rules did not complete: {other}"),
    }
}

/// An empty evaluation dataset, the one a pure expression is evaluated over.
fn empty_data() -> Result<ShaclData, crate::error::ShapesError> {
    let empty = RdfDatasetBuilder::new()
        .freeze()
        .map_err(|error| match error.storage_error() {
            Some(storage) => crate::error::ShapesError::Storage(storage),
            None => crate::error::ShapesError::Processor(crate::error::ProcessorFailure::Query {
                cause: Arc::new(error),
            }),
        })?;
    Ok(ShaclData::new(Arc::clone(&empty), empty, None))
}

/// The one point in time `NOW()` denotes throughout this evaluation.
fn capture_now(
    empty: &ShaclData,
) -> Result<purrdf_sparql_algebra::Literal, crate::error::ShapesError> {
    let now = crate::sparql::eval_scalar_query_view(
        empty.sparql_view(),
        "SELECT (NOW() AS ?result) WHERE {}",
        &[],
    )?;
    let Some(Term::Literal(now)) = now else {
        return Err("NOW() did not evaluate to a literal".into());
    };
    let datatype =
        purrdf_sparql_algebra::NamedNode::new(now.datatype_str()).map_err(|cause| match cause {
            purrdf_sparql_algebra::ParseError::Storage(storage) => {
                crate::error::ShapesError::Storage(storage)
            }
            other => Memory::new(&mut Resident).boxed(other).map_or_else(
                crate::error::ShapesError::Storage,
                |cause| {
                    crate::error::ShapesError::Processor(
                        crate::error::ProcessorFailure::NowDatatype(cause),
                    )
                },
            ),
        })?;
    Ok(purrdf_sparql_algebra::Literal::new_typed(
        now.value(),
        datatype,
    ))
}

/// Surface ↔ term, for every term that enters the store. See the [module docs](self).
#[derive(Debug, Default)]
struct Codec {
    /// Every term, by its surface.
    terms: RefCell<FastMap<String, Term>>,
}

impl Codec {
    /// The surface of `term`, remembering the term under it.
    fn surface(&self, term: &Term) -> Result<String, StorageError> {
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        let surface = term.try_spelling()?;
        let mut terms = self.terms.borrow_mut();
        if !terms.contains_key(&surface) {
            terms
                .try_reserve(1)
                .map_err(|_| StorageError::AllocationFailed)?;
            terms.insert(memory.string(&surface)?, term.try_clone()?);
        }
        Ok(surface)
    }

    fn triple(&self, [s, p, o]: &[Term; 3]) -> Result<[String; 3], StorageError> {
        Ok([self.surface(s)?, self.surface(p)?, self.surface(o)?])
    }

    fn try_term(&self, surface: &str) -> Result<Term, purrdf_datalog::guard::CallbackError> {
        Ok(self
            .terms
            .borrow()
            .get(surface)
            .ok_or_else(|| {
                format!("internal error: the rules engine's store holds an unknown term {surface}")
            })?
            .try_clone()?)
    }

    /// The term a store surface denotes.
    fn term(&self, surface: &str) -> Result<Term, String> {
        self.terms.borrow().get(surface).cloned().ok_or_else(|| {
            format!("internal error: the rules engine's store holds an unknown term {surface}")
        })
    }
}

/// The evaluation graph as the SHACL rules read it: a frozen base with the triples
/// added to it as a delta over it ([`Engine::view`]).
struct LiveView {
    /// The store generation the view was built at.
    generation: u64,
    /// The retained append boundary the view reflects, including vacant slots.
    rows: u64,
    /// The surface bytes of the triples in the delta.
    delta_bytes: usize,
    /// The surface bytes of every delta frozen over this view's base.
    spent: usize,
    /// The Core graph: the base plus the delta.
    core: MutableDataset,
    /// The SPARQL dataset including any named shapes or base graph; `None` when
    /// it is the same as the Core graph.
    sparql: Option<MutableDataset>,
    /// The view as SHACL data.
    data: Rc<ShaclData>,
}

impl LiveView {
    /// A view with no delta over the frozen `core` and `sparql` datasets.
    fn frozen<const N: usize>(
        generation: u64,
        rows: u64,
        core: Arc<RdfDataset>,
        sparql: Arc<RdfDataset>,
        engine: &Engine<'_, '_, N>,
    ) -> Result<Self, crate::error::ShapesError>
    where
        Arity<N>: RuleShape<N>,
    {
        let shared = Arc::ptr_eq(&core, &sparql);
        let data = ShaclData::new(
            Arc::clone(&core),
            Arc::clone(&sparql),
            engine.shapes_graph_iri.clone(),
        );
        let data = Rc::new(
            engine
                .class_supplement
                .as_deref()
                .map(|supplement| supplement.apply(&data, rules::overlay_limits()))
                .transpose()?
                .unwrap_or(data),
        );
        Ok(Self {
            generation,
            rows,
            delta_bytes: 0,
            spent: 0,
            core: MutableDataset::new(core),
            sparql: (!shared).then(|| MutableDataset::new(sparql)),
            data,
        })
    }
}

/// The store term bytes below which [`Engine::view`] never folds a delta into its base
/// on account of the delta's cost: a small delta is cheap to freeze again.
const FOLD_FLOOR_BYTES: usize = 1 << 16;

/// The surface bytes of `term`, the unit a view extension and a fold are costed in.
fn term_bytes(term: &Term) -> usize {
    match term {
        Term::NamedNode(node) => node.as_str().len(),
        Term::BlankNode(label) => label.len(),
        Term::Literal(literal) => literal.value().len() + literal.datatype_str().len(),
        Term::Triple(inner) => {
            term_bytes(&inner.subject) + inner.predicate.as_str().len() + term_bytes(&inner.object)
        }
    }
}

/// The evaluation state the guard evaluator and the layer hooks share.
struct Engine<'r, 'a, const N: usize> {
    /// Compile-time physical rule carrier.
    shape: std::marker::PhantomData<Arity<N>>,
    /// Surface ↔ term.
    codec: Codec,
    /// How every guard is evaluated.
    guards: FastMap<(usize, GuardSite), GuardImpl<'r, 'a>>,
    /// Original domain failure of the synchronous guard or layer hook which
    /// aborted this invocation of the Datalog scheduler.
    callback_failure: Cell<Option<crate::error::ShapesError>>,
    /// The initial Core graph.
    base: Option<Arc<RdfDataset>>,
    /// The raw input before projection, when the caller supplied one.
    original: Option<rules::OriginalRuleBase<'a>>,
    /// The base of the SPARQL dataset a rule queries: the initial Core graph, with the
    /// shapes graph and the original base graph as named graphs where the rules see
    /// them. Built on the first view and shared by every later one; it is the initial
    /// Core graph itself when the rules see neither.
    sparql_base: OnceCell<Arc<RdfDataset>>,
    /// Whether every SHACL rule of the set answers by the evaluation graph as a set of
    /// triples ([`rules::answers_by_set`]), decided at the first view: such a rule set
    /// reads the base graph with a delta over it, any other one a frozen copy.
    by_set: OnceCell<bool>,
    /// The append boundary of the base graph in the store: every row below it is a base
    /// triple or its mirror. No base row is ever retracted, and the store takes no base
    /// triple it does not hold for a new one, so every live row from it on was added by
    /// the evaluation.
    base_rows: u64,
    /// Every subject of a base `rdf:reifies` triple, with whether one of those triples
    /// has a triple term as its object and so declares the subject a reifier.
    base_reifies: FastMap<Term, bool>,
    /// The shapes.
    shapes: GrammarAdmittedShapes<'a>,
    /// Immutable shapes configuration reused across every actual rule snapshot.
    class_supplement: Option<Box<crate::data::ClassSupplement>>,
    /// The shapes graph IRI a SPARQL rule sees as `$shapesGraph`.
    shapes_graph_iri: Option<String>,
    /// The law for constructing the rule query dataset.
    dataset_law: rules::RuleDatasetLaw,
    /// The empty dataset a pure expression is evaluated over.
    empty: ShaclData,
    /// The evaluation-graph view last built.
    view: RefCell<Option<LiveView>>,
    /// Bumped whenever the store is rebuilt by a retraction.
    generation: Cell<u64>,
    /// Executions numbered so far, for blank-node minting.
    mints: Cell<u64>,
    /// The label prefix of every blank node an element rule mints (see
    /// [`LabelPrefixes::unused`]).
    mint_prefix: String,
    /// The expected predicates of each layer.
    expectations: Vec<Vec<String>>,
    /// How an iterating shape rule is re-executed.
    reexecution: Reexecution,
    /// Per shape-rule producer (by rule index), what its re-execution is decided by.
    /// `None` for a volatile rule, which keeps no record.
    records: RefCell<FastMap<usize, Option<ProducerRecord>>>,
}

/// What one shape rule's next execution is decided by: its read set, the store it last
/// ran against, and the focus nodes it ran for since.
struct ProducerRecord {
    /// The rule's read set ([`super::reads`]), plus every `r rdf:reifies t`: a new
    /// reifier turns the triples about its subject into that reifier's annotations, a
    /// different layer of the evaluation graph.
    reads: Vec<ReadPattern>,
    /// The `(generation, append boundary)` of the store the rule last ran against; `None`
    /// before its first execution.
    last: Option<(u64, u64)>,
    /// The focus nodes executed since.
    focus: rules::FocusRecord,
}

/// The read set of a non-volatile shape rule, `rdf:reifies` included (see
/// [`ProducerRecord::reads`]), or `None` for a volatile one.
fn read_patterns(rule: &rules::Rule) -> Option<Vec<ReadPattern>> {
    let RuleReads::Patterns(mut patterns) = super::reads::rule_reads(rule) else {
        return None;
    };
    patterns.push(ReadPattern::unanchored(Some(rdf::REIFIES)));
    Some(patterns)
}

impl<const N: usize> Engine<'_, '_, N>
where
    Arity<N>: RuleShape<N>,
{
    /// The scheduler owns its abort signal. The engine owns the native cause
    /// through the enclosing rule execution receipt.
    fn callback<T>(
        &self,
        result: Result<T, crate::error::ShapesError>,
    ) -> Result<T, purrdf_datalog::guard::CallbackError> {
        result.map_err(|error| match error {
            crate::error::ShapesError::Storage(cause) => {
                purrdf_datalog::guard::CallbackError::Storage(cause)
            }
            cause => {
                self.callback_failure.set(Some(cause));
                purrdf_datalog::guard::CallbackError::Evaluation("rule operation failed".to_owned())
            }
        })
    }

    /// The next execution number.
    fn mint(&self) -> u64 {
        let next = self.mints.get() + 1;
        self.mints.set(next);
        next
    }

    /// A store fact as a triple.
    fn decode_fact(&self, fact: &RuleFact<N>) -> Result<[Term; 3], String> {
        Ok([
            self.codec.term(&fact.subject)?,
            self.codec.term(&fact.predicate)?,
            self.codec.term(&fact.object)?,
        ])
    }

    /// The triples the evaluation added to the base graph, in lexical surface order: the
    /// default-graph rows from the base graph's append boundary on.
    ///
    /// # Errors
    ///
    /// An internal-invariant breach: a store surface the codec never saw.
    fn added_facts(&self, model: &RuleStore<N>) -> Result<Vec<[Term; 3]>, String> {
        let interner = model.interner();
        let mut surfaces: Vec<[&str; 3]> = model
            .rows_from(self.base_rows)
            .filter(|(_, row)| Arity::<N>::is_output_row(model, row))
            .map(|(_, row)| [row[0], row[1], row[2]].map(|id| interner.resolve(id)))
            .collect();
        surfaces.sort_unstable();
        surfaces
            .into_iter()
            .map(|surfaces| {
                let [s, p, o] = surfaces.map(|surface| self.codec.term(surface));
                Ok([s?, p?, o?])
            })
            .collect()
    }

    /// The reifiers the base graph declares.
    fn base_reifiers(&self) -> impl Iterator<Item = &Term> {
        self.base_reifies
            .iter()
            .filter_map(|(reifier, quoted)| quoted.then_some(reifier))
    }

    /// A triple as a default-graph store fact.
    fn fact(
        &self,
        triple: &[Term; 3],
    ) -> Result<RuleFact<N>, purrdf_datalog::guard::CallbackError> {
        let [subject, predicate, object] = self.codec.triple(triple)?;
        Ok(Arity::<N>::fact(Arity::<N>::surface_row([
            subject, predicate, object,
        ])))
    }

    /// The evaluation graph as SHACL data — see the [module docs](self), "The graph a
    /// SHACL rule reads".
    ///
    /// The view is extended rather than rebuilt when the store has only grown since the
    /// last one, by triples that change no triple's layer: its delta gains the triples
    /// committed since. The delta is rebuilt from the whole store ([`Self::rebuild`])
    /// after a retraction, and when a new triple is an `r rdf:reifies t` declaration or
    /// mentions a blank node: the points at which the layer of every added triple is
    /// decided again. Once re-freezing the delta has cost as much as freezing the whole
    /// graph would, the delta is folded into its base ([`Self::extend`]).
    fn view(&self, model: &RuleStore<N>) -> Result<Rc<ShaclData>, crate::error::ShapesError> {
        let generation = self.generation.get();
        let rows = model.row_slots();
        let mut live = self.view.borrow_mut();
        if let Some(view) = live.as_mut()
            && view.generation == generation
        {
            // The full re-execution also rebuilds the graph it reads from the whole store
            // every time the store grew: the evaluation as it ran before either was
            // incremental, which the incremental one is proven against.
            if view.rows == rows {
                return Ok(Rc::clone(&view.data));
            }
            if self.reexecution == Reexecution::Incremental
                && let Some(data) = self.extend(view, model)?
            {
                return Ok(data);
            }
        }
        let view = self.rebuild(model, generation)?;
        let data = Rc::clone(&view.data);
        *live = Some(view);
        Ok(data)
    }

    /// Whether the rules read the base graph shared, with a delta over it — see the
    /// [module docs](self), "The graph a SHACL rule reads". Decided once, where the
    /// rules execute, because a rule's read set follows the parser options in scope.
    fn shares_base(&self) -> Result<bool, crate::error::ShapesError> {
        if let Some(known) = self.by_set.get() {
            return Ok(*known);
        }
        let mut by_set = true;
        for implementation in self.guards.values() {
            if let GuardImpl::Producer(producer) = implementation
                && !rules::answers_by_set(producer.rule, &producer.shapes)?
            {
                by_set = false;
                break;
            }
        }
        Ok(*self.by_set.get_or_init(|| by_set))
    }

    /// The evaluation graph rebuilt from the whole store: the base graph, shared and
    /// not copied, with every triple the evaluation added as a delta over it, each in
    /// the layer the reifiers of the whole graph put it in.
    ///
    /// A rule set that does not answer by the graph as a set ([`Self::shares_base`])
    /// reads one frozen dataset of the base graph and the added triples instead: the
    /// graph rebuilt whole. So does the full re-execution, which the delta is proven
    /// against.
    fn rebuild(
        &self,
        model: &RuleStore<N>,
        generation: u64,
    ) -> Result<LiveView, crate::error::ShapesError> {
        let added = self.added_facts(model)?;
        let mut reifiers = rules::reifier_subjects(added.iter());
        reifiers.extend(self.base_reifiers().cloned());
        let base = self.base.as_ref().ok_or_else(|| {
            crate::error::ShapesError::from(
                "internal error: a parsed SPARQL RL program cannot contain a SHACL producer",
            )
        })?;
        let rows = model.row_slots();
        if self.reexecution == Reexecution::Full || !self.shares_base()? {
            let core = <RdfDataset as rules::Entailed>::entail(base, &added, &[], &reifiers)?;
            let sparql = self.round_base(&core, base)?;
            return LiveView::frozen(generation, rows, core, sparql, self);
        }
        let sparql_base = match self.sparql_base.get() {
            Some(built) => Arc::clone(built),
            None => {
                let built = self.round_base(base, base)?;
                Arc::clone(self.sparql_base.get_or_init(|| built))
            }
        };
        let over = |under: &Arc<RdfDataset>| -> Result<MutableDataset, crate::error::ShapesError> {
            let mut overlay = MutableDataset::new(Arc::clone(under));
            for triple in &added {
                rules::push_fact(&mut overlay, triple, &reifiers)?;
            }
            Ok(overlay)
        };
        let core = over(base)?;
        let sparql = if Arc::ptr_eq(base, &sparql_base) {
            None
        } else {
            Some(over(&sparql_base)?)
        };
        // Freezing the delta costs what its triples hold, as an extension's does.
        let delta_bytes = added.iter().flatten().map(term_bytes).sum::<usize>();
        let data = self.snapshot(&core, sparql.as_ref())?;
        Ok(LiveView {
            generation,
            rows,
            delta_bytes,
            spent: delta_bytes,
            core,
            sparql,
            data,
        })
    }

    /// The rule query dataset over `round` as its default graph
    /// ([`rules::build_round_base`]); `round` itself when the rules see no named graph.
    fn round_base(
        &self,
        round: &Arc<RdfDataset>,
        base: &Arc<RdfDataset>,
    ) -> Result<Arc<RdfDataset>, crate::error::ShapesError> {
        rules::build_round_base(
            round,
            self.original
                .unwrap_or(rules::OriginalRuleBase::Dataset(base)),
            self.shapes.shapes(),
            self.shapes_graph_iri.as_deref(),
            self.dataset_law,
        )
    }

    /// `core` and `sparql` as SHACL data: each its base with its delta frozen over it.
    fn snapshot(
        &self,
        core: &MutableDataset,
        sparql: Option<&MutableDataset>,
    ) -> Result<Rc<ShaclData>, crate::error::ShapesError> {
        let limits = rules::overlay_limits();
        let view =
            |dataset: &MutableDataset| -> Result<Arc<ShaclDatasetView>, crate::error::ShapesError> {
                let delta = dataset
                    .snapshot_view_with_limits(limits)
                    .map_err(crate::error::ShapesError::from)?;
                ShaclDatasetView::delta(Arc::new(delta), false, limits)
                    .map(Arc::new)
                    .map_err(crate::error::ShapesError::from)
            };
        let core = view(core)?;
        let sparql = match sparql {
            Some(sparql) => view(sparql)?,
            None => Arc::clone(&core),
        };
        let data = ShaclData::from_views(core, sparql, self.shapes_graph_iri.clone());
        Ok(Rc::new(
            self.class_supplement
                .as_deref()
                .map(|supplement| supplement.apply(&data, limits))
                .transpose()?
                .unwrap_or(data),
        ))
    }

    /// `view` extended by the store rows committed since it was built, or `None` when
    /// they call for a rebuild (see [`Self::view`]).
    fn extend(
        &self,
        view: &mut LiveView,
        model: &RuleStore<N>,
    ) -> Result<Option<Rc<ShaclData>>, crate::error::ShapesError> {
        let rows = model.row_slots();
        let reifies = Term::NamedNode(NamedNode::from(rdf::REIFIES));
        // Rows from the view's boundary on: none is a base row.
        let triples = self.new_triples(model, view.rows)?;
        if triples
            .iter()
            .any(|triple| triple[1] == reifies || triple.iter().any(rules::term_mentions_blank))
        {
            return Ok(None);
        }
        // Each extension re-freezes the whole delta; folding the delta into its base
        // re-freezes the whole store. Once the deltas frozen since the last fold have cost
        // as much as a fold would, fold instead: the rent-or-buy rule, which keeps the total
        // within twice the cheaper of the two strategies' costs whatever rate the graph
        // grows at.
        let delta_bytes =
            view.delta_bytes + triples.iter().flatten().map(term_bytes).sum::<usize>();
        let fold = view.spent + delta_bytes > model.term_bytes().max(FOLD_FLOOR_BYTES);
        for [subject, predicate, object] in &triples {
            let quad = ::purrdf_rdf::QuadValues::triple(
                subject.to_term_value(),
                predicate.to_term_value(),
                object.to_term_value(),
            );
            for dataset in std::iter::once(&mut view.core).chain(view.sparql.as_mut()) {
                ::purrdf_rdf::DatasetMut::insert(dataset, quad.clone())
                    .map_err(crate::error::ShapesError::from)?;
            }
        }
        view.rows = rows;
        if fold {
            // The delta holds every triple in the layer it reads from, so freezing the
            // base and the delta together changes no triple's layer.
            let limits = rules::overlay_limits();
            let core = view
                .core
                .freeze_with_limits(limits)
                .map_err(crate::error::ShapesError::from)?;
            let sparql = match &view.sparql {
                Some(sparql) => sparql
                    .freeze_with_limits(limits)
                    .map_err(crate::error::ShapesError::from)?,
                None => Arc::clone(&core),
            };
            *view = LiveView::frozen(view.generation, rows, core, sparql, self)?;
            return Ok(Some(Rc::clone(&view.data)));
        }
        view.delta_bytes = delta_bytes;
        view.spent += delta_bytes;
        view.data = self.snapshot(&view.core, view.sparql.as_ref())?;
        Ok(Some(Rc::clone(&view.data)))
    }

    /// The triples of `added` ([`Self::added_facts`]) to delete with `doomed`'s reifiers:
    /// every inferred `r rdf:reifies <<t>>` of a doomed `t`, and every inferred triple
    /// about a reifier left reifying nothing.
    fn reifiers_of(&self, added: &[[Term; 3]], doomed: &FastSet<[Term; 3]>) -> Vec<[Term; 3]> {
        let reifies = Term::NamedNode(NamedNode::from(rdf::REIFIES));
        let reifies_doomed = |fact: &[Term; 3]| -> bool {
            let [_, predicate, object] = fact;
            if *predicate != reifies {
                return false;
            }
            let Term::Triple(reified) = object else {
                return false;
            };
            doomed.contains(&[
                reified.subject.clone(),
                Term::NamedNode(reified.predicate.clone()),
                reified.object.clone(),
            ])
        };
        let mut out: Vec<[Term; 3]> = added
            .iter()
            .filter(|f| reifies_doomed(f))
            .cloned()
            .collect();
        let mut orphaned: FastSet<Term> = out.iter().map(|[r, _, _]| r.clone()).collect();
        // A reifier that still declares another reification is still a reifier, whether
        // the inference graph or the base graph holds the declaration.
        for fact in added {
            if fact[1] == reifies && !reifies_doomed(fact) {
                orphaned.remove(&fact[0]);
            }
        }
        orphaned.retain(|reifier| !self.base_reifies.contains_key(reifier));
        out.extend(
            added
                .iter()
                .filter(|fact| orphaned.contains(&fact[0]))
                .filter(|fact| !reifies_doomed(fact))
                .cloned(),
        );
        out
    }
}

impl<const N: usize> GuardEvaluator<TermInterner, N> for Engine<'_, '_, N>
where
    Arity<N>: RuleShape<N>,
{
    fn evaluate(
        &self,
        call: &GuardCall<'_, TermInterner, N>,
    ) -> Result<purrdf_datalog::guard::GuardRows, purrdf_datalog::guard::CallbackError> {
        self.evaluate_with_charge(call, &mut || true, None)
    }

    fn evaluate_with_charge(
        &self,
        call: &GuardCall<'_, TermInterner, N>,
        charge: &mut dyn FnMut() -> bool,
        premises: Option<&mut Vec<Vec<purrdf_datalog::id::RowId>>>,
    ) -> Result<purrdf_datalog::guard::GuardRows, purrdf_datalog::guard::CallbackError> {
        let implementation = self.guards.get(&(call.rule, call.site)).ok_or(
            purrdf_datalog::guard::CallbackError::Native(
                purrdf_datalog::guard::CallbackDiagnostic::MissingImplementation {
                    rule: call.rule,
                    site: call.site,
                },
            ),
        )?;
        match implementation {
            GuardImpl::Sequence(plan) => {
                call.evaluate_lexical(|inputs| self.sequence(plan, call, inputs, charge, premises))
            }
            GuardImpl::Producer(producer) => {
                let view = self.callback(self.view(call.model))?;
                let mut records = self.records.borrow_mut();
                let selection =
                    self.focus_selection(&mut records, call.rule, producer, call.model)?;
                let triples = self.callback(rules::execute_rule(
                    &view,
                    producer.rule,
                    &producer.shapes,
                    &self.shapes.shapes().validation_options,
                    self.shapes_graph_iri.as_deref(),
                    &mut || self.mint(),
                    selection,
                ))?;
                Memory::new(&mut Resident).try_map(&triples, |triple, memory| {
                    memory.try_map(triple, |term, _| Ok(self.codec.surface(term)?.into()))
                })
            }
            GuardImpl::Filter { query, variables } => call.evaluate_lexical(|lexical| {
                let args = self.arguments(variables, lexical)?;
                let value = self.callback(crate::sparql::eval_scalar_query_view(
                    self.empty.sparql_view(),
                    query,
                    &args,
                ))?;
                Ok(match value {
                    Some(Term::Literal(l)) if l.value() == "true" => vec![Vec::new()],
                    _ => Vec::new(),
                })
            }),
            GuardImpl::Assign { query, variables } => {
                call.evaluate_lexical(|lexical| {
                    let args = self.arguments(variables, lexical)?;
                    // A blank node the expression computes (`BNODE()`) is fresh per
                    // evaluation: each call mints under its own prefix.
                    let prefix = format!("{}a{}_", self.mint_prefix, self.mint());
                    let value = self.callback(crate::sparql::eval_scalar_query_view_minting(
                        self.empty.sparql_view(),
                        query,
                        &args,
                        &prefix,
                    ))?;
                    // "If evaluating the expression in an assignment causes an error, then the
                    // current solution mapping is rejected by the assignment."
                    let Some(term) = value else {
                        return Ok(Vec::new());
                    };
                    Ok(vec![vec![self.codec.surface(&term)?.into()]])
                })
            }
            GuardImpl::FreshBlank => {
                let blank = Term::blank(format!("{}h{}", self.mint_prefix, self.mint()));
                Ok(vec![vec![self.codec.surface(&blank)?.into()]])
            }
            GuardImpl::MatchTriple {
                pattern,
                inputs,
                outputs,
            } => call.evaluate_lexical(|lexical| {
                let term = self.codec.try_term(lexical[0])?;
                let mut known = Row::default();
                for (name, surface) in inputs.iter().zip(&lexical[1..]) {
                    known.insert(name.as_str(), self.codec.try_term(surface)?)?;
                }
                if !match_triple(pattern, &term, &mut known)? {
                    return Ok(Vec::new());
                }
                let values = Memory::new(&mut Resident).try_map(outputs, |name, _| {
                    let value = known
                        .get(name)
                        .expect("a successful match binds every pattern variable");
                    Ok::<_, StorageError>(self.codec.surface(value)?.into())
                })?;
                Ok(vec![values])
            }),
            GuardImpl::BuildTriple { template, inputs } => call.evaluate_lexical(|lexical| {
                let mut known = Row::default();
                for (name, surface) in inputs.iter().zip(lexical) {
                    known.insert(name.as_str(), self.codec.try_term(surface)?)?;
                }
                let term = self.callback(build_triple(template, &known, call.rule))?;
                Ok(vec![vec![self.codec.surface(&term)?.into()]])
            }),
        }
    }
}

impl<const N: usize> Engine<'_, '_, N>
where
    Arity<N>: RuleShape<N>,
{
    /// Which focus nodes shape rule `rule` executes against `model` — see the [module
    /// docs](self), "Re-executing a shape rule".
    ///
    /// # Errors
    ///
    /// An internal-invariant breach: a store surface the codec never saw.
    fn focus_selection<'m>(
        &self,
        records: &'m mut FastMap<usize, Option<ProducerRecord>>,
        rule: usize,
        producer: &super::ir::ShaclProducer<'_>,
        model: &RuleStore<N>,
    ) -> Result<rules::FocusSelection<'m>, String> {
        if self.reexecution == Reexecution::Full || producer.shapes.is_empty() {
            return Ok(rules::FocusSelection::Every);
        }
        let Some(record) = records
            .entry(rule)
            .or_insert_with(|| {
                read_patterns(producer.rule).map(|reads| ProducerRecord {
                    reads,
                    last: None,
                    focus: rules::FocusRecord::default(),
                })
            })
            .as_mut()
        else {
            return Ok(rules::FocusSelection::Every);
        };
        let now = (self.generation.get(), model.row_slots());
        match record.last.replace(now) {
            // A retraction changes the generation: the old incremental selection is invalid.
            Some((generation, rows)) if generation == now.0 => {
                Ok(rules::FocusSelection::Incremental {
                    gained: self.new_triples(model, rows)?,
                    reads: &record.reads,
                    record: &mut record.focus,
                })
            }
            _ => Ok(rules::FocusSelection::Changed(&mut record.focus)),
        }
    }

    /// The default-graph triples of `model`'s rows from `since` on, in row order.
    ///
    /// # Errors
    ///
    /// An internal-invariant breach: a store surface the codec never saw.
    fn new_triples(&self, model: &RuleStore<N>, since: u64) -> Result<Vec<[Term; 3]>, String> {
        model
            .rows_from(since)
            .filter(|(_, row)| Arity::<N>::is_output_row(model, row))
            .map(|(_, row)| {
                let [s, p, o] = [row[0], row[1], row[2]];
                let [s, p, o] = [s, p, o].map(|id| self.codec.term(model.interner().resolve(id)));
                Ok([s?, p?, o?])
            })
            .collect()
    }

    /// The SPARQL pre-bindings of a scalar query: canonical names with decoded values.
    fn arguments(
        &self,
        variables: &[String],
        inputs: &[&str],
    ) -> Result<Vec<(String, Term)>, String> {
        variables
            .iter()
            .zip(inputs)
            .map(|(name, surface)| Ok((name.clone(), self.codec.term(surface)?)))
            .collect()
    }
}

/// Sorted bindings give equal rows the same identity regardless of insertion order.
#[derive(Default, PartialEq, Eq, Hash)]
struct Row<'a>(Vec<(&'a str, Term)>);

impl<'a> Row<'a> {
    fn get(&self, name: &str) -> Option<&Term> {
        purrdf_lex::assoc::get_sorted(&self.0, name)
    }

    fn insert(&mut self, name: &'a str, value: Term) -> Result<(), StorageError> {
        match self.0.binary_search_by_key(&name, |(key, _)| *key) {
            Ok(i) => self.0[i].1 = value,
            Err(i) => {
                Memory::new(&mut Resident).reserve_for_push(&mut self.0)?;
                self.0.insert(i, (name, value));
            }
        }
        Ok(())
    }

    fn try_clone(&self) -> Result<Self, StorageError> {
        Memory::new(&mut Resident)
            .try_map(&self.0, |(name, value), _| Ok((*name, value.try_clone()?)))
            .map(Self)
    }
}

/// Match `term` against the triple term pattern, extending `known`.
fn match_triple<'n>(
    pattern: &'n LoweredTriple,
    term: &Term,
    known: &mut Row<'n>,
) -> Result<bool, StorageError> {
    let Term::Triple(triple) = term else {
        return Ok(false);
    };
    let parts = [
        triple.subject.try_clone()?,
        Term::NamedNode(NamedNode::try_from_iri(triple.predicate.as_str())?),
        triple.object.try_clone()?,
    ];
    match_positions(pattern, parts, known)
}

fn match_positions<'n>(
    pattern: &'n LoweredTriple,
    parts: [Term; 3],
    known: &mut Row<'n>,
) -> Result<bool, StorageError> {
    for (position, value) in pattern.0.iter().zip(parts) {
        let matched = match position {
            LoweredPosition::Constant(constant) => *constant == value,
            LoweredPosition::Variable(name) => match known.get(name.as_str()) {
                Some(bound) => *bound == value,
                None => {
                    known.insert(name, value)?;
                    true
                }
            },
            LoweredPosition::Triple(inner) => match_triple(inner, &value, known)?,
        };
        if !matched {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Build the triple term `template` denotes under `known`.
///
/// # Errors
///
/// The instantiation is not an RDF 1.2 triple term — a subject that is not an IRI or a
/// blank node, or a predicate that is not an IRI: RDF 1.2 Concepts §3.1 "A triple term
/// is an RDF term with the same components as an RDF triple".
fn build_triple(
    template: &LoweredTriple,
    known: &Row<'_>,
    rule: usize,
) -> Result<Term, crate::error::ShapesError> {
    let value = |position: &LoweredPosition| -> Result<Term, crate::error::ShapesError> {
        match position {
            LoweredPosition::Constant(term) => Ok(term.clone()),
            LoweredPosition::Variable(name) => known.get(name.as_str()).cloned().ok_or_else(|| {
                crate::error::ShapesError::internal(format!(
                    "internal error: triple-term template variable {name} is unbound"
                ))
            }),
            LoweredPosition::Triple(inner) => build_triple(inner, known, rule),
        }
    };
    let subject = value(&template.0[0])?;
    let predicate = value(&template.0[1])?;
    let object = value(&template.0[2])?;
    let triple = [subject, predicate, object];
    rdf_triple_check(&triple)
        .map_err(|why| InvalidTriple::refusal(Origin::Template(rule), &triple, why))?;
    let [subject, predicate, object] = triple;
    let Term::NamedNode(predicate) = predicate else {
        unreachable!("rdf_triple_check admits only an IRI predicate")
    };
    Ok(Term::Triple(Box::new(Triple {
        subject,
        predicate,
        object,
    })))
}

/// The source, instantiated terms and invalid RDF position of a rule output.
/// A nested triple term can supply the offending subject.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidTriple {
    origin: Origin,
    terms: [Term; 3],
    why: InvalidPosition,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Origin {
    Data,
    Rule(Term),
    Template(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InvalidPosition<T = Term> {
    Subject(T),
    Predicate(T),
}

impl thin_rust_error::StructuredError for Origin {
    thin_rust_error::error_visit! {
        Data => "srl-data-block" {},
        Rule(rule) => "srl-rule-head" { "rule" => Record(rule) },
        Template(index) => "srl-triple-template" { "index" => Unsigned(*index as u128) },
    }
}

impl thin_rust_error::StructuredError for InvalidPosition {
    thin_rust_error::error_visit! {
        Subject(term) => "srl-invalid-subject" { "term" => Record(term) },
        Predicate(term) => "srl-invalid-predicate" { "term" => Record(term) },
    }
}

impl thin_rust_error::StructuredError for InvalidTriple {
    thin_rust_error::error_visit! {
        @record self { origin, terms, why } => "srl-invalid-triple" {
            "origin" => Record(&self.origin),
            "subject" => Record(&self.terms[0]), "predicate" => Record(&self.terms[1]),
            "object" => Record(&self.terms[2]), "why" => Record(&self.why),
        }
    }
}

impl InvalidTriple {
    fn refusal(
        origin: Origin,
        terms: &[Term; 3],
        why: InvalidPosition<&Term>,
    ) -> crate::error::ShapesError {
        use crate::error::ShapesError;

        let retain = || {
            let why = match why {
                InvalidPosition::Subject(value) => InvalidPosition::Subject(value.try_clone()?),
                InvalidPosition::Predicate(value) => InvalidPosition::Predicate(value.try_clone()?),
            };
            let [s, p, o] = terms;
            Memory::new(&mut Resident).boxed(Self {
                origin,
                terms: [s.try_clone()?, p.try_clone()?, o.try_clone()?],
                why,
            })
        };
        retain().map_or_else(ShapesError::Storage, ShapesError::RuleTriple)
    }
}

impl std::error::Error for InvalidTriple {}

impl std::fmt::Display for InvalidTriple {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let [s, p, o] = &self.terms;
        if matches!(self.origin, Origin::Template(_)) {
            write!(
                f,
                "the head builds the triple term <<( {s} {p} {o} )>>, which is not one: "
            )?;
        } else {
            if let Origin::Rule(rule) = &self.origin {
                write!(f, "rule {rule}")?;
            } else {
                f.write_str("a data block")?;
            }
            write!(
                f,
                " put `{s} {p} {o}` in the inference graph, which is not an RDF triple: "
            )?;
        }
        match &self.why {
            InvalidPosition::Subject(subject) => write!(
                f,
                "its subject {subject} is not an IRI or a blank node (RDF 1.2 Concepts §3.1: \"the subject, which is an IRI or a blank node\")"
            ),
            InvalidPosition::Predicate(predicate) => write!(
                f,
                "its predicate {predicate} is not an IRI (RDF 1.2 Concepts §3.1: \"the predicate, which is an IRI\")"
            ),
        }
    }
}

/// RDF 1.2 Concepts §3.1 also constrains the subject of every nested triple term.
fn rdf_triple_check(triple: &[Term; 3]) -> Result<(), InvalidPosition<&Term>> {
    let [subject, predicate, object] = triple.each_ref();
    if !matches!(subject, Term::NamedNode(_) | Term::BlankNode(_)) {
        return Err(InvalidPosition::Subject(subject));
    }
    if !matches!(predicate, Term::NamedNode(_)) {
        return Err(InvalidPosition::Predicate(predicate));
    }
    if let Some(subject) = super::ir::invalid_nested_subject(object) {
        return Err(InvalidPosition::Subject(subject));
    }
    Ok(())
}

/// The blank-node label prefixes the terms seen so far rule out. A candidate prefix is
/// `srl-` behind some number of `x`, and a label starts with at most one of them: the one
/// with as many `x` as the label has in front.
#[derive(Default)]
struct LabelPrefixes {
    /// The numbers of leading `x` a seen label has in front of `srl-`.
    taken: FastSet<usize>,
}

impl LabelPrefixes {
    /// Rule out the prefix each blank-node label of `term` starts with, nested triple
    /// terms included.
    fn see(&mut self, term: &Term) {
        match term {
            Term::BlankNode(label) => {
                let stem = label.trim_start_matches('x');
                if stem.starts_with("srl-") {
                    self.taken.insert(label.len() - stem.len());
                }
            }
            Term::Triple(inner) => {
                self.see(&inner.subject);
                self.see(&inner.object);
            }
            Term::NamedNode(_) | Term::Literal(_) => {}
        }
    }

    /// A prefix no seen label starts with: `srl-` lengthened with `x` until none does.
    fn unused(&self) -> String {
        let mut leading = 0;
        while self.taken.contains(&leading) {
            leading += 1;
        }
        let mut prefix = "x".repeat(leading);
        prefix.push_str("srl-");
        prefix
    }
}

/// A data-block term with its blank nodes standardized apart from the base graph's: the
/// rule set's data blocks and the base graph are separate RDF graphs, and their union is
/// an RDF merge, so a data-block `_:b` is never the base graph's `_:b`.
fn data_block_term(term: &Term, prefix: &str) -> Term {
    match term {
        Term::BlankNode(label) => Term::blank(format!("{prefix}d-{label}")),
        Term::Triple(inner) => Term::Triple(Box::new(Triple {
            subject: data_block_term(&inner.subject, prefix),
            predicate: inner.predicate.clone(),
            object: data_block_term(&inner.object, prefix),
        })),
        Term::NamedNode(_) | Term::Literal(_) => term.clone(),
    }
}

/// The SHACL layer-boundary actions.
struct Hooks<'e, 'r, 'a, const N: usize> {
    /// The shared evaluation state.
    engine: &'e Engine<'r, 'a, N>,
}

impl<const N: usize> LayerHooks<N> for Hooks<'_, '_, '_, N>
where
    Arity<N>: RuleShape<N>,
{
    /// "Compute the expected derived triples for all rules in the layer".
    fn assume(
        &mut self,
        layer: usize,
        model: &RuleStore<N>,
    ) -> Result<Vec<RuleFact<N>>, purrdf_datalog::guard::CallbackError> {
        let expected = &self.engine.expectations[layer];
        if expected.is_empty() {
            return Ok(Vec::new());
        }
        let view = self.engine.callback(self.engine.view(model))?;
        let predicates: FastSet<&str> = expected.iter().map(String::as_str).collect();
        let triples = self.engine.callback(rules::expected_derived_triples(
            &view,
            self.engine.shapes,
            &predicates,
        ))?;
        Memory::new(&mut Resident).try_map(&triples, |triple, _| self.engine.fact(triple))
    }

    /// "Delete the derived triples (except those that were also inferred by rules) and
    /// their reifiers". A reifier of a deleted triple is the subject `r` of an INFERRED
    /// `r rdf:reifies <<( s p o )>>` whose triple term is that triple; the declaration
    /// goes, and a reifier left reifying nothing is no reifier, so every inferred triple
    /// about it goes too. Nothing the base graph asserts is touched.
    fn retract(
        &mut self,
        _layer: usize,
        model: &RuleStore<N>,
        withdrawn: &[RuleFact<N>],
    ) -> Result<Vec<RuleFact<N>>, purrdf_datalog::guard::CallbackError> {
        self.engine.generation.set(self.engine.generation.get() + 1);
        if withdrawn.is_empty() {
            return Ok(Vec::new());
        }
        let doomed: FastSet<[Term; 3]> = withdrawn
            .iter()
            .map(|fact| self.engine.decode_fact(fact))
            .collect::<Result<_, _>>()?;
        let added = self.engine.added_facts(model)?;
        Memory::new(&mut Resident)
            .try_map(&self.engine.reifiers_of(&added, &doomed), |triple, _| {
                self.engine.fact(triple)
            })
    }

    /// "Delete the temporary triples and their reifiers": "A temporary triple is an
    /// inferred triple for which the inference graph contains a reifier with the value
    /// sh:tempTriple true."
    fn finish(
        &mut self,
        model: &RuleStore<N>,
    ) -> Result<Vec<RuleFact<N>>, purrdf_datalog::guard::CallbackError> {
        self.engine.generation.set(self.engine.generation.get() + 1);
        let added = self.engine.added_facts(model)?;
        let temp = Term::NamedNode(NamedNode::from(sh::TEMP_TRIPLE));
        let reifies = Term::NamedNode(NamedNode::from(rdf::REIFIES));
        let marked: FastSet<Term> = added
            .iter()
            .filter(|fact| fact[1] == temp && crate::shapes::parser_boolean(&fact[2]) == Some(true))
            .map(|[reifier, _, _]| reifier.clone())
            .collect();
        if marked.is_empty() {
            return Ok(Vec::new());
        }
        // A reified triple goes only when the evaluation added it: one the base graph
        // asserts stays, and one the store does not hold has nothing to delete.
        let inferred: FastSet<&[Term; 3]> = added.iter().collect();
        let mut doomed: Vec<[Term; 3]> = Vec::new();
        for fact in &added {
            if !marked.contains(&fact[0]) {
                continue;
            }
            if fact[1] == reifies
                && let Term::Triple(reified) = &fact[2]
            {
                let triple = [
                    reified.subject.clone(),
                    Term::NamedNode(reified.predicate.clone()),
                    reified.object.clone(),
                ];
                if inferred.contains(&triple) {
                    doomed.push(triple);
                }
            }
            doomed.push(fact.clone());
        }
        Memory::new(&mut Resident).try_map(&doomed, |triple, _| self.engine.fact(triple))
    }
}
