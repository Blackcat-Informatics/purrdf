// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Which implementation every node-expression FUNCTION CALL in a shapes graph
//! binds to — asked and answered before any validation runs.
//!
//! # The question this exists to answer
//!
//! A shapes graph that merges the W3C SHACL 1.2 vocabularies declares every
//! built-in function, and may declare custom ones beside them. Loading it resolves
//! each call site against the spec symbol table ([`crate::spec`]); the answer is
//! not visible in a validation report, where a call bound to the wrong
//! implementation and a call bound to the right one can produce the same verdict.
//! This report names, per call site, what the call reached:
//!
//! * [`FunctionBinding::Native`] — a built-in the engine implements: a
//!   `sparql:<NAME>` call, an XPath `fn:` call the engine lowers to SPARQL,
//!   `shnex:conformsToShape`, or a SPARQL-based `sh:select` / `sh:sparqlExpr`
//!   expression;
//! * [`FunctionBinding::Custom`] — a custom node-expression function the shapes
//!   graph declares with a `sh:bodyExpression`;
//! * [`FunctionBinding::SparqlRegistered`] — a `sh:SPARQLFunction` the shapes graph
//!   declares with a SPARQL body;
//! * [`FunctionBinding::HostExtension`] — an IRI the shapes graph does not declare,
//!   resolved at evaluation against the function registry the host installed.
//!
//! Structural node expressions (paths, counts, filters, conditionals, …) are not
//! calls and are not listed; the functions inside them are.

use std::collections::BTreeSet;
use std::sync::Arc;

use crate::expression::{FnCall, NodeExpr, ShapeArg};
use crate::model::{sh, shnex};
use crate::rules::RuleBody;
use crate::shapes::{Constraint, PropertyShape, Shape, Shapes, Target};

/// What a call site binds to. See the [module docs](self).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FunctionBinding {
    /// A built-in the engine implements.
    Native,
    /// A custom node-expression function with a `sh:bodyExpression`.
    Custom,
    /// A `sh:SPARQLFunction` with a SPARQL body.
    SparqlRegistered,
    /// An IRI the shapes graph does not declare, resolved against the host's
    /// function registry at evaluation.
    HostExtension,
}

impl FunctionBinding {
    /// The binding's stable kebab-case label — `native`, `custom`,
    /// `sparql-registered` or `host-extension` — the token every host prints for it.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Custom => "custom",
            Self::SparqlRegistered => "sparql-registered",
            Self::HostExtension => "host-extension",
        }
    }
}

/// One call site: where it is, which function it calls, and what that bound to.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CallSite {
    /// The construct the call sits in, e.g. `sh:expression on <http://…/S>`.
    pub owner: String,
    /// The called function's IRI.
    pub function: String,
    /// What the call bound to.
    pub binding: FunctionBinding,
}

/// Every call site of a shapes graph, sorted and de-duplicated, so the report is
/// a pure function of the shapes graph rather than of traversal order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FunctionResolution {
    sites: BTreeSet<CallSite>,
}

impl FunctionResolution {
    /// Every call site, in order.
    pub fn sites(&self) -> impl Iterator<Item = &CallSite> {
        self.sites.iter()
    }

    /// The distinct bindings `function` has anywhere in the graph.
    #[must_use]
    pub fn bindings_of(&self, function: &str) -> BTreeSet<FunctionBinding> {
        self.sites
            .iter()
            .filter(|site| site.function == function)
            .map(|site| site.binding)
            .collect()
    }

    /// Whether the graph calls no function at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.sites.is_empty()
    }
}

impl Shapes {
    /// Which implementation every node-expression function call in this shapes
    /// graph binds to. See the [module docs](crate::function_resolution).
    ///
    /// # Errors
    /// Returns the original model refusal for an unresolved reference or body,
    /// or when the traversal would enter the physical stack margin.
    pub fn function_resolution(&self) -> Result<FunctionResolution, crate::PreparationRefusal> {
        let mut walk = Walk {
            shapes: self,
            out: FunctionResolution::default(),
            seen_shapes: BTreeSet::new(),
            refusal: None,
            fns_in_flight: BTreeSet::new(),
            model: Arc::clone(&self.owner),
        };
        for shape in &self.node_shapes {
            walk.shape(shape);
        }
        for rule in &self.rules.global_rules {
            walk.rule(rule, &format!("global rule {}", rule.id));
        }
        match walk.refusal {
            Some(error) => Err(error),
            None => Ok(walk.out),
        }
    }
}

