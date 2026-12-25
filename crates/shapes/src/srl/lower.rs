// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Lowering the rule-set IR onto `purrdf-datalog`'s clause IR.
//!
//! One IR rule lowers to exactly one [`DlClause`], at the same index, so a datalog
//! derivation names its IR rule directly:
//!
//! | IR | clause |
//! |---|---|
//! | triple pattern element | a positive atom `triple(s, p, o, g)` |
//! | filter element | a filter guard, evaluated by SPARQL |
//! | assignment element | an assignment guard, evaluated by SPARQL |
//! | negation element | an ordered anti-join over patterns and filters |
//! | head template | a head atom; several templates a conjunctive head |
//! | head blank node | an output of a fresh-blank-node guard, one per label per solution |
//! | triple term with variables | a guard that takes a triple term apart (body) or builds one (head) |
//! | SHACL rule | one model-reading producer guard binding `?s ?p ?o`, head `triple(?s, ?p, ?o)` |
//!
//! # Read authority
//!
//! Triple atoms store exactly subject, predicate and object. WHERE GROUND and NOT GROUND
//! select an immutable base through metadata outside those terms; empty heads use the
//! explicit no-output disposition. Quad lowering retains its established internal
//! base partition and no-output marker, preserving existing quad contract identities.
//! Neither internal quad partition reaches RDF output.

use std::hash::Hash;

use crate::error::ShapesError;
use purrdf_core::{FastMap, FastSet};
use purrdf_datalog::clause::{ClauseAtom, ClauseTerm, DlClause, HeadDisjunct};
use purrdf_datalog::guard::{Guard, GuardReads, GuardSite};
use purrdf_datalog::store::{Arity, RelationStore, ShapeFact, StoreShape, TermInterner};
use purrdf_lex::allocation::{Memory, Resident, SharedText, StorageError};
use purrdf_sparql_algebra::walk::{MutationError, for_each_expression_mut_with_memory};
use purrdf_sparql_algebra::{Child, Expression, Function, GraphPattern, Variable};

use super::ir::{
    Element, ElementRule, IrRuleBody, PatternTerm, RuleSet, ShaclProducer, TriplePattern,
};
use crate::term::Term;

/// The legacy quad-only internal base partition.
const BASE_GRAPH: &str = "#base";
/// The legacy quad-only no-output marker; never decoded as RDF.
const EMPTY_HEAD: &str = "#empty-head";

/// Carrier-specific coordinates; lowering and evaluation remain shared.
pub(crate) trait RuleShape<const N: usize>: StoreShape<N>
where
    Arity<N>: StoreShape<N>,
{
    /// Lower one RDF pattern with its read authority.
    fn atom(terms: [ClauseTerm; 3], base: bool) -> ClauseAtom<N>;
    /// Preserve the carrier's no-output contract identity.
    fn empty_head(body: Vec<ClauseAtom<N>>) -> DlClause<N>;
    /// Add only the coordinates this carrier physically stores.
    fn surface_row<T: Default>(terms: [T; 3]) -> [T; N];
    /// Whether the fact belongs to the evaluation output.
    fn is_output(fact: &ShapeFact<N>) -> bool;
    /// Whether a physical row belongs to the evaluation output.
    fn is_output_row(
        store: &RelationStore<TermInterner, N>,
        row: &[purrdf_datalog::id::TermId; N],
    ) -> bool;
    /// Add the legacy mirror, if this shape needs one.
    fn seed_base(
        store: &mut RelationStore<TermInterner, N>,
        terms: [&str; 3],
    ) -> Result<(), StorageError>;
    /// Capture a separate immutable authority, if this shape needs one.
    fn capture_base(
        store: RelationStore<TermInterner, N>,
    ) -> Result<RelationStore<TermInterner, N>, StorageError>;
}

impl RuleShape<3> for Arity<3> {
    fn atom([s, p, o]: [ClauseTerm; 3], base: bool) -> ClauseAtom<3> {
        let atom = ClauseAtom::triple(s, p, o);
        if base { atom.from_base() } else { atom }
    }
    fn empty_head(body: Vec<ClauseAtom<3>>) -> DlClause<3> {
        DlClause::no_output(body)
    }
    fn surface_row<T: Default>(terms: [T; 3]) -> [T; 3] {
        terms
    }
    fn is_output(_fact: &ShapeFact<3>) -> bool {
        true
    }
    fn is_output_row(
        _store: &RelationStore<TermInterner, 3>,
        _row: &[purrdf_datalog::id::TermId; 3],
    ) -> bool {
        true
    }
    fn seed_base(
        _store: &mut RelationStore<TermInterner, 3>,
        _terms: [&str; 3],
    ) -> Result<(), StorageError> {
        Ok(())
    }
    fn capture_base(
        store: RelationStore<TermInterner, 3>,
    ) -> Result<RelationStore<TermInterner, 3>, StorageError> {
        store.with_base_snapshot()
    }
}

