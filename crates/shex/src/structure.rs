// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Post-parse structural well-formedness (ShEx 2.1 spec §5.7, "Schema
//! Requirements") — what the `negativeStructure` conformance suite checks.
//!
//! A schema that parses may still be rejected for:
//!
//! * **dangling references** — a `@label` shape-expression reference or
//!   `&label` triple-expression inclusion with no matching declaration;
//! * **label collisions** — a label declared twice, or used as both a
//!   shape-expression and a triple-expression label;
//! * **reference-only cycles** — a shape reference reachable from itself
//!   without ever crossing a triple constraint (`S1 = @S1 AND …`);
//! * **the negation requirement** — a negated reference (under `NOT`, or
//!   through a triple constraint whose predicate is `EXTRA` on the
//!   enclosing shape) inside a dependency-graph strongly-connected
//!   component. SCCs come from the workspace's one implementation,
//!   [`purrdf_core::graph::tarjan_scc`] (iterative, no recursion on a
//!   caller-supplied schema).
//!
//! [`check_structure`] reports **all** violations, not just the first.

use core::fmt;

use purrdf_core::graph::tarjan_scc;
use purrdf_core::{FastMap, FastSet};
use purrdf_lex::walk::WorkList;

use crate::ast::{ExprRef, Schema, Shape, ShapeExpr, TripleExpr};

/// A structural well-formedness violation (spec §5.7).
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum StructureError {
    /// A `@label` reference with no matching shape declaration.
    DanglingShapeRef(String),
    /// A `&label` inclusion with no matching triple-expression label (also
    /// raised when the label names a shape expression instead — an inclusion
    /// must reference a *triple* expression).
    DanglingTripleExprRef(String),
    /// The same shape-expression label declared more than once.
    DuplicateShapeLabel(String),
    /// The same triple-expression label declared more than once.
    DuplicateTripleExprLabel(String),
    /// One label used as both a shape-expression and a triple-expression
    /// label.
    LabelCollision(String),
    /// A shape reference reachable from itself without crossing a triple
    /// constraint.
    ReferenceCycle(String),
    /// A negated reference inside a dependency cycle (negation
    /// stratification failure).
    NegatedCycle(String),
}

impl thin_rust_error::StructuredError for StructureError {
    thin_rust_error::error_visit! {
        DanglingShapeRef(label) => "shex-dangling-shape-reference" { "label" => Text(label) },
        DanglingTripleExprRef(label) => "shex-dangling-triple-expression-reference" { "label" => Text(label) },
        DuplicateShapeLabel(label) => "shex-duplicate-shape-label" { "label" => Text(label) },
        DuplicateTripleExprLabel(label) => "shex-duplicate-triple-expression-label" { "label" => Text(label) },
        LabelCollision(label) => "shex-label-collision" { "label" => Text(label) },
        ReferenceCycle(label) => "shex-reference-cycle" { "label" => Text(label) },
        NegatedCycle(label) => "shex-negated-cycle" { "label" => Text(label) },
    }
}

impl fmt::Display for StructureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DanglingShapeRef(l) => write!(f, "reference to undeclared shape {l}"),
            Self::DanglingTripleExprRef(l) => {
                write!(
                    f,
                    "inclusion of {l}, which is not a declared triple expression"
                )
            }
            Self::DuplicateShapeLabel(l) => write!(f, "shape label {l} declared more than once"),
            Self::DuplicateTripleExprLabel(l) => {
                write!(f, "triple expression label {l} declared more than once")
            }
            Self::LabelCollision(l) => write!(
                f,
                "{l} used as both a shape label and a triple expression label"
            ),
            Self::ReferenceCycle(l) => write!(
                f,
                "shape {l} references itself without an intervening triple constraint"
            ),
            Self::NegatedCycle(l) => {
                write!(f, "negated reference to {l} inside a dependency cycle")
            }
        }
    }
}

impl fmt::Debug for StructureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl std::error::Error for StructureError {}

