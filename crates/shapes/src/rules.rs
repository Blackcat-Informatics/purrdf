// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! SHACL 1.2 Inference Rules.
//!
//! This module holds the SHACL rule MODEL the shapes parser produces — [`Rule`],
//! [`RuleBody`], the [`RuleGraph`] of global rules and rule sets — the host's
//! [`RuleOptions`], and the SHACL half of rule execution: the producers that evaluate
//! a triple rule's node expressions or a SPARQL rule's CONSTRUCT query for one
//! execution. It holds no fixpoint. [`infer`] lowers the shapes graph's rules to the
//! rule-set IR ([`crate::srl::ir`]), and the one rules engine ([`crate::srl`]) evaluates
//! that IR on `purrdf-datalog`'s ordered schedule.
//!
//! # The execution the specification defines
//!
//! SHACL 1.2 Inference Rules, "General Execution Instructions for SHACL Rules":
//!
//! > For all layers in the rule set (in ascending order): Compute the expected derived
//! > triples for all rules in the layer; Execute one iteration over all run-once rules
//! > in the layer; do Execute one iteration over all iterating rules in the layer while
//! > the iteration has produced newly inferred triples; Delete the derived triples
//! > (except those that were also inferred by rules) and their reifiers. Delete the
//! > temporary triples and their reifiers.
//!
//! with "an iteration is a single execution of each individual rule in the order as
//! specified by" `sh:order`: "within the same layer, rules with larger order values will
//! be executed after those with smaller values. The inferred triples of one rule (or
//! group of same-order rules) become immediately visible to the subsequent rule (or group
//! of same-order rules) in the order. Rules with the same order are executed concurrently
//! and must not see each other's inferences before they have all completed."
//!
//! Each layer is a layer of the schedule, each `(run-once?, sh:order)` value a group of
//! concurrently executed rules — see [`crate::srl`] for how the schedule is built and
//! `purrdf_datalog::schedule` for how it runs.
//!
//! # Blank nodes are fresh per execution
//!
//! A SPARQL rule's CONSTRUCT template blank nodes and its `BNODE()` calls mint blank
//! nodes under a label prefix unique to ONE execution of the rule for one focus node, so
//! two executions never share a minted blank — "some rules may produce fresh blank nodes
//! with each execution and therefore cause infinite iterations", which is exactly what
//! `sh:runOnce` exists to prevent. A rule that mints on every pass without `sh:runOnce`
//! is stopped by a term limit, as the specification allows: "Rule engines MAY also report
//! a failure after a pre-configured maximum iteration count has been exceeded". Two limits
//! apply ([`RuleOptions`]): the term-generating ROUND limit, which a rule inferring a few
//! new terms per iteration reaches, and the GENERATED-TERM budget, which a rule whose new
//! terms multiply reaches within a few iterations. A run past either is refused as a
//! [`RuleLimitExceeded`] naming the limit, the numbers and the rules that inferred a new
//! term in the last iteration; a host whose rule set needs more states it.
//!
//! # Ill-formed triples are skipped
//!
//! SHACL 1.2 Inference Rules, "Execution of triple rules": "Skip ill-formed triples,
//! for example when a blank node is used as predicate." A triple rule producing a
//! literal subject or a non-IRI predicate produces no triple for that combination, and
//! a SPARQL rule's CONSTRUCT already omits them by SPARQL's own CONSTRUCT semantics.

mod admission;
pub use admission::RuleAdmissionError;

use std::ops::ControlFlow;
use std::sync::Arc;

use ::purrdf_rdf::{FastSet, QuadIds, RdfDataset, RdfDatasetBuilder, RdfQuad, RdfTerm, TermId};
use purrdf_core::TermFactory as _;
use purrdf_lex::allocation::{Memory, Resident, StorageError};
use purrdf_sparql_algebra::{Query, SparqlParser};

use crate::constraints::conforms_with_plan;
use crate::data::{GraphFilter, ShaclData, quads_for_pattern_ids};
use crate::data_view::ShaclRead as _;
use crate::engine::resolve_focus_nodes;
use crate::expression::{NodeExpr, RecursionGuard, eval_planned_node_expr};
use crate::model::{rdf, sh};
use crate::shapes::link::GrammarAdmittedShapes;
use crate::shapes::{Path, Shape, Shapes, Target};
use crate::srl::reads::{Anchor, ReadPattern};
use crate::srl::{self, Inference};

pub use crate::sparql::coordinates::{RuleCoordinates, RuleReceiptError, RuleSources};
use crate::term::canonical_cmp;
use crate::term::{NamedNode, Term, term_id_to_native};

/// The fixed non-default [`::purrdf_rdf::BlankScope`] the shapes document's blanks
/// are standardized apart into when exposed as `$shapesGraph` (see
/// [`build_round_base`]): disjoint from [`::purrdf_rdf::BlankScope::DEFAULT`], which
/// the base data and derived facts share. Named so a second scoped push cannot
/// silently reuse the bare literal `1` and conflate two documents' blanks — every
/// additional shapes-graph-scope push in this module must use this constant.
const SHAPES_BLANK_SCOPE: ::purrdf_rdf::BlankScope = ::purrdf_rdf::BlankScope(1);

// ── Model ───────────────────────────────────────────────────────────────────────

/// What a SHACL rule executes.
#[derive(Debug, Clone)]
#[allow(
    clippy::large_enum_variant,
    reason = "the model mirrors the SHACL rules vocabulary: a TripleRule head is three \
              inline node expressions, a SPARQLRule head one query string; boxing either \
              would obscure the 1:1 mapping with sh:subject/predicate/object vs sh:construct"
)]
pub enum RuleBody {
    /// A `sh:TripleRule`. SHACL 1.2 Inference Rules: "Let S, P and O be the sets of
    /// nodes produced by evaluating the node expressions that are the values of
    /// sh:subject, sh:predicate and sh:object respectively at the triple rule. Where
    /// sh:subject, sh:predicate, or sh:object are absent, use the list consisting of the
    /// current focus node (which is empty for global rules). For each combination of
    /// members s of S, p of P and o of O, infer a triple with subject s, predicate p and
    /// object o."
    Triple {
        /// The `sh:subject` node expression; `None` when absent (the focus node).
        subject: Option<NodeExpr>,
        /// The `sh:predicate` node expression; `None` when absent (the focus node).
        predicate: Option<NodeExpr>,
        /// The `sh:object` node expression; `None` when absent (the focus node).
        object: Option<NodeExpr>,
    },
    /// A `sh:SPARQLRule`, or an instance of a `sh:SPARQLRuleTemplate`. SHACL 1.2
    /// Inference Rules: "If the rule is a shape rule: For each focus node, execute the
    /// query Q pre-binding the variable this to the focus node, and infer the constructed
    /// triples. If the rule is a global rule: Execute the query Q without any
    /// pre-binding, and infer the constructed triples." For a template instance: "Using
    /// a pre-binding map for each declared sh:parameter of T at R similar to SPARQL-based
    /// constraint components, evaluate Q like a corresponding SPARQL Rule but using the
    /// extra pre-bound variables."
    Sparql {
        /// The CONSTRUCT query text, with its `PREFIX` header.
        construct: String,
        /// The template parameters' pre-bindings, `(variable name, value)` in parameter
        /// path order; empty for a `sh:SPARQLRule`.
        parameters: Vec<(String, Term)>,
    },
}

/// A rule's `sh:layer` or `sh:order` value: a numeric literal, lower runs first.
///
/// Not `Ord` (it wraps an `f64`); the scheduler orders values with
/// [`OrderKey::value`] via `f64::total_cmp`.
///
/// The stored value is CANONICAL: `-0.0` is normalized to `0.0` on construction. Both
/// properties are decimal-valued, and equal values mean "same layer" or "same group",
/// which PARTITIONS execution and so changes the inferences — two spellings of the
/// same NUMBER must never land apart. `-0.0` is the only IEEE-754 value with two
/// encodings a decimal lexical form can produce, and `f64::total_cmp` distinguishes
/// them. The non-finite encodings (`NaN`, `INF`), which have no position at all, are
/// refused by the parser before reaching here.
#[derive(Debug, Clone, Copy)]
pub struct OrderKey {
    value: f64,
}

impl OrderKey {
    /// Wrap a numeric value, normalizing `-0.0` to `0.0` so the key identifies the
    /// NUMBER rather than its IEEE-754 encoding.
    #[must_use]
    pub fn new(value: f64) -> Self {
        Self {
            // `+ 0.0` maps -0.0 to +0.0 and is the identity on every other finite value.
            value: value + 0.0,
        }
    }

    /// The canonical numeric value (lower runs first).
    #[must_use]
    pub fn value(self) -> f64 {
        self.value
    }
}

/// One SHACL rule.
#[derive(Debug, Clone)]
pub struct Rule {
    /// The rule node (IRI or blank node): the rule's identity, the tie-break inside a
    /// group, and the name every diagnostic and explanation gives it.
    pub id: Term,
    /// What the rule executes.
    pub body: RuleBody,
    /// The `sh:condition` shapes. SHACL 1.2 Inference Rules: "A shape rule may have
    /// values for the property sh:condition to specify shapes that the target nodes must
    /// conform to before they become focus nodes for the rule." A condition that is a
    /// SHACL instance of both `sh:NodeShape` and `rdfs:Class` brings its non-deactivated
    /// such superclasses with it ("the focus nodes must also conform to the constraints
    /// of the non-deactivated SHACL superclasses of C that are also SHACL instances of
    /// both sh:NodeShape and rdfs:Class"), resolved by the parser into this list.
    ///
    /// These are PARSED SHAPES: a condition that names nothing the shapes graph describes
    /// as a shape is a shapes-LOAD error, so a rule never fires over an unevaluated
    /// condition.
    pub conditions: Vec<Shape>,
    /// The `sh:layer` value, if declared (default layer 0).
    pub layer: Option<OrderKey>,
    /// The `sh:order` value, if declared (default order 0).
    pub order: Option<OrderKey>,
    /// Whether `sh:runOnce true` is set: "A run-once rule is a rule for which at most one
    /// iteration is performed (per shape, if it is a shape rule), i.e. it is executed at
    /// most once per focus node."
    pub run_once: bool,
    /// Whether `sh:deactivated true` is set — "Deactivated rules are ignored by the rules
    /// engine."
    pub deactivated: bool,
    /// The rule's `sh:expectedPredicate` values, sorted and deduplicated (SHACL 1.2
    /// Inference Rules, "Expected Derived Triples").
    pub expected_predicates: Vec<NamedNode>,
    /// The rule's `sh:ruleProcessor` values: IRIs or `xsd:string` literals, in canonical
    /// term order. See [`RuleOptions::with_rule_processor`].
    pub processors: Vec<Term>,
}

impl Rule {
    pub(crate) fn native_replay_roles(&self) -> [(bool, &'static str); 4] {
        [
            (self.layer.is_some(), sh::LAYER),
            (self.run_once, sh::RUN_ONCE),
            (!self.processors.is_empty(), sh::RULE_PROCESSOR),
            (!self.expected_predicates.is_empty(), sh::EXPECTED_PREDICATE),
        ]
    }

    /// The effective layer (declared `sh:layer`, or 0).
    #[must_use]
    pub fn layer_value(&self) -> OrderKey {
        self.layer.unwrap_or_else(|| OrderKey::new(0.0))
    }

    /// The effective order (declared `sh:order`, or 0).
    #[must_use]
    pub fn order_value(&self) -> OrderKey {
        self.order.unwrap_or_else(|| OrderKey::new(0.0))
    }
}

/// A `sh:RuleSet`. SHACL 1.2 Inference Rules, "Rule Sets": "A rule set is identified by
/// an IRI. The property sh:hasRule can be used to declare that a rule set has a given
/// rule as a member. […] Rule sets can use the property sh:includesRuleSet to
/// (transitively) include other rule sets."
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleSetDeclaration {
    /// The rule set's IRI.
    pub id: NamedNode,
    /// Its `sh:hasRule` members, in canonical term order.
    pub rules: Vec<Term>,
    /// Its `sh:includesRuleSet` values, in IRI order.
    pub includes: Vec<NamedNode>,
    /// Its `sh:ruleProcessor` values, in canonical term order. "When used in a rule set,
    /// the values of sh:ruleProcessor from an included rule set also apply to the
    /// including rule set."
    pub processors: Vec<Term>,
}

/// The rules of a shapes graph that are not attached to a shape, and its rule sets.
#[derive(Debug, Clone, Default)]
pub struct RuleGraph {
    /// The GLOBAL rules: "A global rule is a rule that is not linked to a shape by a
    /// sh:rule predicate." In canonical rule-node order.
    pub global_rules: Vec<Rule>,
    /// Every `sh:RuleSet` of the shapes graph, in IRI order.
    pub rule_sets: Vec<RuleSetDeclaration>,
    /// Whether the shapes graph declares the all-rules entailment regime, so
    /// validation runs the rules first. SHACL 1.2 Inference Rules: "Validation engines
    /// that do support the SHACL rules entailment regime execute the rules following the
    /// rules execution instructions prior to performing the actual validation."
    pub entailment: bool,
    /// The rule sets the shapes graph names as values of `sh:entailment`, in IRI order.
    /// The working draft and 2017 Recommendation refuse a nonempty selection.
    /// The editor's draft
    /// (`shacl-ed-2026-10-16`) of SHACL 1.2 Inference Rules, "Entailment using Rule
    /// Sets", defines them: "If the shapes graph has
    /// more than one such value for sh:entailment, or also has the value
    /// sh:RulesEntailment, then the rules of all of them are executed together as a
    /// single rule set."
    pub entailment_rule_sets: Vec<NamedNode>,
}

/// The public rule fields read by source replay. The replay reads authored
/// attached rules from the model owner. Query prebinding checks the active
/// rule's body and parameters against the occurrence when it uses them.
#[derive(Clone, Debug)]
pub(crate) struct SourceRuleState {
    all: bool,
    selected: Vec<NamedNode>,
    sets: Vec<NamedNode>,
    global: Vec<(Term, bool, [bool; 4])>,
}

impl SourceRuleState {
    pub(crate) fn capture(rules: &RuleGraph) -> Result<Self, StorageError> {
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        let copy_iri = |iri: &NamedNode, memory: &mut Memory<'_, Resident>| {
            memory.string(iri.as_str()).map(NamedNode::new_unchecked)
        };
        Ok(Self {
            all: rules.entailment,
            selected: memory.try_map(Self::named_selection(rules), copy_iri)?,
            sets: memory.try_map(rules.rule_sets.iter().map(|set| &set.id), copy_iri)?,
            global: memory.try_map(&rules.global_rules, |rule, _| {
                let (id, triple, roles) = Self::global_rule(rule);
                Ok::<_, StorageError>((id.try_clone()?, triple, roles))
            })?,
        })
    }

    pub(crate) fn matches(&self, rules: &RuleGraph) -> bool {
        self.all == rules.entailment
            && self.selected == Self::named_selection(rules)
            && self
                .sets
                .iter()
                .eq(rules.rule_sets.iter().map(|set| &set.id))
            && self
                .global
                .iter()
                .map(|(id, triple, roles)| (id, *triple, *roles))
                .eq(rules.global_rules.iter().map(Self::global_rule))
    }

    fn named_selection(rules: &RuleGraph) -> &[NamedNode] {
        if rules.entailment {
            &[]
        } else {
            &rules.entailment_rule_sets
        }
    }

    fn global_rule(rule: &Rule) -> (&Term, bool, [bool; 4]) {
        (
            &rule.id,
            matches!(rule.body, RuleBody::Triple { .. }),
            rule.native_replay_roles().map(|(active, _)| active),
        )
    }
}

impl RuleGraph {
    /// Whether the effective named selection includes the compatibility alias.
    /// An explicit all-rules selection makes every named selection redundant.
    pub(crate) fn selects_rules_alias_as_set(&self) -> bool {
        !self.entailment
            && self
                .entailment_rule_sets
                .iter()
                .any(|iri| iri.as_str() == sh::RULES)
    }

    /// Only a retained named alias can gain all-rules meaning under Legacy.
    /// A programmatic selection with no matching RDF declaration keeps its
    /// meaning. Ordinary models stop before touching any RDF index.
    pub(crate) fn needs_legacy_entailment_replay(
        &self,
        dataset: &::purrdf_rdf::RdfDataset,
    ) -> bool {
        if !self.selects_rules_alias_as_set() {
            return false;
        }
        let (Some(predicate), Some(alias)) = (
            dataset.term_id_by_iri(sh::ENTAILMENT),
            dataset.term_id_by_iri(sh::RULES),
        ) else {
            return false;
        };
        quads_for_pattern_ids(
            dataset,
            None,
            Some(predicate),
            Some(alias),
            GraphFilter::AnyGraph,
        )
        .next()
        .is_some()
    }

    /// Check the effective regimes, including ones added without RDF declarations.
    /// Source admission retains actual authored spellings before reaching this check.
    pub(crate) fn admit_entailment(
        &self,
        profile: crate::ShaclProfile,
    ) -> Result<(), crate::ShapesError> {
        let refuse = |iri, named_rule_set| {
            crate::PreparationRefusal::unsupported_entailment(
                None,
                Term::NamedNode(iri),
                profile,
                named_rule_set,
            )
        };
        if self.entailment && !profile.reads_all_rules_entailment(sh::RULES_ENTAILMENT) {
            return Err(refuse(NamedNode::from(sh::RULES_ENTAILMENT), false));
        }
        if let Some(iri) = self.entailment_rule_sets.first()
            && !profile.reads_editors_draft_semantics()
        {
            return Err(refuse(iri.clone(), true));
        }
        Ok(())
    }
}

/// What a host declares a `sh:ruleProcessor` value to mean.
///
/// SHACL 1.2 Inference Rules, "Custom Rule Processors": "The property sh:ruleProcessor
/// can be used at rule sets or rules to instruct a rules engine that non-standard
/// processing is required for the given rules. The values of sh:ruleProcessor are IRIs,
/// or literals with datatype xsd:string. […] A rules engine that encounters rules or rule
/// sets with a value for sh:ruleProcessor that they are unable to handle MUST report a
/// failure." The specification names no processor, and PurRDF mints none: a value is
/// handled exactly when the host has registered it, and every unregistered value is a
/// failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RuleProcessor {
    /// The specification's own "General Execution Instructions for SHACL Rules": the
    /// host declares the value names processing this engine performs by default, with
    /// no additional run-once rules, orders or layers computed.
    Standard,
}

/// The SPARQL dataset law for SHACL inference rules.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum RuleDatasetLaw {
    /// Keep the existing default graph and optional named shapes graph.
    #[default]
    Legacy,
    /// Expose the original input as `urn:graph:base` under the November 23
    /// editor's draft of SHACL 1.2 Inference Rules. This law selects the rule
    /// dataset only, not a SHACL validation, query, or regular-expression profile.
    /// With raw dataset input, only the original default graph goes into the
    /// named base. With already-projected input, the supplied graph is the base.
    Shacl12Ed20261123,
}

impl RuleDatasetLaw {
    /// The stable identity of this rule dataset law.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Legacy => "legacy",
            Self::Shacl12Ed20261123 => "shacl12-ed-2026-11-23",
        }
    }

    pub(crate) const fn base_graph_iri(self) -> Option<&'static str> {
        match self {
            Self::Legacy => None,
            Self::Shacl12Ed20261123 => Some("urn:graph:base"),
        }
    }

    /// The caller may not supply a named graph that claims the reserved name.
    pub(crate) fn check_base_graph_name(
        self,
        original: &RdfDataset,
    ) -> Result<(), crate::error::ShapesError> {
        if let Some(iri) = self.base_graph_iri()
            && let Some(id) = original.term_id_by_iri(iri)
            && original.named_graphs().any(|graph| graph == id)
        {
            return Err(crate::error::ShapesError::reserved_base_graph("input", iri));
        }
        Ok(())
    }
}

/// A host's rule-execution request.
#[derive(Debug, Clone, Default)]
pub struct RuleOptions {
    /// Caller-owned evaluation time, shared without copying its exact coefficient.
    now: Option<Arc<purrdf_xsd::temporal::DateTime>>,
    /// Initial state of the per-execution SPARQL request-seed sequence.
    entropy_seed: Option<u64>,
    /// The `sh:ruleProcessor` values the host handles, and how.
    processors: Vec<(Term, RuleProcessor)>,
    /// The rule sets to execute together as one; `None` for the default rule set.
    rule_sets: Option<Vec<NamedNode>>,
    /// Whether to track each inferred triple's rule with `sh:sourceRule`.
    source_rules: bool,
    /// The caller's override of the Shapes profile's rule dataset law.
    dataset_law: Option<RuleDatasetLaw>,
    /// The caller's term-generating round limit ([`Self::with_max_term_generating_rounds`]).
    max_term_generating_rounds: Option<u64>,
    /// The caller's generated-term budget ([`Self::with_max_generated_terms`]).
    max_generated_terms: Option<u64>,
    /// The caller's stored-fact limit ([`Self::with_max_stored_facts`]).
    max_stored_facts: Option<u64>,
    /// The caller's join-step limit ([`Self::with_max_join_steps`]).
    max_join_steps: Option<u64>,
    /// How the host names the limits' knobs, for a refusal to name them.
    knobs: LimitKnobs,
    /// Predicates the executed program must never derive.
    never_derive: Option<Arc<purrdf_datalog::admission::NeverDeriveDeclarations>>,
}

impl RuleOptions {
    /// Select the SPARQL dataset law for SHACL inference rules.
    #[must_use]
    pub const fn with_dataset_law(mut self, law: RuleDatasetLaw) -> Self {
        self.dataset_law = Some(law);
        self
    }

    /// The explicitly selected SPARQL dataset law, or legacy without a profile.
    #[must_use]
    pub const fn dataset_law(&self) -> RuleDatasetLaw {
        match self.dataset_law {
            Some(law) => law,
            None => RuleDatasetLaw::Legacy,
        }
    }

    /// The rule dataset law for a Shapes request, honoring explicit overrides.
    pub(crate) fn dataset_law_for(&self, shapes: &Shapes) -> RuleDatasetLaw {
        match self.dataset_law {
            Some(law) => law,
            None if shapes.validation_options.shacl_profile
                == crate::profile::ShaclProfile::ED_20261126 =>
            {
                RuleDatasetLaw::Shacl12Ed20261123
            }
            None => RuleDatasetLaw::Legacy,
        }
    }

    /// Use this exact time for every SPARQL request in the rule execution.
    /// The request configuration owns the value; each query admits its own native
    /// coefficient before evaluation. Cloning the options shares the input.
    #[must_use]
    pub fn with_now(mut self, now: purrdf_xsd::temporal::DateTime) -> Self {
        self.now = Some(Arc::new(now));
        self
    }

    /// Select a reproducible sequence of seeds for the rule execution's queries.
    /// Each SPARQL execution takes one draw from the shared `SplitMix64` law;
    /// preparing a query consumes none. A new inference starts the sequence again.
    #[must_use]
    pub const fn with_entropy_seed(mut self, seed: u64) -> Self {
        self.entropy_seed = Some(seed);
        self
    }

    pub(crate) fn coordinate_scope(&self) -> Option<crate::sparql::coordinates::Scope> {
        crate::sparql::coordinates::enter(self.now.clone(), self.entropy_seed)
    }

    /// Declare that the host handles the `sh:ruleProcessor` value `value` as `processor`.
    #[must_use]
    pub fn with_rule_processor(mut self, value: Term, processor: RuleProcessor) -> Self {
        self.processors.retain(|(known, _)| *known != value);
        self.processors.push((value, processor));
        self
    }

    /// Execute the rule set `iri` instead of the default rule set. SHACL 1.2 Inference
    /// Rules: "A SHACL rules engine is a computer procedure that takes as input a data
    /// graph called the base graph, a shapes graph, and an optional rule set (defaulting
    /// to the default rule set of the shapes graph)" — "The default rule set of a graph
    /// is the set of all rules in the graph."
    #[must_use]
    pub fn with_rule_set(mut self, iri: NamedNode) -> Self {
        self.rule_sets = Some(vec![iri]);
        self
    }

    /// Execute the rule sets `iris` together as a single rule set instead of the default
    /// rule set. SHACL 1.2 Inference Rules at the editor's draft, "Entailment using Rule
    /// Sets": "the rules of all of them are executed together as a single rule set." The rules of each set
    /// include those of the sets it includes; an empty `iris` executes no rule.
    #[must_use]
    pub fn with_rule_sets(mut self, iris: impl IntoIterator<Item = NamedNode>) -> Self {
        self.rule_sets = Some(iris.into_iter().collect());
        self
    }

    /// Track the rule that produced each inferred triple. SHACL 1.2 Inference Rules,
    /// "Tracking the Rule that has produced a Triple": "The property sh:sourceRule can be
    /// used in a reifier of a triple in the inferences graph to link the triple with the
    /// rule. […] If a rule engine adds these triples, the triples MUST NOT be visible to
    /// executing rules" — they are added after the last layer.
    #[must_use]
    pub fn with_source_rules(mut self, track: bool) -> Self {
        self.source_rules = track;
        self
    }

    /// Permit exactly `rounds` TERM-GENERATING rounds: rounds that infer a term the
    /// evaluation graph did not hold — a computed literal, a longer IRI, a fresh blank
    /// node. One more is refused with a [`RuleLimitExceeded`] naming the limit.
    ///
    /// SHACL 1.2 Inference Rules: "Rule engines MAY also report a failure after a
    /// pre-configured maximum iteration count has been exceeded". Whether a rule set that
    /// keeps computing new terms terminates is undecidable, so the limit states a bound,
    /// never a verdict. The DEFAULT is
    /// [`DEFAULT_MAX_TERM_GENERATING_ROUNDS`](purrdf_datalog::seminaive::DEFAULT_MAX_TERM_GENERATING_ROUNDS)
    /// (16,384): a counter stepping to 10,000 completes under it, and a counter with no
    /// bound is refused in well under a second.
    #[must_use]
    pub fn with_max_term_generating_rounds(mut self, rounds: u64) -> Self {
        self.max_term_generating_rounds = Some(rounds);
        self
    }

    /// Permit exactly `terms` GENERATED terms: terms the evaluation added beyond the
    /// input's. One more is refused with a [`RuleLimitExceeded`] naming the budget.
    ///
    /// The DEFAULT is `max(65,536, 4 × N)`, `N` the distinct terms of the base graph (and
    /// of a SPARQL 1.2 RL rule set's data blocks)
    /// ([`EvalOptions::generated_term_budget`](purrdf_datalog::seminaive::EvalOptions::generated_term_budget)):
    /// a rule set whose new terms double every iteration is refused within a few
    /// iterations, long before the round limit, while one whose new terms its data bounds
    /// stays well within it.
    #[must_use]
    pub fn with_max_generated_terms(mut self, terms: u64) -> Self {
        self.max_generated_terms = Some(terms);
        self
    }