impl RuleShape<4> for Arity<4> {
    fn atom([s, p, o]: [ClauseTerm; 3], base: bool) -> ClauseAtom<4> {
        ClauseAtom::quad(
            s,
            p,
            o,
            if base {
                ClauseTerm::literal(BASE_GRAPH)
            } else {
                ClauseTerm::DefaultGraph
            },
        )
    }
    fn empty_head(body: Vec<ClauseAtom<4>>) -> DlClause<4> {
        let marker = || ClauseTerm::literal(EMPTY_HEAD);
        DlClause::datalog(
            ClauseAtom::quad(marker(), marker(), marker(), marker()),
            body,
        )
    }
    fn surface_row<T: Default>([s, p, o]: [T; 3]) -> [T; 4] {
        [s, p, o, T::default()]
    }
    fn is_output(fact: &ShapeFact<4>) -> bool {
        fact.graph == RelationStore::DEFAULT_GRAPH
    }
    fn is_output_row(
        store: &RelationStore<TermInterner, 4>,
        row: &[purrdf_datalog::id::TermId; 4],
    ) -> bool {
        store.term_id(RelationStore::DEFAULT_GRAPH) == Some(row[3])
    }
    fn seed_base(
        store: &mut RelationStore<TermInterner, 4>,
        [s, p, o]: [&str; 3],
    ) -> Result<(), StorageError> {
        store.insert(s, p, o, BASE_GRAPH)?;
        Ok(())
    }
    fn capture_base(
        store: RelationStore<TermInterner, 4>,
    ) -> Result<RelationStore<TermInterner, 4>, StorageError> {
        Ok(store)
    }
}

/// How one guard of the lowered program is evaluated.
#[derive(Debug, Clone)]
pub(crate) enum GuardImpl<'r, 'a> {
    /// Group or subsequent indexed probe whose inputs follow authored order.
    Sequence(SequencePlan<'r>),
    /// A SHACL rule's execution.
    Producer(&'r ShaclProducer<'a>),
    /// A filter: `query` binds `?result` to `true` or `false`, reading `variables`.
    Filter {
        /// The scalar SELECT evaluating the expression's effective boolean value.
        query: String,
        /// The canonical SPARQL variable names the query reads, in guard-input order.
        variables: Vec<String>,
    },
    /// An assignment: `query` binds `?result`, reading `variables`.
    Assign {
        /// The scalar SELECT evaluating the expression.
        query: String,
        /// The canonical SPARQL variable names the query reads, in guard-input order.
        variables: Vec<String>,
    },
    /// A fresh blank node per call.
    FreshBlank,
    /// Take a triple term apart against `pattern`. The guard's first input is the triple
    /// term; the remaining inputs are the clause variables in `pattern` already bound,
    /// its outputs the rest, both in `names` order.
    MatchTriple {
        /// The pattern, over clause variable names.
        pattern: LoweredTriple,
        /// The clause variables the guard reads after the triple term.
        inputs: Vec<String>,
        /// The clause variables the guard binds.
        outputs: Vec<String>,
    },
    /// Build a triple term from `template`, reading `inputs`.
    BuildTriple {
        /// The template, over clause variable names.
        template: LoweredTriple,
        /// The clause variables the guard reads.
        inputs: Vec<String>,
    },
}

/// A model-reading guard over a sequence of group pattern elements.
#[derive(Debug, Clone)]
pub(crate) struct SequencePlan<'r> {
    pub(super) base: bool,
    pub(super) steps: Vec<Step>,
    pub(super) result: SequenceResult<'r>,
}

/// Add `value` to `set`, admitting its slot first.
fn admit<T: Eq + Hash>(set: &mut FastSet<T>, value: T) -> Result<(), StorageError> {
    if !set.contains(&value) {
        set.try_reserve(1)
            .map_err(|_| StorageError::AllocationFailed)?;
        set.insert(value);
    }
    Ok(())
}

impl SequencePlan<'_> {
    /// The variables that can hold a term of no row this sequence read: the targets of
    /// its assignments and aggregates, and the variables of its triple term patterns.
    fn computed(&self) -> Result<FastSet<&str>, StorageError> {
        fn nested<'p>(
            LoweredTriple(positions): &'p LoweredTriple,
            out: &mut FastSet<&'p str>,
        ) -> Result<(), StorageError> {
            for position in positions {
                match position {
                    LoweredPosition::Variable(name) => admit(out, name.as_str())?,
                    LoweredPosition::Triple(inner) => nested(inner, out)?,
                    LoweredPosition::Constant(_) => {}
                }
            }
            Ok(())
        }
        let mut computed = FastSet::default();
        for step in &self.steps {
            match step {
                Step::Pattern(LoweredTriple(positions)) => {
                    for position in positions {
                        if let LoweredPosition::Triple(inner) = position {
                            nested(inner, &mut computed)?;
                        }
                    }
                }
                Step::Expression { target, .. } => {
                    if let Some(target) = target {
                        admit(&mut computed, target.as_str())?;
                    }
                }
            }
        }
        if let SequenceResult::Groups(grouping) = &self.result {
            for (name, _) in &grouping.assignments {
                admit(&mut computed, name.as_str())?;
            }
        }
        Ok(computed)
    }
}

