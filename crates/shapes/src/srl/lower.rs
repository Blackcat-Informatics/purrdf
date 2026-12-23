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
//! | negation element | a negated conjunction of its patterns and filters |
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

use std::collections::BTreeMap;

use purrdf_datalog::clause::{ClauseAtom, ClauseTerm, DlClause, HeadDisjunct};
use purrdf_datalog::guard::{Guard, GuardReads, GuardSite, Negation};
use purrdf_datalog::store::{Arity, RelationStore, ShapeFact, StoreShape, TermInterner};
use purrdf_lex::allocation::StorageError;
use purrdf_sparql_algebra::{Child, Expression, Function, GraphPattern, Variable};

use super::ir::{
    Element, ElementRule, IrRuleBody, PatternTerm, RuleSet, ShaclProducer, TriplePattern,
    expression_variables,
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
    Sequence(SequencePlan),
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
pub(crate) struct SequencePlan {
    pub(super) base: bool,
    pub(super) steps: Vec<Step>,
    pub(super) group: Option<Grouping>,
}

#[derive(Debug, Clone)]
pub(super) struct Grouping {
    pub(super) keys: Vec<String>,
    pub(super) assignments: Vec<(String, super::ir::Aggregate)>,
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
    pub(crate) fn variables(&self, out: &mut Vec<String>) {
        for position in &self.0 {
            match position {
                LoweredPosition::Variable(name) => {
                    if !out.contains(name) {
                        out.push(name.clone());
                    }
                }
                LoweredPosition::Triple(inner) => inner.variables(out),
                LoweredPosition::Constant(_) => {}
            }
        }
    }
}

/// A rule set lowered onto the clause IR.
#[derive(Debug)]
pub(crate) struct Lowered<'r, 'a, const N: usize> {
    /// One clause per IR rule, at the IR rule's index.
    pub(crate) clauses: Vec<DlClause<N>>,
    /// How every guard is evaluated, by `(clause, site)`.
    pub(crate) guards: BTreeMap<(usize, GuardSite), GuardImpl<'r, 'a>>,
    /// Whether some atom reads the immutable base.
    pub(crate) uses_base: bool,
}

/// Lower `set`. `now`, when given, replaces every `NOW()` call — SPARQL 1.2 RL:
/// "NOW() is permitted and is defined to return the same point in time throughout a rule
/// set evaluation."
pub(crate) fn lower<'r, 'a, const N: usize>(
    set: &'r RuleSet<'a>,
    now: Option<&purrdf_sparql_algebra::Literal>,
) -> Result<Lowered<'r, 'a, N>, crate::error::ShapesError>
where
    Arity<N>: RuleShape<N>,
{
    let mut lowered = Lowered {
        clauses: Vec::with_capacity(set.rules.len()),
        guards: BTreeMap::new(),
        uses_base: false,
    };
    for (index, rule) in set.rules.iter().enumerate() {
        let clause = match &rule.body {
            IrRuleBody::Shacl(producer) => {
                let outputs = vec!["?s".to_owned(), "?p".to_owned(), "?o".to_owned()];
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
                    scope: None,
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
pub(super) fn variable(name: &str) -> String {
    format!("?{name}")
}

/// The clause variable of a BODY blank node: "each blank node in a triple pattern in
/// R.body is replaced by a variable which is not used in the rule". `.` never starts a
/// SPARQL variable name, so no generated name collides with an authored one.
fn body_blank(label: &str) -> String {
    format!("?.b{label}")
}

/// The clause variable a HEAD blank node's fresh-node guard binds.
fn head_blank(label: &str) -> String {
    format!("?.h{label}")
}

/// The clause-term constant of an RDF term: an IRI as an IRI, everything else by its
/// lexical surface — the same surface the store interns the term by.
pub(crate) fn constant(term: &Term) -> ClauseTerm {
    match term {
        Term::NamedNode(iri) => ClauseTerm::iri(iri.as_str()),
        other => ClauseTerm::literal(other.to_string()),
    }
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
    impls: &'m mut BTreeMap<(usize, GuardSite), GuardImpl<'r, 'a>>,
    /// Generated-variable counter.
    generated: usize,
    /// Whether an atom reads the immutable base.
    uses_base: bool,
    /// While lowering negation element `index`: the enclosing rule's bound clause
    /// variables. Every other variable of the element is LOCAL to it — SPARQL 1.2 RL
    /// evaluates the element body "given the set of variables Vi-1", so a variable the
    /// rule binds only LATER is a different, existentially quantified variable inside —
    /// and is renamed apart.
    scope: Option<(usize, Vec<String>)>,
}

/// What lowering a pattern's positions produced: the atom, and the triple-term patterns
/// it moved into guards.
struct PendingTriples(Vec<(String, LoweredTriple)>);

impl<const N: usize> ClauseBuilder<'_, '_, '_, N>
where
    Arity<N>: RuleShape<N>,
{
    /// Scope a clause variable name: inside a negation element, a variable the enclosing
    /// rule does not bind is renamed apart.
    fn scoped(&self, plain: String) -> String {
        match &self.scope {
            Some((index, outer)) if !outer.contains(&plain) => {
                format!("?.n{index}.{}", &plain[1..])
            }
            _ => plain,
        }
    }

    /// The clause variable of an SRL variable in the current scope.
    fn var(&self, name: &str) -> String {
        self.scoped(variable(name))
    }

    /// The clause variable of a body blank node in the current scope.
    fn blank(&self, label: &str) -> String {
        self.scoped(body_blank(label))
    }

    /// A body triple term pattern over clause variable names in the current scope.
    fn body_triple(&self, pattern: &TriplePattern) -> LoweredTriple {
        LoweredTriple(pattern.positions().map(|position| match position {
            PatternTerm::Variable(name) => LoweredPosition::Variable(self.var(name)),
            PatternTerm::BlankNode(label) => LoweredPosition::Variable(self.blank(label)),
            PatternTerm::Term(term) => LoweredPosition::Constant(term.clone()),
            PatternTerm::Triple(inner) => {
                LoweredPosition::Triple(Box::new(self.body_triple(inner)))
            }
        }))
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
    ) -> ClauseTerm {
        match position {
            PatternTerm::Variable(name) => ClauseTerm::var(self.var(name)),
            PatternTerm::BlankNode(label) => ClauseTerm::var(self.blank(label)),
            PatternTerm::Term(term) => constant(term),
            PatternTerm::Triple(inner) => {
                let name = self.fresh();
                pending.0.push((name.clone(), self.body_triple(inner)));
                ClauseTerm::var(name)
            }
        }
    }

    /// Lower a body pattern to an atom in `graph`.
    fn body_atom(
        &mut self,
        pattern: &TriplePattern,
        base: bool,
        pending: &mut PendingTriples,
    ) -> ClauseAtom<N> {
        let [s, p, o] = pattern
            .positions()
            .map(|position| self.body_position(position, pending));
        self.uses_base |= base;
        Arity::<N>::atom([s, p, o], base)
    }

    /// Lower an expression to a SPARQL scalar query over canonical variable names, and
    /// the clause variables it reads in the same order.
    fn expression_query(
        &self,
        expression: &Expression,
        filter: bool,
    ) -> (String, Vec<String>, Vec<String>) {
        let names = expression_variables(expression);
        let canonical: Vec<String> = (0..names.len()).map(|i| format!("v{i}")).collect();
        let mut rewritten = expression.clone();
        rewrite_expression(&mut rewritten, &names, &canonical, self.now);
        let expression = if filter {
            // The effective boolean value, with an evaluation error read as false: IF
            // raises the error, the projection is then unbound, and the solution drops.
            Expression::If(
                Child::new(rewritten),
                Child::new(Expression::Literal(boolean(true))),
                Child::new(Expression::Literal(boolean(false))),
            )
        } else {
            rewritten
        };
        let mut query = pattern_query(expression);
        if let Some(base) = self.base_iri {
            query.insert_str(0, &format!("BASE <{base}>\n"));
        }
        (
            query,
            canonical,
            names.iter().map(|name| self.var(name)).collect(),
        )
    }

    /// Lower an element rule.
    fn element_rule(
        &mut self,
        rule: &ElementRule,
    ) -> Result<DlClause<N>, crate::error::ShapesError> {
        let mut atoms: Vec<ClauseAtom<N>> = Vec::new();
        let mut pending = PendingTriples(Vec::new());
        // A later join must not multiply the inputs of an assignment or group.
        for element in &rule.body {
            if matches!(element, Element::Group(_) | Element::Assign { .. }) {
                break;
            }
            if let Element::Pattern(pattern) = element {
                let atom = self.body_atom(pattern, rule.data, &mut pending);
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
            self.take_apart(name, pattern, &mut bound, None);
        }
        // Filters, assignments and negations, in authored order. `authored` is SPARQL 1.2
        // RL's V(i-1) at each element: the variables of the elements BEFORE it. A
        // negation element is evaluated "given the set of variables Vi-1", so only those
        // are shared with it; the positive atoms all join before any guard runs, and a
        // variable a later pattern binds is a different, local variable inside it.
        let mut authored: Vec<String> = Vec::new();
        let mut negations: Vec<Negation<N>> = Vec::new();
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
                    let mut names = Vec::new();
                    pattern_clause_variables(pattern, &mut names);
                    for name in names {
                        if !authored.contains(&name) {
                            authored.push(name);
                        }
                    }
                }
                Element::Filter(expression) => {
                    let (query, variables, inputs) = self.expression_query(expression, true);
                    let site = GuardSite::Body(self.guards.len());
                    let name = format!("srl-filter {query}");
                    self.impls
                        .insert((self.index, site), GuardImpl::Filter { query, variables });
                    self.guards.push(Guard::filter(name, inputs));
                }
                Element::Assign {
                    variable: target,
                    expression,
                } => {
                    let (query, variables, inputs) = self.expression_query(expression, false);
                    let site = GuardSite::Body(self.guards.len());
                    let name = format!("srl-assign {query}");
                    self.impls
                        .insert((self.index, site), GuardImpl::Assign { query, variables });
                    let target = variable(target);
                    self.guards
                        .push(Guard::assign(name, inputs, target.clone()));
                    authored.push(target);
                    ordered = true;
                }
                Element::Negation { elements, data } => {
                    let index = negations.len();
                    negations.push(self.negation(index, elements, *data || rule.data, &authored));
                }
            }
        }

        // The head: fresh blank nodes first, then built triple terms, then the atoms.
        let mut head_blanks: Vec<String> = Vec::new();
        for template in &rule.head {
            collect_head_blanks(template, &mut head_blanks);
        }
        for label in &head_blanks {
            let site = GuardSite::Body(self.guards.len());
            self.impls.insert((self.index, site), GuardImpl::FreshBlank);
            self.guards.push(Guard::new(
                format!("srl-bnode {label}"),
                Vec::new(),
                vec![head_blank(label)],
                GuardReads::Bindings,
            ));
        }
        let head: Vec<ClauseAtom<N>> = rule
            .head
            .iter()
            .map(|template| {
                let [s, p, o] = template
                    .positions()
                    .map(|position| self.head_position(position));
                Arity::<N>::atom([s, p, o], false)
            })
            .collect();
        let clause = if head.is_empty() {
            Arity::<N>::empty_head(atoms)
        } else if head.len() == 1 {
            DlClause::datalog(head.into_iter().next().expect("one head atom"), atoms)
        } else {
            DlClause::new(vec![HeadDisjunct::new(head)], Vec::new(), atoms)
        };
        Ok(clause
            .with_guards(std::mem::take(&mut self.guards))
            .with_negations(negations))
    }

    /// Later triples cannot bind a group key or result before the group runs.
    fn sequence(
        &mut self,
        element: &Element,
        base: bool,
        authored: &mut Vec<String>,
    ) -> Result<(), crate::error::ShapesError> {
        let mut steps = Vec::new();
        let mut outputs = Vec::new();
        let mut inputs = Vec::new();
        let group = match element {
            Element::Group(group) => {
                let mut keys = Vec::new();
                for name in &group.keys {
                    let key = self.var(name);
                    if keys.contains(&key) {
                        continue;
                    }
                    if authored.contains(&key) {
                        inputs.push(key.clone());
                    } else {
                        outputs.push(key.clone());
                    }
                    keys.push(key);
                }
                for step in &group.pattern {
                    steps.push(match step {
                        Element::Pattern(pattern) => Step::Pattern(self.body_triple(pattern)),
                        Element::Filter(expression) | Element::Assign { expression, .. } => {
                            let target = if let Element::Assign { variable, .. } = step {
                                Some(self.var(variable))
                            } else {
                                None
                            };
                            let (query, parameters, inputs) =
                                self.expression_query(expression, target.is_none());
                            Step::Expression {
                                query,
                                parameters,
                                inputs,
                                target,
                            }
                        }
                        Element::Negation { .. } | Element::Group(_) => unreachable!(
                            "well-formed groups have only patterns, filters and assignments"
                        ),
                    });
                }
                let assignments = group
                    .assignments
                    .iter()
                    .map(|(name, agg)| {
                        let name = self.var(name);
                        outputs.push(name.clone());
                        (name, agg.clone())
                    })
                    .collect();
                Some(Grouping { keys, assignments })
            }
            Element::Pattern(pattern) => {
                let pattern = self.body_triple(pattern);
                let mut names = Vec::new();
                pattern.variables(&mut names);
                (inputs, outputs) = names.into_iter().partition(|name| authored.contains(name));
                steps.push(Step::Pattern(pattern));
                None
            }
            _ => unreachable!("sequence guards implement grouping and subsequent probes"),
        };
        authored.extend(outputs.iter().cloned());
        let name = super::identity::guard(element, base, self.base_iri, self.now)?;
        let site = GuardSite::Body(self.guards.len());
        self.impls.insert(
            (self.index, site),
            GuardImpl::Sequence(SequencePlan { base, steps, group }),
        );
        self.guards
            .push(Guard::new(name, inputs, outputs, GuardReads::Model));
        Ok(())
    }

    /// Lower a head position: a triple term with variables becomes a built triple term.
    fn head_position(&mut self, position: &PatternTerm) -> ClauseTerm {
        match position {
            PatternTerm::Variable(name) => ClauseTerm::var(variable(name)),
            PatternTerm::BlankNode(label) => ClauseTerm::var(head_blank(label)),
            PatternTerm::Term(term) => constant(term),
            PatternTerm::Triple(inner) => {
                let template = head_triple(inner);
                let mut inputs = Vec::new();
                template.variables(&mut inputs);
                let output = self.fresh();
                let site = GuardSite::Body(self.guards.len());
                self.impls.insert(
                    (self.index, site),
                    GuardImpl::BuildTriple {
                        template,
                        inputs: inputs.clone(),
                    },
                );
                self.guards.push(Guard::new(
                    format!("srl-triple {inner:?}"),
                    inputs,
                    vec![output.clone()],
                    GuardReads::Bindings,
                ));
                ClauseTerm::var(output)
            }
        }
    }

    /// Emit a take-apart guard for the triple term bound to `name` against `pattern`,
    /// into the body (`negation` `None`) or into a negated conjunction's guard list.
    fn take_apart(
        &mut self,
        name: String,
        pattern: LoweredTriple,
        bound: &mut Vec<String>,
        negation: Option<(usize, &mut Vec<Guard>)>,
    ) {
        let mut variables = Vec::new();
        pattern.variables(&mut variables);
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
        match negation {
            None => {
                let site = GuardSite::Body(self.guards.len());
                self.impls.insert((self.index, site), implementation);
                self.guards.push(guard);
            }
            Some((index, guards)) => {
                let site = GuardSite::Negation {
                    negation: index,
                    guard: guards.len(),
                };
                self.impls.insert((self.index, site), implementation);
                guards.push(guard);
            }
        }
    }

    /// Lower a negation element's body into a negated conjunction.
    fn negation(
        &mut self,
        index: usize,
        elements: &[Element],
        base: bool,
        outer: &[String],
    ) -> Negation<N> {
        let saved = self.scope.replace((index, outer.to_vec()));
        let negation = self.negation_body(index, elements, base, outer);
        self.scope = saved;
        negation
    }

    /// [`Self::negation`], inside the element's scope.
    fn negation_body(
        &mut self,
        index: usize,
        elements: &[Element],
        base: bool,
        outer: &[String],
    ) -> Negation<N> {
        let mut atoms: Vec<ClauseAtom<N>> = Vec::new();
        let mut pending = PendingTriples(Vec::new());
        for element in elements {
            if let Element::Pattern(pattern) = element {
                let atom = self.body_atom(pattern, base, &mut pending);
                atoms.push(atom);
            }
        }
        let mut bound: Vec<String> = outer.to_vec();
        for atom in &atoms {
            for term in atom.terms() {
                if let Some(name) = term.variable()
                    && !bound.iter().any(|b| b == name)
                {
                    bound.push(name.to_owned());
                }
            }
        }
        let mut guards: Vec<Guard> = Vec::new();
        for (name, pattern) in pending.0 {
            self.take_apart(name, pattern, &mut bound, Some((index, &mut guards)));
        }
        for element in elements {
            if let Element::Filter(expression) = element {
                let (query, variables, inputs) = self.expression_query(expression, true);
                let site = GuardSite::Negation {
                    negation: index,
                    guard: guards.len(),
                };
                let name = format!("srl-filter {query}");
                self.impls
                    .insert((self.index, site), GuardImpl::Filter { query, variables });
                guards.push(Guard::filter(name, inputs));
            }
        }
        Negation::new(atoms, guards)
    }
}

/// The clause variables a body pattern binds outside any negation: its variables and
/// its blank nodes, triple terms included.
fn pattern_clause_variables(pattern: &TriplePattern, out: &mut Vec<String>) {
    for position in pattern.positions() {
        match position {
            PatternTerm::Variable(name) => out.push(variable(name)),
            PatternTerm::BlankNode(label) => out.push(body_blank(label)),
            PatternTerm::Triple(inner) => pattern_clause_variables(inner, out),
            PatternTerm::Term(_) => {}
        }
    }
}

/// A HEAD triple term template over clause variable names.
fn head_triple(pattern: &TriplePattern) -> LoweredTriple {
    LoweredTriple(pattern.positions().map(|position| match position {
        PatternTerm::Variable(name) => LoweredPosition::Variable(variable(name)),
        PatternTerm::BlankNode(label) => LoweredPosition::Variable(head_blank(label)),
        PatternTerm::Term(term) => LoweredPosition::Constant(term.clone()),
        PatternTerm::Triple(inner) => LoweredPosition::Triple(Box::new(head_triple(inner))),
    }))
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
    purrdf_sparql_algebra::Literal::new_typed(
        if value { "true" } else { "false" },
        purrdf_sparql_algebra::NamedNode::new(crate::model::xsd::BOOLEAN)
            .expect("xsd:boolean is an absolute IRI"),
    )
}

/// The single-row scalar SELECT binding `?result` to `expression`.
pub(crate) fn pattern_query(expression: Expression) -> String {
    purrdf_sparql_algebra::pattern_to_select_query(&GraphPattern::Extend {
        inner: Child::new(GraphPattern::Bgp {
            patterns: Vec::new(),
        }),
        variable: Variable::new("result"),
        expression,
    })
}

/// Rename `names[i]` to `canonical[i]` throughout `expression`, and replace every `NOW()`
/// by `now` when given.
fn rewrite_expression(
    expression: &mut Expression,
    names: &[String],
    canonical: &[String],
    now: Option<&purrdf_sparql_algebra::Literal>,
) {
    let rename = |variable: &mut Variable| {
        if let Some(position) = names.iter().position(|name| name == variable.as_str()) {
            *variable = Variable::new(canonical[position].clone());
        }
    };
    // An explicit work list of the sub-expressions still to rewrite, so a taller
    // expression needs no more machine stack. An `EXISTS` pattern is not entered.
    let mut pending: Vec<&mut Expression> = vec![expression];
    while let Some(expression) = pending.pop() {
        match expression {
            Expression::Variable(v) | Expression::Bound(v) => rename(v),
            Expression::FunctionCall(Function::Now, args) if args.is_empty() => {
                if let Some(now) = now {
                    *expression = Expression::Literal(now.clone());
                }
            }
            Expression::NamedNode(_) | Expression::Literal(_) | Expression::Exists(_) => {}
            Expression::Or(operands) | Expression::And(operands) => {
                pending.extend(operands.iter_mut());
            }
            Expression::Equal(a, b)
            | Expression::SameTerm(a, b)
            | Expression::Greater(a, b)
            | Expression::GreaterOrEqual(a, b)
            | Expression::Less(a, b)
            | Expression::LessOrEqual(a, b) => {
                pending.push(&mut **a);
                pending.push(&mut **b);
            }
            Expression::Arithmetic(first, steps) => {
                pending.push(&mut **first);
                pending.extend(steps.iter_mut().map(|(_, operand)| operand));
            }
            Expression::UnaryPlus(a) | Expression::UnaryMinus(a) | Expression::Not(a) => {
                pending.push(&mut **a);
            }
            Expression::In(a, list) => {
                pending.push(&mut **a);
                pending.extend(list.iter_mut());
            }
            Expression::If(a, b, c) => {
                pending.push(&mut **a);
                pending.push(&mut **b);
                pending.push(&mut **c);
            }
            Expression::Coalesce(list) | Expression::FunctionCall(_, list) => {
                pending.extend(list.iter_mut());
            }
        }
    }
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