/// Check the spec §5.7 structural requirements, reporting every violation.
///
/// # Examples
///
/// A reference to an undeclared shape parses, but fails the structural check:
///
/// ```
/// use purrdf_shex::{check_structure, parse_shexc};
///
/// let ok = parse_shexc(
///     "<http://example.org/S> { <http://example.org/p> . }",
///     None,
/// )
/// .expect("a well-formed schema parses");
/// assert!(check_structure(&ok).is_ok());
///
/// let dangling = parse_shexc("<http://example.org/S> @<http://example.org/Missing>", None)
///     .expect("syntactically fine");
/// assert!(check_structure(&dangling).is_err());
/// ```
pub fn check_structure(schema: &Schema) -> Result<(), Vec<StructureError>> {
    let mut errors = Vec::new();
    let checker = Checker::new(schema, &mut errors);
    checker.run();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// A shape-to-shape dependency edge; `negated` marks references under `NOT`
/// or through an `EXTRA`-covered triple constraint.
struct Edge {
    from: usize,
    to: usize,
    negated: bool,
    /// `true` when the reference never crossed a triple constraint (the
    /// reference-only cycle graph is the sub-graph of these edges).
    ref_only: bool,
}

struct Checker<'a> {
    schema: &'a Schema,
    shape_labels: FastMap<&'a str, usize>,
    triple_exprs: FastMap<&'a str, &'a TripleExpr>,
    errors: &'a mut Vec<StructureError>,
    edges: Vec<Edge>,
}

impl<'a> Checker<'a> {
    fn new(schema: &'a Schema, errors: &'a mut Vec<StructureError>) -> Self {
        Self {
            schema,
            shape_labels: FastMap::default(),
            triple_exprs: FastMap::default(),
            errors,
            edges: Vec::new(),
        }
    }

    fn run(mut self) {
        self.collect_labels();
        self.collect_edges_and_check_refs();
        self.check_reference_cycles();
        self.check_negation_requirement();
    }

    // ── labels ──────────────────────────────────────────────────────────────

    fn collect_labels(&mut self) {
        for (index, decl) in self.schema.shapes.iter().enumerate() {
            if self.shape_labels.insert(decl.id.as_str(), index).is_some() {
                self.errors
                    .push(StructureError::DuplicateShapeLabel(decl.id.clone()));
            }
        }
        let mut triple_labels: Vec<(&'a str, &'a TripleExpr)> = Vec::new();
        for decl in &self.schema.shapes {
            collect_triple_labels_shape_expr(&decl.expr, &mut triple_labels);
        }
        if let Some(start) = &self.schema.start {
            collect_triple_labels_shape_expr(start, &mut triple_labels);
        }
        for (label, expr) in triple_labels {
            if self.triple_exprs.insert(label, expr).is_some() {
                self.errors
                    .push(StructureError::DuplicateTripleExprLabel(label.to_owned()));
            }
        }
        for label in self.triple_exprs.keys() {
            if self.shape_labels.contains_key(label) {
                self.errors
                    .push(StructureError::LabelCollision((*label).to_owned()));
            }
        }
    }

    // ── dependency edges + dangling references ──────────────────────────────

    fn collect_edges_and_check_refs(&mut self) {
        let mut dangling_shape: Vec<String> = Vec::new();
        let mut dangling_triple: Vec<String> = Vec::new();
        for (index, decl) in self.schema.shapes.iter().enumerate() {
            let mut walker = Walker {
                shape_labels: &self.shape_labels,
                triple_exprs: &self.triple_exprs,
                edges: &mut self.edges,
                dangling_shape: &mut dangling_shape,
                dangling_triple: &mut dangling_triple,
                from: Some(index),
                include_stack: Vec::new(),
            };
            walker.shape_expr(&decl.expr, false, true);
        }
        if let Some(start) = &self.schema.start {
            let mut walker = Walker {
                shape_labels: &self.shape_labels,
                triple_exprs: &self.triple_exprs,
                edges: &mut self.edges,
                dangling_shape: &mut dangling_shape,
                dangling_triple: &mut dangling_triple,
                from: None,
                include_stack: Vec::new(),
            };
            walker.shape_expr(start, false, true);
        }
        dangling_shape.sort();
        dangling_shape.dedup();
        dangling_triple.sort();
        dangling_triple.dedup();
        self.errors.extend(
            dangling_shape
                .into_iter()
                .map(StructureError::DanglingShapeRef),
        );
        self.errors.extend(
            dangling_triple
                .into_iter()
                .map(StructureError::DanglingTripleExprRef),
        );
    }

