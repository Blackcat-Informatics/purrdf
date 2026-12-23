// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Derive ordered solution columns without opening an operand.

use purrdf_sparql_algebra::{
    Chain, GraphPattern, NamedNodePattern, TermPattern, TriplePattern, Variable,
};

use crate::solution::{SchemaBuilder, SharedSchema};
use crate::{AdmittedVec, EvalError, WorkspaceCapability};

/// An empty or stopped pattern still needs a header. A streaming UNION
/// needs the actual row width before spending the first cell.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Layout {
    Syntactic,
    Fixed,
}

/// Keep the first occurrence of each column, including those an outer
/// projection hides. A projected subquery fixes its layout even over
/// a dynamic SERVICE.
pub(super) fn union_columns(
    arms: &Chain<GraphPattern>,
    require_fixed: bool,
    workspace: &WorkspaceCapability,
) -> Result<Option<SchemaBuilder>, EvalError> {
    let layout = if require_fixed {
        Layout::Fixed
    } else {
        Layout::Syntactic
    };
    columns(arms, layout, workspace)
}

/// Derive the header without spending a stopped budget or running a
/// side effect in a branch known to be empty.
pub(crate) fn syntactic_schema(pattern: &GraphPattern) -> SharedSchema {
    syntactic_schema_admitted(pattern, &WorkspaceCapability::default())
        .expect("resident syntactic schema allocation")
}

pub(crate) fn syntactic_schema_admitted(
    pattern: &GraphPattern,
    workspace: &WorkspaceCapability,
) -> Result<SharedSchema, EvalError> {
    columns(std::slice::from_ref(pattern), Layout::Syntactic, workspace)?
        .expect("only a fixed-width request can depend on runtime columns")
        .finish()?
        .shared_admitted(workspace)
}

#[derive(Clone, Copy)]
enum Visibility {
    All,
    Distinguished,
}

impl Visibility {
    fn include(self, variable: &Variable) -> bool {
        matches!(self, Self::All) || !crate::blank_scope::is_joined_blank(variable)
    }
}