/// The walk, with the same two guards `extension_usage` documents: shapes are a
/// visited set (a shape's calls are recorded under its own id), custom-function
/// bodies are a stack (the owner label embeds the caller).
struct Walk<'a> {
    model: Arc<crate::shapes::ModelOwner>,
    shapes: &'a Shapes,
    out: FunctionResolution,
    seen_shapes: BTreeSet<(usize, usize)>,
    refusal: Option<crate::PreparationRefusal>,
    fns_in_flight: BTreeSet<(usize, usize)>,
}

impl Walk<'_> {
    fn record(&mut self, owner: &str, function: &str, binding: FunctionBinding) {
        self.out.sites.insert(CallSite {
            owner: owner.to_owned(),
            function: function.to_owned(),
            binding,
        });
    }

    /// Walk one rule: its node expressions, under `owner`, and its condition shapes.
    fn rule(&mut self, rule: &crate::rules::Rule, owner: &str) {
        if let RuleBody::Triple {
            subject,
            predicate,
            object,
        } = &rule.body
        {
            for expr in [subject, predicate, object].into_iter().flatten() {
                self.node_expr(expr, owner);
            }
        }
        for condition in &rule.conditions {
            self.shape(condition);
        }
    }

    fn shape(&mut self, shape: &Shape) {
        if !crate::PreparationRefusal::admit_walk(&mut self.refusal) {
            return;
        }
        let previous_model = Arc::clone(&self.model);
        if let Some(model) = &shape.owner {
            self.model = Arc::clone(model);
        }
        let owner = Arc::as_ptr(&self.model).addr();
        if !self
            .seen_shapes
            .insert((owner, std::ptr::from_ref(shape).addr()))
        {
            self.model = previous_model;
            return;
        }
        if self.model.conditions.get().is_some() {
            let model = Arc::clone(&self.model);
            for condition in model.shape_conditions(shape) {
                self.reference(condition, false);
            }
        }
        let id = shape.id.to_string();
        self.exprs(&shape.deactivated_when, &id);
        for rule in &shape.rules {
            self.rule(rule, &format!("sh:rule on {id}"));
        }
        self.targets(&shape.targets, &id);
        self.constraints(&shape.constraints, &id);
        for property in &shape.property_shapes {
            self.property(property);
        }
        self.model = previous_model;
    }

    fn property(&mut self, property: &PropertyShape) {
        if !crate::PreparationRefusal::admit_walk(&mut self.refusal) {
            return;
        }
        if self.model.conditions.get().is_some() {
            let model = Arc::clone(&self.model);
            for condition in model.property_conditions(property) {
                self.reference(condition, false);
            }
        }
        let id = property.id.to_string();
        self.exprs(&property.deactivated_when, &id);
        if let Some(expr) = &property.values {
            self.node_expr(expr, &format!("sh:values on {id}"));
        }
        if let Some(expr) = &property.default_value {
            self.node_expr(expr, &format!("sh:defaultValue on {id}"));
        }
        self.constraints(&property.constraints, &id);
        for nested in &property.property_shapes {
            self.property(nested);
        }
        for reifier in &property.reifier_shapes {
            self.shape(reifier);
        }
    }

    fn constraints(&mut self, constraints: &[Constraint], owner: &str) {
        for constraint in constraints {
            match constraint {
                Constraint::Reference(target) => self.reference(target, false),
                Constraint::PropertyReference(edge) => {
                    self.exprs(&edge.deactivated_when, owner);
                    self.reference(&edge.target, true);
                }
                Constraint::Expression { expr, .. } => {
                    self.node_expr(expr, &format!("sh:expression on {owner}"));
                }
                Constraint::NodeByExpression { expr, .. } => {
                    self.node_expr(expr, &format!("sh:nodeByExpression on {owner}"));
                }
                Constraint::Not(shape)
                | Constraint::Node(shape)
                | Constraint::MemberShape(shape)
                | Constraint::SomeValue(shape) => {
                    self.shape(shape);
                }
                Constraint::And(shapes) | Constraint::Or(shapes) | Constraint::Xone(shapes) => {
                    for shape in shapes {
                        self.shape(shape);
                    }
                }
                Constraint::QualifiedValueShape {
                    shape, siblings, ..
                } => {
                    self.shape(shape);
                    for sibling in siblings {
                        self.shape(sibling);
                    }
                }
                // No node expression and no nested shape.
                Constraint::Class(_)
                | Constraint::Datatype(_)
                | Constraint::NodeKind(_)
                | Constraint::MinCount(_)
                | Constraint::MaxCount(_)
                | Constraint::In(_)
                | Constraint::HasValue(_)
                | Constraint::Pattern { .. }
                | Constraint::MinLength(_)
                | Constraint::MaxLength(_)
                | Constraint::UniqueLang(_)
                | Constraint::LanguageIn(_)
                | Constraint::Closed { .. }
                | Constraint::MinInclusive(_)
                | Constraint::MaxInclusive(_)
                | Constraint::MinExclusive(_)
                | Constraint::MaxExclusive(_)
                | Constraint::Sparql { .. }
                | Constraint::Equals(_)
                | Constraint::Disjoint(_)
                | Constraint::SubsetOf(_)
                | Constraint::LessThan(_)
                | Constraint::LessThanOrEquals(_)
                | Constraint::MinListLength(_)
                | Constraint::MaxListLength(_)
                | Constraint::UniqueMembers(_)
                | Constraint::SingleLine(_)
                | Constraint::RootClass(_)
                | Constraint::Component { .. } => {}
                Constraint::UniqueValuesFor { targets, .. } => self.targets(targets, owner),
            }
        }
    }

    /// The call sites a shape's target declarations carry: a structured
    /// `sh:targetNode` is a node expression, and a `sh:targetWhere` shape is
    /// walked as any nested shape is. Wildcard-free, as the constraint walk is.
    fn targets(&mut self, targets: &[Target], owner: &str) {
        for target in targets {
            match target {
                Target::NodeExpression(expr) => {
                    self.node_expr(expr, &format!("sh:targetNode on {owner}"));
                }
                Target::Where(shape) => self.shape(shape),
                Target::Class(_)
                | Target::SubjectsOf(_)
                | Target::ObjectsOf(_)
                | Target::Node(_)
                | Target::ImplicitClass(_)
                | Target::Sparql { .. } => {}
            }
        }
    }

    /// The binding a non-`sparql:`, non-custom call IRI reaches.
    fn call_binding(&self, iri: &str) -> FunctionBinding {
        if crate::expression::builtin_keyword(iri).is_some() {
            return FunctionBinding::Native;
        }
        let functions = &self.shapes.functions;
        if functions.resolve(iri).is_some() {
            FunctionBinding::SparqlRegistered
        } else if functions.resolve_expr(iri).is_some() {
            FunctionBinding::Custom
        } else {
            FunctionBinding::HostExtension
        }
    }

    fn node_expr(&mut self, expr: &NodeExpr, owner: &str) {
        if !crate::PreparationRefusal::admit_walk(&mut self.refusal) {
            return;
        }
        match expr {
            NodeExpr::Call(FnCall::Sparql { iri, args, .. }) => {
                self.record(owner, iri.as_str(), FunctionBinding::Native);
                self.exprs(args, owner);
            }
            NodeExpr::Call(FnCall::Builtin { iri, args } | FnCall::UserDefined { iri, args }) => {
                let binding = self.call_binding(iri.as_str());
                self.record(owner, iri.as_str(), binding);
                self.exprs(args, owner);
            }
            NodeExpr::CustomCall { func, args } => {
                let iri = func.as_str();
                let function = self.model.function(func).cloned();
                self.record(owner, iri, FunctionBinding::Custom);
                for (_, arg) in args {
                    self.node_expr(arg, owner);
                }
                if let Some(function) = function {
                    let key = (
                        Arc::as_ptr(&self.model).addr(),
                        Arc::as_ptr(&function).addr(),
                    );
                    if self.fns_in_flight.insert(key) {
                        if let Some(body) = function.body.get() {
                            self.node_expr(body, &format!("{owner} via <{iri}>"));
                        } else {
                            self.refusal.get_or_insert_with(|| {
                                crate::PreparationRefusal::MissingFunctionBody(func.clone())
                            });
                        }
                        self.fns_in_flight.remove(&key);
                    }
                } else {
                    self.refusal.get_or_insert_with(|| {
                        crate::PreparationRefusal::UnknownFunction(func.clone())
                    });
                }
            }
            NodeExpr::Owned { expr, owner: model } => {
                let previous = std::mem::replace(&mut self.model, Arc::clone(model));
                self.node_expr(expr, owner);
                self.model = previous;
            }
            NodeExpr::ConformsToShape { node, shape } => {
                self.record(owner, shnex::CONFORMS_TO_SHAPE, FunctionBinding::Native);
                self.node_expr(node, owner);
                match shape {
                    ShapeArg::Named(shape) => self.shape(shape),
                    ShapeArg::Computed { expr, .. } => self.node_expr(expr, owner),
                }
            }
            NodeExpr::Select { key, .. } => {
                let function = if *key == "sh:select" {
                    sh::SELECT_EXPRESSION
                } else {
                    sh::SPARQL_EXPR_EXPRESSION
                };
                self.record(owner, function, FunctionBinding::Native);
            }
            NodeExpr::Union(items) | NodeExpr::Intersection(items) | NodeExpr::Concat(items) => {
                self.exprs(items, owner);
            }
            NodeExpr::If { cond, then, els } => {
                self.node_expr(cond, owner);
                self.node_expr(then, owner);
                self.node_expr(els, owner);
            }
            NodeExpr::Count { of, .. }
            | NodeExpr::Distinct(of)
            | NodeExpr::Min(of)
            | NodeExpr::Max(of)
            | NodeExpr::Sum(of)
            | NodeExpr::Limit { of, .. }
            | NodeExpr::Offset { of, .. }
            | NodeExpr::InstancesOf(of)
            | NodeExpr::Exists(of) => self.node_expr(of, owner),
            NodeExpr::OrderBy { of, key, .. } => {
                self.node_expr(of, owner);
                self.node_expr(key, owner);
            }
            NodeExpr::Filter { nodes, shape }
            | NodeExpr::FindFirst { nodes, shape }
            | NodeExpr::MatchAll { nodes, shape } => {
                self.node_expr(nodes, owner);
                self.shape(shape);
            }
            NodeExpr::Remove { nodes, remove } => {
                self.node_expr(nodes, owner);
                self.node_expr(remove, owner);
            }
            NodeExpr::FlatMap { nodes, map } => {
                self.node_expr(nodes, owner);
                self.node_expr(map, owner);
            }
            NodeExpr::PathValues { focus, .. } => self.node_expr(focus, owner),
            NodeExpr::NodesMatching(shape) => self.shape(shape),
            // Leaves: no call and no nested expression.
            NodeExpr::Constant(_)
            | NodeExpr::This
            | NodeExpr::Path(_)
            | NodeExpr::Empty
            | NodeExpr::Var(_)
            | NodeExpr::Arg(_)
            | NodeExpr::List(_) => {}
        }
    }

    fn exprs(&mut self, exprs: &[NodeExpr], owner: &str) {
        for expr in exprs {
            self.node_expr(expr, owner);
        }
    }

    fn reference(&mut self, target: &crate::term::Term, property: bool) {
        let model = Arc::clone(&self.model);
        let definition = if property {
            model
                .property_definition(target)
                .map(|_| ())
                .and_then(|()| model.definition_required(target))
        } else {
            model.definition_required(target)
        };
        match definition {
            Ok(definition) => self.shape(definition),
            Err(error) => {
                self.refusal.get_or_insert(error);
            }
        }
    }
}