    /// Permit an evaluation store of exactly `facts` facts — the base graph's triples, the
    /// rule set's data, and every triple inferred — and refuse one more with a
    /// [`RuleLimitExceeded`] naming the limit.
    ///
    /// Unstated, this capacity setting imposes no logical ceiling on any target.
    /// Physical storage admission still applies. A limit can only refuse; an
    /// admitted run infers the same complete result under any larger ceiling.
    #[must_use]
    pub fn with_max_stored_facts(mut self, facts: u64) -> Self {
        self.max_stored_facts = Some(facts);
        self
    }

    /// Permit exactly `steps` JOIN STEPS — candidate solutions the rule bodies enumerate —
    /// and refuse one more with a [`RuleLimitExceeded`] naming the limit.
    ///
    /// Unstated, this capacity setting imposes no logical ceiling on any target.
    /// A finite setting also bounds a body that enumerates far more candidates
    /// than it infers triples. Counter overflow remains a typed refusal.
    #[must_use]
    pub fn with_max_join_steps(mut self, steps: u64) -> Self {
        self.max_join_steps = Some(steps);
        self
    }

    /// Refuse, before execution, any SRL rule set whose executed program can
    /// derive a predicate these declarations protect. Crate-private: a lowered
    /// SHACL-AF rule has a variable-predicate head, which admission refuses as
    /// undecidable, so the public setter is the SRL one on `InferOptions`.
    #[must_use]
    pub(crate) fn with_never_derive_declarations(
        mut self,
        declarations: purrdf_datalog::admission::NeverDeriveDeclarations,
    ) -> Self {
        self.never_derive = Some(Arc::new(declarations));
        self
    }

    /// The never-derive declarations the executed program is admitted against.
    #[must_use]
    pub(crate) fn never_derive_declarations(
        &self,
    ) -> Option<&purrdf_datalog::admission::NeverDeriveDeclarations> {
        self.never_derive.as_deref()
    }

    /// Name the limits' knobs as the host exposes them, so a refusal tells its caller
    /// what to change in the caller's own terms. The default names this type's methods.
    #[must_use]
    pub fn with_limit_knobs(mut self, knobs: LimitKnobs) -> Self {
        self.knobs = knobs;
        self
    }

    /// The datalog governors these options state.
    #[must_use]
    pub fn eval_options(&self) -> purrdf_datalog::seminaive::EvalOptions {
        let mut options = purrdf_datalog::seminaive::EvalOptions::default();
        if let Some(rounds) = self.max_term_generating_rounds {
            options = options.with_max_term_generating_rounds(rounds);
        }
        if let Some(terms) = self.max_generated_terms {
            options = options.with_max_generated_terms(terms);
        }
        if let Some(facts) = self.max_stored_facts {
            options = options.with_max_stored_facts(facts);
        }
        if let Some(steps) = self.max_join_steps {
            options = options.with_max_join_steps(steps);
        }
        options
    }

    /// How the host names the limits' knobs.
    #[must_use]
    pub fn limit_knobs(&self) -> &LimitKnobs {
        &self.knobs
    }

    /// How the host handles `value`, if it does.
    #[must_use]
    pub fn rule_processor(&self, value: &Term) -> Option<RuleProcessor> {
        self.processors
            .iter()
            .find(|(known, _)| known == value)
            .map(|(_, processor)| *processor)
    }

    /// The rule sets to execute together, if not the default rule set.
    #[must_use]
    pub fn rule_sets(&self) -> Option<&[NamedNode]> {
        self.rule_sets.as_deref()
    }

    /// Whether inferred triples are tracked with `sh:sourceRule`.
    #[must_use]
    pub fn source_rules(&self) -> bool {
        self.source_rules
    }
}

/// How a host names the knobs of the four rule-evaluation limits, so a
/// [`RuleLimitExceeded`] tells its caller what to change in the caller's own terms: a
/// command-line flag, a keyword argument, an option, a parameter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LimitKnobs {
    /// The term-generating round limit's knob.
    rounds: String,
    /// The generated-term budget's knob.
    generated_terms: String,
    /// The stored-fact limit's knob.
    stored_facts: String,
    /// The join-step limit's knob.
    join_steps: String,
}

impl LimitKnobs {
    /// Knobs named `rounds`, `generated_terms`, `stored_facts` and `join_steps`.
    #[must_use]
    pub fn new(
        rounds: impl Into<String>,
        generated_terms: impl Into<String>,
        stored_facts: impl Into<String>,
        join_steps: impl Into<String>,
    ) -> Self {
        Self {
            rounds: rounds.into(),
            generated_terms: generated_terms.into(),
            stored_facts: stored_facts.into(),
            join_steps: join_steps.into(),
        }
    }

    /// The stored-fact limit's knob.
    #[must_use]
    pub fn stored_facts(&self) -> &str {
        &self.stored_facts
    }

    /// The join-step limit's knob.
    #[must_use]
    pub fn join_steps(&self) -> &str {
        &self.join_steps
    }

    /// The term-generating round limit's knob.
    #[must_use]
    pub fn rounds(&self) -> &str {
        &self.rounds
    }

    /// The generated-term budget's knob.
    #[must_use]
    pub fn generated_terms(&self) -> &str {
        &self.generated_terms
    }
}

impl Default for LimitKnobs {
    /// The Rust API's knobs: [`RuleOptions::with_max_term_generating_rounds`],
    /// [`RuleOptions::with_max_generated_terms`], [`RuleOptions::with_max_stored_facts`] and
    /// [`RuleOptions::with_max_join_steps`].
    fn default() -> Self {
        Self::new(
            "RuleOptions::with_max_term_generating_rounds",
            "RuleOptions::with_max_generated_terms",
            "RuleOptions::with_max_stored_facts",
            "RuleOptions::with_max_join_steps",
        )
    }
}

/// Which rule-evaluation limit a run passed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleLimit {
    /// The term-generating round limit ([`RuleOptions::with_max_term_generating_rounds`]).
    TermGeneratingRounds,
    /// The generated-term budget ([`RuleOptions::with_max_generated_terms`]).
    GeneratedTerms,
    /// The stored-fact limit ([`RuleOptions::with_max_stored_facts`]).
    StoredFacts,
    /// The join-step limit ([`RuleOptions::with_max_join_steps`]).
    JoinSteps,
}

impl thin_rust_error::StructuredError for RuleLimit {
    thin_rust_error::error_visit! {
        TermGeneratingRounds => "rule-limit-term-generating-rounds" {},
        GeneratedTerms => "rule-limit-generated-terms" {},
        StoredFacts => "rule-limit-stored-facts" {},
        JoinSteps => "rule-limit-join-steps" {},
    }
}

/// A rule set refused for passing a rule-evaluation limit ([`RuleOptions`]).
///
/// It states the limit, how far past it the run went, the knob that raises it and — for
/// the two term limits — the rules that inferred a new term in the last iteration. It is
/// never a verdict that the rule set diverges: whether it would have terminated is
/// undecidable, and a rule set that needs more states it with the knob this names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleLimitExceeded {
    /// The original complete resource report of the refused evaluation.
    usage: purrdf_datalog::seminaive::BudgetReport,
    limit: RuleLimit,
    observed: u64,
    permitted: u64,
    /// Whether the limit was the caller's rather than the default.
    stated: bool,
    input_terms: u64,
    rules: Vec<String>,
    /// The same rules, as indices into the evaluated rule set.
    indices: Vec<usize>,
    /// The knob that raises the limit, as the host names it.
    knob: String,
}

impl thin_rust_error::StructuredError for RuleLimitExceeded {
    thin_rust_error::error_visit! {
        @record self { usage, limit, observed, permitted, stated, input_terms, rules, indices, knob }
        => "shacl-rule-limit-exceeded" {
            "usage" => Record(&self.usage), "limit" => Record(&self.limit),
            "observed" => Unsigned(u128::from(self.observed)), "permitted" => Unsigned(u128::from(self.permitted)),
            "stated" => Boolean(self.stated), "input_terms" => Unsigned(u128::from(self.input_terms)),
            "rules" => List(self.rules.iter().map(|value| thin_rust_error::ErrorValue::Text(value))),
            "indices" => List(self.indices.iter().map(|value| thin_rust_error::ErrorValue::Unsigned(*value as u128))),
            "knob" => Text(&self.knob),
        }
    }
}

impl RuleLimitExceeded {
    /// Every measured resource and effective limit at the refusal.
    #[must_use]
    pub fn usage(&self) -> &purrdf_datalog::seminaive::BudgetReport {
        &self.usage
    }

    /// Rename the rules by their index into the evaluated rule set.
    pub(crate) fn rename(&mut self, name: impl Fn(usize) -> Option<String>) {
        for (slot, &index) in self.rules.iter_mut().zip(&self.indices) {
            if let Some(renamed) = name(index) {
                *slot = renamed;
            }
        }
    }

    /// The limit passed.
    #[must_use]
    pub fn limit(&self) -> RuleLimit {
        self.limit
    }

    /// What the run reached: term-generating rounds, generated terms, stored facts or join
    /// steps.
    #[must_use]
    pub fn observed(&self) -> u64 {
        self.observed
    }

    /// The limit in force.
    #[must_use]
    pub fn permitted(&self) -> u64 {
        self.permitted
    }

    /// Whether the limit was the caller's rather than the default.
    #[must_use]
    pub fn stated(&self) -> bool {
        self.stated
    }

    /// The distinct terms of the evaluation's input.
    #[must_use]
    pub fn input_terms(&self) -> u64 {
        self.input_terms
    }

    /// The rules that inferred a new term in the last iteration, as the rule set names
    /// them, in rule order. Empty for the stored-fact and join-step limits, which no one
    /// rule passes.
    #[must_use]
    pub fn rules(&self) -> &[String] {
        &self.rules
    }

    /// The knob that raises the limit, as the host names it.
    #[must_use]
    pub fn knob(&self) -> &str {
        &self.knob
    }
}

impl std::fmt::Display for RuleLimitExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let rules = if self.rules.is_empty() {
            String::new()
        } else {
            format!(
                "; {} inferred a new term in the last iteration",
                self.rules.join(", ")
            )
        };
        match self.limit {
            RuleLimit::TermGeneratingRounds => write!(
                f,
                "the rules exceeded the term-generating round limit: {} rounds inferred a \
                 term the evaluation graph did not hold, past the limit of {} ({}){rules} \
                 (SHACL 1.2 Inference Rules: \"Rule engines MAY also report a failure after a \
                 pre-configured maximum iteration count has been exceeded\"); if the rule set \
                 terminates, raise the limit with {}",
                self.observed,
                self.permitted,
                if self.stated {
                    "the caller's limit"
                } else {
                    "the default"
                },
                self.knob,
            ),
            RuleLimit::GeneratedTerms => write!(
                f,
                "the rules exceeded the generated-term budget: {} terms were inferred beyond \
                 the input's {} terms, past the budget of {} ({}){rules}; if the rule set \
                 terminates, raise the budget with {}",
                self.observed,
                self.input_terms,
                self.permitted,
                if self.stated {
                    "the caller's budget".to_owned()
                } else {
                    format!(
                        "the default, max({}, {} per input term)",
                        purrdf_datalog::seminaive::GENERATED_TERM_BUDGET_FLOOR,
                        purrdf_datalog::seminaive::GENERATED_TERMS_PER_INPUT_TERM
                    )
                },
                self.knob,
            ),
            RuleLimit::StoredFacts => write!(
                f,
                "the rules exceeded the stored-fact limit: {} facts observed, {} permitted \
                 ({}); raise it with {}",
                self.observed,
                self.permitted,
                capacity_origin(self.stated),
                self.knob,
            ),
            RuleLimit::JoinSteps => write!(
                f,
                "the rules exceeded the join-step limit: {} join steps observed, {} permitted \
                 ({}); raise it with {}",
                self.observed,
                self.permitted,
                capacity_origin(self.stated),
                self.knob,
            ),
        }
    }
}

/// Where a stored-fact or join-step limit came from, for a diagnostic.
const fn capacity_origin(stated: bool) -> &'static str {
    if stated {
        "the caller's limit"
    } else {
        "the unlimited setting"
    }
}

impl std::error::Error for RuleLimitExceeded {}

/// A failed rule execution with its original typed cause and observed contexts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleExecutionError {
    /// Original failure; cancellation and resource reports are not rendered away.
    pub cause: Box<RulesError>,
    /// Supplied coordinates and all contexts captured before the failure.
    pub coordinates: RuleCoordinates,
}

impl thin_rust_error::StructuredError for RuleExecutionError {
    thin_rust_error::error_visit! {
        @record self { cause, coordinates } => "shacl-rule-execution" {
            "cause" => Cause(self.cause.as_ref()), "coordinates" => Record(&self.coordinates),
        }
    }
}
impl RuleExecutionError {
    /// Recover the original typed cause after retaining this execution's receipt.
    #[must_use]
    pub fn into_cause(self) -> RulesError {
        match *self.cause {
            RulesError::Execution(error) => error.into_cause(),
            cause => cause,
        }
    }
    /// The original typed shapes cause through any nested rule invocation.
    #[must_use]
    pub const fn original_shapes(&self) -> Option<&crate::error::ShapesError> {
        match &*self.cause {
            RulesError::Shapes(error) => Some(error),
            RulesError::Execution(error) => error.original_shapes(),
            _ => None,
        }
    }
    /// Preserve whether the original failure was operational or an input refusal.
    #[must_use]
    pub const fn failure_class(&self) -> crate::error::FailureClass {
        match &*self.cause {
            RulesError::Shapes(error) => error.failure_class(),
            RulesError::Execution(error) => error.failure_class(),
            RulesError::LimitExceeded(_) | RulesError::Stopped { .. } => {
                crate::error::FailureClass::Processor
            }
            RulesError::Failed(_) | RulesError::WellFormedness(_) | RulesError::Schedule { .. } => {
                crate::error::FailureClass::Evaluation
            }
        }
    }
}
impl std::fmt::Display for RuleExecutionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.cause.fmt(f)
    }
}
impl std::error::Error for RuleExecutionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.cause.as_ref())
    }
}

/// Why [`crate::srl::evaluate`] refused: a passed rule-evaluation limit, or any other
/// failure, as the engine's diagnostic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RulesError {
    /// A native Datalog compilation, scheduling or execution refusal.
    Schedule {
        /// Human-readable diagnostic with authored rule names.
        detail: String,
        /// Original rule indices, evidence and refusal operands.
        cause: Box<purrdf_datalog::seminaive::EvalError>,
    },
    /// Original violated rule condition and native operands.
    WellFormedness(srl::ir::WellFormednessError),
    /// Executed contexts retained beside the original failure.
    Execution(Box<RuleExecutionError>),
    /// A typed shapes or data materialization refusal.
    Shapes(crate::error::ShapesError),
    /// The rule set passed a rule-evaluation limit ([`RuleOptions`]).
    LimitExceeded(Box<RuleLimitExceeded>),
    /// Cooperative cancellation retains the original native stopped cause.
    Stopped {
        /// The Datalog stopped error, including its original usage report.
        cause: Box<purrdf_datalog::seminaive::EvalError>,
    },
    /// Any other failure.
    Failed(String),
}

impl thin_rust_error::StructuredError for RulesError {
    thin_rust_error::error_visit! {
        Execution(cause) => "shacl-rules-execution" { "cause" => Cause(cause.as_ref()) },
        Shapes(cause) => "shacl-rules-shapes" { "cause" => Cause(cause) },
        LimitExceeded(cause) => "shacl-rules-limit-exceeded" { "cause" => Cause(cause.as_ref()) },
        Stopped { cause } => "shacl-rules-stopped" { "cause" => Cause(cause.as_ref()) },
        Schedule { detail, cause } => "shacl-rules-schedule" { "detail" => Message(detail), "cause" => Cause(cause.as_ref()) },
        WellFormedness(cause) => "shacl-rules-well-formedness" { "cause" => Cause(cause) },
        Failed(message) => "shacl-rules-failed" { "message" => Text(message) },
    }
}

impl RulesError {
    /// A passed limit, from the datalog report of the refused run.
    pub(crate) fn limit_exceeded(
        limit: RuleLimit,
        rules: Vec<(usize, String)>,
        report: purrdf_datalog::seminaive::BudgetReport,
        knobs: &LimitKnobs,
    ) -> Self {
        let (indices, rules) = rules.into_iter().unzip();
        let (observed, permitted, stated, knob) = match limit {
            RuleLimit::TermGeneratingRounds => (
                report.term_generating_rounds(),
                report.term_generating_round_limit(),
                report.term_generating_round_limit_stated(),
                knobs.rounds(),
            ),
            RuleLimit::GeneratedTerms => (
                report.generated_terms(),
                report.generated_term_budget(),
                report.generated_term_budget_stated(),
                knobs.generated_terms(),
            ),
            RuleLimit::StoredFacts => (
                u64::try_from(report.observed_stored_facts()).unwrap_or(u64::MAX),
                report.stored_fact_limit(),
                report.stored_fact_limit_stated(),
                knobs.stored_facts(),
            ),
            RuleLimit::JoinSteps => (
                report.join_steps(),
                report.join_step_limit(),
                report.join_step_limit_stated(),
                knobs.join_steps(),
            ),
        };
        Self::LimitExceeded(Box::new(RuleLimitExceeded {
            usage: report,
            limit,
            observed,
            permitted,
            stated,
            input_terms: report.input_terms(),
            rules,
            indices,
            knob: knob.to_owned(),
        }))
    }
}

impl std::fmt::Display for RulesError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Execution(error) => error.fmt(f),
            Self::Shapes(error) => error.fmt(f),
            Self::LimitExceeded(limit) => write!(f, "SHACL rules did not complete: {limit}"),
            Self::Stopped { cause } => cause.fmt(f),
            Self::WellFormedness(error) => error.fmt(f),
            Self::Failed(message)
            | Self::Schedule {
                detail: message, ..
            } => f.write_str(message),
        }
    }
}

impl std::error::Error for RulesError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Execution(error) => Some(error.as_ref()),
            Self::Shapes(error) => Some(error),
            Self::LimitExceeded(error) => Some(error.as_ref()),
            Self::Stopped { cause } | Self::Schedule { cause, .. } => Some(cause.as_ref()),
            Self::WellFormedness(error) => Some(error),
            Self::Failed(_) => None,
        }
    }
}

thin_rust_error::variant_from!(RulesError {
    Shapes(crate::error::ShapesError),
    Failed(String),
});

impl From<RulesError> for String {
    fn from(error: RulesError) -> Self {
        error.to_string()
    }
}

// ── Entry points ────────────────────────────────────────────────────────────────

/// Execute the shapes graph's rules over `data` and return the dataset of the base
/// graph plus every inferred triple. The default rule set, with no rule processor
/// registered.
///
/// The rules read and write the FLATTENED default graph (the same projection the
/// validator operates over, exposed by [`ShaclData::core`]). The result is
/// deterministic: byte-stable across runs, under isomorphic input relabeling, and under
/// permutation of the shapes graph's insertion order.
///
/// # Errors
///
/// See [`infer`].
pub fn apply_rules(
    data: &ShaclData,
    shapes: &Shapes,
) -> Result<Arc<RdfDataset>, crate::error::ShapesError> {
    infer(data, shapes, &RuleOptions::default()).map(|inference| Arc::clone(inference.dataset()))
}

/// Execute the shapes graph's rules over `data` under `options`.
///
/// # Errors
///
/// A failure the specification makes one: a `sh:ruleProcessor` value the host has not
/// registered, on a rule or on any rule set; a requested rule set the shapes graph does
/// not declare; a rule or expression that fails during execution; a rule set that keeps
/// inferring new terms past a rule-evaluation limit, or that holds or enumerates more than
/// the selected stored-fact or join-step limit permits ([`RuleLimitExceeded`]).
pub fn infer(
    data: &ShaclData,
    shapes: &Shapes,
    options: &RuleOptions,
) -> Result<Inference, crate::error::ShapesError> {
    infer_complete(data, shapes, options)
        .map_err(crate::report::CompleteValidationError::into_shapes)
}

/// Execute rules under the shapes' current dated/native request, preserving
/// typed admission and resource refusals independently of rule failure.
/// # Errors
/// Returns the actual current profile, source, governor or rule-execution refusal.
pub fn infer_complete(
    data: &ShaclData,
    shapes: &Shapes,
    options: &RuleOptions,
) -> Result<Inference, crate::report::CompleteValidationError> {
    infer_complete_from(data, GrammarAdmittedShapes::admit(shapes)?, options, None)
}

fn infer_complete_from(
    data: &ShaclData,
    admitted: GrammarAdmittedShapes<'_>,
    options: &RuleOptions,
    original: Option<&RdfDataset>,
) -> Result<Inference, crate::report::CompleteValidationError> {
    let shapes = admitted.shapes();
    let execute = || {
        infer_from(
            data,
            admitted,
            options,
            srl::eval::Reexecution::Incremental,
            original,
        )
        .map_err(crate::report::CompleteValidationError::execution)
    };
    crate::profile::Request::run_rules(shapes, execute)
}

/// The four rule-evaluation limits a host names, each `None` for the engine default.
///
/// [`run_rules`] turns them into the one [`RuleOptions`] (a SHACL shapes graph's rules) or
/// [`srl::InferOptions`] (a SPARQL 1.2 RL rule set) the run is bounded by, so every host's
/// rules run — the command line, Python, WebAssembly, C, and the entailment service — is
/// bounded identically by the same knobs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RuleLimits {
    /// The term-generating round limit.
    pub max_term_generating_rounds: Option<u64>,
    /// The generated-term budget.
    pub max_generated_terms: Option<u64>,
    /// The stored-fact limit.
    pub max_stored_facts: Option<u64>,
    /// The join-step limit.
    pub max_join_steps: Option<u64>,
}

impl RuleLimits {
    /// The [`RuleOptions`] these limits describe, a refusal naming `knobs`.
    #[must_use]
    pub fn rule_options(&self, knobs: LimitKnobs) -> RuleOptions {
        let mut options = RuleOptions::default().with_limit_knobs(knobs);
        if let Some(rounds) = self.max_term_generating_rounds {
            options = options.with_max_term_generating_rounds(rounds);
        }
        if let Some(terms) = self.max_generated_terms {
            options = options.with_max_generated_terms(terms);
        }
        if let Some(facts) = self.max_stored_facts {
            options = options.with_max_stored_facts(facts);
        }
        if let Some(steps) = self.max_join_steps {
            options = options.with_max_join_steps(steps);
        }
        options
    }

    /// The [`srl::InferOptions`] these limits describe, a refusal naming `knobs`.
    #[must_use]
    pub fn infer_options(&self, knobs: LimitKnobs) -> srl::InferOptions {
        let mut options = srl::InferOptions::default().with_limit_knobs(knobs);
        if let Some(rounds) = self.max_term_generating_rounds {
            options = options.with_max_term_generating_rounds(rounds);
        }
        if let Some(terms) = self.max_generated_terms {
            options = options.with_max_generated_terms(terms);
        }
        if let Some(facts) = self.max_stored_facts {
            options = options.with_max_stored_facts(facts);
        }
        if let Some(steps) = self.max_join_steps {
            options = options.with_max_join_steps(steps);
        }
        options
    }
}