#[derive(Debug, Clone)]
pub(super) enum SequenceResult<'r> {
    Bindings,
    Negative,
    Groups(Grouping<'r>),
}

#[derive(Debug, Clone)]
pub(super) struct Grouping<'r> {
    pub(super) keys: Vec<String>,
    pub(super) assignments: Vec<(String, &'r super::ir::Aggregate)>,
}

#[derive(Debug, Clone)]
pub(super) enum Step {
    Pattern(LoweredTriple),
    Expression {
        query: String,
        parameters: Vec<String>,
        inputs: Vec<String>,
        target: Option<String>,
    },
}

/// A triple term pattern over clause variable names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LoweredTriple(pub(crate) [LoweredPosition; 3]);

/// One position of a [`LoweredTriple`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LoweredPosition {
    /// A clause variable.
    Variable(String),
    /// A constant term.
    Constant(Term),
    /// A nested triple term pattern.
    Triple(Box<LoweredTriple>),
}

impl LoweredTriple {
    /// The clause variables of the pattern, in first-occurrence order.
    fn variables(&self, out: &mut Vec<String>) -> Result<(), StorageError> {
        for position in &self.0 {
            match position {
                LoweredPosition::Variable(name) => {
                    if !out.contains(name) {
                        Resident::push(out, Memory::new(&mut Resident).string(name)?)?;
                    }
                }
                LoweredPosition::Triple(inner) => inner.variables(out)?,
                LoweredPosition::Constant(_) => {}
            }
        }
        Ok(())
    }
}

/// A rule set lowered onto the clause IR.
#[derive(Debug)]
pub(crate) struct Lowered<'r, 'a, const N: usize> {
    /// One clause per IR rule, at the IR rule's index.
    pub(crate) clauses: Vec<DlClause<N>>,
    /// How every guard is evaluated, by `(clause, site)`.
    pub(crate) guards: FastMap<(usize, GuardSite), GuardImpl<'r, 'a>>,
    /// Whether some atom reads the immutable base.
    pub(crate) uses_base: bool,
}

impl<const N: usize> Lowered<'_, '_, N>
where
    Arity<N>: RuleShape<N>,
{
    /// The predicates whose base rows some rule body can read, or `None` when the whole
    /// base graph has to be in the store.
    ///
    /// This is the decision which base rows the store holds. Without the other rows an
    /// evaluation is the same step for step, join steps and minted labels included, when
    /// the bodies meet the same rows in the same order. The store orders rows by term
    /// number, and a base term of no loaded row, constant or data block has no number
    /// until a rule derives it. So the whole graph is loaded when
    ///
    /// - a body reads the named base mirror ([`Self::uses_base`]);
    /// - a body pattern has a variable or a triple term as its predicate, and so can
    ///   read any row;
    /// - a rule can put a computed term — the value of an assignment or an aggregate, a
    ///   component taken out of a triple term, a built triple term, any output of a SHACL
    ///   rule — into a row some body reads: equal to an unloaded base term, it would be
    ///   numbered after the terms it precedes in a full load;
    /// - a later body element looks a computed term up: the lookup of a term the store
    ///   knows costs a join step where that of an unknown one costs none.
    ///
    /// When no body reads the store at all, the set is empty, whatever the rules derive:
    /// a SHACL rule reads the evaluation graph as a dataset, never the store.
    pub(crate) fn base_reads(&self) -> Result<Option<FastSet<String>>, StorageError> {
        if self.uses_base {
            return Ok(None);
        }
        let mut reads = FastSet::default();
        let mut computed_lookup = false;
        // Each rule's variables that can hold a term of no row the rule read.
        let mut computed: Vec<FastSet<&str>> = Vec::new();
        Memory::new(&mut Resident).reserve(&mut computed, self.clauses.len())?;
        for (index, clause) in self.clauses.iter().enumerate() {
            // Every plain pattern before the first other element joins first.
            let mut stored: FastSet<&str> = FastSet::default();
            for atom in clause.body() {
                let terms = atom.terms();
                let ClauseTerm::Iri(predicate) = terms[1] else {
                    return Ok(None);
                };
                admit(&mut reads, Memory::new(&mut Resident).string(predicate)?)?;
                for name in [terms[0], terms[2]]
                    .into_iter()
                    .filter_map(ClauseTerm::variable)
                {
                    admit(&mut stored, name)?;
                }
            }
            let mut unstored: FastSet<&str> = FastSet::default();
            for (site, guard) in clause.guards().iter().enumerate() {
                let outputs = guard.outputs().iter().map(String::as_str);
                match self.guards.get(&(index, GuardSite::Body(site))) {
                    // Minted under a prefix no base label has: never a base term.
                    Some(GuardImpl::FreshBlank) => {}
                    Some(GuardImpl::Sequence(plan)) => {
                        let own = plan.computed()?;
                        for step in &plan.steps {
                            let Step::Pattern(LoweredTriple([s, p, o])) = step else {
                                continue;
                            };
                            let LoweredPosition::Constant(Term::NamedNode(predicate)) = p else {
                                return Ok(None);
                            };
                            admit(
                                &mut reads,
                                Memory::new(&mut Resident).string(predicate.as_str())?,
                            )?;
                            for position in [s, o] {
                                if let LoweredPosition::Variable(name) = position {
                                    let name = name.as_str();
                                    computed_lookup |= own.contains(name)
                                        || (guard.inputs().iter().any(|input| input == name)
                                            && unstored.contains(name));
                                }
                            }
                        }
                        for name in outputs.filter(|name| own.contains(name)) {
                            admit(&mut unstored, name)?;
                        }
                    }
                    _ => {
                        for name in outputs.filter(|name| !stored.contains(name)) {
                            admit(&mut unstored, name)?;
                        }
                    }
                }
            }
            computed.push(unstored);
        }
        if reads.is_empty() {
            return Ok(Some(reads));
        }
        let derives_computed = self
            .clauses
            .iter()
            .zip(&computed)
            .any(|(clause, computed)| {
                clause.head_atoms().any(|atom| {
                    let terms = atom.terms();
                    let read = match terms[1] {
                        ClauseTerm::Iri(predicate) => reads.contains(predicate.as_str()),
                        ClauseTerm::Var(_) => true,
                        ClauseTerm::Literal(_) | ClauseTerm::DefaultGraph => false,
                    };
                    read && [terms[0], terms[2]]
                        .into_iter()
                        .filter_map(ClauseTerm::variable)
                        .any(|name| computed.contains(name))
                })
            });
        Ok((!computed_lookup && !derives_computed).then_some(reads))
    }
}