/// Each pending sibling keeps the visibility of its parent. DISTINCT and
/// REDUCED remove shared blanks only from their own descendants. Append
/// each surviving column at its first occurrence in evaluation order.
enum Step<'a> {
    Pattern(&'a GraphPattern),
    Arms(&'a [GraphPattern]),
    Column(&'a Variable),
}

fn columns(
    roots: &[GraphPattern],
    layout: Layout,
    workspace: &WorkspaceCapability,
) -> Result<Option<SchemaBuilder>, EvalError> {
    let mut schema = SchemaBuilder::new(workspace);
    let mut pending = AdmittedVec::new(workspace);
    let mut positions = AdmittedVec::new(workspace);
    for root in roots {
        let mut current = Some((Step::Pattern(root), Visibility::All));
        while let Some((step, visibility)) = current.take().or_else(|| pending.pop()) {
            let mut add = |variable: &Variable| -> Result<(), EvalError> {
                if visibility.include(variable) {
                    schema.push(variable.clone())?;
                }
                Ok(())
            };
            let pattern = match step {
                Step::Pattern(pattern) => pattern,
                Step::Column(variable) => {
                    add(variable)?;
                    continue;
                }
                Step::Arms(arms) => {
                    let Some((first, rest)) = arms.split_first() else {
                        continue;
                    };
                    if !rest.is_empty() {
                        pending.push((Step::Arms(rest), visibility))?;
                    }
                    first
                }
            };
            let inner = match pattern {
                GraphPattern::Join { left, right }
                | GraphPattern::LeftJoin { left, right, .. }
                | GraphPattern::Lateral { left, right }
                | GraphPattern::Apply { left, right, .. } => {
                    // Most correlated right operands need a driver row to
                    // discover their columns. A lateral property function
                    // compiles its columns even for an empty driver.
                    if layout == Layout::Fixed
                        && (matches!(pattern, GraphPattern::Apply { .. })
                            || matches!(pattern, GraphPattern::Lateral { .. })
                                && !matches!(right.as_ref(), GraphPattern::PropertyFunction(_)))
                    {
                        return Ok(None);
                    }
                    pending.push((Step::Pattern(right), visibility))?;
                    left
                }
                GraphPattern::Union { arms } => {
                    current = Some((Step::Arms(arms), visibility));
                    continue;
                }
                GraphPattern::Service { inner, .. } => {
                    if layout == Layout::Fixed {
                        return Ok(None);
                    }
                    inner
                }
                GraphPattern::Distinct { inner } | GraphPattern::Reduced { inner } => {
                    current = Some((Step::Pattern(inner), Visibility::Distinguished));
                    continue;
                }
                GraphPattern::Minus { left: inner, .. }
                | GraphPattern::Filter { inner, .. }
                | GraphPattern::OrderBy { inner, .. }
                | GraphPattern::Slice { inner, .. } => inner,
                GraphPattern::Graph { name, inner } => {
                    if let NamedNodePattern::Variable(variable) = name {
                        pending.push((Step::Column(variable), visibility))?;
                    }
                    inner
                }
                GraphPattern::Extend {
                    inner, variable, ..
                } => {
                    pending.push((Step::Column(variable), visibility))?;
                    inner
                }
                GraphPattern::Unfold {
                    inner,
                    element,
                    companion,
                    ..
                } => {
                    if let Some(companion) = companion {
                        pending.push((Step::Column(companion), visibility))?;
                    }
                    pending.push((Step::Column(element), visibility))?;
                    inner
                }
                GraphPattern::Project { variables, .. }
                | GraphPattern::Values { variables, .. } => {
                    for variable in variables {
                        add(variable)?;
                    }
                    continue;
                }
                GraphPattern::ProjectStar { variables, .. } => {
                    for variable in variables {
                        add(variable)?;
                    }
                    continue;
                }
                GraphPattern::Group {
                    variables,
                    aggregates,
                    ..
                } => {
                    for variable in variables {
                        add(variable)?;
                    }
                    for (variable, _) in aggregates {
                        add(variable)?;
                    }
                    continue;
                }
                GraphPattern::Bgp { patterns } => {
                    for triple in patterns {
                        push_triple(triple, &mut positions)?;
                        visit_positions(&mut positions, &mut add)?;
                    }
                    continue;
                }
                GraphPattern::Path {
                    subject, object, ..
                } => {
                    positions.push(Position::Term(object))?;
                    positions.push(Position::Term(subject))?;
                    visit_positions(&mut positions, &mut add)?;
                    continue;
                }
                GraphPattern::PropertyFunction(call) => {
                    for term in call.subject_args.iter().chain(&call.object_args) {
                        positions.push(Position::Term(term))?;
                        visit_positions(&mut positions, &mut add)?;
                    }
                    continue;
                }
            };
            current = Some((Step::Pattern(inner), visibility));
        }
    }
    Ok(Some(schema))
}

/// Schema order is subject, predicate, object at every quoted depth.
/// The general occurrence visitor visits a quoted predicate first.
enum Position<'a> {
    Term(&'a TermPattern),
    Predicate(&'a NamedNodePattern),
}

fn push_triple<'a>(
    triple: &'a TriplePattern,
    pending: &mut AdmittedVec<Position<'a>>,
) -> Result<(), EvalError> {
    pending.push(Position::Term(&triple.object))?;
    pending.push(Position::Predicate(&triple.predicate))?;
    pending.push(Position::Term(&triple.subject))
}

fn visit_positions(
    pending: &mut AdmittedVec<Position<'_>>,
    add: &mut impl FnMut(&Variable) -> Result<(), EvalError>,
) -> Result<(), EvalError> {
    while let Some(position) = pending.pop() {
        match position {
            Position::Term(TermPattern::Variable(variable))
            | Position::Predicate(NamedNodePattern::Variable(variable)) => add(variable)?,
            Position::Term(TermPattern::Triple(triple)) => push_triple(triple, pending)?,
            Position::Term(
                TermPattern::NamedNode(_) | TermPattern::BlankNode(_) | TermPattern::Literal(_),
            )
            | Position::Predicate(NamedNodePattern::NamedNode(_)) => {}
        }
    }
    Ok(())
}