/// The rule set a [`run_rules`] call executes: exactly one of the two rule languages, which
/// neither specification defines running as one.
#[derive(Debug, Clone, Copy)]
pub enum RuleSource<'a> {
    /// The SHACL-AF rules of a parsed shapes graph.
    Shapes(&'a Shapes),
    /// A checked SPARQL 1.2 RL rule set.
    Srl(&'a srl::RuleSetDocument),
}

/// Run `source`'s rules over `data` under `limits` — the ONE rules-dispatch entry every
/// host uses (the `purrdf rules` command, the Python, WebAssembly and C rules entry points
/// through `purrdf_validate::apply_rules_to_ntriples`, and the entailment service), so a
/// rules run of the same rule set over the same data is the same [`Inference`] whichever
/// host asks. A SHACL shapes graph's data is projected into the SHACL evaluation view
/// first; a SPARQL 1.2 RL rule set uses its existing inference projection.
///
/// # Errors
///
/// The refusal's text: as [`infer`] for a shapes graph, and the [`srl::SrlError`] for a
/// rule set that fails during execution or passes a limit; `knobs` names what to change.
pub fn run_rules(
    source: RuleSource<'_>,
    data: &RdfDataset,
    limits: &RuleLimits,
    knobs: LimitKnobs,
) -> Result<Inference, crate::error::ShapesError> {
    run_rules_with_options(source, data, &limits.rule_options(knobs))
}

/// Run either rule source with the caller's native execution options.
///
/// This is the shared dispatch used by [`run_rules`], retaining its projection,
/// static checks and refusal behavior while honoring supplied time and entropy.
/// When the named base is selected, it reads the original RDF default graph,
/// before the growing default graph's SHACL projection flattens named input.
/// Existing program identities and proof text do not become execution identities.
///
/// # Errors
/// The errors of [`run_rules`], under the limits and knob names in `options`.
pub fn run_rules_with_options(
    source: RuleSource<'_>,
    data: &RdfDataset,
    options: &RuleOptions,
) -> Result<Inference, crate::error::ShapesError> {
    match source {
        RuleSource::Shapes(shapes) => {
            let admitted = GrammarAdmittedShapes::admit(shapes)?;
            let law = options.dataset_law_for(shapes);
            law.check_base_graph_name(data)?;
            let original = law.base_graph_iri().map(|_| data);
            let projected = crate::engine::project_dataset(data)?;
            let holder = ShaclData::new(Arc::clone(&projected), projected, None);
            infer_complete_from(&holder, admitted, options, original)
                .map_err(crate::report::CompleteValidationError::into_shapes)
        }
        RuleSource::Srl(_) if options.dataset_law() != RuleDatasetLaw::Legacy => Err(format!(
            "rule dataset law {} requires a SHACL shapes graph, not a SPARQL 1.2 RL rule set",
            options.dataset_law().id()
        )
        .into()),
        RuleSource::Srl(document) => srl::infer(
            document,
            data,
            &srl::InferOptions::from_rules(options.clone()),
        )
        .map_err(crate::error::ShapesError::from),
    }
}

/// [`infer`], re-executing iterating shape rules as `reexecution` says.
#[cfg(test)]
pub(crate) fn infer_with(
    data: &ShaclData,
    shapes: &Shapes,
    options: &RuleOptions,
    reexecution: srl::eval::Reexecution,
) -> Result<Inference, crate::error::ShapesError> {
    infer_from(
        data,
        GrammarAdmittedShapes::admit(shapes)?,
        options,
        reexecution,
        None,
    )
}

/// The projected data drives rule execution. When a raw dataset is supplied,
/// its original default graph alone is the named base. The carrier `D` holds the
/// base graph plus the inferred triples.
pub(crate) fn infer_from<D: Entailed>(
    data: &ShaclData,
    admitted: GrammarAdmittedShapes<'_>,
    options: &RuleOptions,
    reexecution: srl::eval::Reexecution,
    original: Option<&RdfDataset>,
) -> Result<Inference<D>, crate::error::ShapesError> {
    let shapes = admitted.shapes();
    // Declared SHACL-AF functions, and any caller-injected custom aggregates, are in
    // scope for node expressions and CONSTRUCT bodies for the whole run; the guards
    // restore the previous tables on drop.
    let _function_scope = crate::sparql::enter_function_scope(crate::sparql::bind_in_current_env(
        shapes,
        data.shapes_graph_iri(),
    )?);
    let _aggregate_scope = crate::sparql::enter_aggregate_scope(Arc::clone(&shapes.aggregates));
    let rule_set = shacl_rule_set(shapes, options)?;
    srl::eval::evaluate_from(
        &rule_set,
        data,
        admitted,
        options,
        reexecution,
        None,
        original,
    )
    .map_err(|error| match error {
        RulesError::Execution(error) => crate::error::ShapesError::RuleExecution(error),
        RulesError::Shapes(error) => error,
        RulesError::WellFormedness(error) => crate::error::ShapesError::RuleWellFormedness(error),
        error => crate::error::ShapesError::Invalid(error.to_string()),
    })
}

/// Execute the shapes graph's rules over a frozen [`RdfDataset`]: build the SHACL
/// projection, run [`apply_rules`], and return the entailed dataset (mirrors
/// [`validate_dataset`](crate::engine::validate_dataset)).
///
/// # Errors
///
/// Returns `Err(String)` when the SHACL projection cannot be frozen or when rule
/// application fails (see [`infer`]).
pub fn entail_dataset(
    data: &RdfDataset,
    shapes: &Shapes,
) -> Result<Arc<RdfDataset>, crate::error::ShapesError> {
    run_rules_with_options(RuleSource::Shapes(shapes), data, &RuleOptions::default())
        .map(|inference| Arc::clone(inference.dataset()))
}

/// Lower the shapes graph's rules — the default rule set, or the one `options` names —
/// to the rule-set IR.
///
/// Every `sh:ruleProcessor` value the rules engine encounters is checked first: those of
/// every rule set the shapes graph declares, since "a rules engine that encounters rules
/// or rule sets with a value for sh:ruleProcessor that they are unable to handle MUST
/// report a failure" and a declared rule set is encountered whether or not it is
/// executed, and those of every rule executed.
///
/// A rule linked from several shapes is ONE rule executed for the target nodes of each
/// linked, non-deactivated shape.
///
/// # Errors
///
/// An unregistered rule processor, or a requested rule set that is not declared.
pub fn shacl_rule_set<'a>(
    shapes: &'a Shapes,
    options: &RuleOptions,
) -> Result<srl::ir::RuleSet<'a>, RuleAdmissionError> {
    for set in &shapes.rules.rule_sets {
        for value in &set.processors {
            if options.rule_processor(value).is_none() {
                return Err(RuleAdmissionError::processor(
                    Term::NamedNode(set.id.clone()),
                    value.clone(),
                    true,
                ));
            }
        }
    }
    let members = match options.rule_sets() {
        None => None,
        Some(iris) => Some(rule_set_members(&shapes.rules.rule_sets, iris)?),
    };
    let selected = |rule: &Rule| members.as_ref().is_none_or(|set| set.contains(&rule.id));

    // Shape rules: one IR rule per rule node, linked to every non-deactivated shape.
    let mut linked: Vec<(&'a Rule, Vec<&'a Shape>)> = Vec::new();
    for shape in &shapes.node_shapes {
        for rule in &shape.rules {
            if !selected(rule) {
                continue;
            }
            match linked.iter_mut().find(|(known, _)| known.id == rule.id) {
                Some((_, shapes)) => {
                    if !shape.deactivated {
                        shapes.push(shape);
                    }
                }
                None => linked.push((
                    rule,
                    if shape.deactivated {
                        Vec::new()
                    } else {
                        vec![shape]
                    },
                )),
            }
        }
    }
    let mut rules: Vec<srl::ir::IrRule<'a>> = Vec::new();
    for (rule, shapes) in linked {
        check_rule_processors(rule, options)?;
        // A rule linked only from deactivated shapes executes for no focus node; it is
        // still checked, and it is still a shape rule rather than a global one.
        if !rule.deactivated && !shapes.is_empty() {
            rules.push(ir_rule(rule, shapes));
        }
    }
    for rule in &shapes.rules.global_rules {
        if shapes.validation_options().shacl_profile == crate::profile::ShaclProfile::REC_20170720
            && matches!(rule.body, RuleBody::Triple { .. })
        {
            continue;
        }
        if selected(rule) {
            check_rule_processors(rule, options)?;
            if !rule.deactivated {
                rules.push(ir_rule(rule, Vec::new()));
            }
        }
    }
    Ok(srl::ir::RuleSet {
        rules,
        data: Vec::new(),
        scheduling: srl::ir::Scheduling::Declared,
    })
}

/// Refuse a rule whose `sh:ruleProcessor` the host has not registered.
fn check_rule_processors(rule: &Rule, options: &RuleOptions) -> Result<(), RuleAdmissionError> {
    for value in &rule.processors {
        if options.rule_processor(value).is_none() {
            return Err(RuleAdmissionError::processor(
                rule.id.clone(),
                value.clone(),
                false,
            ));
        }
    }
    Ok(())
}

/// The IR rule of a SHACL rule linked from `shapes` (none for a global rule).
///
/// A global SPARQL rule whose CONSTRUCT is a conjunctive pattern is its element reading
/// ([`srl::sparql_rule`]), evaluated semi-naively under compatibility execution.
/// A selected dated query law keeps the producer route so the whole authored
/// query is admitted at its actual scheduled execution, including an empty
/// solution bag. This IR is rebuilt for each rule operation, not cached in a
/// prepared shapes model or serialized product.
fn ir_rule<'a>(rule: &'a Rule, shapes: Vec<&'a Shape>) -> srl::ir::IrRule<'a> {
    let elements = match &rule.body {
        RuleBody::Sparql {
            construct,
            parameters,
        } if shapes.is_empty()
            && parameters.is_empty()
            && crate::query_law::current().is_none() =>
        {
            srl::sparql_rule::elements(construct)
        }
        _ => None,
    };
    srl::ir::IrRule {
        id: rule.id.clone(),
        body: elements.map_or_else(
            || srl::ir::IrRuleBody::Shacl(srl::ir::ShaclProducer { rule, shapes }),
            srl::ir::IrRuleBody::Elements,
        ),
        schedule: srl::ir::DeclaredSchedule {
            layer: rule.layer_value(),
            order: rule.order_value(),
            run_once: rule.run_once,
        },
        expected_predicates: rule.expected_predicates.clone(),
    }
}

/// The rules of the rule sets `iris`, their included rule sets' transitively.
///
/// # Errors
///
/// When an IRI, or a rule set it includes, is not a declared rule set.
fn rule_set_members(
    sets: &[RuleSetDeclaration],
    iris: &[NamedNode],
) -> Result<Vec<Term>, RuleAdmissionError> {
    let mut members: Vec<Term> = Vec::new();
    let mut pending = iris.to_vec();
    let mut seen: Vec<NamedNode> = Vec::new();
    while let Some(next) = pending.pop() {
        if seen.contains(&next) {
            continue;
        }
        let Some(set) = sets.iter().find(|set| set.id == next) else {
            return Err(RuleAdmissionError::missing_set(next));
        };
        members.extend(set.rules.iter().cloned());
        pending.extend(set.includes.iter().cloned());
        seen.push(next);
    }
    Ok(members)
}

// ── Producers: one execution of one SHACL rule ──────────────────────────────────

/// Which of a shape rule's focus nodes one execution runs the rule for.
///
/// The SHACL execution runs a shape rule for every focus node, every iteration. Within
/// one layer the evaluation graph only grows, and the rule's answer for one focus node
/// is a function of that node, the rule's constants and the triples its read set
/// ([`crate::srl::reads`]) matches — so a focus node already executed, over a graph that
/// has gained no triple the rule reads for it since, would yield only triples the graph
/// already holds. [`Self::Changed`] and [`Self::Incremental`] carry the record that lets
/// the rules engine skip exactly those executions.
pub(crate) enum FocusSelection<'m> {
    /// Every focus node, with no record kept: a global or volatile rule, or the full
    /// re-execution the incremental one is proven against.
    Every,
    /// Every focus node, replacing the record: the record is fresh, or a retraction
    /// rebuilt the evaluation graph since it was written.
    Changed(&'m mut FocusRecord),
    /// The graph has only grown, by `gained`, since the record was written: execute the
    /// focus nodes the record does not hold and those a gained triple the rule `reads`
    /// is about, and add them to it. A gained triple the rule reads for every focus node
    /// makes this [`Self::Changed`].
    Incremental {
        /// The record.
        record: &'m mut FocusRecord,
        /// The rule's read set.
        reads: &'m [ReadPattern],
        /// The triples the evaluation graph gained since the record was written.
        gained: Vec<[Term; 3]>,
    },
}

/// The focus nodes a shape rule was executed for since the graph last gained a triple
/// the rule reads for them, one set per linked shape.
///
/// For a shape whose focus nodes [`discover`] can find from the gained triples alone,
/// the set is exactly the shape's eligible focus nodes, so it answers for them without
/// resolving the shape's targets again.
#[derive(Debug, Default)]
pub(crate) struct FocusRecord {
    /// Per linked shape, in [`crate::srl::ir::ShaclProducer::shapes`] order.
    executed: Vec<FastSet<Term>>,
}

/// Whether `term` is or nests a blank node, found over [`Term::visit_nested`]'s work
/// list.
pub(crate) fn term_mentions_blank(term: &Term) -> bool {
    term.visit_nested(|term| {
        if matches!(term, Term::BlankNode(_)) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .is_break()
}

/// Whether an IRI anchor admits `term`.
fn anchor_admits(anchor: &Anchor, term: &Term) -> bool {
    match anchor {
        Anchor::Any | Anchor::Focus => true,
        Anchor::Iri(iri) => matches!(term, Term::NamedNode(node) if node.as_str() == iri),
    }
}

/// The focus nodes the `gained` triples change the answer for, or `None` when one of
/// them changes it for every focus node — it matches a pattern with no focus position,
/// or mentions a blank node, whose label the analysis does not compare.
fn affected_focus_nodes(reads: &[ReadPattern], gained: &[[Term; 3]]) -> Option<FastSet<Term>> {
    let mut affected = FastSet::default();
    for triple in gained {
        let [subject, predicate, object] = triple;
        for pattern in reads {
            let predicate_matches = pattern.predicate.as_ref().is_none_or(
                |iri| matches!(predicate, Term::NamedNode(node) if node.as_str() == iri),
            );
            if !predicate_matches
                || !anchor_admits(&pattern.subject, subject)
                || !anchor_admits(&pattern.object, object)
            {
                continue;
            }
            if triple.iter().any(term_mentions_blank) {
                return None;
            }
            let focus_subject = pattern.subject == Anchor::Focus;
            let focus_object = pattern.object == Anchor::Focus;
            if !focus_subject && !focus_object {
                return None;
            }
            if focus_subject {
                affected.insert(subject.clone());
            }
            if focus_object {
                affected.insert(object.clone());
            }
        }
    }
    Some(affected)
}

/// Whether the focus nodes `rule` is executed for under `shape` are selected by the
/// triples of the graph alone: every target is `sh:targetClass`, an implicit class,
/// `sh:targetSubjectsOf`, `sh:targetObjectsOf` or a constant `sh:targetNode`, the rule
/// has no condition, and no node expression deactivates the shape.
///
/// Such a selection only grows as the graph does, and it is the same for two graphs
/// that hold the same triples whatever numbers their terms have. A SPARQL target, a
/// node-expression target, `sh:targetWhere`, a condition and a node-expression
/// `sh:deactivated` are decided over the graph as it stands, and may select by an
/// order the triples do not fix.
fn selects_by_core_targets(rule: &Rule, shape: &Shape) -> Result<bool, crate::error::ShapesError> {
    let definition = shape.resolved_in(shape.owner.as_deref())?;
    Ok(rule.conditions.is_empty()
        && definition.deactivated_when.is_empty()
        && shape.targets.iter().all(|target| {
            matches!(
                target,
                Target::Class(_)
                    | Target::ImplicitClass(Term::NamedNode(_))
                    | Target::SubjectsOf(_)
                    | Target::ObjectsOf(_)
                    | Target::Node(_)
            )
        }))
}

/// Whether every execution of `rule` for `shapes` answers by the evaluation graph as a
/// set of triples: its body does not
/// [answer by row order](srl::reads::answers_by_row_order) and each linked shape
/// [selects its focus nodes by core targets](selects_by_core_targets). The inference of
/// such a rule is the same over two graphs that hold the same triples, whatever numbers
/// their terms have.
///
/// A rule that mints blank nodes, selects by an order the triples do not fix, folds a
/// `SUM`, `AVG`, `MIN` or `MAX`, or checks a shape in a node expression answers by the
/// order of its solutions, which follows the term numbering of the graph it reads.
///
/// # Errors
///
/// When a linked shape does not resolve.
pub(crate) fn answers_by_set(
    rule: &Rule,
    shapes: &[&Shape],
) -> Result<bool, crate::error::ShapesError> {
    if srl::reads::answers_by_row_order(rule) {
        return Ok(false);
    }
    for shape in shapes {
        if !selects_by_core_targets(rule, shape)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The focus nodes `shape` gains from the `gained` triples, found from those triples
/// alone — or `None` when they cannot be: the shape does not
/// [select its focus nodes by core targets](selects_by_core_targets), or a gained
/// triple is an `rdfs:subClassOf` (which can make every instance of a class an instance
/// of another) or an `sh:shape` (an explicit shape target).
///
/// Those targets only grow as the graph does, so the shape's focus nodes are its
/// earlier ones plus the nodes a gained triple makes targets: the subject of a gained
/// `rdf:type` that is now a SHACL instance of a target class, the subject (object) of a
/// gained triple with a `sh:targetSubjectsOf` (`sh:targetObjectsOf`) predicate.
fn discover(
    data: &ShaclData,
    rule: &Rule,
    shape: &Shape,
    gained: &[[Term; 3]],
) -> Result<Option<Vec<Term>>, crate::error::ShapesError> {
    if !selects_by_core_targets(rule, shape)? {
        return Ok(None);
    }
    let classes: Vec<&str> = shape
        .targets
        .iter()
        .filter_map(|target| match target {
            Target::Class(class) | Target::ImplicitClass(Term::NamedNode(class)) => {
                Some(class.as_str())
            }
            _ => None,
        })
        .collect();
    let is = |term: &Term, iri: &str| matches!(term, Term::NamedNode(node) if node.as_str() == iri);
    let view = data.core_view();
    let mut found = Vec::new();
    for [subject, predicate, object] in gained {
        if is(predicate, crate::model::rdfs::SUB_CLASS_OF) || is(predicate, sh::SHAPE) {
            return Ok(None);
        }
        for target in &shape.targets {
            match target {
                Target::SubjectsOf(p) if is(predicate, p.as_str()) => found.push(subject.clone()),
                Target::ObjectsOf(p) if is(predicate, p.as_str()) => found.push(object.clone()),
                _ => {}
            }
        }
        if !classes.is_empty() && is(predicate, rdf::TYPE) {
            let subject_id = crate::data::resolve_id(view, subject);
            let instance = subject_id.is_some_and(|subject_id| {
                classes.iter().any(|class| {
                    view.term_id_by_iri(class)
                        .is_some_and(|class_id| data.class_view().is_instance(subject_id, class_id))
                })
            });
            if instance {
                found.push(subject.clone());
            }
        }
    }
    Ok(Some(found))
}

impl FocusRecord {
    /// The executed set of the `shape`-th linked shape.
    fn slot(&mut self, shape: usize) -> &mut FastSet<Term> {
        if self.executed.len() <= shape {
            self.executed.resize_with(shape + 1, FastSet::default);
        }
        &mut self.executed[shape]
    }
}

/// The focus nodes of `shape` that conform to every condition of `rule`, in canonical
/// order: the target nodes the rule is executed for.
fn eligible_focus_nodes(
    data: &ShaclData,
    rule: &Rule,
    shape: &Shape,
    request: &crate::engine::ValidationRequest,
) -> Result<Vec<Term>, crate::error::ShapesError> {
    let plan = RulePlan::of(data, shape, &rule.conditions, request)?;
    // Read once per resolution, polled per focus node: a governed rule application stops
    // (and a host slicing its signal into yields gets the event loop back) between the
    // condition checks of successive focus nodes; the ungoverned path pays one branch.
    let governors = crate::sparql::current_governors();
    let shape_plan = plan.shape_plan()?;
    let mut focus_nodes = Vec::new();
    for focus in plan.focus_nodes(data)? {
        crate::sparql::poll_between_evaluations(governors.as_deref())?;
        // SHACL 1.2 Inference Rules: a shape rule is executed "for each target node of
        // each of the linked and non-deactivated shapes", and Core decides a shape's
        // deactivation per focus node when its `sh:deactivated` is a node expression.
        if crate::constraints::deactivated_at(
            data,
            shape_plan,
            0,
            &crate::engine::FocusNode::resolve(data.core_view(), &focus),
            &shape.id,
            shape_plan.deactivated_when()?,
        )? {
            continue;
        }
        if conditions_hold(data, &focus, &plan)? {
            focus_nodes.push(focus);
        }
    }
    Ok(focus_nodes)
}

/// Execute one SHACL rule over the evaluation graph `data` and return the triples it
/// infers, well-formed ones only.
///
/// `mint` numbers this execution: every blank node the execution mints carries it, so no
/// two executions ever mint the same blank node. A SPARQL shape rule draws one number per
/// ELIGIBLE focus node whether or not `selection` executes it, so the labels every
/// execution mints are the same under every selection.
///
/// # Errors
///
/// When a condition, a node expression or the CONSTRUCT query fails to evaluate.
pub(crate) fn execute_rule(
    data: &ShaclData,
    rule: &Rule,
    shapes: &[&Shape],
    request: &crate::engine::ValidationRequest,
    shapes_graph_iri: Option<&str>,
    mint: &mut dyn FnMut() -> u64,
    mut selection: FocusSelection<'_>,
) -> Result<Vec<[Term; 3]>, crate::error::ShapesError> {
    let mut out: Vec<[Term; 3]> = Vec::new();
    if shapes.is_empty() {
        match &rule.body {
            RuleBody::Triple {
                subject,
                predicate,
                object,
            } => global_triple_rule(
                data,
                request,
                subject.as_ref(),
                predicate.as_ref(),
                object.as_ref(),
                mint(),
                &mut out,
            )?,
            RuleBody::Sparql {
                construct,
                parameters,
            } => sparql_rule_execution(
                data,
                &SparqlExecution {
                    rule,
                    construct,
                    parameters,
                    focus_nodes: None,
                    shape: None,
                    shapes_graph_iri,
                },
                mint,
                &mut out,
            )?,
        }
        return Ok(out);
    }
    let affected = match &selection {
        FocusSelection::Incremental { reads, gained, .. } => affected_focus_nodes(reads, gained),
        FocusSelection::Every | FocusSelection::Changed(_) => Some(FastSet::default()),
    };
    // A gained triple the rule reads for every focus node re-executes every one.
    let affected = match (affected, selection) {
        (Some(affected), kept) => {
            selection = kept;
            affected
        }
        (None, FocusSelection::Incremental { record, .. } | FocusSelection::Changed(record)) => {
            selection = FocusSelection::Changed(record);
            FastSet::default()
        }
        (None, FocusSelection::Every) => {
            selection = FocusSelection::Every;
            FastSet::default()
        }
    };
    let mut shared_focus = FastSet::default();
    for (index, shape) in shapes.iter().enumerate() {
        let (focus_nodes, mut run, eligible) = match &mut selection {
            FocusSelection::Every => {
                let focus_nodes = eligible_focus_nodes(data, rule, shape, request)?;
                let run = vec![true; focus_nodes.len()];
                let eligible = focus_nodes.len();
                (focus_nodes, run, eligible)
            }
            FocusSelection::Changed(record) => {
                let focus_nodes = eligible_focus_nodes(data, rule, shape, request)?;
                *record.slot(index) = focus_nodes.iter().cloned().collect();
                let run = vec![true; focus_nodes.len()];
                let eligible = focus_nodes.len();
                (focus_nodes, run, eligible)
            }
            FocusSelection::Incremental { record, gained, .. } => {
                let executed = record.slot(index);
                match discover(data, rule, shape, gained)? {
                    Some(found) => {
                        let mut focus_nodes: Vec<Term> = found
                            .into_iter()
                            .filter(|focus| executed.insert(focus.clone()))
                            .collect();
                        focus_nodes.extend(
                            affected
                                .iter()
                                .filter(|focus| executed.contains(*focus))
                                .cloned(),
                        );
                        focus_nodes.sort_by(canonical_cmp);
                        focus_nodes.dedup();
                        let run = vec![true; focus_nodes.len()];
                        (focus_nodes, run, executed.len())
                    }
                    None => {
                        let focus_nodes = eligible_focus_nodes(data, rule, shape, request)?;
                        let run: Vec<bool> = focus_nodes
                            .iter()
                            .map(|focus| !executed.contains(focus) || affected.contains(focus))
                            .collect();
                        // After this execution every eligible focus node is up to date, and
                        // only those: one no longer eligible (a condition that stopped
                        // holding) is dropped, so it is executed afresh if it holds again
                        // over a graph that has gained, meanwhile, what the rule reads.
                        *executed = focus_nodes.iter().cloned().collect();
                        let eligible = focus_nodes.len();
                        (focus_nodes, run, eligible)
                    }
                }
            }
        };
        if rule.run_once && request.shacl_profile.reads_november_draft_semantics() {
            for (focus, execute) in focus_nodes.iter().zip(&mut run) {
                if *execute {
                    *execute = shared_focus.insert(focus.clone());
                }
            }
        }
        match &rule.body {
            RuleBody::Triple {
                subject,
                predicate,
                object,
            } => {
                let executed: Vec<Term> = focus_nodes
                    .iter()
                    .zip(&run)
                    .filter(|(_, run)| **run)
                    .map(|(focus, _)| focus.clone())
                    .collect();
                triple_rule_execution(
                    data,
                    request,
                    [subject, predicate, object],
                    &executed,
                    &mut out,
                )?;
            }
            RuleBody::Sparql {
                construct,
                parameters,
            } => sparql_rule_execution(
                data,
                &SparqlExecution {
                    rule,
                    construct,
                    parameters,
                    focus_nodes: Some((&focus_nodes, &run, eligible)),
                    shape: Some(&shape.id),
                    shapes_graph_iri,
                },
                mint,
                &mut out,
            )?,
        }
    }
    Ok(out)
}

/// Whether `(s, p, o)` is a well-formed RDF triple: an IRI or blank subject, an IRI
/// predicate. A triple term subject is admitted as RDF 1.2 admits it nowhere, so it is
/// refused as ill-formed too.
fn well_formed(subject: &Term, predicate: &Term) -> bool {
    matches!(subject, Term::NamedNode(_) | Term::BlankNode(_))
        && matches!(predicate, Term::NamedNode(_))
}

/// A shape rule's `sh:TripleRule` execution over its focus nodes.
fn triple_rule_execution(
    data: &ShaclData,
    request: &crate::engine::ValidationRequest,
    expressions: [&Option<NodeExpr>; 3],
    focus_nodes: &[Term],
    out: &mut Vec<[Term; 3]>,
) -> Result<(), crate::error::ShapesError> {
    // The head's node expressions are rule constants: lowered and bound ONCE per
    // execution rather than once per focus node.
    let plans: Vec<Option<ExprPlan<'_>>> = expressions
        .iter()
        .map(|expr| {
            expr.as_ref()
                .map(|expr| ExprPlan::of(data, expr, request))
                .transpose()
        })
        .collect::<Result<_, crate::error::ShapesError>>()?;
    // Read once per execution, polled per focus node: a governed rule application stops
    // (and a host slicing its signal into yields gets the event loop back) between focus
    // nodes of a rule that runs no SPARQL; the ungoverned path pays one branch.
    let governors = crate::sparql::current_governors();
    for focus in focus_nodes {
        crate::sparql::poll_between_evaluations(governors.as_deref())?;
        let mut guard = RecursionGuard::default();
        // An absent position denotes the focus itself. Borrow it until the
        // Cartesian product materializes a well-formed triple.
        let mut values = |plan: &Option<ExprPlan<'_>>| match plan {
            Some(plan) => plan
                .eval(data, focus, &mut guard)
                .map(std::borrow::Cow::Owned),
            None => Ok(std::borrow::Cow::Borrowed(std::slice::from_ref(focus))),
        };
        let subjects = values(&plans[0])?;
        let predicates = values(&plans[1])?;
        let objects = values(&plans[2])?;
        cartesian(&subjects, &predicates, &objects, out);
    }
    Ok(())
}

/// A GLOBAL `sh:TripleRule` execution: "(which is empty for global rules)".
///
/// An absent `sh:subject`, `sh:predicate` or `sh:object` is the empty list, so the rule
/// infers nothing unless all three are present. The three expressions are evaluated with
/// NO focus node: they are evaluated at a blank node minted for this execution alone,
/// which no graph mentions — it has no values, no types and conforms to nothing a graph
/// states about it — and every output node that IS that blank node is dropped, because
/// it stands for the focus node a global rule does not have. So `sh:this` yields nothing
/// and a path from the focus yields nothing, while a constant or a node-independent
/// expression yields exactly its value.
fn global_triple_rule(
    data: &ShaclData,
    request: &crate::engine::ValidationRequest,
    subject: Option<&NodeExpr>,
    predicate: Option<&NodeExpr>,
    object: Option<&NodeExpr>,
    execution: u64,
    out: &mut Vec<[Term; 3]>,
) -> Result<(), crate::error::ShapesError> {
    let (Some(subject), Some(predicate), Some(object)) = (subject, predicate, object) else {
        return Ok(());
    };
    let absent = Term::blank(format!("g-x{execution}_focus"));
    let mut guard = RecursionGuard::default();
    let mut sets: Vec<Vec<Term>> = Vec::with_capacity(3);
    for expr in [subject, predicate, object] {
        let mut values = ExprPlan::of(data, expr, request)?.eval(data, &absent, &mut guard)?;
        values.retain(|value| *value != absent);
        sets.push(values);
    }
    cartesian(&sets[0], &sets[1], &sets[2], out);
    Ok(())
}

/// Every well-formed `(s, p, o)` of `S × P × O`.
fn cartesian(subjects: &[Term], predicates: &[Term], objects: &[Term], out: &mut Vec<[Term; 3]>) {
    for s in subjects {
        for p in predicates {
            // "Skip ill-formed triples, for example when a blank node is used as
            // predicate."
            if !well_formed(s, p) {
                continue;
            }
            for o in objects {
                out.push([s.clone(), p.clone(), o.clone()]);
            }
        }
    }
}

/// One SPARQL rule's execution parameters.
struct SparqlExecution<'q> {
    /// The actual authored rule, before any CONSTRUCT lowering.
    rule: &'q Rule,
    /// The CONSTRUCT query text.
    construct: &'q str,
    /// The template parameters' pre-bindings.
    parameters: &'q [(String, Term)],
    /// For a shape rule: focus nodes, each with whether this execution runs the query
    /// for it, and the number of focus nodes the shape has — one execution number is
    /// drawn for each of those, executed or not (see [`execute_rule`]). `None` for a
    /// global rule.
    focus_nodes: Option<(&'q [Term], &'q [bool], usize)>,
    /// The linking shape of a shape rule.
    shape: Option<&'q Term>,
    /// The shapes graph IRI, pre-bound as `$shapesGraph` for a shape rule.
    shapes_graph_iri: Option<&'q str>,
}

impl SparqlExecution<'_> {
    fn invocation<'a>(
        &self,
        law: Option<&'a crate::query_law::Runtime>,
    ) -> Result<crate::query_law::Invocation<'a>, String> {
        match law {
            Some(law) => law.rule_invocation(self.rule, self.shape),
            None => Ok(crate::query_law::Invocation::without_parameters(
                if self.shape.is_some() {
                    crate::profile::QueryPurpose::ConstructRule
                } else {
                    crate::profile::QueryPurpose::GlobalConstructRule
                },
            )),
        }
    }
}