/// Lower `set`. `now`, when given, replaces every `NOW()` call — SPARQL 1.2 RL:
/// "NOW() is permitted and is defined to return the same point in time throughout a rule
/// set evaluation."
pub(crate) fn lower<'r, 'a, const N: usize>(
    set: &'r RuleSet<'a>,
    now: Option<&purrdf_sparql_algebra::Literal>,
) -> Result<Lowered<'r, 'a, N>, ShapesError>
where
    Arity<N>: RuleShape<N>,
{
    let mut lowered = Lowered {
        clauses: Vec::new(),
        guards: FastMap::default(),
        uses_base: false,
    };
    Memory::new(&mut Resident).reserve(&mut lowered.clauses, set.rules.len())?;
    for (index, rule) in set.rules.iter().enumerate() {
        let clause = match &rule.body {
            IrRuleBody::Shacl(producer) => {
                let outputs = vec!["?s".to_owned(), "?p".to_owned(), "?o".to_owned()];
                lowered
                    .guards
                    .try_reserve(1)
                    .map_err(|_| StorageError::AllocationFailed)?;
                lowered
                    .guards
                    .insert((index, GuardSite::Body(0)), GuardImpl::Producer(producer));
                DlClause::datalog(
                    Arity::<N>::atom(
                        [
                            ClauseTerm::var("?s"),
                            ClauseTerm::var("?p"),
                            ClauseTerm::var("?o"),
                        ],
                        false,
                    ),
                    Vec::new(),
                )
                .with_guards(vec![Guard::new(
                    format!("shacl-rule {}", rule.id),
                    Vec::new(),
                    outputs,
                    GuardReads::Model,
                )])
            }
            IrRuleBody::Elements(element_rule) => {
                let mut builder = ClauseBuilder::<N> {
                    shape: std::marker::PhantomData,
                    index,
                    now,
                    base_iri: element_rule
                        .base_iri
                        .as_ref()
                        .map(purrdf_sparql_algebra::NamedNode::as_str),
                    guards: Vec::new(),
                    impls: &mut lowered.guards,
                    generated: 0,
                    uses_base: false,
                };
                let clause = builder.element_rule(element_rule)?;
                lowered.uses_base |= builder.uses_base;
                clause
            }
        };
        lowered.clauses.push(clause);
    }
    Ok(lowered)
}

/// The clause variable of an SRL variable.
pub(super) fn variable(name: &str) -> Result<String, StorageError> {
    Memory::new(&mut Resident).format(&format_args!("?{name}"))
}

/// The clause variable of a BODY blank node: "each blank node in a triple pattern in
/// R.body is replaced by a variable which is not used in the rule". `.` never starts a
/// SPARQL variable name, so no generated name collides with an authored one.
fn body_blank(label: &str) -> Result<String, StorageError> {
    Memory::new(&mut Resident).format(&format_args!("?.b{label}"))
}

/// The clause variable a HEAD blank node's fresh-node guard binds.
fn head_blank(label: &str) -> Result<String, StorageError> {
    Memory::new(&mut Resident).format(&format_args!("?.h{label}"))
}

/// The clause-term constant of an RDF term: an IRI as an IRI, everything else by its
/// lexical surface — the same surface the store interns the term by.
fn constant(term: &Term) -> Result<ClauseTerm, StorageError> {
    Ok(match term {
        Term::NamedNode(iri) => ClauseTerm::iri(Memory::new(&mut Resident).string(iri.as_str())?),
        other => ClauseTerm::literal(other.try_spelling()?),
    })
}