    // ── reference-only cycles ────────────────────────────────────────────────

    fn check_reference_cycles(&mut self) {
        let n = self.schema.shapes.len();
        let mut adjacency = vec![Vec::new(); n];
        for edge in self.edges.iter().filter(|e| e.ref_only) {
            adjacency[edge.from].push(edge.to);
        }
        let components = tarjan_scc(&adjacency);
        let mut flagged: FastSet<usize> = FastSet::default();
        for component in &components {
            if component.len() > 1 {
                flagged.extend(component.iter().copied());
            }
        }
        for edge in self.edges.iter().filter(|e| e.ref_only) {
            if edge.from == edge.to {
                flagged.insert(edge.from);
            }
        }
        let mut labels: Vec<&str> = flagged
            .into_iter()
            .map(|i| self.schema.shapes[i].id.as_str())
            .collect();
        labels.sort_unstable();
        self.errors.extend(
            labels
                .into_iter()
                .map(|l| StructureError::ReferenceCycle(l.to_owned())),
        );
    }

    // ── negation requirement ─────────────────────────────────────────────────

    fn check_negation_requirement(&mut self) {
        let n = self.schema.shapes.len();
        let mut adjacency = vec![Vec::new(); n];
        for edge in &self.edges {
            adjacency[edge.from].push(edge.to);
        }
        let components = tarjan_scc(&adjacency);
        let mut component_of = vec![0usize; n];
        for (id, component) in components.iter().enumerate() {
            for &node in component {
                component_of[node] = id;
            }
        }
        let mut labels: Vec<&str> = Vec::new();
        for edge in &self.edges {
            if edge.negated && component_of[edge.from] == component_of[edge.to] {
                // A self-loop is trivially in its own SCC; a cross-node edge is
                // cyclic only when both ends share a non-trivial SCC.
                let same_node = edge.from == edge.to;
                let in_cycle = same_node || components[component_of[edge.from]].len() > 1;
                if in_cycle {
                    labels.push(self.schema.shapes[edge.to].id.as_str());
                }
            }
        }
        labels.sort_unstable();
        labels.dedup();
        self.errors.extend(
            labels
                .into_iter()
                .map(|l| StructureError::NegatedCycle(l.to_owned())),
        );
    }
}

/// Collect `$label` declarations under one shape expression. Crate-visible:
/// the validator reuses it to build its inclusion table.
pub(crate) fn collect_triple_labels_shape_expr<'a>(
    expr: &'a ShapeExpr,
    out: &mut Vec<(&'a str, &'a TripleExpr)>,
) {
    for node in ExprRef::Shape(expr).walk() {
        let ExprRef::Triple(expr) = node else {
            continue;
        };
        let id = match expr {
            TripleExpr::EachOf(group) | TripleExpr::OneOf(group) => &group.id,
            TripleExpr::TripleConstraint(constraint) => &constraint.id,
            TripleExpr::Ref(_) => continue,
        };
        if let Some(id) = id {
            out.push((id.as_str(), expr));
        }
    }
}

/// Walks one declaration, recording dependency edges and dangling references.
struct Walker<'a, 'b> {
    shape_labels: &'b FastMap<&'a str, usize>,
    triple_exprs: &'b FastMap<&'a str, &'a TripleExpr>,
    edges: &'b mut Vec<Edge>,
    dangling_shape: &'b mut Vec<String>,
    dangling_triple: &'b mut Vec<String>,
    /// The declaration index edges originate from (`None` for `start`).
    from: Option<usize>,
    /// Inclusion labels on the walk stack (guards include cycles).
    include_stack: Vec<&'a str>,
}

/// Explicit traversal continuations retain the same branch-local inclusion
/// guard and polarity as the recursive call stack did.
enum Frame<'a> {
    Shape(&'a ShapeExpr, bool, bool),
    Triple(&'a TripleExpr, &'a Shape, bool),
    LeaveInclude,
}