/// A `sh:SPARQLRule` (or template instance) execution: the CONSTRUCT query once per
/// focus node with `$this` pre-bound, or once without it for a global rule.
fn sparql_rule_execution(
    data: &ShaclData,
    run: &SparqlExecution<'_>,
    mint: &mut dyn FnMut() -> u64,
    out: &mut Vec<[Term; 3]>,
) -> Result<(), crate::error::ShapesError> {
    let query_law = crate::query_law::current();
    match run.focus_nodes {
        Some((focus_nodes, selected, eligible)) => {
            // SHACL-SPARQL pre-binds `$this`, `$shapesGraph` and `$currentShape`, and a
            // template instance its parameters. Everything but `$this` is a constant of
            // the RULE, so the query is PREPARED once for the whole focus set and only
            // `$this` is rewritten per focus node.
            const THIS_SLOT: usize = 0;
            let context =
                crate::sparql::this_and_shape_context_names(run.shapes_graph_iri, run.shape);
            let mut names: Vec<&str> = context.to_vec();
            names.extend(run.parameters.iter().map(|(name, _)| name.as_str()));
            // Polled between focus nodes as well as inside each CONSTRUCT, as on the
            // triple rule execution.
            let governors = crate::sparql::current_governors();
            crate::sparql::with_cached_execution(run.construct, &names, |execution| {
                let first = crate::sparql::bind_shape_context(
                    execution,
                    THIS_SLOT + 1,
                    run.shapes_graph_iri,
                    run.shape,
                )?;
                for (slot, (_, value)) in (first..).zip(run.parameters) {
                    execution.bind(slot, value.to_term_value())?;
                }
                for (focus, selected) in focus_nodes.iter().zip(selected) {
                    let execution_number = mint();
                    if !*selected {
                        continue;
                    }
                    crate::sparql::poll_between_evaluations(governors.as_deref())?;
                    let tag = mint_tag(Some(focus), execution_number);
                    execution.bind(THIS_SLOT, focus.to_term_value())?;
                    let graph = crate::sparql::run_bound_construct_with_shacl_prebinding_view(
                        data.sparql_view(),
                        execution,
                        Some(tag.as_str()),
                        run.invocation(query_law.as_deref())?,
                    )?;
                    read_constructed(&graph, out);
                }
                for _ in focus_nodes.len()..eligible {
                    mint();
                }
                Ok(())
            })
        }
        None => {
            // "Execute the query Q without any pre-binding" — a template instance's
            // parameters are its only pre-bindings.
            let names: Vec<&str> = run
                .parameters
                .iter()
                .map(|(name, _)| name.as_str())
                .collect();
            crate::sparql::with_cached_execution(run.construct, &names, |execution| {
                for (slot, (_, value)) in run.parameters.iter().enumerate() {
                    execution.bind(slot, value.to_term_value())?;
                }
                let tag = mint_tag(None, mint());
                let graph = crate::sparql::run_bound_construct_with_shacl_prebinding_view(
                    data.sparql_view(),
                    execution,
                    Some(tag.as_str()),
                    run.invocation(query_law.as_deref())?,
                )?;
                read_constructed(&graph, out);
                Ok(())
            })
        }
    }
}

/// Read a CONSTRUCT graph's triples — its RDF 1.2 statement layer included, since a
/// `?r rdf:reifies <<( … )>>` head row is a reifier declaration and a row about `?r` its
/// annotation, both held beside the quads — keeping the well-formed ones.
fn read_constructed(graph: &RdfDataset, out: &mut Vec<[Term; 3]>) {
    for quad in quads_for_pattern_ids(graph, None, None, None, GraphFilter::AnyGraph)
        .chain(graph.reifier_quads())
        .chain(graph.annotation_quads())
    {
        let s = term_id_to_native(graph, quad.s);
        let p = term_id_to_native(graph, quad.p);
        if !well_formed(&s, &p) {
            continue;
        }
        out.push([s, p, term_id_to_native(graph, quad.o)]);
    }
}

// ── Expected derived triples ────────────────────────────────────────────────────

/// Whether property shape `ps` computes derived value nodes for one of
/// `expected`: it is not deactivated, its path is one of those predicates, and it
/// declares `sh:values` or `sh:defaultValue`.
fn derives_expected(view: crate::shapes::PropertyView<'_>, expected: &FastSet<&str>) -> bool {
    let ps = view.property;
    !view.deactivated()
        && (ps.values.is_some() || ps.default_value.is_some())
        && matches!(&ps.path, Path::Predicate(p) if expected.contains(p.as_str()))
}

/// The EXPECTED DERIVED TRIPLES for the predicates `expected`, read over `data`.
///
/// SHACL 1.2 Inference Rules, "Expected Derived Triples": "For a given predicate p, the
/// derived value nodes are all value nodes that can be computed using sh:defaultValue and
/// sh:values as defined by SHACL 1.2 Core in any (non-deactivated) property shape that
/// uses p as sh:path in the shapes graph. For these derived value nodes v the derived
/// triples are the triples where v is the object, p is the predicate and the subjects are
/// the target nodes of the property shapes."
///
/// A property shape's target nodes are the focus nodes its declaring shape's targets
/// select — in the specification's own example the property shape carries no target and
/// its node shape `sh:targetClass ex:Rectangle` supplies the subjects — so each
/// non-deactivated top-level shape's targets are resolved and its property shapes' value
/// nodes computed there, by the one "Value Nodes of Property Shapes" rule validation
/// applies. The path's own value nodes are already triples of the graph, so only the
/// computed ones are new. A literal target node cannot be the subject of a triple, so it
/// has no derived triple.
///
/// # Errors
///
/// Returns an error when target resolution or an expression evaluation fails.
pub(crate) fn expected_derived_triples(
    data: &ShaclData,
    admitted: GrammarAdmittedShapes<'_>,
    expected: &FastSet<&str>,
) -> Result<Vec<[Term; 3]>, crate::error::ShapesError> {
    let shapes = admitted.shapes();
    let profile = shapes.validation_options.shacl_profile;
    let mut out: Vec<[Term; 3]> = Vec::new();
    for shape in &shapes.node_shapes {
        if shape.deactivated {
            continue;
        }
        let model = shape.owner.as_ref().unwrap_or(&shapes.owner);
        let definition = shape.resolved_in(Some(model))?;
        if definition.deactivated {
            continue;
        }
        let mut derives = false;
        for view in definition.properties_in(Some(model)) {
            if derives_expected(view?, expected) {
                derives = true;
                break;
            }
        }
        if !derives {
            continue;
        }
        let lowered = crate::plan::lower_shapes_in_model(std::iter::once(definition), Some(model))?;
        lowered.admit_node_expression_grammar(profile)?;
        let mut binding = lowered.bind(data.core_view(), lowered.classes());
        binding.set_validation_request(&shapes.validation_options);
        let focus_nodes = resolve_focus_nodes(
            data,
            &shape.id,
            &shape.targets,
            lowered.target_binding(&binding, lowered.classes(), Some(model)),
        )?;
        let plan = lowered.untargeted_plan(definition, 0, &binding)?;
        for property in plan
            .properties()?
            .map(Ok)
            .chain(plan.referenced_properties()?)
        {
            let (ps, property_plan) = property?;
            if !derives_expected(
                crate::shapes::PropertyView {
                    property: ps,
                    edge: property_plan.edge(),
                },
                expected,
            ) {
                continue;
            }
            let Path::Predicate(predicate) = &ps.path else {
                continue;
            };
            for focus in &focus_nodes {
                let focus = focus.to_term(data.core_view());
                if !focus.is_subject() {
                    continue;
                }
                // A node-expression `sh:deactivated` deactivates the shape, or the
                // property shape, at the focus nodes where it produces `true`.
                let focus_node = crate::engine::FocusNode::resolve(data.core_view(), &focus);
                if crate::constraints::deactivated_at(
                    data,
                    plan,
                    0,
                    &focus_node,
                    &shape.id,
                    plan.deactivated_when()?,
                )? || crate::constraints::deactivated_at(
                    data,
                    property_plan.parent(),
                    0,
                    &focus_node,
                    &ps.id,
                    property_plan.deactivated_when(ps)?,
                )? || crate::constraints::deactivated_at(
                    data,
                    property_plan.parent(),
                    0,
                    &focus_node,
                    &ps.id,
                    property_plan.edge_deactivation(),
                )? {
                    continue;
                }
                for value in
                    crate::constraints::property_value_terms(data, &focus, ps, property_plan)?
                {
                    out.push([focus.clone(), Term::NamedNode(predicate.clone()), value]);
                }
            }
        }
    }
    Ok(out)
}

// ── Helpers ─────────────────────────────────────────────────────────────────────

/// The one lowering a rule execution needs: the rule's shape AND every `sh:condition`
/// shape it will check, lowered and bound once.
///
/// The conditions follow the rule's shape in the lowering, so condition `i` is plan
/// position `i + 1`.
struct RulePlan<'a> {
    lowered: crate::plan::LoweredShapes,
    binding: crate::plan::DatasetBinding,
    shape: &'a Shape,
    conditions: &'a [Shape],
}

impl<'a> RulePlan<'a> {
    /// Lower the rule's shape TOGETHER WITH its conditions and bind the lot to `data`,
    /// once per execution. One lowering rather than several is what fixes the plan
    /// positions the rest of this type relies on.
    fn of(
        data: &ShaclData,
        shape: &'a Shape,
        conditions: &'a [Shape],
        request: &crate::engine::ValidationRequest,
    ) -> Result<Self, crate::error::ShapesError> {
        let lowered = crate::plan::lower_shapes(std::iter::once(shape).chain(conditions))?;
        lowered.admit_node_expression_grammar(request.shacl_profile)?;
        let mut binding = lowered.bind(data.core_view(), lowered.classes());
        binding.set_validation_request(request);
        Ok(Self {
            lowered,
            binding,
            shape,
            conditions,
        })
    }

    /// Resolve the focus nodes of the rule's shape against the current dataset.
    fn focus_nodes(&self, data: &ShaclData) -> Result<Vec<Term>, crate::error::ShapesError> {
        resolve_focus_nodes(
            data,
            &self.shape.id,
            &self.shape.targets,
            self.lowered.target_binding(
                &self.binding,
                self.lowered.classes(),
                self.shape.owner.as_ref(),
            ),
        )
        .map(|nodes| {
            // The rules engine drives the owned-term SHACL-AF surfaces, so this is one of
            // the boundaries that really does need every focus node materialized.
            nodes
                .into_iter()
                .map(|node| node.to_term(data.core_view()))
                .collect()
        })
    }

    /// The plan of `shape`, the `position`-th shape this rule lowered.
    fn plan_at<'b>(
        &'b self,
        shape: &'b Shape,
        position: usize,
    ) -> Result<crate::plan::ShapePlan<'b>, crate::error::ShapesError> {
        self.lowered.untargeted_plan(shape, position, &self.binding)
    }

    /// The plan of the rule's own shape.
    fn shape_plan(&self) -> Result<crate::plan::ShapePlan<'_>, crate::error::ShapesError> {
        self.plan_at(self.shape, 0)?.definition()
    }

    /// The plan of the `position`-th `sh:condition` shape.
    fn condition(
        &self,
        position: usize,
    ) -> Result<crate::plan::ShapePlan<'_>, crate::error::ShapesError> {
        self.plan_at(&self.conditions[position], position + 1)
    }
}

/// One node expression of a rule head, lowered and bound once per execution.
struct ExprPlan<'a> {
    expr: &'a NodeExpr,
    lowering: crate::plan::StandaloneLowering,
    binding: crate::plan::DatasetBinding,
}

impl<'a> ExprPlan<'a> {
    /// Lower `expr` standalone and resolve every identity it names against `data`.
    fn of(
        data: &ShaclData,
        expr: &'a NodeExpr,
        request: &crate::engine::ValidationRequest,
    ) -> Result<Self, crate::error::ShapesError> {
        let lowering = crate::plan::lower_standalone_expression(expr, None)?;
        let binding = lowering.bind(data.core_view(), request)?;
        Ok(Self {
            expr,
            lowering,
            binding,
        })
    }

    /// Evaluate the expression at `focus`. `guard` is supplied rather than created here
    /// because the three head expressions of one execution share a single budget.
    fn eval(
        &self,
        data: &ShaclData,
        focus: &Term,
        guard: &mut RecursionGuard,
    ) -> Result<Vec<Term>, crate::error::ShapesError> {
        eval_planned_node_expr(
            data,
            focus,
            self.expr,
            self.lowering.expr(),
            self.lowering.plan(&self.binding),
            guard,
        )
    }
}