/// Canonical query parameters correspond to the clause inputs in first-use order.
struct ScalarQuery {
    query: String,
    variables: Vec<String>,
    inputs: Vec<String>,
}

/// Lowers one element rule.
struct ClauseBuilder<'m, 'r, 'a, const N: usize> {
    /// Compile-time carrier coordinates.
    shape: std::marker::PhantomData<Arity<N>>,
    /// The rule's index.
    index: usize,
    /// The `NOW()` replacement, if any.
    now: Option<&'m purrdf_sparql_algebra::Literal>,
    /// The base for relative IRI and URI function arguments.
    base_iri: Option<&'m str>,
    /// The body guards, in order.
    guards: Vec<Guard>,
    /// The guard implementation table.
    impls: &'m mut FastMap<(usize, GuardSite), GuardImpl<'r, 'a>>,
    /// Generated-variable counter.
    generated: usize,
    /// Whether an atom reads the immutable base.
    uses_base: bool,
}

/// What lowering a pattern's positions produced: the atom, and the triple-term patterns
/// it moved into guards.
struct PendingTriples(Vec<(String, LoweredTriple)>);

impl<'r, 'a, const N: usize> ClauseBuilder<'_, 'r, 'a, N>
where
    Arity<N>: RuleShape<N>,
{
    /// Associate the implementation with its position in the ordered body.
    fn add_guard(
        &mut self,
        guard: Guard,
        implementation: GuardImpl<'r, 'a>,
    ) -> Result<(), StorageError> {
        let site = GuardSite::Body(self.guards.len());
        self.impls
            .try_reserve(1)
            .map_err(|_| StorageError::AllocationFailed)?;
        Resident::push(&mut self.guards, guard)?;
        self.impls.insert((self.index, site), implementation);
        Ok(())
    }

    /// A fresh generated variable.
    fn fresh(&mut self) -> String {
        self.generated += 1;
        format!("?.g{}", self.generated)
    }

    /// Lower a body position: a triple term with variables becomes a fresh variable and a
    /// take-apart guard evaluated after the atom.
    fn body_position(
        &mut self,
        position: &PatternTerm,
        pending: &mut PendingTriples,
    ) -> Result<ClauseTerm, StorageError> {
        Ok(match position {
            PatternTerm::Variable(name) => ClauseTerm::var(variable(name)?),
            PatternTerm::BlankNode(label) => ClauseTerm::var(body_blank(label)?),
            PatternTerm::Term(term) => constant(term)?,
            PatternTerm::Triple(inner) => {
                let name = self.fresh();
                Resident::push(
                    &mut pending.0,
                    (
                        Memory::new(&mut Resident).string(&name)?,
                        lower_triple(inner, body_blank)?,
                    ),
                )?;
                ClauseTerm::var(name)
            }
        })
    }

    /// Lower a body pattern to an atom in `graph`.
    fn body_atom(
        &mut self,
        pattern: &TriplePattern,
        base: bool,
        pending: &mut PendingTriples,
    ) -> Result<ClauseAtom<N>, StorageError> {
        let [s, p, o] = pattern.positions();
        let terms = [
            self.body_position(s, pending)?,
            self.body_position(p, pending)?,
            self.body_position(o, pending)?,
        ];
        self.uses_base |= base;
        Ok(Arity::<N>::atom(terms, base))
    }

    /// Lower an expression to a SPARQL scalar query over canonical variable names, and
    /// the clause variables it reads in the same order.
    fn expression_query(
        &self,
        expression: &Expression,
        filter: bool,
    ) -> Result<ScalarQuery, ShapesError> {
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        let mut rewritten = expression.clone_with_memory(&mut memory)?;
        let mut inputs = Vec::<String>::new();
        let mut variables = Vec::new();
        let mut canonical = Vec::<Variable>::new();
        for_each_expression_mut_with_memory([&mut rewritten], &mut memory, |expr, memory| {
            match expr {
                Expression::Variable(v) | Expression::Bound(v) => {
                    let index = if let Some(index) = inputs
                        .iter()
                        .position(|name| name.strip_prefix('?') == Some(v.as_str()))
                    {
                        index
                    } else {
                        let index = inputs.len();
                        let name = memory.format(&format_args!("v{index}"))?;
                        memory.add_bytes(SharedText::allocation_layout::<Resident>().size())?;
                        let text = SharedText::try_from_admitted(memory.string(&name)?, Resident)
                            .map_err(|_| StorageError::AllocationFailed)?;
                        memory.push(&mut canonical, Variable::from_admitted(text))?;
                        memory.push(&mut variables, name)?;
                        memory.push(&mut inputs, variable(v.as_str())?)?;
                        index
                    };
                    *v = canonical[index].clone();
                }
                Expression::FunctionCall(Function::Now, args) if args.is_empty() => {
                    if let Some(now) = self.now {
                        *expr = Expression::Literal(now.clone());
                    }
                }
                _ => {}
            }
            Ok::<_, StorageError>(())
        })
        .map_err(|error| match error {
            MutationError::Visitor(cause) | MutationError::Storage(cause) => cause,
        })?;
        let expression = if filter {
            // IF raises an evaluation error, leaving the projection unbound and dropping the solution.
            Expression::If(
                Child::try_new(rewritten, &mut memory)?,
                Child::try_new(Expression::Literal(boolean(true)), &mut memory)?,
                Child::try_new(Expression::Literal(boolean(false)), &mut memory)?,
            )
        } else {
            rewritten
        };
        let mut query = pattern_query(expression, &mut memory)?;
        if let Some(base) = self.base_iri {
            query = memory.format(&format_args!("BASE <{base}>\n{query}"))?;
        }
        Ok(ScalarQuery {
            query,
            variables,
            inputs,
        })
    }

    /// Lower an element rule.
    fn element_rule(&mut self, rule: &'r ElementRule) -> Result<DlClause<N>, ShapesError> {
        let mut atoms: Vec<ClauseAtom<N>> = Vec::new();
        let mut pending = PendingTriples(Vec::new());
        // A later join must not multiply the inputs of an assignment or group.
        for element in &rule.body {
            if !matches!(element, Element::Pattern(_)) {
                break;
            }
            if let Element::Pattern(pattern) = element {
                let atom = self.body_atom(pattern, rule.data, &mut pending)?;
                atoms.push(atom);
            }
        }
        let mut bound: Vec<String> = Vec::new();
        for atom in &atoms {
            for term in atom.terms() {
                if let Some(name) = term.variable()
                    && !bound.iter().any(|b| b == name)
                {
                    bound.push(name.to_owned());
                }
            }
        }
        // The take-apart guards of the positive patterns' triple terms.
        for (name, pattern) in std::mem::take(&mut pending.0) {
            self.take_apart(name, pattern, &mut bound)?;
        }
        // Filters, assignments and negations, in authored order. `authored` is SPARQL 1.2
        // RL's V(i-1) at each element: the variables of the elements BEFORE it. A
        // negation element is evaluated "given the set of variables Vi-1", so only those
        // are shared with it; the positive atoms all join before any guard runs, and a
        // variable a later pattern binds is a different, local variable inside it.
        let mut authored: Vec<String> = Vec::new();
        let mut ordered = false;
        for element in &rule.body {
            match element {
                Element::Group(_) => {
                    ordered = true;
                    self.sequence(element, rule.data, &mut authored)?;
                }
                Element::Pattern(_) if ordered => {
                    self.sequence(element, rule.data, &mut authored)?;
                }
                Element::Pattern(pattern) => {
                    pattern_clause_variables(pattern, &mut authored)?;
                }
                Element::Filter(expression) => {
                    ordered = true;
                    let ScalarQuery {
                        query,
                        variables,
                        inputs,
                    } = self.expression_query(expression, true)?;
                    let name =
                        Memory::new(&mut Resident).format(&format_args!("srl-filter {query}"))?;
                    self.add_guard(
                        Guard::filter(name, inputs),
                        GuardImpl::Filter { query, variables },
                    )?;
                }
                Element::Assign {
                    variable: target,
                    expression,
                } => {
                    let ScalarQuery {
                        query,
                        variables,
                        inputs,
                    } = self.expression_query(expression, false)?;
                    let mut resident = Resident;
                    let mut memory = Memory::new(&mut resident);
                    let name = memory.format(&format_args!("srl-assign {query}"))?;
                    let target = variable(target)?;
                    let output = memory.string(&target)?;
                    let outputs = memory.collect([output])?;
                    self.add_guard(
                        Guard::new(name, inputs, outputs, GuardReads::Bindings),
                        GuardImpl::Assign { query, variables },
                    )?;
                    Resident::push(&mut authored, target)?;
                    ordered = true;
                }
                Element::Negation { data, .. } => {
                    ordered = true;
                    self.sequence(element, *data || rule.data, &mut authored)?;
                }
            }
        }

        // The head: fresh blank nodes first, then built triple terms, then the atoms.
        let mut head_blanks: Vec<String> = Vec::new();
        for template in &rule.head {
            collect_head_blanks(template, &mut head_blanks);
        }
        for label in &head_blanks {
            let mut resident = Resident;
            let mut memory = Memory::new(&mut resident);
            self.add_guard(
                Guard::new(
                    memory.format(&format_args!("srl-bnode {label}"))?,
                    Vec::new(),
                    memory.collect([head_blank(label)?])?,
                    GuardReads::Bindings,
                ),
                GuardImpl::FreshBlank,
            )?;
        }
        let head = Memory::new(&mut Resident).try_map(&rule.head, |template, _| {
            let [s, p, o] = template.positions();
            Ok::<_, StorageError>(Arity::<N>::atom(
                [
                    self.head_position(s)?,
                    self.head_position(p)?,
                    self.head_position(o)?,
                ],
                false,
            ))
        })?;
        let clause = if head.is_empty() {
            Arity::<N>::empty_head(atoms)
        } else if head.len() == 1 {
            DlClause::datalog(head.into_iter().next().expect("one head atom"), atoms)
        } else {
            DlClause::new(vec![HeadDisjunct::new(head)], Vec::new(), atoms)
        };
        Ok(clause.with_guards(std::mem::take(&mut self.guards)))
    }

    /// Later triples cannot bind a group key or result before the group runs.
    fn sequence(
        &mut self,
        element: &'r Element,
        base: bool,
        authored: &mut Vec<String>,
    ) -> Result<(), ShapesError> {
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        let mut steps = Vec::new();
        let mut outputs = Vec::new();
        let mut inputs = Vec::new();
        let result = match element {
            Element::Group(group) => {
                let mut keys = Vec::new();
                for name in &group.keys {
                    let key = variable(name)?;
                    if keys.contains(&key) {
                        continue;
                    }
                    let names = if authored.contains(&key) {
                        &mut inputs
                    } else {
                        &mut outputs
                    };
                    Resident::push(names, memory.string(&key)?)?;
                    memory.push(&mut keys, key)?;
                }
                steps = self.steps(&group.pattern)?;
                let assignments =
                    memory.try_map(&group.assignments, |(name, aggregate), memory| {
                        let name = variable(name)?;
                        Resident::push(&mut outputs, memory.string(&name)?)?;
                        Ok::<_, StorageError>((name, aggregate))
                    })?;
                SequenceResult::Groups(Grouping { keys, assignments })
            }
            Element::Pattern(pattern) => {
                let pattern = lower_triple(pattern, body_blank)?;
                let mut names = Vec::new();
                pattern.variables(&mut names)?;
                for name in names {
                    Resident::push(
                        if authored.contains(&name) {
                            &mut inputs
                        } else {
                            &mut outputs
                        },
                        name,
                    )?;
                }
                memory.push(&mut steps, Step::Pattern(pattern))?;
                SequenceResult::Bindings
            }
            Element::Negation { elements, .. } => {
                inputs = memory.try_map(&*authored, |name, memory| memory.string(name))?;
                steps = self.steps(elements)?;
                SequenceResult::Negative
            }
            _ => unreachable!("sequence guards implement grouping and subsequent probes"),
        };
        for output in &outputs {
            Resident::push(authored, memory.string(output)?)?;
        }
        let name = super::identity::guard(element, base, self.base_iri, self.now)?;
        self.add_guard(
            Guard::new(name, inputs, outputs, GuardReads::Model),
            GuardImpl::Sequence(SequencePlan {
                base,
                steps,
                result,
            }),
        )?;
        Ok(())
    }

    fn steps(&self, elements: &[Element]) -> Result<Vec<Step>, ShapesError> {
        Memory::new(&mut Resident).try_map(elements, |step, _| {
            Ok(match step {
                Element::Pattern(pattern) => Step::Pattern(lower_triple(pattern, body_blank)?),
                Element::Filter(expression) | Element::Assign { expression, .. } => {
                    let target = if let Element::Assign { variable: name, .. } = step {
                        Some(variable(name)?)
                    } else {
                        None
                    };
                    let ScalarQuery {
                        query,
                        variables: parameters,
                        inputs,
                    } = self.expression_query(expression, target.is_none())?;
                    Step::Expression {
                        query,
                        parameters,
                        inputs,
                        target,
                    }
                }
                Element::Negation { .. } | Element::Group(_) => unreachable!(
                    "well-formed group and negation bodies contain no nested groups or negations"
                ),
            })
        })
    }

    /// Lower a head position: a triple term with variables becomes a built triple term.
    fn head_position(&mut self, position: &PatternTerm) -> Result<ClauseTerm, StorageError> {
        Ok(match position {
            PatternTerm::Variable(name) => ClauseTerm::var(variable(name)?),
            PatternTerm::BlankNode(label) => ClauseTerm::var(head_blank(label)?),
            PatternTerm::Term(term) => constant(term)?,
            PatternTerm::Triple(inner) => {
                let template = lower_triple(inner, head_blank)?;
                let mut inputs = Vec::new();
                template.variables(&mut inputs)?;
                let output = self.fresh();
                let mut resident = Resident;
                let mut memory = Memory::new(&mut resident);
                let names = memory.try_map(&inputs, |name, memory| memory.string(name))?;
                let output_name = memory.string(&output)?;
                self.add_guard(
                    Guard::new(
                        memory.format(&format_args!("srl-triple {inner:?}"))?,
                        inputs,
                        memory.collect([output_name])?,
                        GuardReads::Bindings,
                    ),
                    GuardImpl::BuildTriple {
                        template,
                        inputs: names,
                    },
                )?;
                ClauseTerm::var(output)
            }
        })
    }

    /// Bind a positive pattern's triple-term components before its guard sequence.
    fn take_apart(
        &mut self,
        name: String,
        pattern: LoweredTriple,
        bound: &mut Vec<String>,
    ) -> Result<(), StorageError> {
        let mut variables = Vec::new();
        pattern.variables(&mut variables)?;
        let (inputs, outputs): (Vec<String>, Vec<String>) =
            variables.into_iter().partition(|v| bound.contains(v));
        bound.extend(outputs.iter().cloned());
        let mut guard_inputs = vec![name];
        guard_inputs.extend(inputs.iter().cloned());
        let guard = Guard::new(
            format!("srl-match {pattern:?}"),
            guard_inputs,
            outputs.clone(),
            GuardReads::Bindings,
        );
        let implementation = GuardImpl::MatchTriple {
            pattern,
            inputs,
            outputs,
        };
        self.add_guard(guard, implementation)
    }
}