impl<'a> Walker<'a, '_> {
    /// `negated`: under an odd number of `NOT`s / EXTRA-covered constraints.
    /// `ref_only`: no triple constraint crossed yet.
    fn shape_expr(&mut self, expr: &'a ShapeExpr, negated: bool, ref_only: bool) {
        let mut pending = WorkList::<_, 16>::with(Frame::Shape(expr, negated, ref_only));
        while let Some(frame) = pending.pop() {
            match frame {
                Frame::Shape(expr, negated, ref_only) => match expr {
                    ShapeExpr::And(parts) | ShapeExpr::Or(parts) => {
                        pending.extend(
                            parts
                                .iter()
                                .rev()
                                .map(|part| Frame::Shape(part, negated, ref_only)),
                        );
                    }
                    ShapeExpr::Not(inner) => {
                        pending.push(Frame::Shape(inner, !negated, ref_only));
                    }
                    ShapeExpr::Ref(label) => match self.shape_labels.get(label.as_str()) {
                        Some(&to) => {
                            if let Some(from) = self.from {
                                self.edges.push(Edge {
                                    from,
                                    to,
                                    negated,
                                    ref_only,
                                });
                            }
                        }
                        None => self.dangling_shape.push(label.clone()),
                    },
                    ShapeExpr::Shape(shape) => {
                        if let Some(expr) = &shape.expression {
                            pending.push(Frame::Triple(expr, shape, negated));
                        }
                    }
                    ShapeExpr::Node(_) | ShapeExpr::External => {}
                },
                Frame::Triple(expr, enclosing, negated) => match expr {
                    TripleExpr::EachOf(group) | TripleExpr::OneOf(group) => {
                        pending.extend(
                            group
                                .expressions
                                .iter()
                                .rev()
                                .map(|member| Frame::Triple(member, enclosing, negated)),
                        );
                    }
                    TripleExpr::TripleConstraint(tc) => {
                        if let Some(ve) = &tc.value_expr {
                            // EXTRA-covered forward constraints reverse polarity
                            // (spec §5.7); inverse constraints do not.
                            let extra_negates = tc.inverse != Some(true)
                                && enclosing.extra.iter().any(|p| p == &tc.predicate);
                            pending.push(Frame::Shape(ve, negated ^ extra_negates, false));
                        }
                    }
                    TripleExpr::Ref(label) => match self.triple_exprs.get(label.as_str()) {
                        Some(&target) => {
                            if !self.include_stack.contains(&label.as_str()) {
                                self.include_stack.push(label.as_str());
                                pending.push(Frame::LeaveInclude);
                                pending.push(Frame::Triple(target, enclosing, negated));
                            }
                        }
                        None => self.dangling_triple.push(label.clone()),
                    },
                },
                Frame::LeaveInclude => {
                    self.include_stack.pop();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_syntax_walk_preserves_nested_label_preorder() {
        let schema = crate::parse_shexc(
            "PREFIX ex: <http://example.org/>\n\
             ex:S { $ex:Group ($ex:First ex:p { $ex:Nested ex:q . }; $ex:Last ex:r .) }",
            None,
        )
        .unwrap();
        let mut labels = Vec::new();
        collect_triple_labels_shape_expr(&schema.shapes[0].expr, &mut labels);
        assert_eq!(
            labels.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            ["Group", "First", "Nested", "Last"].map(|local| format!("http://example.org/{local}"))
        );
    }

    #[test]
    fn tarjan_finds_reference_cycle_over_shape_indices() {
        // The shared SCC authority, exercised in the shape-index space this
        // module builds: shapes 0 → 1 → 2 → 0 are one reference cycle, shape 3
        // depends on nothing. The algorithm's own battery lives with the
        // implementation in `purrdf_core::graph`.
        let adjacency = vec![vec![1], vec![2], vec![0], vec![]];
        let mut components = tarjan_scc(&adjacency);
        for c in &mut components {
            c.sort_unstable();
        }
        components.sort();
        assert_eq!(components, vec![vec![0, 1, 2], vec![3]]);
    }
}