/// Whether `focus` conforms to every `sh:condition` shape.
///
/// An error from the conformance check itself propagates rather than being read as "the
/// condition did not hold" — a rule must never fire, or decline to fire, on a verdict
/// that was not computed.
fn conditions_hold(
    data: &ShaclData,
    focus: &Term,
    plan: &RulePlan<'_>,
) -> Result<bool, crate::error::ShapesError> {
    for position in 0..plan.conditions.len() {
        if !conforms_with_plan(data, focus, plan.condition(position)?)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The blank-node mint prefix of one rule execution: the focus node's identity encoded
/// into the blank-node-label alphabet ([`focus_tag`]) followed by the execution number,
/// or `g` and the execution number for a global rule.
///
/// Every label the execution mints is spelled `{prefix}{label}` at mint time, so two
/// executions — the same focus node in two passes, or two focus nodes in one — never
/// mint the same blank node. The execution number follows `-x`, which the focus
/// encoding never produces (its `-` always opens a two-hex-digit escape), so the prefix
/// stays injective; it ends in `_`, a legal `BLANK_NODE_LABEL` and `rdf:nodeID` prefix
/// outside `BlankScope`'s reserved `purrdfesc` marker namespace.
fn mint_tag(focus: Option<&Term>, execution: u64) -> String {
    match focus {
        Some(focus) => {
            let mut tag = focus_tag(focus);
            tag.pop();
            format!("{tag}-x{execution}_")
        }
        None => format!("g-x{execution}_"),
    }
}

/// The focus node's identity encoded into the blank-node-label alphabet, followed by
/// the `_` separator.
///
/// Every ASCII-alphanumeric byte of the focus rendering passes through; every other
/// byte becomes `-` plus two lowercase hex digits. The encoding is injective: `-` itself
/// is escaped (`-2d`), so each `-` in the output opens a fixed-width escape and decoding
/// is unambiguous. `_` never appears ahead of the separator (escaped as `-5f`), and the
/// output matches `f[A-Za-z0-9-]*_`.
fn focus_tag(focus: &Term) -> String {
    let rendered = focus.to_string();
    let mut tag = String::with_capacity(rendered.len() * 3 + 2);
    tag.push('f');
    purrdf_core::ir::skolem::escape_label_bytes_into(rendered.as_bytes(), &mut tag);
    tag.push('_');
    tag
}

/// Seed `builder` with the base projection's statements, keeping every blank's
/// (scope-qualified) label at the DEFAULT blank scope.
///
/// Deliberately NOT [`RdfDatasetBuilder::push_dataset`]: that standardizes the source
/// apart into a fresh blank scope, which is right when merging unrelated documents but
/// wrong here — the engine re-materializes the SAME document every time the evaluation
/// graph changes, and an inferred triple that references a base blank carries that
/// blank's label ([`push_fact`] pushes owned terms at the DEFAULT scope). Re-scoping
/// the base would sever exactly that co-reference.
pub(crate) fn push_projection(
    builder: &mut RdfDatasetBuilder,
    base: &RdfDataset,
) -> Result<(), crate::error::ShapesError> {
    for quad in base.owned_quads() {
        builder.push_owned_quad(&quad)?;
    }
    for reifier in base.owned_reifiers() {
        builder.push_owned_reifier(&reifier)?;
    }
    for annotation in base.owned_annotations() {
        builder.push_owned_annotation(&annotation)?;
    }
    Ok(())
}

/// Every subject of a `r rdf:reifies <<( s p o )>>` fact: the reifiers of the graph,
/// whose other triples are their annotations.
pub(crate) fn reifier_subjects<'t>(facts: impl Iterator<Item = &'t [Term; 3]>) -> FastSet<Term> {
    facts
        .filter(|[_, p, o]| {
            matches!(p, Term::NamedNode(p) if p.as_str() == rdf::REIFIES)
                && matches!(o, Term::Triple(_))
        })
        .map(|[r, _, _]| r.clone())
        .collect()
}

/// Physical role selected by the existing RDF 1.2 statement classifier.
#[derive(Clone, Copy)]
pub(crate) enum RuleRow {
    /// An asserted base triple.
    Triple,
    /// A reifier declaration whose object is a quoted triple.
    Reifier,
    /// An annotation belonging to a reifier.
    Annotation,
}

/// The existing rule classifier writes either physical carrier through this seam.
pub(crate) trait RuleFactSink {
    /// Frozen physical carrier produced by this builder.
    type Dataset;
    /// Complete validation and publish this carrier through its original freeze home.
    fn finish_rules(self) -> Result<Arc<Self::Dataset>, crate::error::ShapesError>;
    /// Publish at the carrier's original owned-term and row insertion homes.
    fn publish_rule_row(
        &mut self,
        role: RuleRow,
        subject: &Term,
        predicate: &str,
        object: &Term,
    ) -> Result<(), crate::error::ShapesError>;
}

/// Publish inferred and source-rule triples through their one physical classifier.
pub(crate) fn publish_inference<B: RuleFactSink>(
    mut builder: B,
    inferred: &[[Term; 3]],
    sources: &[[Term; 3]],
    reifiers: &FastSet<Term>,
) -> Result<Arc<B::Dataset>, crate::error::ShapesError> {
    for triple in inferred.iter().chain(sources) {
        push_fact(&mut builder, triple, reifiers)?;
    }
    builder.finish_rules()
}

impl RuleFactSink for RdfDatasetBuilder {
    type Dataset = RdfDataset;
    fn finish_rules(self) -> Result<Arc<RdfDataset>, crate::error::ShapesError> {
        self.freeze().map_err(crate::error::ShapesError::from)
    }
    fn publish_rule_row(
        &mut self,
        role: RuleRow,
        subject: &Term,
        predicate: &str,
        object: &Term,
    ) -> Result<(), crate::error::ShapesError> {
        match role {
            RuleRow::Triple => self.push_owned_quad(&RdfQuad::new(
                subject.to_rdf_term(),
                predicate,
                object.to_rdf_term(),
            ))?,
            RuleRow::Reifier => {
                let Term::Triple(statement) = object else {
                    return Err("internal error: reifier object is not a triple term".into());
                };
                self.push_owned_reifier(&::purrdf_rdf::RdfReifier::new(
                    subject.to_rdf_term(),
                    ::purrdf_rdf::RdfTriple::new(
                        statement.subject.to_rdf_term(),
                        statement.predicate.as_str(),
                        statement.object.to_rdf_term(),
                    ),
                ))?;
            }
            RuleRow::Annotation => {
                self.push_owned_annotation(&::purrdf_rdf::RdfAnnotation::new(
                    subject.to_rdf_term(),
                    predicate,
                    object.to_rdf_term(),
                ))?;
            }
        }
        Ok(())
    }
}

impl RuleFactSink for purrdf_core::TripleDatasetBuilder {
    type Dataset = purrdf_core::TripleDataset;
    fn finish_rules(self) -> Result<Arc<Self::Dataset>, crate::error::ShapesError> {
        self.freeze()
            .map(Arc::new)
            .map_err(purrdf_core::RdfDiagnostic::from)
            .map_err(crate::error::ShapesError::from)
    }
    fn publish_rule_row(
        &mut self,
        role: RuleRow,
        subject: &Term,
        predicate: &str,
        object: &Term,
    ) -> Result<(), crate::error::ShapesError> {
        let s = self.intern_owned_term(&subject.to_rdf_term())?;
        let p = self.intern_iri(predicate)?;
        let o = self.intern_owned_term(&object.to_rdf_term())?;
        match role {
            RuleRow::Triple => self.push_triple(s, p, o)?,
            RuleRow::Reifier => self.push_reifier(s, o)?,
            RuleRow::Annotation => self.push_annotation(s, p, o)?,
        }
        Ok(())
    }
}

/// The view ceilings of an overlay on an admitted base graph: the source count only.
///
/// A view over a base and a delta is charged the base's terms, rows and bytes again, and
/// the delta's dictionary repeats every base term an added row mentions. The base graph
/// was admitted where it was frozen, so no ceiling here refuses a graph the materialized
/// result holds. The rule limits bound the new terms a run adds. Triples over terms the
/// graph already holds count only against a stored-fact or join-step limit the caller
/// states.
pub(crate) fn overlay_limits() -> ::purrdf_rdf::ViewLimits {
    ::purrdf_rdf::ViewLimits {
        max_terms: usize::MAX,
        max_rows: usize::MAX,
        max_payload_bytes: usize::MAX,
        max_auxiliary_bytes: usize::MAX,
        ..::purrdf_rdf::ViewLimits::default()
    }
}

/// The base graph shared and unchanged, with the published triples as a delta over it.
impl RuleFactSink for ::purrdf_rdf::MutableDataset {
    type Dataset = ::purrdf_rdf::DeltaDatasetView;
    fn finish_rules(self) -> Result<Arc<Self::Dataset>, crate::error::ShapesError> {
        self.snapshot_view_with_limits(overlay_limits())
            .map(Arc::new)
            .map_err(crate::error::ShapesError::from)
    }
    fn publish_rule_row(
        &mut self,
        role: RuleRow,
        subject: &Term,
        predicate: &str,
        object: &Term,
    ) -> Result<(), crate::error::ShapesError> {
        let kind = match role {
            RuleRow::Triple => ::purrdf_rdf::ir::RecordKind::Ordinary,
            RuleRow::Reifier => ::purrdf_rdf::ir::RecordKind::Reifier,
            RuleRow::Annotation => ::purrdf_rdf::ir::RecordKind::Annotation,
        };
        self.insert_record(&::purrdf_rdf::ir::RecordValues {
            kind,
            quad: ::purrdf_rdf::QuadValues::triple(
                subject.to_term_value(),
                ::purrdf_rdf::TermValue::iri(predicate),
                object.to_term_value(),
            ),
        })?;
        Ok(())
    }
}

/// A carrier of the base graph plus every inferred triple.
pub(crate) trait Entailed: Sized {
    /// `base` with `inferred` and `sources` added, each in the layer [`push_fact`] puts
    /// it in.
    ///
    /// # Errors
    ///
    /// A triple the carrier refuses, or storage it cannot obtain.
    fn entail(
        base: &Arc<RdfDataset>,
        inferred: &[[Term; 3]],
        sources: &[[Term; 3]],
        reifiers: &FastSet<Term>,
    ) -> Result<Arc<Self>, crate::error::ShapesError>;
}

/// One frozen dataset: a copy of the base graph with the inferred triples.
impl Entailed for RdfDataset {
    fn entail(
        base: &Arc<RdfDataset>,
        inferred: &[[Term; 3]],
        sources: &[[Term; 3]],
        reifiers: &FastSet<Term>,
    ) -> Result<Arc<Self>, crate::error::ShapesError> {
        let mut builder = RdfDatasetBuilder::new();
        push_projection(&mut builder, base.as_ref())?;
        publish_inference(builder, inferred, sources, reifiers)
    }
}

/// The base graph itself with the inferred triples over it: nothing of the base is
/// copied.
impl Entailed for ::purrdf_rdf::DeltaDatasetView {
    fn entail(
        base: &Arc<RdfDataset>,
        inferred: &[[Term; 3]],
        sources: &[[Term; 3]],
        reifiers: &FastSet<Term>,
    ) -> Result<Arc<Self>, crate::error::ShapesError> {
        publish_inference(
            ::purrdf_rdf::MutableDataset::new(Arc::clone(base)),
            inferred,
            sources,
            reifiers,
        )
    }
}

/// Publish one already-classified RDF triple through its actual carrier's builder.
pub(crate) fn push_rule_row(
    builder: &mut impl RuleFactSink,
    triple: &[Term; 3],
    role: RuleRow,
) -> Result<(), crate::error::ShapesError> {
    let [s, p, o] = triple;
    let Term::NamedNode(predicate) = p else {
        return Err(format!("internal error: inferred triple has non-IRI predicate {p}").into());
    };
    builder.publish_rule_row(role, s, predicate.as_str(), o)
}

/// Push one owned triple into `builder`, into the layer RDF 1.2 puts it in:
/// `r rdf:reifies <<( s p o )>>` is a reifier declaration, a triple whose subject is one
/// of `reifiers` is that reifier's annotation, and every other triple is a quad — the
/// classification a parsed graph gets, so a rule's reification reads back through the
/// statement layer exactly as an asserted one does.
///
/// # Errors
///
/// An internal-invariant breach: a non-IRI predicate, which the producers never emit.
pub(crate) fn push_fact(
    builder: &mut impl RuleFactSink,
    triple: &[Term; 3],
    reifiers: &FastSet<Term>,
) -> Result<(), crate::error::ShapesError> {
    let [s, p, o] = triple;
    let role = if matches!(p, Term::NamedNode(predicate) if predicate.as_str() == rdf::REIFIES)
        && matches!(o, Term::Triple(_))
    {
        RuleRow::Reifier
    } else if reifiers.contains(s) {
        RuleRow::Annotation
    } else {
        RuleRow::Triple
    };
    push_rule_row(builder, triple, role)
}

/// Original rule input, with the same scope mapping as the growing Core graph.
#[derive(Clone, Copy)]
pub(crate) enum OriginalRuleBase<'a> {
    Dataset(&'a RdfDataset),
    View(&'a crate::data_view::ShaclDatasetView),
}

impl OriginalRuleBase<'_> {
    pub(crate) fn check_name(self, law: RuleDatasetLaw) -> Result<(), crate::error::ShapesError> {
        match self {
            Self::Dataset(dataset) => law.check_base_graph_name(dataset),
            Self::View(view) => {
                if let Some(iri) = law.base_graph_iri()
                    && view.has_rule_base_collision(iri)
                {
                    return Err(crate::error::ShapesError::reserved_base_graph("input", iri));
                }
                Ok(())
            }
        }
    }

    fn push_named(
        self,
        builder: &mut RdfDatasetBuilder,
        iri: &str,
    ) -> Result<(), crate::error::ShapesError> {
        let graph = builder.intern_iri(iri)?;
        builder.declare_named_graph(graph)?;
        match self {
            Self::Dataset(dataset) => push_named_rule_base(
                builder,
                graph,
                dataset,
                quads_for_pattern_ids(dataset, None, None, None, GraphFilter::DefaultGraph),
                dataset.reifier_quads().filter(|row| row.g.is_none()),
                dataset.annotation_quads().filter(|row| row.g.is_none()),
            ),
            Self::View(view) => {
                if view.missing_graph() {
                    return Ok(());
                }
                let selected = view.rule_base_graph();
                let graph_matches = |row: &QuadIds| row.g == selected;
                push_named_rule_base(
                    builder,
                    graph,
                    view,
                    view.rule_base_quads(),
                    view.raw_reifiers().filter(graph_matches),
                    view.raw_annotations().filter(graph_matches),
                )
            }
        }
    }
}

fn push_named_rule_base(
    builder: &mut RdfDatasetBuilder,
    graph: TermId,
    source: &impl crate::data_view::ShaclRead,
    asserted: impl Iterator<Item = QuadIds>,
    reifiers: impl Iterator<Item = QuadIds>,
    annotations: impl Iterator<Item = QuadIds>,
) -> Result<(), crate::error::ShapesError> {
    use crate::error::ShapesError;
    let intern = |builder: &mut RdfDatasetBuilder, id| {
        let value = source.term_value_with_memory(
            id,
            &mut Memory::new(&mut Resident),
            |error| ShapesError::Invalid(error.to_string()),
            |error, _| ShapesError::Storage(error),
        )?;
        builder.intern_value(&value).map_err(ShapesError::from)
    };
    let graph = Some(graph);
    for row in asserted {
        let (s, p, o) = (
            intern(builder, row.s)?,
            intern(builder, row.p)?,
            intern(builder, row.o)?,
        );
        builder.push_quad(s, p, o, graph)?;
    }
    for row in reifiers {
        let (s, o) = (intern(builder, row.s)?, intern(builder, row.o)?);
        builder.push_reifier_in_graph(s, o, graph)?;
    }
    for row in annotations {
        let (s, p, o) = (
            intern(builder, row.s)?,
            intern(builder, row.p)?,
            intern(builder, row.o)?,
        );
        builder.push_annotation_in_graph(s, p, o, graph)?;
    }
    Ok(())
}

/// Build the rule query dataset. The current round remains the default graph;
/// the shapes and original base graphs, when exposed, are separate named graphs.
pub(crate) fn build_round_base(
    round: &Arc<RdfDataset>,
    original: OriginalRuleBase<'_>,
    shapes: &Shapes,
    graph_iri: Option<&str>,
    dataset_law: RuleDatasetLaw,
) -> Result<Arc<RdfDataset>, crate::error::ShapesError> {
    let base_graph_iri = dataset_law.base_graph_iri();
    if graph_iri.is_none() && base_graph_iri.is_none() {
        return Ok(Arc::clone(round));
    }

    let mut builder = RdfDatasetBuilder::new();
    push_projection(&mut builder, round.as_ref())?;
    if let Some(iri) = graph_iri {
        // The shapes document is separate from the data. Its blanks must not
        // co-refer with same-label blanks in either data graph.
        let graph = RdfTerm::iri(iri);
        for quad in shapes.shapes_dataset.owned_quads() {
            builder.push_owned_quad_scoped(&quad.in_graph(graph.clone()), SHAPES_BLANK_SCOPE)?;
        }
    }
    if let Some(iri) = base_graph_iri {
        original.push_named(&mut builder, iri)?;
    }

    builder.freeze().map_err(crate::error::ShapesError::from)
}

/// Validate a SPARQL rule's CONSTRUCT at load: it parses, is a CONSTRUCT, names no
/// target graph, and — for a shape rule, and for any pre-bound template parameter —
/// meets the pre-binding restrictions.
///
/// SHACL 1.2 Inference Rules: "For SPARQL rules that are shape rules (i.e., linked to a
/// shape with sh:rule), a SHACL rules engine also counts as a SHACL-SPARQL processor
/// […] and the syntax limitations required by pre-binding do apply to shape rules. Since
/// global SPARQL rules do not use pre-binding, the syntax limitations required by
/// pre-binding do not apply to them."
///
/// A template that names a graph is refused: a SHACL rule derives triples into the data
/// graph — the one graph targets, paths, conditions and every other rule read — so a
/// head naming another graph would produce output no shape could observe.
///
/// # Errors
///
/// A message naming the rule and the defect.
pub(crate) fn check_construct(
    parser: &crate::shapes::Parser<'_>,
    rule_node: &Term,
    construct: &str,
    prebound: &[&str],
    has_focus: bool,
) -> Result<(), String> {
    // The names the rule's evaluation pre-binds are constants to the grouping check
    // (SPARQL 1.1 §11.4), exactly as they are when it runs: `prebound`, and for a
    // shape rule the shape context as well (`crate::sparql::absent_shape_context`).
    let shape_rule = prebound.contains(&"this");
    let context: &[&str] = if shape_rule {
        &crate::sparql::THIS_AND_SHAPE_CONTEXT[1..]
    } else {
        &[]
    };
    let query = SparqlParser::new()
        .with_prebound_variables(prebound.iter().chain(context))
        .parse_query(construct)
        .map_err(|e| {
            parser.refuse_syntax(construct, e, || {
                Ok(crate::sparql::QuerySite::Rule {
                    node: rule_node.try_clone()?,
                    has_focus,
                })
            })
        })?;
    let Query::Construct { template, .. } = &query else {
        return Err(format!("SPARQL rule {rule_node} must be a CONSTRUCT query"));
    };
    if let Some(graph) = template.iter().find_map(|quad| quad.graph.as_ref()) {
        let graph = match graph {
            purrdf_sparql_algebra::NamedNodePattern::NamedNode(n) => format!("<{}>", n.as_str()),
            purrdf_sparql_algebra::NamedNodePattern::Variable(v) => format!("?{}", v.as_str()),
        };
        return Err(format!(
            "SPARQL rule {rule_node} uses CONSTRUCT GRAPH {graph}; a SHACL rule head produces \
             triples inferred into the data graph and cannot target a named graph"
        ));
    }
    let purpose = if has_focus {
        crate::profile::QueryPurpose::ConstructRule
    } else {
        crate::profile::QueryPurpose::GlobalConstructRule
    };
    let parameters = if has_focus { &prebound[1..] } else { prebound };
    let audit = crate::shapes::audit_query(parser.profile(), purpose, &query, parameters, || {
        if prebound.is_empty() {
            return Ok(());
        }
        crate::prebinding::check_construct(&query, prebound)?;
        // A shape rule runs with the shape context declared pre-bound, valued or not
        // (`crate::sparql::absent_shape_context`); a global rule pre-binds none of it.
        if shape_rule {
            crate::prebinding::check_shape_context_unassigned(&query)?;
        }
        Ok(())
    });
    let Err(refusal) = audit else {
        return Ok(());
    };
    if !refusal.requires_parse_failure() {
        return Ok(());
    }
    Err(match refusal {
        legacy @ crate::shapes::QueryRefusal::Legacy { .. } => parser.refuse_prebinding(
            crate::error::PrebindingViolation::new(format!("SPARQL rule {rule_node}"), legacy)
                .for_rule(),
        ),
        dated @ crate::shapes::QueryRefusal::Dated(_) => {
            parser.refuse_query(format!("SPARQL rule {rule_node}"), dated)
        }
    })
}

// ── Tests ───────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use std::cmp::Ordering;

    use super::*;
    use crate::shapes::Shapes;

    const PREFIXES: &str = r"
        @prefix sh:   <http://www.w3.org/ns/shacl#> .
        @prefix ex:   <http://example.org/ns#> .
        @prefix rdf:  <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
        @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
        @prefix xsd:  <http://www.w3.org/2001/XMLSchema#> .
    ";

    fn parse_shapes(body: &str) -> Shapes {
        crate::engine::parse_shapes(&format!("{PREFIXES}\n{body}"), None)
            .expect("shapes must parse")
    }

    fn parse_shapes_err(body: &str) -> String {
        crate::engine::parse_shapes(&format!("{PREFIXES}\n{body}"), None)
            .expect_err("shapes must fail to parse")
            .to_string()
    }

    fn entail(data_ttl: &str, shapes_body: &str) -> Arc<RdfDataset> {
        let data =
            crate::text_ingest::parse_turtle_to_dataset(&format!("{PREFIXES}\n{data_ttl}"), None)
                .expect("data must parse");
        let shapes = parse_shapes(shapes_body);
        entail_dataset(data.as_ref(), &shapes).expect("entailment must succeed")
    }

    /// Entail under explicit `options`.
    fn entail_with(
        data_ttl: &str,
        shapes_body: &str,
        options: &RuleOptions,
    ) -> Result<Arc<RdfDataset>, String> {
        let data =
            crate::text_ingest::parse_turtle_to_dataset(&format!("{PREFIXES}\n{data_ttl}"), None)
                .expect("data must parse");
        let projected = crate::engine::project_dataset(data.as_ref()).expect("projects");
        let holder = ShaclData::new(Arc::clone(&projected), projected, None);
        let shapes = parse_shapes(shapes_body);
        infer(&holder, &shapes, options)
            .map(|inference| Arc::clone(inference.dataset()))
            .map_err(|error| error.to_string())
    }

    /// Every default-graph triple of `ds` as `(s, p, o)` N-Triples strings.
    fn triples(ds: &RdfDataset) -> Vec<(String, String, String)> {
        quads_for_pattern_ids(ds, None, None, None, GraphFilter::DefaultGraph)
            .map(|q| {
                (
                    term_id_to_native(ds, q.s).to_string(),
                    term_id_to_native(ds, q.p).to_string(),
                    term_id_to_native(ds, q.o).to_string(),
                )
            })
            .collect()
    }

    fn ex(local: &str) -> String {
        format!("<http://example.org/ns#{local}>")
    }

    /// Whether the dataset asserts `(s, p, o)` in IRI shorthand.
    fn has_iri(ds: &RdfDataset, s: &str, p: &str, o: &str) -> bool {
        triples(ds).contains(&(ex(s), ex(p), ex(o)))
    }

    fn canon(ds: &RdfDataset) -> purrdf_core::Canonicalized {
        ::purrdf_rdf::try_canonicalize(
            ds,
            &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
        )
        .unwrap()
    }

    // ── Parsing ────────────────────────────────────────────────────────────────

    #[test]
    fn dated_explicit_shape_targets_agree_in_rules_and_srl() {
        use crate::engine::{ValidationOptions, parse_shapes_with_options};
        use crate::profile::ShaclProfile;

        let shapes_text = format!(
            "{PREFIXES}
            ex:DataTarget a sh:NodeShape ;
                sh:rule [ a sh:TripleRule ; sh:subject ex:focus ;
                          sh:predicate ex:hit ; sh:object ex:DataTarget ] .
            ex:DeclaredTarget a sh:NodeShape ; sh:targetNode ex:control ;
                sh:rule [ a sh:TripleRule ; sh:subject ex:control ;
                          sh:predicate ex:hit ; sh:object ex:DeclaredTarget ] ."
        );
        let dataset = crate::text_ingest::parse_turtle_to_dataset(
            &format!("{PREFIXES} ex:focus sh:shape ex:DataTarget ."),
            None,
        )
        .unwrap();
        let data = ShaclData::new(Arc::clone(&dataset), Arc::clone(&dataset), None);
        let declared = [ex("control"), ex("hit"), ex("DeclaredTarget")];
        let data_target = [ex("focus"), ex("hit"), ex("DataTarget")];
        let options = RuleOptions::default();
        for (profile, expected) in [
            (ShaclProfile::REC_20170720, vec![declared.clone()]),
            (ShaclProfile::ED_20261126, vec![declared, data_target]),
        ] {
            let shapes = parse_shapes_with_options(
                &shapes_text,
                None,
                None,
                None,
                &crate::imports::ShapesImports::new(),
                &ValidationOptions::default().with_profile(profile),
            )
            .expect("the attached AF rules are valid");
            let rules = run_rules_with_options(RuleSource::Shapes(&shapes), &dataset, &options)
                .expect("rules run");
            let srl = srl::eval::evaluate(
                &shacl_rule_set(&shapes, &options).expect("lower attached rules"),
                &data,
                &shapes,
                &options,
            )
            .expect("SRL runs");
            for inferred in [rules.inferred(), srl.inferred()] {
                let mut triples: Vec<_> = inferred
                    .iter()
                    .map(|terms| terms.each_ref().map(ToString::to_string))
                    .collect();
                triples.sort_unstable();
                assert_eq!(triples, expected, "profile {}", profile.id());
            }
        }
    }

    #[test]
    fn derived_values_use_the_graph_owner_for_bare_shape_targets() {
        let mut shapes = parse_shapes(
            "ex:Selection sh:node ex:Named .
             ex:Named sh:nodeKind sh:IRI .
             ex:S a sh:NodeShape; sh:targetWhere ex:Selection;
               sh:property [ sh:path ex:derived; sh:values ex:value ] .",
        );
        let root = shapes
            .node_shapes
            .iter_mut()
            .find(|shape| shape.id.to_string() == ex("S"))
            .unwrap();
        *root = shapes.owner.definition(&root.id).unwrap().clone();
        assert!(root.owner.is_none());
        let dataset = crate::text_ingest::parse_turtle_to_dataset(
            &format!("{PREFIXES}ex:a ex:source 1 ."),
            None,
        )
        .unwrap();
        let data = ShaclData::new(Arc::clone(&dataset), dataset, None);
        let expected = FastSet::from_iter(["http://example.org/ns#derived"]);
        let admitted = GrammarAdmittedShapes::admit(&shapes).unwrap();
        let triples = expected_derived_triples(&data, admitted, &expected).unwrap();
        assert!(triples.iter().any(|[s, p, o]| s.to_string() == ex("a")
            && p.to_string() == ex("derived")
            && o.to_string() == ex("value")));
    }

    #[test]
    fn rules_admit_copied_target_grammar_before_deactivation() {
        use crate::engine::{ValidationOptions, parse_shapes_with_options};
        use crate::error::{PreparationRefusal, ShapesError};
        use crate::profile::ShaclProfile;
        use crate::shapes::Target;

        let parse = |body, profile| {
            parse_shapes_with_options(
                &format!("{PREFIXES} @prefix sparql: <http://www.w3.org/ns/sparql#> . {body}"),
                None,
                None,
                None,
                &crate::imports::ShapesImports::new(),
                &ValidationOptions::default().with_profile(profile),
            )
            .unwrap()
        };
        let latest = ShaclProfile::ED_20261126;
        let containing = parse(
            "ex:S a sh:NodeShape ; sh:property [ sh:path ex:derived ; sh:values ex:value ] .",
            latest,
        );
        let dataset = crate::text_ingest::parse_turtle_to_dataset("", None).unwrap();
        let data = ShaclData::new(Arc::clone(&dataset), Arc::clone(&dataset), None);
        let expected = FastSet::from_iter(["http://example.org/ns#derived"]);
        for profile in [latest, ShaclProfile::ED_20261106] {
            let source = parse(
                "ex:Gate a sh:NodeShape ; sh:targetNode [ sparql:sameTerm ( sh:this ex:n ) ] .",
                profile,
            );
            let gate = &source.node_shapes[0];
            let [Target::NodeExpression(expression)] = gate.targets.as_slice() else {
                panic!("the source model has one structured target");
            };
            for target in [
                Target::Where(Box::new(gate.clone())),
                Target::NodeExpression(NodeExpr::Owned {
                    expr: Box::new(expression.clone()),
                    owner: Arc::clone(gate.owner.as_ref().unwrap()),
                }),
            ] {
                let mut shapes = containing.clone();
                let root = &mut shapes.node_shapes[0];
                root.targets.push(target);
                root.deactivated = true;
                let options = RuleOptions::default();
                let rules = run_rules_with_options(RuleSource::Shapes(&shapes), &dataset, &options)
                    .map(|inference| inference.inferred().is_empty());
                let srl = srl::eval::evaluate(
                    &shacl_rule_set(&shapes, &options).unwrap(),
                    &data,
                    &shapes,
                    &options,
                )
                .map(|inference| inference.inferred().is_empty());
                let derived = GrammarAdmittedShapes::admit(&shapes)
                    .and_then(|admitted| expected_derived_triples(&data, admitted, &expected))
                    .map(|triples| triples.is_empty());
                if profile == latest {
                    assert!(matches!(rules, Ok(true)));
                    assert!(matches!(srl, Ok(true)));
                    assert!(matches!(derived, Ok(true)));
                } else {
                    let is_stale = |error: &ShapesError| {
                        matches!(
                            error,
                            ShapesError::Preparation(
                                PreparationRefusal::IncompatibleNodeExpressionGrammar(
                                    ShaclProfile::ED_20261126
                                )
                            )
                        )
                    };
                    assert!(
                        rules.as_ref().err().is_some_and(is_stale)
                            && matches!(&srl, Err(RulesError::Shapes(error)) if is_stale(error))
                            && derived.as_ref().err().is_some_and(is_stale),
                        "stale grammar was not refused: rules={rules:?}, SRL={srl:?}, derived={derived:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn parses_triple_rule() {
        let shapes = parse_shapes(
            r"
            ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
              sh:rule [ a sh:TripleRule ;
                        sh:subject sh:this ;
                        sh:predicate ex:adult ;
                        sh:object true ] .",
        );
        let shape = shapes
            .node_shapes
            .iter()
            .find(|s| !s.rules.is_empty())
            .expect("a shape with a rule");
        assert_eq!(shape.rules.len(), 1);
        assert!(matches!(shape.rules[0].body, RuleBody::Triple { .. }));
        assert!(!shape.rules[0].deactivated);
        assert!(shape.rules[0].order.is_none());
        assert!(shape.rules[0].conditions.is_empty());
    }

    #[test]
    fn parses_sparql_rule() {
        let shapes = parse_shapes(
            r#"
            ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
              sh:rule [ a sh:SPARQLRule ;
                        sh:construct "CONSTRUCT { $this ex:adult true } WHERE { $this a ex:Person }" ] ."#,
        );
        let shape = shapes
            .node_shapes
            .iter()
            .find(|s| !s.rules.is_empty())
            .expect("a shape with a rule");
        assert!(matches!(shape.rules[0].body, RuleBody::Sparql { .. }));
    }

    /// A shape rule's CONSTRUCT is checked against the grouping constraint (SPARQL
    /// 1.1 §11.4) with the names its run pre-binds as constants — `$this` and the shape
    /// context — so a sub-`SELECT` projecting `$this` beside an aggregate, or reading
    /// `$currentShape` above its implicit group, loads and entails. The neighbour
    /// reading a variable nothing pre-binds is still refused at load.
    #[test]
    fn a_shape_rule_reads_its_pre_bound_names_above_a_group() {
        let out = entail(
            "ex:alice a ex:Person ; ex:p ex:o1, ex:o2 .",
            r#"
            ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
              sh:rule [ a sh:SPARQLRule ;
                        sh:construct "CONSTRUCT { $this ex:counted ?ok } WHERE { { SELECT $this ((COUNT(?o) = 2 && BOUND($currentShape)) AS ?ok) WHERE { $this ex:p ?o } } FILTER(?ok) }" ] ."#,
        );
        assert!(
            triples(&out)
                .iter()
                .any(|(s, p, _)| *s == ex("alice") && *p == ex("counted")),
            "the grouped sub-SELECT ran with $this and $currentShape bound"
        );
        let err = parse_shapes_err(
            r#"
            ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
              sh:rule [ a sh:SPARQLRule ;
                        sh:construct "CONSTRUCT { $this ex:counted ?ok } WHERE { { SELECT $this ((COUNT(?o) = 2 && BOUND(?other)) AS ?ok) WHERE { $this ex:p ?o } } }" ] ."#,
        );
        assert!(err.contains("neither a GROUP BY key"), "got: {err}");
    }

    /// A shape rule runs with `$shapesGraph` and `$currentShape` declared pre-bound,
    /// so assigning either is refused where the shapes graph loads — not admitted and
    /// then aborted by the run. A GLOBAL rule pre-binds nothing ("Execute the query Q
    /// without any pre-binding"), so the identical CONSTRUCT loads and entails there.
    #[test]
    fn only_a_shape_rule_refuses_assigning_the_shape_context() {
        let construct = "CONSTRUCT { ?x ex:tagged ?currentShape } WHERE { ?x a ex:Person BIND(ex:t AS ?currentShape) }";
        let err = parse_shapes_err(&format!(
            r#"
            ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
              sh:rule [ a sh:SPARQLRule ; sh:construct "{}" ] ."#,
            construct.replace("?x", "$this")
        ));
        assert!(
            err.contains("the query assigns ?currentShape, which SHACL-SPARQL pre-binds"),
            "got: {err}"
        );
        let out = entail(
            "ex:alice a ex:Person .",
            &format!(r#"ex:G a sh:SPARQLRule ; sh:construct "{construct}" ."#),
        );
        assert!(has_iri(&out, "alice", "tagged", "t"));
    }

    #[test]
    fn parses_order_deactivated_and_conditions() {
        let shapes = parse_shapes(
            r"
            ex:HasName a sh:NodeShape ; sh:property [ sh:path ex:name ; sh:minCount 1 ] .
            ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
              sh:rule [ a sh:TripleRule ;
                        sh:order 3 ;
                        sh:deactivated true ;
                        sh:condition ex:HasName ;
                        sh:subject sh:this ; sh:predicate ex:p ; sh:object ex:o ] .",
        );
        let rule = shapes
            .node_shapes
            .iter()
            .flat_map(|s| &s.rules)
            .next()
            .expect("a rule");
        assert!((rule.order.expect("order").value() - 3.0).abs() < f64::EPSILON);
        assert!(rule.deactivated);
        assert_eq!(rule.conditions.len(), 1);
        // The condition retains its original catalog identity and property edge.
        assert_eq!(rule.conditions[0].id.to_string(), ex("HasName"));
        assert_eq!(
            shapes
                .owner
                .definition(&rule.conditions[0].id)
                .unwrap()
                .properties_in(Some(&shapes.owner))
                .collect::<Result<Vec<_>, _>>()
                .expect("original property definitions")
                .len(),
            1,
            "the referenced shape's sh:property was parsed into the condition"
        );
    }

    #[test]
    fn malformed_rule_unknown_kind_errors() {
        let err = parse_shapes_err(
            r"
            ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
              sh:rule [ ex:foo ex:bar ] .",
        );
        assert!(err.contains("not a recognised SHACL rule"), "got: {err}");
    }

    /// SHACL 1.2 Inference Rules: "Where sh:subject, sh:predicate, or sh:object are
    /// absent, use the list consisting of the current focus node". A second value of one
    /// is refused: "Each triple rule must have at most one value of the property".
    #[test]
    fn an_absent_triple_rule_position_is_the_focus_node() {
        let out = entail(
            "ex:alice a ex:Person .",
            r"
            ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
              sh:rule [ a sh:TripleRule ; sh:predicate ex:self ] .",
        );
        assert!(has_iri(&out, "alice", "self", "alice"));
        let err = parse_shapes_err(
            r"
            ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
              sh:rule [ a sh:TripleRule ; sh:predicate ex:p , ex:q ] .",
        );
        assert!(err.contains("more than one value"), "got: {err}");
    }

    #[test]
    fn ambiguous_rule_both_kinds_errors() {
        let err = parse_shapes_err(
            r#"
            ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
              sh:rule [ a sh:TripleRule , sh:SPARQLRule ;
                        sh:subject sh:this ; sh:predicate ex:p ; sh:object ex:o ;
                        sh:construct "CONSTRUCT { $this ex:x ex:y } WHERE { $this a ex:Person }" ] ."#,
        );
        assert!(err.contains("ambiguous"), "got: {err}");
    }

    /// "Each SHACL rule has at least one rdf:type which is an IRI", and "If a rules
    /// engine is not able to execute a given rule because it does not support any of
    /// the rule types of the rule, then it reports a failure": an UNTYPED rule node is
    /// refused even when its properties look like a triple rule's. The typed neighbour
    /// loads ([`parses_triple_rule`]).
    #[test]
    fn an_untyped_rule_is_refused() {
        let err = parse_shapes_err(
            r"
            ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
              sh:rule [ sh:subject sh:this ; sh:predicate ex:p ; sh:object ex:o ] .",
        );
        assert!(err.contains("not a recognised SHACL rule"), "got: {err}");
    }

    #[test]
    fn non_numeric_order_errors() {
        let err = parse_shapes_err(
            r#"
            ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
              sh:rule [ a sh:TripleRule ; sh:order "soon" ;
                        sh:subject sh:this ; sh:predicate ex:p ; sh:object ex:o ] ."#,
        );
        assert!(err.contains("shacl#order"), "got: {err}");
    }

    #[test]
    fn sparql_rule_non_construct_query_errors() {
        let err = parse_shapes_err(
            r#"
            ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
              sh:rule [ a sh:SPARQLRule ; sh:construct "SELECT $this WHERE { $this a ex:Person }" ] ."#,
        );
        assert!(err.contains("must be a CONSTRUCT"), "got: {err}");
    }

    /// The quad-producing `CONSTRUCT` parses as a `CONSTRUCT`, but a SHACL rule
    /// head produces TRIPLES inferred into the data graph — `sparql_rule_producer`
    /// returns `[Term; 3]` and has nowhere to put a graph name. Accepting one
    /// would silently discard the named graph, so the rule loader refuses EVERY
    /// spelling that names a graph and names the graph it refused: the
    /// whole-template shorthand, a `GRAPH` block inside the template, a graph
    /// block that scopes only PART of the template, and a graph VARIABLE.
    #[test]
    fn sparql_rule_construct_graph_errors() {
        for (construct, named) in [
            (
                "CONSTRUCT GRAPH <http://example.org/g> { $this ex:x ex:y } \
                 WHERE { $this a ex:Person }",
                "<http://example.org/g>",
            ),
            (
                "CONSTRUCT { GRAPH <http://example.org/g> { $this ex:x ex:y } } \
                 WHERE { $this a ex:Person }",
                "<http://example.org/g>",
            ),
            (
                "CONSTRUCT { $this ex:x ex:y . GRAPH <http://example.org/g> { $this ex:x ex:z } } \
                 WHERE { $this a ex:Person }",
                "<http://example.org/g>",
            ),
            (
                "CONSTRUCT { GRAPH ?g { $this ex:x ex:y } } \
                 WHERE { $this a ex:Person . GRAPH ?g { $this a ex:Person } }",
                "?g",
            ),
        ] {
            let err = parse_shapes_err(&format!(
                r#"
            ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
              sh:rule [ a sh:SPARQLRule ; sh:construct "{construct}" ] ."#
            ));
            assert!(err.contains("CONSTRUCT GRAPH"), "got: {err}");
            assert!(
                err.contains(named),
                "the diagnostic must name `{named}`, got: {err}"
            );
        }
    }

    /// The counterpart that keeps the refusal falsifiable: a `sh:SPARQLRule`
    /// whose template names NO graph is still accepted.
    #[test]
    fn sparql_rule_without_a_target_graph_loads() {
        let shapes = parse_shapes(
            r#"
            ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
              sh:rule [ a sh:SPARQLRule ; sh:construct
                "CONSTRUCT { $this ex:x ex:y } WHERE { $this a ex:Person }" ] ."#,
        );
        assert_eq!(shapes.node_shapes.len(), 1);
    }

    #[test]
    fn sparql_rule_illegal_prebinding_errors() {
        // MINUS is forbidden under pre-binding; must be rejected at load.
        let err = parse_shapes_err(
            r#"
            ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
              sh:rule [ a sh:SPARQLRule ; sh:construct
                "CONSTRUCT { $this ex:x ex:y } WHERE { $this a ex:Person MINUS { $this a ex:Robot } }" ] ."#,
        );
        assert!(err.contains("MINUS"), "got: {err}");
    }

    // ── TripleRule execution ─────────────────────────────────────────────────────

    #[test]
    fn single_triple_rule_derives_head() {
        let out = entail(
            "ex:alice a ex:Person .",
            r"
            ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
              sh:rule [ a sh:TripleRule ;
                        sh:subject sh:this ; sh:predicate ex:adult ; sh:object ex:yes ] .",
        );
        assert!(has_iri(&out, "alice", "adult", "yes"));
        // The base triple survives.
        assert!(triples(&out).contains(&(
            ex("alice"),
            "<http://www.w3.org/1999/02/22-rdf-syntax-ns#type>".to_owned(),
            ex("Person"),
        )));
    }

    #[test]
    fn triple_rule_cartesian_product() {
        // subject=path ex:child (two values), object=this → two derived triples.
        let out = entail(
            "ex:p a ex:Parent ; ex:child ex:a, ex:b .",
            r"
            ex:S a sh:NodeShape ; sh:targetClass ex:Parent ;
              sh:rule [ a sh:TripleRule ;
                        sh:subject [ sh:path ex:child ] ;
                        sh:predicate ex:childOf ;
                        sh:object sh:this ] .",
        );
        assert!(has_iri(&out, "a", "childOf", "p"));
        assert!(has_iri(&out, "b", "childOf", "p"));
    }

    /// SHACL 1.2 Inference Rules, "Execution of triple rules": "Skip ill-formed
    /// triples, for example when a blank node is used as predicate." A literal subject
    /// or a literal predicate infers nothing, while the well-formed combinations of the
    /// same rule are still inferred.
    #[test]
    fn triple_rule_ill_formed_combinations_are_skipped() {
        for (label, head) in [
            (
                "literal subject",
                r#"sh:subject ( "notasubject" ex:bob ) ; sh:predicate ex:p ; sh:object ex:o"#,
            ),
            (
                "literal predicate",
                r#"sh:subject ex:bob ; sh:predicate ( "notapred" ex:p ) ; sh:object ex:o"#,
            ),
        ] {
            let out = entail(
                "ex:alice a ex:Person .",
                &format!(
                    "ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
                       sh:rule [ a sh:TripleRule ; {head} ] ."
                ),
            );
            let derived: Vec<(String, String, String)> = triples(&out)
                .into_iter()
                .filter(|(_, _, o)| *o == ex("o"))
                .collect();
            assert_eq!(
                derived,
                vec![(ex("bob"), ex("p"), ex("o"))],
                "{label}: only the well-formed combination is inferred"
            );
        }
    }

    // ── Node-expression audit (every normative kind × rule head position) ────────
    //
    // A *confirmed audit* that EVERY normative SHACL node-expression kind works in
    // the `sh:subject` / `sh:predicate` / `sh:object` positions of a
    // `sh:TripleRule`. All kinds route through the shared `eval_node_expr`; the
    // audit proves each one end-to-end in a rule head:
    //
    //   NodeExpr variant  object   subject   predicate  legality (subj/pred)
    //   Constant(IRI)       ✓        ✓          ✓
    //   Constant(literal)   ✓                              hard-fail (existing)
    //   This                ✓        ✓          ✓
    //   Path                ✓        ✓          ✓
    //   Filter              ✓        ✓          ✓
    //   Union               ✓        ✓          ✓
    //   Intersection        ✓        ✓          ✓
    //   If                  ✓        ✓          ✓
    //   Count               ✓                              hard-fail
    //   Count(distinct)     ✓
    //   Distinct            ✓        ✓          ✓
    //   Min                 ✓        ✓ (IRI)    ✓ (IRI)
    //   Max                 ✓        ✓ (IRI)    ✓ (IRI)
    //   Sum                 ✓                              hard-fail
    //   Limit               ✓        ✓          ✓
    //   Offset              ✓        ✓          ✓
    //   OrderBy             ✓        ✓          ✓
    //   Exists              ✓                              hard-fail
    //   Call::Builtin       ✓                              hard-fail (literal cast)
    //   Call::UserDefined   ✓        ✓          ✓ (IRI-returning fn)

    /// Focus `ex:a` (class `ex:Root`) with IRI-valued edges (`ex:p → {ex:b, ex:c}`),
    /// numeric edges (`ex:n → {1, 2}`), and `ex:b` marked so a filter shape can
    /// select it.
    const AUDIT_DATA: &str = "ex:a a ex:Root ; ex:p ex:b, ex:c ; ex:n 1, 2 . ex:b a ex:Keep .";

    /// A `sh:SPARQLFunction` returning a fixed IRI (`ex:derived`) regardless of its
    /// single argument — the IRI-yielding surface used to exercise a user-defined
    /// function call (`FnCall::UserDefined`) in subject/predicate position, where
    /// the head term must be an IRI.
    const MK_IRI_FN: &str = r#"
        ex:mkIri a sh:SPARQLFunction ;
          sh:parameter [ sh:path ex:arg ] ;
          sh:select "SELECT (IRI(\"http://example.org/ns#derived\") AS ?out) WHERE {}" .
    "#;

    fn int(n: &str) -> String {
        format!("\"{n}\"^^<http://www.w3.org/2001/XMLSchema#integer>")
    }

    fn boolean(b: bool) -> String {
        format!("\"{b}\"^^<http://www.w3.org/2001/XMLSchema#boolean>")
    }

    /// Entail [`AUDIT_DATA`] under a single `sh:TripleRule` whose head is
    /// (`subject`, `predicate`, `object`), returning every derived default-graph
    /// triple. `extra` injects auxiliary shapes-graph declarations (e.g. a
    /// `sh:SPARQLFunction`).
    fn entail_rule(
        subject: &str,
        predicate: &str,
        object: &str,
        extra: &str,
    ) -> Vec<(String, String, String)> {
        let out = entail(
            AUDIT_DATA,
            &format!(
                "{extra}
                 ex:S a sh:NodeShape ; sh:targetClass ex:Root ;
                   sh:rule [ a sh:TripleRule ;
                             sh:subject {subject} ; sh:predicate {predicate} ;
                             sh:object {object} ] ."
            ),
        );
        triples(&out)
    }

    /// The IRI-yielding kinds (usable in subject/predicate position): `(label,
    /// node-expression Turtle, expected head IRI N-Triples, extra shapes)`.
    fn iri_yielding_cases() -> Vec<(&'static str, &'static str, String, &'static str)> {
        vec![
            ("This", "sh:this", ex("a"), ""),
            ("Constant(IRI)", "ex:z", ex("z"), ""),
            ("Path", "[ sh:path ex:p ]", ex("b"), ""),
            (
                "Filter",
                "[ sh:filterShape [ sh:in ( ex:b ) ] ; sh:nodes [ sh:path ex:p ] ]",
                ex("b"),
                "",
            ),
            (
                "Union",
                "[ sh:union ( [ sh:path ex:p ] ex:z ) ]",
                ex("z"),
                "",
            ),
            (
                "Intersection",
                "[ sh:intersection ( [ sh:path ex:p ] [ sh:path ex:p ] ) ]",
                ex("b"),
                "",
            ),
            (
                "If",
                "[ sh:if [ sh:exists [ sh:path ex:p ] ] ; sh:then ex:yes ; sh:else ex:no ]",
                ex("yes"),
                "",
            ),
            ("Distinct", "[ sh:distinct [ sh:path ex:p ] ]", ex("b"), ""),
            ("Min(IRI)", "[ sh:min [ sh:path ex:p ] ]", ex("b"), ""),
            ("Max(IRI)", "[ sh:max [ sh:path ex:p ] ]", ex("c"), ""),
            ("Limit", "[ sh:path ex:p ; sh:limit 1 ]", ex("b"), ""),
            ("Offset", "[ sh:path ex:p ; sh:offset 1 ]", ex("c"), ""),
            (
                "OrderBy",
                "[ sh:path ex:p ; sh:orderby sh:this ]",
                ex("b"),
                "",
            ),
            (
                "Call(user-defined)",
                "[ ex:mkIri ( sh:this ) ]",
                ex("derived"),
                MK_IRI_FN,
            ),
        ]
    }

    /// Every normative node-expression kind works positively in **object**
    /// position of a `sh:TripleRule` head — including the function-call kinds
    /// (`FnCall::Builtin` and `FnCall::UserDefined`) and the filter-shape kind.
    #[test]
    fn audit_object_position_every_node_expr_kind() {
        // (label, object node-expression, expected object N-Triples, extra shapes).
        let cases: Vec<(&str, &str, String, &str)> = vec![
            ("Constant(IRI)", "ex:z", ex("z"), ""),
            ("Constant(literal)", "\"lit\"", "\"lit\"".to_owned(), ""),
            ("This", "sh:this", ex("a"), ""),
            ("Path", "[ sh:path ex:p ]", ex("b"), ""),
            (
                "Filter",
                "[ sh:filterShape [ sh:in ( ex:b ) ] ; sh:nodes [ sh:path ex:p ] ]",
                ex("b"),
                "",
            ),
            (
                "Union",
                "[ sh:union ( [ sh:path ex:p ] ex:z ) ]",
                ex("z"),
                "",
            ),
            (
                "Intersection",
                "[ sh:intersection ( [ sh:path ex:p ] [ sh:path ex:p ] ) ]",
                ex("b"),
                "",
            ),
            (
                "If",
                "[ sh:if [ sh:exists [ sh:path ex:p ] ] ; sh:then ex:yes ; sh:else ex:no ]",
                ex("yes"),
                "",
            ),
            ("Count", "[ sh:count [ sh:path ex:n ] ]", int("2"), ""),
            (
                "Count(distinct)",
                "[ sh:count [ sh:distinct [ sh:path ex:n ] ] ]",
                int("2"),
                "",
            ),
            ("Distinct", "[ sh:distinct [ sh:path ex:p ] ]", ex("b"), ""),
            ("Min", "[ sh:min [ sh:path ex:n ] ]", int("1"), ""),
            ("Max", "[ sh:max [ sh:path ex:n ] ]", int("2"), ""),
            ("Sum", "[ sh:sum [ sh:path ex:n ] ]", int("3"), ""),
            ("Limit", "[ sh:path ex:p ; sh:limit 1 ]", ex("b"), ""),
            ("Offset", "[ sh:path ex:p ; sh:offset 1 ]", ex("c"), ""),
            (
                "OrderBy",
                "[ sh:path ex:p ; sh:orderby sh:this ]",
                ex("b"),
                "",
            ),
            (
                "Exists",
                "[ sh:exists [ sh:path ex:p ] ]",
                boolean(true),
                "",
            ),
            (
                // `xsd:string(<iri>)` casts to a simple literal (rendered without an
                // explicit `^^xsd:string` datatype in N-Triples).
                "Call(builtin)",
                "[ xsd:string ( [ sh:path ex:p ] ) ]",
                "\"http://example.org/ns#b\"".to_owned(),
                "",
            ),
            (
                "Call(user-defined)",
                "[ ex:mkIri ( sh:this ) ]",
                ex("derived"),
                MK_IRI_FN,
            ),
        ];
        for (label, obj, expected, extra) in cases {
            let objects: Vec<String> = entail_rule("sh:this", "ex:out", obj, extra)
                .into_iter()
                .filter(|(s, p, _)| *s == ex("a") && *p == ex("out"))
                .map(|(_, _, o)| o)
                .collect();
            assert!(
                objects.contains(&expected),
                "object kind {label} ({obj}) must derive {expected}; got {objects:?}"
            );
        }
    }

    /// Every IRI-yielding node-expression kind works positively in **subject**
    /// position of a `sh:TripleRule` head (the head subject must be an IRI/blank).
    #[test]
    fn audit_subject_position_iri_yielding_kinds() {
        for (label, expr, expected, extra) in iri_yielding_cases() {
            let subjects: Vec<String> = entail_rule(expr, "ex:out", "ex:marker", extra)
                .into_iter()
                .filter(|(_, p, o)| *p == ex("out") && *o == ex("marker"))
                .map(|(s, _, _)| s)
                .collect();
            assert!(
                subjects.contains(&expected),
                "subject kind {label} ({expr}) must derive subject {expected}; got {subjects:?}"
            );
        }
    }

    /// Every IRI-yielding node-expression kind works positively in **predicate**
    /// position of a `sh:TripleRule` head (the head predicate must be an IRI).
    #[test]
    fn audit_predicate_position_iri_yielding_kinds() {
        for (label, expr, expected, extra) in iri_yielding_cases() {
            let predicates: Vec<String> = entail_rule("sh:this", expr, "ex:marker", extra)
                .into_iter()
                .filter(|(s, _, o)| *s == ex("a") && *o == ex("marker"))
                .map(|(_, p, _)| p)
                .collect();
            assert!(
                predicates.contains(&expected),
                "predicate kind {label} ({expr}) must derive predicate {expected}; got {predicates:?}"
            );
        }
    }

    /// A node-expression kind whose result is a literal is well-formed only in
    /// **object** position: in subject or predicate position every combination is an
    /// ill-formed triple, which SHACL 1.2 Inference Rules skips ("Skip ill-formed
    /// triples"). Completes the audit for the literal-yielding kinds (`Count`, `Sum`,
    /// `Exists`, and a literal-casting `Call::Builtin`).
    #[test]
    fn audit_literal_only_kinds_are_skipped_in_subject_and_predicate() {
        // (label, node-expression yielding a literal, extra shapes).
        let literal_kinds: Vec<(&str, &str, &str)> = vec![
            ("Count", "[ sh:count [ sh:path ex:n ] ]", ""),
            ("Sum", "[ sh:sum [ sh:path ex:n ] ]", ""),
            ("Exists", "[ sh:exists [ sh:path ex:p ] ]", ""),
            ("Call(builtin literal)", "[ xsd:string ( sh:this ) ]", ""),
        ];
        for (label, expr, extra) in &literal_kinds {
            for derived in [
                entail_rule(expr, "ex:out", "ex:marker", extra),
                entail_rule("sh:this", expr, "ex:marker", extra),
            ] {
                assert!(
                    !derived.iter().any(|(_, _, o)| *o == ex("marker")),
                    "literal kind {label} in subject or predicate position infers nothing \
                     (\"Skip ill-formed triples\"): {derived:?}"
                );
            }
        }
    }

    // ── SPARQLRule execution ─────────────────────────────────────────────────────

    /// A rule's CONSTRUCT head may declare a reifier (`_:r rdf:reifies <<( … )>>`)
    /// and annotate it; both live in the CONSTRUCT graph's RDF 1.2 statement layer,
    /// not its quads, and both reach the entailed graph's statement layer — the
    /// reifier declared for the reified triple, the annotation on the reifier —
    /// rather than being dropped as the quads-only read did. A second rule then
    /// READS the reification back (`?r rdf:reifies ?t`), so a derived reifier is
    /// visible to rules exactly as an asserted one is. The control rule reads the
    /// same pattern over a graph with no reification and derives nothing.
    #[test]
    fn a_rule_derived_reification_reaches_the_statement_layer() {
        let shapes = r#"
            ex:S a sh:NodeShape ; sh:targetClass ex:T ;
              sh:rule [ a sh:SPARQLRule ; sh:order 0 ;
                sh:runOnce true ; sh:construct """CONSTRUCT {
                    _:r rdf:reifies <<( $this ex:p ?o )>> . _:r ex:source "rule" }
                  WHERE { $this ex:p ?o }""" ] ;
              sh:rule [ a sh:SPARQLRule ; sh:order 1 ;
                sh:construct """CONSTRUCT { $this ex:reified true }
                  WHERE { ?r rdf:reifies <<( $this ex:p ?o )>> }""" ] .
        "#;
        let ds = entail("ex:a a ex:T ; ex:p ex:b .", shapes);
        assert_eq!(ds.reifiers().count(), 1, "{:?}", triples(&ds));
        let (reifier, _) = ds.reifiers().next().expect("one reifier");
        assert_eq!(ds.annotations_of(reifier).count(), 1);
        assert!(
            triples(&ds)
                .iter()
                .any(|(s, p, _)| *s == ex("a") && *p == ex("reified")),
            "{:?}",
            triples(&ds)
        );

        let control = entail(
            "ex:a a ex:T ; ex:p ex:b .",
            r#"
            ex:S a sh:NodeShape ; sh:targetClass ex:T ;
              sh:rule [ a sh:SPARQLRule ;
                sh:construct """CONSTRUCT { $this ex:reified true }
                  WHERE { ?r rdf:reifies <<( $this ex:p ?o )>> }""" ] .
            "#,
        );
        assert_eq!(control.reifiers().count(), 0);
        assert!(
            !triples(&control)
                .iter()
                .any(|(_, p, _)| *p == ex("reified")),
            "{:?}",
            triples(&control)
        );
    }

    #[test]
    fn single_sparql_rule_derives_head() {
        crate::class_membership::reset_thread_index_builds();
        let out = entail(
            "ex:Leaf rdfs:subClassOf ex:Person . ex:alice a ex:Leaf .",
            r#"
            ex:S a sh:NodeShape ; sh:targetNode ex:alice ;
              sh:rule [ a sh:SPARQLRule ; sh:construct
                "CONSTRUCT { $this ex:adult ex:yes } WHERE { $this a ex:Person }" ] ."#,
        );
        assert!(has_iri(&out, "alice", "adult", "yes"));
        assert_eq!(
            crate::class_membership::thread_index_builds(),
            1,
            "the deriving round builds one shared index; the terminating round gained no \
             triple the rule reads and no focus node, so it executes nothing and builds none"
        );
    }

    #[test]
    fn sparql_rule_prebinds_shapes_graph() {
        // A sh:SPARQLRule CONSTRUCT that derives its head ONLY when `$shapesGraph`
        // is pre-bound to the RIGHT graph IRI: it reads a marker triple attached to
        // `$currentShape` (living exclusively in the shapes graph) and then requires
        // the enclosing graph name to EQUAL `$shapesGraph`. If `$shapesGraph` is left
        // unbound (the bug), the `?g = $shapesGraph` filter compares against an
        // unbound value, yields no solution, and the head is never derived — so a
        // stray single named graph cannot mask the missing binding.
        let shapes_ttl = format!(
            "{PREFIXES}\n{}",
            r#"
            ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
              ex:marker ex:secret ;
              sh:rule [ a sh:SPARQLRule ; sh:construct
                "CONSTRUCT { $this ex:marked ?m } WHERE { GRAPH ?g { $currentShape ex:marker ?m } FILTER(?g = $shapesGraph) }" ] .
            "#
        );
        let shapes_dataset = crate::text_ingest::parse_turtle_to_dataset(&shapes_ttl, None)
            .expect("shapes must parse");
        let prefixes = crate::text_ingest::parse_turtle_document(&shapes_ttl, None)
            .expect("fixture parses")
            .prefixes;
        let shapes = crate::shapes::from_dataset_with_config_and_graph(
            &shapes_dataset,
            &prefixes,
            None,
            Some("http://example.org/shapes-graph".to_owned()),
        )
        .expect("shapes must parse");

        let data = crate::text_ingest::parse_turtle_to_dataset(
            &format!("{PREFIXES}\n ex:alice a ex:Person ."),
            None,
        )
        .expect("data must parse");
        let projected = crate::engine::project_dataset(data.as_ref()).expect("project");
        let holder = ShaclData::new(Arc::clone(&projected), Arc::clone(&projected), None);
        let out = apply_rules(&holder, &shapes).expect("entailment must succeed");

        // The head is derived — proving `$shapesGraph` (and `$currentShape`) were
        // pre-bound so the CONSTRUCT could reach `ex:S ex:marker ex:secret`.
        assert!(
            has_iri(&out, "alice", "marked", "secret"),
            "sh:SPARQLRule must derive ex:alice ex:marked ex:secret via $shapesGraph; got {:?}",
            triples(&out)
        );
        // The shapes graph must NOT leak into the entailed default graph.
        assert!(
            !has_iri(&out, "S", "marker", "secret"),
            "the shapes graph must stay a named graph, never leaking into the data graph"
        );
    }

    // ── Driver: fixpoint / conditions / order / deactivation ─────────────────────

    #[test]
    fn two_round_fixpoint_chain() {
        // Rule A: Person → a ex:Adult. Rule B: Adult → ex:status ex:verified. B can
        // only fire once A has produced the ex:Adult typing, i.e. a later round.
        let out = entail(
            "ex:alice a ex:Person .",
            r"
            ex:PersonRule a sh:NodeShape ; sh:targetClass ex:Person ;
              sh:rule [ a sh:TripleRule ; sh:subject sh:this ; sh:predicate rdf:type ; sh:object ex:Adult ] .
            ex:AdultRule a sh:NodeShape ; sh:targetClass ex:Adult ;
              sh:rule [ a sh:TripleRule ; sh:subject sh:this ; sh:predicate ex:status ; sh:object ex:verified ] .",
        );
        assert!(triples(&out).contains(&(
            ex("alice"),
            "<http://www.w3.org/1999/02/22-rdf-syntax-ns#type>".to_owned(),
            ex("Adult"),
        )));
        assert!(has_iri(&out, "alice", "status", "verified"));
    }

    #[test]
    fn condition_gates_rule_firing() {
        let shapes = r"
            ex:HasName a sh:NodeShape ; sh:property [ sh:path ex:name ; sh:minCount 1 ] .
            ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
              sh:rule [ a sh:TripleRule ; sh:condition ex:HasName ;
                        sh:subject sh:this ; sh:predicate ex:greeted ; sh:object ex:yes ] .";
        let out = entail(
            "ex:alice a ex:Person ; ex:name \"Alice\" .\n ex:bob a ex:Person .",
            shapes,
        );
        assert!(has_iri(&out, "alice", "greeted", "yes"), "alice conforms");
        assert!(
            !has_iri(&out, "bob", "greeted", "yes"),
            "bob lacks ex:name, condition fails"
        );
    }

    /// An ANONYMOUS inline condition shape gates the rule.
    ///
    /// `sh:condition [ sh:property [ … ] ]` is legal SHACL and is what the
    /// specification's own examples use, but a blank node is in no index of
    /// top-level shapes: resolving conditions by IRI string at firing time refused
    /// it outright. Resolving them at shapes-load makes it ordinary.
    #[test]
    fn an_inline_anonymous_condition_shape_gates_rule_firing() {
        let shapes = r"
            ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
              sh:rule [ a sh:TripleRule ;
                        sh:condition [ sh:property [ sh:path ex:name ; sh:minCount 1 ] ] ;
                        sh:subject sh:this ; sh:predicate ex:greeted ; sh:object ex:yes ] .";
        let out = entail(
            "ex:alice a ex:Person ; ex:name \"Alice\" .\n ex:bob a ex:Person .",
            shapes,
        );
        assert!(
            has_iri(&out, "alice", "greeted", "yes"),
            "alice has ex:name, so the inline condition holds"
        );
        assert!(
            !has_iri(&out, "bob", "greeted", "yes"),
            "bob lacks ex:name, so the inline condition fails and the rule must not fire"
        );
    }

    /// A top-level `sh:PropertyShape` is a legal condition, and it constrains the
    /// focus node's values along its own path.
    #[test]
    fn a_property_shape_condition_gates_rule_firing() {
        let shapes = r"
            ex:NameRequired a sh:PropertyShape ; sh:path ex:name ; sh:minCount 1 .
            ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
              sh:rule [ a sh:TripleRule ; sh:condition ex:NameRequired ;
                        sh:subject sh:this ; sh:predicate ex:greeted ; sh:object ex:yes ] .";
        let out = entail(
            "ex:alice a ex:Person ; ex:name \"Alice\" .\n ex:bob a ex:Person .",
            shapes,
        );
        assert!(
            has_iri(&out, "alice", "greeted", "yes"),
            "alice satisfies the property-shape condition"
        );
        assert!(
            !has_iri(&out, "bob", "greeted", "yes"),
            "bob does not, so the rule must not fire"
        );
    }

    /// A `sh:condition` naming something that is not a shape is a shapes-LOAD
    /// error even when the owning shape TARGETS NOTHING.
    ///
    /// This is the swallowed error the load-time resolution exists to kill.
    /// Resolving conditions when a rule fires meant the check ran only after the
    /// shape produced a focus node — so an untargeted shape never reached it, the
    /// graph loaded green, and the rule was free to entail as though a condition
    /// nobody could evaluate had held.
    #[test]
    fn an_unresolvable_condition_on_an_untargeted_shape_is_a_load_error() {
        let err = parse_shapes_err(
            r"
            ex:S a sh:NodeShape ;
              sh:rule [ a sh:TripleRule ; sh:condition ex:NotAShape ;
                        sh:subject sh:this ; sh:predicate ex:p ; sh:object ex:o ] .",
        );
        assert!(
            err.contains("does not resolve to a shape"),
            "the refusal must name the unresolvable condition: {err}"
        );
        assert!(err.contains("NotAShape"), "got: {err}");
    }

    /// The same refusal for a TARGETED shape, so the load-time check is not
    /// specific to the untargeted case.
    #[test]
    fn an_unresolvable_condition_on_a_targeted_shape_is_a_load_error() {
        let err = parse_shapes_err(
            r"
            ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
              sh:rule [ a sh:TripleRule ; sh:condition ex:NotAShape ;
                        sh:subject sh:this ; sh:predicate ex:p ; sh:object ex:o ] .",
        );
        assert!(err.contains("does not resolve to a shape"), "got: {err}");
    }

    /// A rule conditioned on ITS OWN shape resolves to that shape's real
    /// constraints, not to an empty stand-in.
    ///
    /// Load-time resolution has to reach a shape that is, at that moment, already
    /// being parsed. If the ordinary cycle guard answered with the empty
    /// stand-in shape, the condition would conform to everything and silently
    /// always hold — so this asserts the negative case actually fails.
    #[test]
    fn a_rule_conditioned_on_its_own_shape_sees_that_shape_s_constraints() {
        let shapes = r"
            ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
              sh:property [ sh:path ex:name ; sh:minCount 1 ] ;
              sh:rule [ a sh:TripleRule ; sh:condition ex:S ;
                        sh:subject sh:this ; sh:predicate ex:greeted ; sh:object ex:yes ] .";
        let out = entail(
            "ex:alice a ex:Person ; ex:name \"Alice\" .\n ex:bob a ex:Person .",
            shapes,
        );
        assert!(
            has_iri(&out, "alice", "greeted", "yes"),
            "alice conforms to ex:S, so the self-condition holds"
        );
        assert!(
            !has_iri(&out, "bob", "greeted", "yes"),
            "bob violates ex:S's own sh:minCount, so the self-condition must NOT hold"
        );
    }

    #[test]
    fn deactivated_rule_is_skipped() {
        let out = entail(
            "ex:alice a ex:Person .",
            r"
            ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
              sh:rule [ a sh:TripleRule ; sh:deactivated true ;
                        sh:subject sh:this ; sh:predicate ex:adult ; sh:object ex:yes ] .",
        );
        assert!(!has_iri(&out, "alice", "adult", "yes"));
    }

    #[test]
    fn deactivated_shape_rules_are_skipped() {
        let out = entail(
            "ex:alice a ex:Person .",
            r"
            ex:S a sh:NodeShape ; sh:targetClass ex:Person ; sh:deactivated true ;
              sh:rule [ a sh:TripleRule ;
                        sh:subject sh:this ; sh:predicate ex:adult ; sh:object ex:yes ] .",
        );
        assert!(!has_iri(&out, "alice", "adult", "yes"));
    }

    #[test]
    fn sh_order_is_applied_and_result_is_order_independent() {
        // Two rules with explicit orders. A monotonic fixpoint is order-independent,
        // so swapping the orders must yield byte-identical entailment (proving the
        // order key is honored without corrupting the result).
        let data = "ex:alice a ex:Person .";
        let forward = entail(
            data,
            r"
            ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
              sh:rule [ a sh:TripleRule ; sh:order 1 ; sh:subject sh:this ; sh:predicate ex:a ; sh:object ex:x ] ;
              sh:rule [ a sh:TripleRule ; sh:order 2 ; sh:subject sh:this ; sh:predicate ex:b ; sh:object ex:y ] .",
        );
        let swapped = entail(
            data,
            r"
            ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
              sh:rule [ a sh:TripleRule ; sh:order 2 ; sh:subject sh:this ; sh:predicate ex:a ; sh:object ex:x ] ;
              sh:rule [ a sh:TripleRule ; sh:order 1 ; sh:subject sh:this ; sh:predicate ex:b ; sh:object ex:y ] .",
        );
        assert!(has_iri(&forward, "alice", "a", "x"));
        assert!(has_iri(&forward, "alice", "b", "y"));
        assert_eq!(canon(&forward).nquads(), canon(&swapped).nquads());
    }

    // ── Ordered execution (SHACL 1.2 Inference Rules) ────────────────────────────

    /// The order-0 rule tags the focus node; the order-1 rule is gated on a shape
    /// demanding ZERO tags. "The inferred triples of one rule (or group of same-order
    /// rules) become immediately visible to the subsequent rule (or group of
    /// same-order rules) in the order", so the order-1 rule evaluates its
    /// `sh:condition` over the tag, the condition FAILS and the order-1 head is ABSENT.
    ///
    /// A single global fixpoint over one flat rule list evaluates both rules against
    /// the same graph, sees an untagged focus node, and derives `ex:untagged true` —
    /// so the exact-set assertion below is what separates the two models.
    const LAYERED_GATING_DATA: &str = "ex:alice a ex:Person .";

    /// The gating shapes graph, parameterized on the two rules' `sh:order` values.
    fn layered_gating_shapes(tag_order: u32, gated_order: u32) -> String {
        format!(
            r"
            ex:Untagged a sh:NodeShape ; sh:property [ sh:path ex:tag ; sh:maxCount 0 ] .
            ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
              sh:rule [ a sh:TripleRule ; sh:order {tag_order} ;
                        sh:subject sh:this ; sh:predicate ex:tag ; sh:object ex:seen ] ;
              sh:rule [ a sh:TripleRule ; sh:order {gated_order} ; sh:condition ex:Untagged ;
                        sh:subject sh:this ; sh:predicate ex:untagged ; sh:object true ] ."
        )
    }

    /// The default-graph triples of `ds` as a sorted, deduplicated set.
    fn triple_set(ds: &RdfDataset) -> std::collections::BTreeSet<(String, String, String)> {
        triples(ds).into_iter().collect()
    }

    /// The same gating pair as [`layered_gating_shapes`], with NAMED rule nodes:
    /// when the two rules share an order they run CONCURRENTLY — "Rules with the same
    /// order are executed concurrently and must not see each other's inferences
    /// before they have all completed" — so the gated rule sees an untagged node and
    /// its head IS derived.
    fn same_group_probe_shapes(tag_order: &str, gated_order: &str) -> String {
        format!(
            r"
            ex:Untagged a sh:NodeShape ; sh:property [ sh:path ex:tag ; sh:maxCount 0 ] .
            ex:S a sh:NodeShape ; sh:targetClass ex:Person ; sh:rule ex:rTag, ex:rGated .
            ex:rTag a sh:TripleRule ; sh:order {tag_order} ;
                    sh:subject sh:this ; sh:predicate ex:tag ; sh:object ex:seen .
            ex:rGated a sh:TripleRule ; sh:order {gated_order} ; sh:condition ex:Untagged ;
                    sh:subject sh:this ; sh:predicate ex:untagged ; sh:object true ."
        )
    }

    /// `sh:order -0.0` and `sh:order 0` are the SAME NUMBER, so the two rules
    /// share a group and compute the same inferences.
    ///
    /// `f64::total_cmp` — which the scheduler needs for its deterministic total
    /// order — separates `-0.0` from `0.0`. Since a group PARTITIONS execution,
    /// treating the two spellings as different orders would silently run one rule
    /// before the other and change the derived set. The probe makes that
    /// observable: sharing a group lets `ex:rGated` fire (both rules read the
    /// untagged node), whereas a spurious `-0.0 < 0.0` split runs `ex:rTag` first and
    /// the gated head disappears.
    #[test]
    fn negative_zero_order_shares_the_group_of_zero() {
        let plain = entail(LAYERED_GATING_DATA, &same_group_probe_shapes("0", "0"));
        let negative_zero = entail(LAYERED_GATING_DATA, &same_group_probe_shapes("-0.0", "0"));

        let gated_head = (
            ex("alice"),
            ex("untagged"),
            "\"true\"^^<http://www.w3.org/2001/XMLSchema#boolean>".to_owned(),
        );
        assert!(
            triple_set(&plain).contains(&gated_head),
            "baseline: rules sharing a group let the gated rule fire: {:?}",
            triple_set(&plain)
        );
        assert!(
            triple_set(&negative_zero).contains(&gated_head),
            "sh:order -0.0 must share the group of sh:order 0: {:?}",
            triple_set(&negative_zero)
        );
        assert_eq!(
            canon(&plain).nquads(),
            canon(&negative_zero).nquads(),
            "sh:order -0.0 and sh:order 0 must produce the identical closure"
        );
    }

    /// `sh:order -0.0` parses to the canonical `+0.0`, so nothing downstream can
    /// observe the sign of the zero.
    #[test]
    fn negative_zero_order_is_normalized_at_parse_time() {
        let shapes = parse_shapes(
            r"
            ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
              sh:rule [ a sh:TripleRule ; sh:order -0.0 ;
                        sh:subject sh:this ; sh:predicate ex:p ; sh:object ex:o ] .",
        );
        let rule = shapes
            .node_shapes
            .iter()
            .flat_map(|s| &s.rules)
            .next()
            .expect("a rule");
        let value = rule.order.expect("order").value();
        assert!(
            value.is_sign_positive(),
            "sh:order -0.0 must normalize to +0.0, got {value:?}"
        );
        assert_eq!(value.total_cmp(&0.0_f64), Ordering::Equal);
    }

    /// A non-finite `sh:order` has no position in the order (`NaN` is not
    /// even equal to itself), so it must be REFUSED rather than scheduled at an
    /// unresolvable position. `"NaN"` and `"inf"` both parse as `f64`, which is
    /// exactly why the check is explicit.
    #[test]
    fn non_finite_order_errors() {
        for spelling in ["NaN", "inf", "-inf"] {
            let err = parse_shapes_err(&format!(
                r#"
                ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
                  sh:rule [ a sh:TripleRule ; sh:order "{spelling}"^^xsd:decimal ;
                            sh:subject sh:this ; sh:predicate ex:p ; sh:object ex:o ] ."#
            ));
            assert!(
                err.contains("xsd:decimal"),
                "sh:order \"{spelling}\" must be refused, got: {err}"
            );
        }
    }

    #[test]
    fn layered_execution_differs_from_flat_fixpoint() {
        let out = entail(LAYERED_GATING_DATA, &layered_gating_shapes(0, 1));
        let expected: std::collections::BTreeSet<(String, String, String)> = [
            (
                ex("alice"),
                "<http://www.w3.org/1999/02/22-rdf-syntax-ns#type>".to_owned(),
                ex("Person"),
            ),
            (ex("alice"), ex("tag"), ex("seen")),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            triple_set(&out),
            expected,
            "the order-1 head must be ABSENT: the order-0 tag was visible before \
             the order-1 rule checked ex:Untagged"
        );
    }

    /// Swapping the two `sh:order` values changes the INFERRED SET: with the gated
    /// rule at the LOWER order it fires (nothing has tagged the node yet) and the
    /// tag rule then also fires, so both heads are derived.
    ///
    /// This is the assertion that proves `sh:order` is no longer semantically
    /// inert — under a flat global fixpoint both spellings produce the same set.
    #[test]
    fn swapping_orders_changes_the_inferred_set() {
        let forward = entail(LAYERED_GATING_DATA, &layered_gating_shapes(0, 1));
        let swapped = entail(LAYERED_GATING_DATA, &layered_gating_shapes(1, 0));

        assert_ne!(
            canon(&forward).nquads(),
            canon(&swapped).nquads(),
            "swapping sh:order over a condition-gated rule must change the closure"
        );
        // And concretely: the gated head appears only when its rule runs FIRST.
        assert!(!has_iri(&forward, "alice", "untagged", "true"));
        assert!(
            triple_set(&swapped).contains(&(
                ex("alice"),
                ex("untagged"),
                "\"true\"^^<http://www.w3.org/2001/XMLSchema#boolean>".to_owned(),
            )),
            "with the gated rule at order 0 it fires: {:?}",
            triple_set(&swapped)
        );
        assert!(has_iri(&swapped, "alice", "tag", "seen"));
    }

    /// A head-minting `sh:SPARQLRule` with `sh:runOnce true` is evaluated exactly once
    /// at the start of its layer, so each focus node gets EXACTLY ONE minted resource
    /// — not one per pass, and not a ceiling error.
    #[test]
    fn once_rule_runs_exactly_once_and_terminates() {
        let out = entail(
            "ex:alice a ex:Person . ex:bob a ex:Person .",
            r#"
            ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
              sh:rule [ a sh:SPARQLRule ; sh:runOnce true ; sh:construct
                "CONSTRUCT { $this ex:addr _:a . _:a ex:city ex:Metropolis } WHERE { $this a ex:Person }" ] ."#,
        );

        // One ex:addr edge per focus node, each to a DISTINCT minted subject.
        let addrs: Vec<(String, String)> = triples(&out)
            .into_iter()
            .filter(|(_, p, _)| *p == ex("addr"))
            .map(|(s, _, o)| (s, o))
            .collect();
        assert_eq!(addrs.len(), 2, "exactly one mint per focus node: {addrs:?}");
        let minted: FastSet<&String> = addrs.iter().map(|(_, o)| o).collect();
        assert_eq!(minted.len(), 2, "the two foci mint distinct blanks");
        let sources: FastSet<&String> = addrs.iter().map(|(s, _)| s).collect();
        assert_eq!(sources.len(), 2, "one edge from each focus node");

        // Each minted subject carries its whole head, exactly once.
        let cities: Vec<String> = triples(&out)
            .into_iter()
            .filter(|(_, p, o)| *p == ex("city") && *o == ex("Metropolis"))
            .map(|(s, _, _)| s)
            .collect();
        assert_eq!(cities.len(), 2, "one ex:city per minted blank: {cities:?}");
    }

    /// Entailment is byte-identical when the SAME shapes graph is spelled with its
    /// rule triples emitted in a DIFFERENT insertion order.
    ///
    /// The scheduler orders layers by `sh:layer`, groups by `sh:order` and rules within
    /// a group by rule-node identity, so nothing downstream may depend on the order the
    /// shapes document happened to assert its triples in. The proof is a byte
    /// comparison of the serialized N-Triples, not an isomorphism check.
    #[test]
    fn layered_entailment_is_byte_identical_under_insertion_permutation() {
        let data = "ex:alice a ex:Employee . ex:bob a ex:Employee .";

        // The same nine rule assertions, emitted in two different orders. Named
        // rule nodes keep the two spellings term-for-term identical, so any byte
        // difference is a scheduling artefact rather than a blank-label artefact.
        let forward = r#"
            ex:S a sh:NodeShape ; sh:targetClass ex:Employee ; sh:rule ex:r1, ex:r2, ex:r3 .
            ex:T a sh:NodeShape ; sh:targetClass ex:Person ; sh:rule ex:r4 .
            ex:r1 a sh:TripleRule ; sh:order 0 ; sh:subject sh:this ; sh:predicate rdf:type ; sh:object ex:Person .
            ex:r2 a sh:TripleRule ; sh:order 1 ; sh:subject sh:this ; sh:predicate ex:b ; sh:object ex:y .
            ex:r3 a sh:TripleRule ; sh:order 1 ; sh:subject sh:this ; sh:predicate ex:a ; sh:object ex:x .
            ex:r4 a sh:SPARQLRule ; sh:layer 1 ; sh:runOnce true ; sh:construct
                "CONSTRUCT { $this ex:addr _:a . _:a ex:city ex:Metropolis } WHERE { $this a ex:Person }" .
        "#;
        let permuted = r#"
            ex:r4 a sh:SPARQLRule ; sh:layer 1 ; sh:runOnce true ; sh:construct
                "CONSTRUCT { $this ex:addr _:a . _:a ex:city ex:Metropolis } WHERE { $this a ex:Person }" .
            ex:r3 a sh:TripleRule ; sh:order 1 ; sh:subject sh:this ; sh:predicate ex:a ; sh:object ex:x .
            ex:T a sh:NodeShape ; sh:targetClass ex:Person ; sh:rule ex:r4 .
            ex:r1 a sh:TripleRule ; sh:order 0 ; sh:subject sh:this ; sh:predicate rdf:type ; sh:object ex:Person .
            ex:S a sh:NodeShape ; sh:targetClass ex:Employee ; sh:rule ex:r3 .
            ex:r2 a sh:TripleRule ; sh:order 1 ; sh:subject sh:this ; sh:predicate ex:b ; sh:object ex:y .
            ex:S sh:rule ex:r2 .
            ex:S sh:rule ex:r1 .
        "#;

        let serialize = |shapes_body: &str| {
            let entailed = entail(data, shapes_body);
            ::purrdf_rdf::serialize_dataset(
                entailed.as_ref(),
                "application/n-triples",
                ::purrdf_rdf::SerializeGraph::Dataset,
            )
            .expect("N-Triples serialization must succeed")
        };

        let a = serialize(forward);
        let b = serialize(permuted);
        assert_eq!(
            std::str::from_utf8(&a).expect("N-Triples is UTF-8"),
            std::str::from_utf8(&b).expect("N-Triples is UTF-8"),
            "permuting the shapes graph's insertion order must not move a single \
             output byte"
        );
        // The permuted spelling really did exercise the whole layered pipeline.
        let entailed = entail(data, forward);
        assert!(has_iri(&entailed, "alice", "a", "x"));
        assert!(has_iri(&entailed, "alice", "b", "y"));
        assert_eq!(
            triples(&entailed)
                .into_iter()
                .filter(|(_, p, _)| *p == ex("addr"))
                .count(),
            2,
            "the layer-1 run-once rule saw layer 0's ex:Person typing"
        );
    }

    /// A rule is run-once exactly when it says so. SHACL 1.2 Inference Rules: "A rule
    /// that has true as its value for sh:runOnce is a run-once rule. Custom rule
    /// processors may compute additional run-once rules when sh:runOnce is absent" —
    /// and the standard processor computes none, so a CONSTRUCT template minting a
    /// blank node without `sh:runOnce` is an iterating rule.
    #[test]
    fn run_once_is_read_from_sh_run_once_only() {
        let run_once = |body: &str| {
            parse_shapes(body)
                .node_shapes
                .iter()
                .flat_map(|s| &s.rules)
                .map(|r| r.run_once)
                .next()
                .expect("a rule")
        };
        assert!(!run_once(
            r#"ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
                 sh:rule [ a sh:SPARQLRule ; sh:construct
                   "CONSTRUCT { $this ex:addr _:a } WHERE { $this a ex:Person }" ] ."#
        ));
        assert!(run_once(
            r#"ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
                 sh:rule [ a sh:SPARQLRule ; sh:runOnce true ; sh:construct
                   "CONSTRUCT { $this ex:addr _:a } WHERE { $this a ex:Person }" ] ."#
        ));
        assert!(!run_once(
            r"ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
                sh:rule [ a sh:TripleRule ; sh:runOnce false ; sh:predicate ex:p ;
                          sh:object ex:o ] ."
        ));
        // "The values of sh:runOnce at rules are literals with datatype xsd:boolean."
        let err = parse_shapes_err(
            r#"ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
                 sh:rule [ a sh:TripleRule ; sh:runOnce "yes" ; sh:predicate ex:p ;
                           sh:object ex:o ] ."#,
        );
        assert!(err.contains("sh:runOnce"), "{err}");
    }

    /// A `sh:layer` is a layer, `sh:order` an order inside it; both take
    /// `xsd:integer` or `xsd:decimal`, and a rule may carry at most one of each.
    #[test]
    fn layer_and_order_are_read_as_declared() {
        let rule = |body: &str| {
            parse_shapes(body)
                .node_shapes
                .into_iter()
                .flat_map(|s| s.rules)
                .next()
                .expect("a rule")
        };
        let declared = rule(
            r"ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
                sh:rule [ a sh:TripleRule ; sh:layer 2 ; sh:order 1.5 ;
                          sh:predicate ex:p ; sh:object ex:o ] .",
        );
        assert!((declared.layer_value().value() - 2.0).abs() < f64::EPSILON);
        assert!((declared.order_value().value() - 1.5).abs() < f64::EPSILON);
        let defaulted = rule(
            r"ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
                sh:rule [ a sh:TripleRule ; sh:predicate ex:p ; sh:object ex:o ] .",
        );
        assert!(defaulted.layer.is_none() && defaulted.order.is_none());
        assert!(defaulted.layer_value().value().abs() < f64::EPSILON);
        for bad in [
            r#"sh:layer "1""#,
            r#"sh:layer "1"^^xsd:double"#,
            "sh:layer 1 , 2",
            "sh:order 1 , 2",
        ] {
            let err = parse_shapes_err(&format!(
                "ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
                   sh:rule [ a sh:TripleRule ; {bad} ; sh:predicate ex:p ; sh:object ex:o ] ."
            ));
            assert!(
                err.contains("layer") || err.contains("order"),
                "{bad}: {err}"
            );
        }
    }

    /// A bare blank node in a `sh:TripleRule` head position is a
    /// `shnex:EmptyExpression` (SHACL 1.2 Node Expressions §4.1.1), whose output
    /// nodes are the empty list — so the head produces NOTHING and no triple is
    /// inferred from it.
    #[test]
    fn a_bare_blank_in_a_triple_rule_head_produces_nothing() {
        for position in [
            "sh:subject _:x ; sh:predicate ex:p ; sh:object ex:o",
            "sh:subject sh:this ; sh:predicate ex:p ; sh:object _:x",
        ] {
            let body = format!(
                "ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
                   sh:rule [ a sh:TripleRule ; {position} ] ."
            );
            let shapes = parse_shapes(&body);
            let rule = shapes
                .node_shapes
                .iter()
                .flat_map(|s| &s.rules)
                .next()
                .expect("the shape declares one rule");
            let RuleBody::Triple {
                subject, object, ..
            } = &rule.body
            else {
                panic!("expected a sh:TripleRule head for {position}");
            };
            assert!(
                subject
                    .as_ref()
                    .is_some_and(|expr| matches!(expr.in_model().0, NodeExpr::Empty))
                    || object
                        .as_ref()
                        .is_some_and(|expr| matches!(expr.in_model().0, NodeExpr::Empty)),
                "a bare blank head position is an empty expression for {position}"
            );
            let out = entail("ex:alice a ex:Person .", &body);
            assert!(
                !triples(&out).iter().any(|(_, p, _)| *p == ex("p")),
                "an empty expression infers nothing for {position}"
            );
        }
    }

    // ── Termination ───────────────────────────────────────────────────────────────

    #[test]
    fn bounded_self_feeding_rule_converges() {
        // "ex:knows is symmetric": derive the reverse edge. Bounded (value-preserving
        // over {alice, bob}), so it reaches a fixpoint.
        let out = entail(
            "ex:alice ex:knows ex:bob .",
            r"
            ex:S a sh:NodeShape ; sh:targetSubjectsOf ex:knows ;
              sh:rule [ a sh:TripleRule ;
                        sh:subject [ sh:path ex:knows ] ;
                        sh:predicate ex:knows ;
                        sh:object sh:this ] .",
        );
        assert!(has_iri(&out, "bob", "knows", "alice"));
        assert!(has_iri(&out, "alice", "knows", "bob"));
    }

    #[test]
    fn diverging_fresh_term_rule_errors() {
        // An iterating rule that mints a strictly LONGER IRI each pass: every pass's
        // fresh Counter becomes the next pass's focus, so fresh-term minting never
        // stops and the caller's term-generating round limit refuses the run, naming
        // the limit and how to raise it.
        let options = RuleOptions::default().with_max_term_generating_rounds(64);
        let err = entail_with(
            "ex:c0 a ex:Counter .",
            r#"
            ex:S a sh:NodeShape ; sh:targetClass ex:Counter ;
              sh:rule [ a sh:SPARQLRule ; sh:construct
                "CONSTRUCT { $this ex:next ?n . ?n a ex:Counter } WHERE { $this a ex:Counter . BIND(IRI(CONCAT(STR($this), \"0\")) AS ?n) }" ] ."#,
            &options,
        )
        .map(|_| ())
        .expect_err("a rule minting a longer IRI every pass passes the limit");
        assert!(
            err.contains("past the limit of 64 (the caller's limit)"),
            "got: {err}"
        );
        assert!(err.contains("65 rounds"), "got: {err}");
        assert!(
            err.contains("RuleOptions::with_max_term_generating_rounds"),
            "got: {err}"
        );
    }

    /// The SAME shape of self-feeding rule, but with the fresh term MINTED AS A
    /// BLANK NODE in the CONSTRUCT template and `sh:runOnce true`, terminates: a
    /// run-once rule is evaluated exactly once at the start of its layer, so the
    /// minted `ex:Counter` never becomes a focus node for a second firing. The
    /// assertion below pins the EXACT derived set rather than merely accepting `Ok`.
    #[test]
    fn head_minting_self_feeding_rule_runs_once_and_terminates() {
        let out = entail(
            "ex:c0 a ex:Counter .",
            r#"
            ex:S a sh:NodeShape ; sh:targetClass ex:Counter ;
              sh:rule [ a sh:SPARQLRule ; sh:runOnce true ; sh:construct
                "CONSTRUCT { $this ex:next _:n . _:n a ex:Counter } WHERE { $this a ex:Counter }" ] ."#,
        );
        // Exactly one minted Counter: `ex:c0 ex:next _:n` plus `_:n a ex:Counter`.
        let nexts: Vec<String> = triples(&out)
            .into_iter()
            .filter(|(s, p, _)| *s == ex("c0") && *p == ex("next"))
            .map(|(_, _, o)| o)
            .collect();
        assert_eq!(nexts.len(), 1, "one firing → one minted Counter: {nexts:?}");
        assert!(
            nexts[0].starts_with("_:"),
            "the minted term is a blank node"
        );
        let counters: Vec<String> = triples(&out)
            .into_iter()
            .filter(|(_, p, o)| {
                *p == "<http://www.w3.org/1999/02/22-rdf-syntax-ns#type>" && *o == ex("Counter")
            })
            .map(|(s, _, _)| s)
            .collect();
        assert_eq!(
            counters.len(),
            2,
            "the base ex:c0 and exactly one minted Counter: {counters:?}"
        );
    }

    /// A run-once rule's minted blank nodes are ordinary terms of the graph the next
    /// layer reads, so a LATER layer that merely propagates them is not mistaken for
    /// a rule generating terms.
    ///
    /// Layer 1 here is strictly value-preserving over the minted terms: it only
    /// closes `ex:reaches` transitively over the minted chain, deriving no term that
    /// does not already exist. It needs one pass per chain link, and none of those
    /// passes commits a term the store did not already hold, so none counts against
    /// the term-generating round limit.
    ///
    /// The limit itself stays live: `diverging_fresh_term_rule_errors` pins that a
    /// rule minting a NEW term on every pass still reaches it.
    #[test]
    fn minted_terms_are_ordinary_terms_for_later_layers() {
        use std::fmt::Write as _;

        // One run-once firing mints a chain of M blank nodes, linked by ex:b and
        // seeded on ex:reaches for every direct link.
        const M: usize = 40;
        let mut template = String::from("$this ex:head _:n0 .");
        for i in 0..M - 1 {
            let j = i + 1;
            write!(template, " _:n{i} ex:b _:n{j} . _:n{i} ex:reaches _:n{j} .")
                .expect("write to String");
        }
        let shapes = format!(
            r#"
            ex:Mint a sh:NodeShape ; sh:targetClass ex:Seed ;
              sh:rule [ a sh:SPARQLRule ; sh:layer 0 ; sh:runOnce true ; sh:construct
                "CONSTRUCT {{ {template} }} WHERE {{ $this a ex:Seed }}" ] .
            ex:Close a sh:NodeShape ; sh:targetSubjectsOf ex:b ;
              sh:rule [ a sh:SPARQLRule ; sh:layer 1 ; sh:construct
                "CONSTRUCT {{ $this ex:reaches ?z }} WHERE {{ $this ex:b ?y . ?y ex:reaches ?z }}" ] ."#
        );

        // The closure needs one pass per chain link — about M of them — yet the run
        // completes under a limit far below M: only the one minting round counts.
        // Were the propagating passes counted, this limit would refuse the run.
        let options = RuleOptions::default().with_max_term_generating_rounds(4);
        let out = entail_with("ex:s0 a ex:Seed .", &shapes, &options)
            .expect("no propagating pass counts as term-generating");

        // And the closure is EXACT: every i<j pair over the minted chain, no more.
        let reaches: Vec<(String, String)> = triples(&out)
            .into_iter()
            .filter(|(_, p, _)| *p == ex("reaches"))
            .map(|(s, _, o)| (s, o))
            .collect();
        let distinct: std::collections::BTreeSet<&(String, String)> = reaches.iter().collect();
        assert_eq!(
            distinct.len(),
            M * (M - 1) / 2,
            "transitive closure over the minted chain must be exactly the i<j pairs"
        );
        // Every closure endpoint is a MINTED blank, not a base term.
        assert!(
            distinct
                .iter()
                .all(|(s, o)| s.starts_with("_:") && o.starts_with("_:")),
            "the closure must run entirely over run-once-minted blank nodes"
        );
    }

    // ── Determinism ───────────────────────────────────────────────────────────────

    #[test]
    fn entailment_is_byte_identical_across_runs() {
        let data = "ex:alice a ex:Person . ex:bob a ex:Person .";
        let shapes = r"
            ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
              sh:rule [ a sh:TripleRule ; sh:subject sh:this ; sh:predicate ex:adult ; sh:object ex:yes ] .";
        assert_eq!(
            canon(&entail(data, shapes)).nquads(),
            canon(&entail(data, shapes)).nquads()
        );
    }

    #[test]
    fn blank_minting_rule_is_byte_stable() {
        let data = "ex:alice a ex:Person . ex:bob a ex:Person .";
        let shapes = r#"
            ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
              sh:rule [ a sh:SPARQLRule ; sh:runOnce true ; sh:construct
                "CONSTRUCT { $this ex:addr _:a . _:a ex:city ex:Metropolis } WHERE { $this a ex:Person }" ] ."#;
        let first = entail(data, shapes);
        let second = entail(data, shapes);
        assert_eq!(canon(&first).nquads(), canon(&second).nquads());
        // Distinct focus nodes get distinct minted blanks (two ex:addr edges to two
        // different blank subjects of ex:city).
        let addr_objects: Vec<String> = triples(&first)
            .into_iter()
            .filter(|(_, p, _)| *p == ex("addr"))
            .map(|(_, _, o)| o)
            .collect();
        assert_eq!(addr_objects.len(), 2, "two persons → two blanks");
        assert_ne!(
            addr_objects[0], addr_objects[1],
            "blanks are per-focus distinct"
        );
    }

    #[test]
    fn blank_focus_blank_minting_is_distinct_and_stable() {
        // Two DISTINCT blank nodes are the objects of ex:hasContact; a shape
        // targeting those blanks (sh:targetObjectsOf) runs a sh:SPARQLRule whose
        // CONSTRUCT mints a fresh blank per focus and links it. The mint-time
        // prefix tags the minted blank with `focus_tag(focus)`, which encodes the
        // focus's `_:...` rendering — a corner the IRI-focus minting test never
        // exercises.
        // We prove: (i) it works at all with a blank focus; (ii) the two blank foci
        // do NOT conflate (distinct minted blanks); (iii) re-derivation in a later
        // fixpoint round produces the identical label so the fixpoint converges and
        // output is byte-stable across independent runs.
        let data = "\
            ex:alice ex:hasContact [ a ex:Contact ] .\n\
            ex:bob   ex:hasContact [ a ex:Contact ] .";
        let shapes = r#"
            ex:S a sh:NodeShape ; sh:targetObjectsOf ex:hasContact ;
              sh:rule [ a sh:SPARQLRule ; sh:runOnce true ; sh:construct
                "CONSTRUCT { $this ex:addr _:a . _:a ex:city ex:Metropolis } WHERE { $this a ex:Contact }" ] ."#;

        // (iii) Byte-stable across two INDEPENDENT entailment runs. A blank focus that
        // re-minted a different label each round would diverge (never converge) or
        // differ run-to-run; identical canonical N-Quads proves stable re-derivation.
        let first = entail(data, shapes);
        let second = entail(data, shapes);
        assert_eq!(
            canon(&first).nquads(),
            canon(&second).nquads(),
            "blank-focus blank-minting must be byte-identical across runs"
        );

        // (ii) Two distinct blank foci → two ex:addr edges to two DISTINCT minted
        // blanks. If the per-focus tag failed to disambiguate (both foci minting the
        // same `_:c1`), the two edges would point at the SAME blank and these labels
        // would be equal — so `assert_ne!` genuinely catches conflation.
        let addr_objects: Vec<String> = triples(&first)
            .into_iter()
            .filter(|(_, p, _)| *p == ex("addr"))
            .map(|(_, _, o)| o)
            .collect();
        assert_eq!(
            addr_objects.len(),
            2,
            "two blank foci → two minted blanks; got {addr_objects:?}"
        );
        assert_ne!(
            addr_objects[0], addr_objects[1],
            "distinct blank foci must mint distinct blanks (no conflation)"
        );

        // (i) Each minted blank carries its ex:city structure — the CONSTRUCT head is
        // fully materialized per focus, not just the linking edge.
        let city_count = triples(&first)
            .into_iter()
            .filter(|(_, p, o)| *p == ex("city") && *o == ex("Metropolis"))
            .count();
        assert_eq!(
            city_count, 2,
            "each per-focus minted blank must carry its ex:city ex:Metropolis edge"
        );
    }

    #[test]
    fn value_preserving_chain_converges_over_many_passes() {
        // A transitive-closure chain over a path n0→n1→…→n(N-1) (via ex:next), seeding
        // ex:reaches on every DIRECT edge. The rule is strictly VALUE-PRESERVING: every
        // produced term already exists, so no pass is a term-generating round. The
        // extend-by-one-hop rule advances the reachability frontier by a single ex:next
        // step each pass, so the closure legitimately needs ~N passes — a genuine
        // multi-pass chain that must converge without reaching any ceiling.
        use std::fmt::Write as _;
        const N: usize = 8; // n0..n7 → 7 edges → ~6 rounds; closure = C(8,2) = 28 pairs.
        let mut data = String::new();
        for i in 0..N - 1 {
            let j = i + 1;
            writeln!(data, "ex:n{i} ex:next ex:n{j} .").expect("write to String");
            writeln!(data, "ex:n{i} ex:reaches ex:n{j} .").expect("write to String");
        }
        let shapes = r#"
            ex:S a sh:NodeShape ; sh:targetSubjectsOf ex:next ;
              sh:rule [ a sh:SPARQLRule ; sh:construct
                "CONSTRUCT { $this ex:reaches ?z } WHERE { $this ex:next ?y . ?y ex:reaches ?z }" ] ."#;

        // `entail` unwraps the `Ok`, so a completed call is itself the assertion that
        // NO ceiling error was raised for this multi-pass value-preserving chain.
        let out = entail(&data, shapes);

        // The closure must be EXACT: ex:reaches holds for every ordered pair i<j and
        // for nothing else.
        let reaches: std::collections::BTreeSet<(String, String)> = triples(&out)
            .into_iter()
            .filter(|(_, p, _)| *p == ex("reaches"))
            .map(|(s, _, o)| (s, o))
            .collect();
        let mut expected: std::collections::BTreeSet<(String, String)> =
            std::collections::BTreeSet::new();
        for i in 0..N {
            for j in i + 1..N {
                expected.insert((ex(&format!("n{i}")), ex(&format!("n{j}"))));
            }
        }
        assert_eq!(
            reaches, expected,
            "transitive closure of ex:reaches must be exactly the i<j pairs"
        );
    }

    #[test]
    fn entailment_is_stable_under_isomorphic_input_relabeling() {
        let shapes = r"
            ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
              sh:rule [ a sh:TripleRule ; sh:subject sh:this ; sh:predicate ex:adult ; sh:object ex:yes ] .";
        let a = entail("_:x a ex:Person .", shapes);
        let b = entail("_:y a ex:Person .", shapes);
        assert_eq!(
            canon(&a).nquads(),
            canon(&b).nquads(),
            "isomorphic inputs (blank relabeled) must entail identically"
        );
    }

    // ── Focus tags and mint-time blank labels ────────────────────────────────────

    /// The per-focus tag is injective across every focus kind — foci whose
    /// renderings differ only in an escaped byte (`/` vs `#`, `/` vs a literal
    /// `-2f-`) must get distinct tags — and every minted `{tag}c{n}` label
    /// (`tag` already carries its trailing `_` separator) is a serializable
    /// `BLANK_NODE_LABEL`.
    #[test]
    fn focus_tag_is_injective_across_focus_kinds() {
        use crate::term::{Literal, NamedNode, Triple};
        let foci = vec![
            Term::NamedNode(NamedNode::new_unchecked("http://example.org/x/y")),
            Term::NamedNode(NamedNode::new_unchecked("http://example.org/x#y")),
            Term::NamedNode(NamedNode::new_unchecked("urn:x/y")),
            Term::NamedNode(NamedNode::new_unchecked("urn:x-2f-y")),
            Term::blank("b1"),
            Term::blank("b_1"),
            Term::Literal(Literal::new_directional_language_tagged_literal_unchecked(
                "x",
                "en",
                ::purrdf_rdf::RdfTextDirection::Ltr,
            )),
            Term::Literal(Literal::new_typed_literal(
                "x",
                NamedNode::new_unchecked("http://example.org/dt"),
            )),
            Term::Triple(Box::new(Triple::new(
                Term::NamedNode(NamedNode::new_unchecked("http://example.org/s")),
                NamedNode::new_unchecked("http://example.org/p"),
                Term::blank("o1"),
            ))),
        ];
        let tags: Vec<String> = foci.iter().map(focus_tag).collect();
        for (i, (focus, left)) in foci.iter().zip(&tags).enumerate() {
            for (other, right) in foci.iter().zip(&tags).skip(i + 1) {
                assert_ne!(left, right, "foci {focus} and {other} must not share a tag");
            }
            assert!(
                ::purrdf_rdf::blank_label::is_valid_blank_node_label(&format!("{left}c1")),
                "the minted label for focus {focus} must be serializable: {left}c1"
            );
        }
    }

    /// Byte sweep over the escape classes: whatever bytes the focus rendering
    /// carries (alphanumeric, `-`, `_`, a raw C0 control, a space, multi-byte
    /// UTF-8), the tag stays inside `f[A-Za-z0-9-]*_` (the trailing `_` is the
    /// constant mint-time separator) and distinct inputs give distinct tags.
    /// Blank-node foci are used because their labels render raw.
    #[test]
    fn focus_tag_byte_sweep_stays_in_alphabet() {
        let inputs = ["a", "Z", "9", "-", "_", "\u{1f}", " ", "é", "日"];
        let tags: Vec<String> = inputs
            .iter()
            .map(|s| focus_tag(&Term::blank((*s).to_owned())))
            .collect();
        for (input, tag) in inputs.iter().zip(&tags) {
            assert!(tag.starts_with('f'), "{input:?} → {tag}");
            assert!(tag.ends_with('_'), "{input:?} → {tag}");
            let body = &tag[1..tag.len() - 1];
            assert!(
                body.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'),
                "the tag must match f[A-Za-z0-9-]*_: {input:?} → {tag}"
            );
        }
        for (i, left) in tags.iter().enumerate() {
            for right in &tags[i + 1..] {
                assert_ne!(left, right, "distinct inputs must give distinct tags");
            }
        }
        // Pin the exact output for a couple of representative inputs: an
        // alphanumeric byte passes through untouched and an escaped byte
        // becomes `-` + two lowercase hex digits, all inside `_:<label>`
        // (blank-node `Display` renders as `_:a`), terminated by `_`.
        assert_eq!(tags[0], "f-5f-3aa_", "blank(\"a\") → _:a → f-5f-3aa_");
        assert_eq!(tags[3], "f-5f-3a-2d_", "blank(\"-\") → _:- → f-5f-3a-2d_");
    }

    /// A minted `{tag}c{n}` label (`tag` already carries its trailing `_`
    /// separator) starts with `f` and is dot-free by construction (`.` is
    /// escaped as `-2e`), so it lands outside the reserved `purrdfesc` marker
    /// namespace and the scope decode must return it verbatim — even when the
    /// focus rendering itself contains a scope-suffix-shaped substring.
    #[test]
    fn minted_labels_are_never_scope_split() {
        let foci = [
            Term::NamedNode(NamedNode::new_unchecked("http://example.org/x.s5")),
            Term::blank("b.s2"),
            Term::blank("b1"),
        ];
        for focus in &foci {
            let label = format!("{}c1", focus_tag(focus));
            assert!(!label.contains('.'), "minted labels are dot-free: {label}");
            assert_eq!(
                ::purrdf_rdf::BlankScope::unqualify_label(&label),
                (
                    std::borrow::Cow::Borrowed(label.as_str()),
                    ::purrdf_rdf::BlankScope::DEFAULT
                ),
                "{label}"
            );
        }
        // The §16.2 freshness suffix `r{k}` is alphanumeric, so a reminted label
        // is equally immune.
        assert_eq!(
            ::purrdf_rdf::BlankScope::unqualify_label("fb1_c1r0"),
            (
                std::borrow::Cow::Borrowed("fb1_c1r0"),
                ::purrdf_rdf::BlankScope::DEFAULT
            )
        );
    }

    /// A `sh:SPARQLRule` carrying a DATA blank through a CONSTRUCT variable must
    /// preserve co-reference: the derived triple references the SAME blank node
    /// as the base triple (mint-time prefixing touches only minted blanks), the
    /// fixpoint closes without error, and entailment is stable under repetition.
    #[test]
    fn sparql_rule_preserves_data_blank_co_reference() {
        let data = "ex:alice ex:has _:contact . _:contact a ex:Contact .";
        let shapes = r#"
            ex:S a sh:NodeShape ; sh:targetSubjectsOf ex:has ;
              sh:rule [ a sh:SPARQLRule ; sh:construct
                "CONSTRUCT { $this ex:copied ?b } WHERE { $this ex:has ?b }" ] ."#;

        // The fixpoint is reached without error (`entail` unwraps) and repeated
        // entailment is byte-stable.
        let first = entail(data, shapes);
        let second = entail(data, shapes);
        assert_eq!(canon(&first).nquads(), canon(&second).nquads());

        // Canonical labels: the blank in the base ex:has triple and in the
        // derived ex:copied triple must canonicalize to the SAME label.
        let nq_owner = canon(&first);
        let nq = nq_owner.nquads();
        let object_of = |predicate: &str| -> String {
            nq.lines()
                .find(|line| line.contains(predicate))
                .and_then(|line| line.split_whitespace().nth(2))
                .unwrap_or_else(|| panic!("no triple with {predicate} in {nq}"))
                .to_owned()
        };
        let has_object = object_of("ns#has>");
        let copied_object = object_of("ns#copied>");
        assert!(
            has_object.starts_with("_:"),
            "the base object is a blank: {has_object}"
        );
        assert_eq!(
            has_object, copied_object,
            "the derived triple must reference the SAME blank node as the base triple"
        );

        // Entailing the entailed dataset derives nothing new: the derived triple
        // already co-refers with the base blank, so the closure is stable.
        let shapes_parsed = parse_shapes(shapes);
        let again = entail_dataset(first.as_ref(), &shapes_parsed).expect("re-entailment");
        assert_eq!(canon(&first).nquads(), canon(&again).nquads());
    }

    /// The same co-reference guarantee for a data blank whose label is DOTTED.
    ///
    /// A dotted label is the one that survives the projection only if the owned
    /// round trip is exactly invertible: the projection, every fixpoint round,
    /// and the `$this` pre-binding each re-materialize the focus term, and a
    /// re-encoding that rewrote the label would silently point the derived
    /// triple at a node that does not exist.
    #[test]
    fn sparql_rule_preserves_a_dotted_data_blank_co_reference() {
        // `_:a..b` is a legal `BLANK_NODE_LABEL` and denotes the label `a..b`
        // itself — every surface must carry it byte for byte.
        let data = "ex:alice ex:has _:a..b . _:a..b a ex:Contact .";
        let shapes = r#"
            ex:S a sh:NodeShape ; sh:targetSubjectsOf ex:has ;
              sh:rule [ a sh:SPARQLRule ; sh:construct
                "CONSTRUCT { $this ex:copied ?b } WHERE { $this ex:has ?b }" ] ."#;

        let entailed = entail(data, shapes);
        let nq_owner = canon(&entailed);
        let nq = nq_owner.nquads();
        let object_of = |predicate: &str| -> String {
            nq.lines()
                .find(|line| line.contains(predicate))
                .and_then(|line| line.split_whitespace().nth(2))
                .unwrap_or_else(|| panic!("no triple with {predicate} in {nq}"))
                .to_owned()
        };
        assert_eq!(
            object_of("ns#has>"),
            object_of("ns#copied>"),
            "the derived triple must reference the SAME dotted blank node: {nq}"
        );

        // The label itself never grew: the entailed dataset still holds `a..b`.
        assert!(
            blank_labels(&entailed).contains(&"a..b".to_owned()),
            "the dotted label must survive un-requalified: {:?}",
            blank_labels(&entailed)
        );
    }

    /// The derivation matrix: a rule targeting blank foci must fire for EVERY
    /// focus label, including the ones whose spelling collides with the
    /// blank-scope encoding.
    ///
    /// `a..b`, `x.s1` and `a..b..c` are the labels a non-invertible owned round
    /// trip mangles; a mangled focus term denotes nothing in the projection, so
    /// the rule derives NOTHING for it and `entail_dataset` still returns `Ok` —
    /// a silent wrong answer, which is why every label is checked rather than a
    /// representative one.
    #[test]
    fn every_blank_focus_label_derives_regardless_of_dots_and_scopes() {
        // Each token is a legal `BLANK_NODE_LABEL` denoting ITSELF: the dotted
        // spellings and the scope-suffix-shaped `x.s1` are ordinary labels that
        // every surface must carry through unchanged.
        let data = "\
            _:p a ex:Person .\n\
            _:ab a ex:Person .\n\
            _:a..b a ex:Person .\n\
            _:x.s1 a ex:Person .\n\
            _:a..b..c a ex:Person .";
        let shapes = r#"
            ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
              sh:rule [ a sh:SPARQLRule ; sh:construct
                "CONSTRUCT { $this ex:seen true } WHERE { $this a ex:Person }" ] ."#;

        let entailed = entail(data, shapes);
        let seen: FastSet<String> = triples(&entailed)
            .into_iter()
            .filter(|(_, p, _)| *p == ex("seen"))
            .map(|(s, _, _)| s)
            .collect();
        let people: FastSet<String> = triples(&entailed)
            .into_iter()
            .filter(|(_, p, o)| {
                *p == "<http://www.w3.org/1999/02/22-rdf-syntax-ns#type>" && *o == ex("Person")
            })
            .map(|(s, _, _)| s)
            .collect();
        assert_eq!(people.len(), 5, "five distinct foci: {people:?}");
        assert_eq!(
            seen, people,
            "every focus must derive ex:seen — a focus missing here derived NOTHING"
        );
    }

    // ── Hostile-focus serialization round-trips ──────────────────────────────────
    //
    // End-to-end net over the full pipeline: a `sh:SPARQLRule` whose CONSTRUCT
    // template mints anonymous property-shape blanks (`ex:property [ ex:path … ;
    // ex:minCount 1 ]`), run against focus nodes whose renderings carry bytes
    // OUTSIDE the blank-node-label alphabet (`#`, `:`, `/`). The minted per-focus
    // labels must stay serializable, survive Turtle and N-Triples egress
    // byte-clean, and re-parse into an isomorphic dataset.

    /// Two focus IRIs whose renderings are hostile to naive label minting: a
    /// fragment IRI and a colon-riddled URN.
    const HOSTILE_FOCI_DATA: &str = "\
        <http://example.org/p#frag> a ex:Thing .\n\
        <urn:maplib:69e3353f-2246-4469-bb83-a068cdaa9f1c> a ex:Thing .";

    /// A `sh:SPARQLRule` whose CONSTRUCT template carries an anonymous
    /// property-shape-style blank (bracketed, so the engine mints its label).
    const PROPERTY_MINTING_SHAPES: &str = r#"
        ex:S a sh:NodeShape ; sh:targetClass ex:Thing ;
          sh:rule [ a sh:SPARQLRule ; sh:runOnce true ; sh:construct
            "CONSTRUCT { $this ex:property [ ex:path ex:name ; ex:minCount 1 ] } WHERE { $this a ex:Thing }" ] ."#;

    /// The distinct blank-node labels of `ds`, as serialized (scope-qualified).
    fn blank_labels(ds: &RdfDataset) -> Vec<String> {
        let mut labels: Vec<String> =
            quads_for_pattern_ids(ds, None, None, None, GraphFilter::AnyGraph)
                .flat_map(|q| [q.s, q.p, q.o])
                .filter_map(|id| {
                    term_id_to_native(ds, id)
                        .blank_label()
                        .map(ToOwned::to_owned)
                })
                .collect();
        labels.sort();
        labels.dedup();
        labels
    }

    /// Every `_:` token of a serialized document (from `_:` up to whitespace)
    /// must be free of `<`, `>`, and raw C0 control bytes — the raw-focus-bytes
    /// leak signature.
    fn assert_blank_tokens_clean(bytes: &[u8], media: &str) {
        let text = std::str::from_utf8(bytes).expect("serialized RDF text is UTF-8");
        let mut rest = text;
        while let Some(pos) = rest.find("_:") {
            let token = rest[pos..]
                .split_whitespace()
                .next()
                .expect("a found token has a non-whitespace head");
            assert!(
                !token.contains('<') && !token.contains('>') && !token.contains('\u{1f}'),
                "{media}: blank token carries raw focus bytes: {token:?}"
            );
            rest = &rest[pos + 2..];
        }
    }

    /// Serialize `entailed` to Turtle and N-Triples, assert every blank token is
    /// byte-clean, re-parse each document, and assert the re-parsed dataset is
    /// isomorphic to the entailed one (canonical N-Quads equality).
    fn assert_serialization_roundtrip(entailed: &RdfDataset) {
        for media in ["text/turtle", "application/n-triples"] {
            let bytes = ::purrdf_rdf::serialize_dataset(
                entailed,
                media,
                ::purrdf_rdf::SerializeGraph::Dataset,
            )
            .unwrap_or_else(|e| panic!("{media} serialization must succeed: {e}"));
            assert_blank_tokens_clean(&bytes, media);
            let reparsed = ::purrdf_rdf::parse_dataset(&bytes, media, None)
                .unwrap_or_else(|e| panic!("{media} re-parse must succeed: {e}"));
            assert_eq!(
                canon(entailed).nquads(),
                canon(reparsed.as_ref()).nquads(),
                "{media} round-trip must be isomorphic to the entailed dataset"
            );
        }
    }

    /// Hostile IRI foci (fragment IRI + colon-riddled URN): every minted blank
    /// label is a legal `BLANK_NODE_LABEL`, both text egresses succeed byte-clean,
    /// and both round-trip isomorphically.
    #[test]
    fn hostile_iri_foci_entail_and_roundtrip_through_text() {
        let entailed = entail(HOSTILE_FOCI_DATA, PROPERTY_MINTING_SHAPES);
        let labels = blank_labels(&entailed);
        assert!(!labels.is_empty(), "the rule must mint template blanks");
        for label in &labels {
            assert!(
                ::purrdf_rdf::blank_label::is_valid_blank_node_label(label),
                "minted label must be a legal BLANK_NODE_LABEL: {label:?}"
            );
        }
        assert_serialization_roundtrip(&entailed);
    }

    /// Blank-node foci (via `sh:targetObjectsOf`): the minted labels encode a
    /// `_:` rendering and must satisfy the same egress contract end-to-end.
    #[test]
    fn blank_foci_entail_and_roundtrip_through_text() {
        let data = "\
            ex:alice ex:hasContact [ a ex:Contact ] .\n\
            ex:bob   ex:hasContact [ a ex:Contact ] .";
        let shapes = r#"
            ex:S a sh:NodeShape ; sh:targetObjectsOf ex:hasContact ;
              sh:rule [ a sh:SPARQLRule ; sh:runOnce true ; sh:construct
                "CONSTRUCT { $this ex:property [ ex:path ex:name ; ex:minCount 1 ] } WHERE { $this a ex:Contact }" ] ."#;
        let entailed = entail(data, shapes);
        let labels = blank_labels(&entailed);
        // Two data blanks (the contacts) plus two minted template blanks.
        assert!(
            labels.len() >= 4,
            "expected data + minted blanks: {labels:?}"
        );
        for label in &labels {
            assert!(
                ::purrdf_rdf::blank_label::is_valid_blank_node_label(label),
                "label must be a legal BLANK_NODE_LABEL: {label:?}"
            );
        }
        assert_serialization_roundtrip(&entailed);
    }

    /// Two foci each mint a template blank; after Turtle egress and re-parse the
    /// two blanks are still DISTINCT nodes (no conflation on the wire).
    #[test]
    fn multi_focus_minted_blanks_stay_distinct_after_serialization() {
        let entailed = entail(HOSTILE_FOCI_DATA, PROPERTY_MINTING_SHAPES);
        assert_eq!(
            blank_labels(&entailed).len(),
            2,
            "two foci mint one template blank each"
        );
        let bytes = ::purrdf_rdf::serialize_dataset(
            entailed.as_ref(),
            "text/turtle",
            ::purrdf_rdf::SerializeGraph::Dataset,
        )
        .expect("Turtle serialization must succeed");
        let reparsed = ::purrdf_rdf::parse_dataset(&bytes, "text/turtle", None)
            .expect("re-parse must succeed");
        assert_eq!(
            blank_labels(reparsed.as_ref()).len(),
            2,
            "the two per-focus blanks must stay distinct through the wire"
        );
        // Each focus's ex:property edge points at its OWN blank.
        let property_objects: FastSet<String> = triples(reparsed.as_ref())
            .into_iter()
            .filter(|(_, p, _)| *p == ex("property"))
            .map(|(_, _, o)| o)
            .collect();
        assert_eq!(
            property_objects.len(),
            2,
            "distinct foci must keep distinct property-shape blanks"
        );
    }

    /// Two independent entailment runs serialize to byte-identical Turtle.
    #[test]
    fn entailed_serialization_is_byte_identical_across_runs() {
        let serialize = || {
            let entailed = entail(HOSTILE_FOCI_DATA, PROPERTY_MINTING_SHAPES);
            ::purrdf_rdf::serialize_dataset(
                entailed.as_ref(),
                "text/turtle",
                ::purrdf_rdf::SerializeGraph::Dataset,
            )
            .expect("Turtle serialization must succeed")
        };
        assert_eq!(
            serialize(),
            serialize(),
            "independent entailment runs must serialize byte-identically"
        );
    }
}

#[cfg(test)]
mod term_walk_tests {
    //! The blank-carrying test against its recursive reference.

    use super::term_mentions_blank;
    use crate::term::Term;
    use crate::term::term_walk_tests::generated;

    fn reference(term: &Term) -> bool {
        match term {
            Term::BlankNode(_) => true,
            Term::Triple(inner) => reference(&inner.subject) || reference(&inner.object),
            Term::NamedNode(_) | Term::Literal(_) => false,
        }
    }

    /// Every generated term carries a blank node exactly when the recursive reference
    /// says it does.
    #[test]
    fn the_test_agrees_with_its_recursive_reference_on_generated_terms() {
        let mut carrying = 0;
        for seed in 0..400_u64 {
            let term = generated(seed);
            let found = term_mentions_blank(&term);
            assert_eq!(found, reference(&term), "seed {seed}");
            carrying += usize::from(found);
        }
        assert!(carrying > 0, "some generated term carries a blank node");
    }
}