/// The clause variables a body pattern binds outside any negation: its variables and
/// its blank nodes, triple terms included.
fn pattern_clause_variables(
    pattern: &TriplePattern,
    out: &mut Vec<String>,
) -> Result<(), StorageError> {
    for position in pattern.positions() {
        let name = match position {
            PatternTerm::Variable(name) => variable(name)?,
            PatternTerm::BlankNode(label) => body_blank(label)?,
            PatternTerm::Triple(inner) => {
                pattern_clause_variables(inner, out)?;
                continue;
            }
            PatternTerm::Term(_) => continue,
        };
        if !out.contains(&name) {
            Resident::push(out, name)?;
        }
    }
    Ok(())
}

/// Lower nested triple terms using the blank-node scope of their containing pattern.
fn lower_triple(
    pattern: &TriplePattern,
    blank: fn(&str) -> Result<String, StorageError>,
) -> Result<LoweredTriple, StorageError> {
    let lower = |position: &PatternTerm| -> Result<_, StorageError> {
        Ok(match position {
            PatternTerm::Variable(name) => LoweredPosition::Variable(variable(name)?),
            PatternTerm::BlankNode(label) => LoweredPosition::Variable(blank(label)?),
            PatternTerm::Term(term) => LoweredPosition::Constant(term.try_clone()?),
            PatternTerm::Triple(inner) => LoweredPosition::Triple(
                Memory::new(&mut Resident).boxed(lower_triple(inner, blank)?)?,
            ),
        })
    };
    let [s, p, o] = pattern.positions();
    Ok(LoweredTriple([lower(s)?, lower(p)?, lower(o)?]))
}

/// Record the head blank-node labels of `template`, in first-occurrence order.
fn collect_head_blanks(template: &TriplePattern, out: &mut Vec<String>) {
    for position in template.positions() {
        match position {
            PatternTerm::BlankNode(label) => {
                if !out.contains(label) {
                    out.push(label.clone());
                }
            }
            PatternTerm::Triple(inner) => collect_head_blanks(inner, out),
            PatternTerm::Variable(_) | PatternTerm::Term(_) => {}
        }
    }
}

/// An `xsd:boolean` literal.
fn boolean(value: bool) -> purrdf_sparql_algebra::Literal {
    purrdf_sparql_algebra::Literal::from_admitted(
        SharedText::from_static(if value { "true" } else { "false" }),
        purrdf_sparql_algebra::NamedNode::from_admitted(SharedText::from_static(
            crate::model::xsd::BOOLEAN,
        )),
        None,
        None,
    )
}

/// The single-row scalar SELECT binding `?result` to `expression`.
fn pattern_query(
    expression: Expression,
    memory: &mut Memory<'_, Resident>,
) -> Result<String, ShapesError> {
    use purrdf_sparql_algebra::CarrierError;
    purrdf_sparql_algebra::try_pattern_to_select_query_with_memory(
        &GraphPattern::Extend {
            inner: Child::try_new(
                GraphPattern::Bgp {
                    patterns: Vec::new(),
                },
                memory,
            )?,
            variable: Variable::from_admitted(SharedText::from_static("result")),
            expression,
        },
        memory,
    )
    .map_err(|error| match error {
        CarrierError::Storage(cause) => ShapesError::Storage(cause),
        CarrierError::Parse(cause) => {
            purrdf_core::RdfDiagnostic::from_native_cause("srl-expression", cause).into()
        }
    })
}

/// Whether any element expression of `set` calls `NOW()`.
pub(crate) fn uses_now(set: &RuleSet<'_>) -> bool {
    let mut found = false;
    let mut look = |expression: &Expression| {
        super::ir::visit_expression(expression, &mut |e| {
            found |= matches!(e, Expression::FunctionCall(Function::Now, _));
        });
    };
    for rule in &set.rules {
        if let IrRuleBody::Elements(rule) = &rule.body {
            visit_elements(&rule.body, &mut look);
        }
    }
    found
}

/// Visit every expression of `elements`, negation bodies included.
fn visit_elements(elements: &[Element], f: &mut dyn FnMut(&Expression)) {
    for element in elements {
        match element {
            Element::Filter(expression) | Element::Assign { expression, .. } => f(expression),
            Element::Negation { elements, .. } => visit_elements(elements, f),
            Element::Group(group) => visit_elements(&group.pattern, f),
            Element::Pattern(_) => {}
        }
    }
}
