// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Path endpoints the enclosing join has already bound.
//!
//! A path between two variables relates every node of the active graph. When the path
//! stands in the right operand of a join, an `OPTIONAL` or a `MINUS`, the left solutions
//! are complete before it is evaluated. If all of them bind an endpoint variable, a path
//! row with any other value there is compatible with none of them: it could join nothing
//! and remove nothing. The path then needs only the rows at the nodes the left binds.
//!
//! This holds only while every row the path produces carries the variable unchanged to
//! the enclosing operator, so [`enter_bound_paths`] descends through the operators that
//! do and stops at every other. A path is recorded by the address of its expression in
//! the operand being evaluated. A path the walk does not reach, or a copy of one, has no
//! record and is evaluated over the whole graph.
//!
//! The reverse holds as well. A path with one fixed end is walked from that end whatever the
//! join has bound, so `patterns ⋈ path` walks it first and can then look the patterns up at
//! the nodes it reaches ([`fixed_end_path`], [`seeds_patterns`]).

use purrdf_core::DatasetView;
use purrdf_sparql_algebra::{
    GraphPattern, GroundTerm, PropertyPathExpression, TermPattern, TriplePattern, Variable,
};

use crate::error::EvalError;
use crate::eval::EvalCtx;
use crate::scratch::SolutionTerm;
use crate::solution::SolutionSeq;
use crate::workspace::{AdmittedVec, SharedWorkspace};

/// The distinct dataset nodes an endpoint can take, ascending.
pub(crate) type BoundNodes<I> = SharedWorkspace<AdmittedVec<I>>;

/// Which endpoint of a path a [`BoundPath`] restricts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PathEnd {
    Subject,
    Object,
}

/// The nodes one endpoint of one path can take in the operand being evaluated.
#[derive(Debug, Clone)]
pub(crate) struct BoundPath<I> {
    /// The address of the path expression. The operand outlives its frames.
    path: usize,
    end: PathEnd,
    nodes: BoundNodes<I>,
    /// Whether the operand's rows reach the result in their own order: the join runs
    /// its right operand first and keeps the order of the operand holding the path.
    ordered: bool,
}

/// Whether any record of `path` was made where the path's own row order reaches the
/// result.
pub(super) fn ordered_ends<'c, I: 'c>(
    mut frames: impl Iterator<Item = &'c BoundPath<I>>,
    path: &PropertyPathExpression,
) -> bool {
    let path = std::ptr::from_ref(path) as usize;
    frames.any(|frame| frame.path == path && frame.ordered)
}

/// The smallest recorded node set for one endpoint of `path`. Nested joins can each
/// record one, and every one of them holds.
pub(super) fn bound_nodes<'c, I: 'c>(
    frames: impl Iterator<Item = &'c BoundPath<I>>,
    path: &PropertyPathExpression,
    end: PathEnd,
) -> Option<BoundNodes<I>> {
    let path = std::ptr::from_ref(path) as usize;
    frames
        .filter(|frame| frame.path == path && frame.end == end)
        .min_by_key(|frame| frame.nodes.len())
        .map(|frame| frame.nodes.clone())
}

/// The nodes a column takes in `left`, or `None` when some solution leaves it unbound and
/// is therefore compatible with every value.
///
/// A computed term is left out: a value the dataset holds is always its dataset id, so a
/// computed one equals no node.
fn column_nodes<D: DatasetView + Sync>(
    left: &SolutionSeq<D::Id>,
    column: usize,
    ctx: &EvalCtx<'_, D>,
) -> Result<Option<BoundNodes<D::Id>>, EvalError> {
    let workspace = &ctx.growth;
    for chunk in left.rows.chunks(1024) {
        if ctx.stop_check().is_some() || chunk.iter().any(|row| row[column].is_none()) {
            return Ok(None);
        }
    }
    let mut nodes = AdmittedVec::new(workspace);
    for (index, row) in left.rows.iter().enumerate() {
        if index.is_multiple_of(1024) && ctx.stop_check().is_some() {
            return Ok(None);
        }
        if let Some(SolutionTerm::Existing(node)) = row[column]
            && nodes.last() != Some(&node)
        {
            // Leave at least half a buffer for new rows after every compaction,
            // unless all remaining rows fit. Otherwise a single duplicate could
            // make the next row sort the entire column again.
            if nodes.len() == nodes.capacity() {
                nodes.as_mut_slice().sort_unstable();
                nodes.dedup();
                if nodes.len() > nodes.capacity() / 2 {
                    nodes.reserve_total(nodes.capacity().saturating_mul(2).min(left.rows.len()))?;
                }
            }
            nodes.push(node)?;
        }
    }
    nodes.as_mut_slice().sort_unstable();
    nodes.dedup();
    // The record keeps exactly its nodes.
    let mut exact = AdmittedVec::with_capacity(nodes.len(), workspace)?;
    for &node in &nodes {
        exact.push_reserved(node);
    }
    drop(nodes);
    SharedWorkspace::new_admitted(exact, workspace).map(Some)
}

/// Live bytes a record needs beyond its nodes: its frame slot and the header of its shared
/// node array.
const RECORD_MARGIN: u64 = 4096;

/// Whether the live-byte limit leaves room to record a column of `rows` rows: the array
/// that collects its nodes, its replacement during growth or the exact copy, and
/// [`RECORD_MARGIN`]. Only the initial allocation can exceed the row count and the
/// margin covers that minimum. A record is optional: without the room, the path is
/// evaluated over the whole relation, as if no join bound it.
fn room_for_record<I>(rows: usize, workspace: &crate::WorkspaceCapability) -> bool {
    let bytes = (rows as u64).saturating_mul(3 * size_of::<I>() as u64);
    workspace
        .live_room()
        .is_none_or(|room| room >= bytes.saturating_add(RECORD_MARGIN))
}

/// Record, for every path in a direct position of `operand`, the nodes `left` binds its
/// variable endpoints to. `ordered` states that the rows of `operand` reach the result in
/// their own order. The caller owns the frame depth and drops the records with it.
///
/// Evidence reports what a query consulted, so an execution that collects it keeps the
/// whole relation.
pub(crate) fn enter_bound_paths<D: DatasetView + Sync>(
    left: &SolutionSeq<D::Id>,
    operand: &GraphPattern,
    ordered: bool,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<(), EvalError> {
    if ctx.evidence_input.is_some() || left.schema.is_empty() || !ctx.may_hold_path(operand) {
        return Ok(());
    }
    let growth = ctx.growth.clone();
    let mut storage = crate::workspace::LexicalFrame::new(&growth);
    let mut pending = purrdf_lex::walk::WorkList::<&GraphPattern, 16>::new();
    let mut memory = purrdf_lex::allocation::Memory::new(&mut storage);
    let mut next = Some(operand);
    // The columns read so far: every path that names one shares its nodes.
    let mut columns: AdmittedVec<(usize, Option<BoundNodes<D::Id>>)> = AdmittedVec::new(&growth);
    while let Some(node) = next.take().or_else(|| pending.pop()) {
        // Dropping rows must not change what a stateful expression draws for the rest. In
        // a substituted copy an `EXISTS` placeholder is judged by the body it stands for.
        let pure = match node {
            GraphPattern::LeftJoin {
                expression: Some(expression),
                ..
            }
            | GraphPattern::Filter {
                expr: expression, ..
            }
            | GraphPattern::Extend { expression, .. } => {
                ctx.expression_is_parallel_safe_admitted(expression)?
            }
            _ => true,
        };
        let children: &[&GraphPattern] = match node {
            GraphPattern::Path {
                subject: TermPattern::Variable(subject),
                path,
                object: TermPattern::Variable(object),
            } => {
                for (variable, end) in [(subject, PathEnd::Subject), (object, PathEnd::Object)] {
                    let Some(column) = left.schema.index_of(variable) else {
                        continue;
                    };
                    let known = columns.iter().find(|(read, _)| *read == column);
                    let nodes = if let Some((_, nodes)) = known {
                        nodes.clone()
                    } else {
                        let nodes = if room_for_record::<D::Id>(left.rows.len(), &growth) {
                            column_nodes(left, column, ctx)?
                        } else {
                            None
                        };
                        columns.push((column, nodes.clone()))?;
                        nodes
                    };
                    if let Some(nodes) = nodes {
                        ctx.endpoint_frames.push_path(
                            BoundPath {
                                path: std::ptr::from_ref(path) as usize,
                                end,
                                nodes,
                                ordered,
                            },
                            &growth,
                        )?;
                    }
                }
                &[]
            }
            GraphPattern::Join { left, right } => &[&**right, &**left],
            GraphPattern::Graph { inner, .. } => &[&**inner],
            GraphPattern::Minus { left, .. } => &[&**left],
            GraphPattern::LeftJoin { left, .. } if pure => &[&**left],
            GraphPattern::Filter { inner, .. } | GraphPattern::Extend { inner, .. } if pure => {
                &[&**inner]
            }
            GraphPattern::Union { arms } => {
                for arm in arms {
                    pending
                        .try_push_admitted(arm, &mut memory)
                        .map_err(|error| {
                            memory
                                .admission_mut()
                                .storage_error(error, "bound path census")
                        })?;
                }
                &[]
            }
            // Any other operator re-scopes, re-selects or absorbs the rows below it, or
            // holds no path.
            _ => &[],
        };
        for child in children {
            pending
                .try_push_admitted(child, &mut memory)
                .map_err(|error| {
                    memory
                        .admission_mut()
                        .storage_error(error, "bound path census")
                })?;
        }
    }
    pending.release_admitted(&mut memory).map_err(|error| {
        memory
            .admission_mut()
            .storage_error(error, "bound path census")
    })
}

/// Whether `path ⋈ right` should evaluate its right operand first: `right` is an inline
/// table that binds an endpoint of a path between two variables. Correlated substitution
/// writes this shape for every outer row.
///
/// The join still runs as written, in the row order of the path. An inline table of
/// several objects would reorder the derivations of a repetition-free path, so the object
/// qualifies only for a single row. Evaluating the table first holds it while the path is
/// evaluated. An execution that admits no holdings that save work
/// ([`crate::WorkspaceCapability::admits_extra_holdings`]) evaluates the table first only
/// for a single row over one predicate step, whose holdings are that row and the path's
/// own pairs; otherwise the join keeps its operand order.
pub(crate) fn binds_left_path<D: DatasetView + Sync>(
    left: &GraphPattern,
    right: &GraphPattern,
    ctx: &EvalCtx<'_, D>,
) -> bool {
    let (
        GraphPattern::Path {
            subject: TermPattern::Variable(subject),
            object: TermPattern::Variable(object),
            path,
        },
        GraphPattern::Values {
            variables,
            bindings,
        },
    ) = (left, right)
    else {
        return false;
    };
    let binds = |endpoint: &Variable| {
        variables
            .iter()
            .position(|variable| variable == endpoint)
            .is_some_and(|column| {
                // A row of another width is the table's to refuse.
                bindings
                    .iter()
                    .all(|row| row.get(column).is_some_and(Option::is_some))
            })
    };
    let single_row = bindings.len() == 1;
    let reverses = binds(subject) || single_row && binds(object);
    ctx.evidence_input.is_none()
        && reverses
        && (ctx.growth.admits_extra_holdings() || single_row && is_one_predicate_step(path))
}

/// Whether `path` is one predicate, in either direction, alone or under `*`, `+` or `?`.
fn is_one_predicate_step(path: &PropertyPathExpression) -> bool {
    fn forward(mut path: &PropertyPathExpression) -> &PropertyPathExpression {
        while let PropertyPathExpression::Reverse(inner) = path {
            path = inner;
        }
        path
    }
    let step = match forward(path) {
        PropertyPathExpression::ZeroOrMore(inner)
        | PropertyPathExpression::OneOrMore(inner)
        | PropertyPathExpression::ZeroOrOne(inner) => forward(inner),
        path => path,
    };
    matches!(step, PropertyPathExpression::NamedNode(_))
}

/// The operand order [`fixed_end_path`] found for `patterns ⋈ path`.
#[derive(Clone, Copy)]
pub(crate) struct FixedEndPath<'p> {
    /// The basic graph pattern to look up at the nodes of the path.
    pub(crate) block: &'p GraphPattern,
    /// The triple patterns of `block`.
    pub(crate) patterns: &'p [TriplePattern],
    /// The variable at the open end of the path, which the patterns hold.
    pub(crate) variable: &'p Variable,
}

/// A leaf, alone or joined with a table of one complete row.
struct RestoredLeaf<'p> {
    leaf: &'p GraphPattern,
    /// The columns of the table and their terms.
    columns: &'p [Variable],
    row: &'p [Option<GroundTerm>],
    /// What a projection around the join keeps. Without one, every column is visible.
    kept: Option<&'p [Variable]>,
}

impl<'p> RestoredLeaf<'p> {
    /// `pattern` in one of the forms pre-binding writes: `leaf`, `leaf ⋈ table`, or a
    /// projection of that join. A projection without a table is the author's own scope.
    fn of(pattern: &'p GraphPattern) -> Option<Self> {
        let (joined, kept) = match pattern {
            GraphPattern::Project { inner, variables }
                if matches!(**inner, GraphPattern::Join { .. }) =>
            {
                (&**inner, Some(variables.as_slice()))
            }
            pattern => (pattern, None),
        };
        let GraphPattern::Join { left, right } = joined else {
            return Some(Self {
                leaf: joined,
                columns: &[],
                row: &[],
                kept,
            });
        };
        let GraphPattern::Values {
            variables,
            bindings,
        } = &**right
        else {
            return None;
        };
        let [row] = bindings.as_slice() else {
            return None;
        };
        (row.len() == variables.len() && row.iter().all(Option::is_some)).then_some(Self {
            leaf: left,
            columns: variables,
            row,
            kept,
        })
    }

    fn shows(&self, variable: &Variable) -> bool {
        self.kept.is_none_or(|kept| kept.contains(variable))
    }

    /// Whether every row of `other` already holds what the table adds to the rows of the
    /// leaf, so that the leaf alone can take the place of `self` in a join with `other`.
    fn adds_nothing_to(
        &self,
        other: &Self,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<bool, EvalError> {
        let carried = self.columns.iter().zip(self.row).all(|(column, term)| {
            !self.shows(column)
                || other.shows(column)
                    && other
                        .columns
                        .iter()
                        .zip(other.row)
                        .any(|entry| entry == (column, term))
        });
        if !carried || self.kept.is_none() {
            return Ok(carried);
        }
        // The projection hides no column of the leaf, and no hidden column of the table
        // restricts the leaf.
        let schema = crate::eval::syntactic_schema_admitted(self.leaf, workspace)?;
        Ok(schema.vars().iter().all(|variable| self.shows(variable)))
    }
}

/// The triple patterns and the shared variable of `patterns ⋈ path`, where the path has one
/// fixed end and the patterns hold the variable at the other.
///
/// The parser joins the paths of a block after its triple patterns, wherever they were
/// written. In `ex:part ex:partOf+ ?x . ?x ex:mass ?m` the patterns alone read every mass of
/// the graph. The walk from the fixed end takes the same work in either order, so it can run
/// first, and its nodes then show whether to look the patterns up there
/// ([`seeds_patterns`]).
///
/// Pre-binding writes the value of `$this` into the path and into the patterns, and joins
/// each of them with a table of one row that restores the column. In an `EXISTS` body it
/// hides the column again with a projection. The table beside the patterns adds nothing
/// where the one beside the path binds the same columns to the same terms, or where its
/// columns are hidden, so the patterns can be looked up without it. With any other table
/// the operands keep their order.
///
/// An inline table of one term beside the path fixes its start as well: correlated
/// substitution writes this shape for every outer row. A table does not fix the end here,
/// because the walk to a tabled end runs forward from the starts the patterns bind, and
/// those can be far fewer than the nodes that lead to it.
///
/// Evidence reports what a query consulted, so an execution that collects it keeps the
/// operand order. So does one with a live-byte limit
/// ([`crate::WorkspaceCapability::admits_extra_holdings`]): the nodes are held while the
/// patterns are evaluated.
pub(crate) fn fixed_end_path<'p, D: DatasetView + Sync>(
    left: &'p GraphPattern,
    right: &'p GraphPattern,
    ctx: &EvalCtx<'_, D>,
) -> Result<Option<FixedEndPath<'p>>, EvalError> {
    // The cheap tests come first: every join of a query passes here.
    let Some(path) = RestoredLeaf::of(right) else {
        return Ok(None);
    };
    let GraphPattern::Path {
        subject, object, ..
    } = path.leaf
    else {
        return Ok(None);
    };
    let Some(block) = RestoredLeaf::of(left) else {
        return Ok(None);
    };
    let GraphPattern::Bgp { patterns } = block.leaf else {
        return Ok(None);
    };
    let tabled = |variable: &Variable| path.columns.contains(variable);
    let ground =
        |end: &TermPattern| matches!(end, TermPattern::NamedNode(_) | TermPattern::Literal(_));
    let variable = match (subject, object) {
        (TermPattern::Variable(subject), TermPattern::Variable(object)) if subject == object => {
            return Ok(None);
        }
        (TermPattern::Variable(start), TermPattern::Variable(variable)) if tabled(start) => {
            variable
        }
        (start, TermPattern::Variable(variable)) if ground(start) => variable,
        (TermPattern::Variable(variable), end) if ground(end) => variable,
        _ => return Ok(None),
    };
    let applies = !tabled(variable)
        && path.shows(variable)
        && ctx.evidence_input.is_none()
        && ctx.growth.admits_extra_holdings()
        && crate::bgp::holds_variable(patterns, variable)
        && block.adds_nothing_to(&path, &ctx.growth)?;
    Ok(applies.then_some(FixedEndPath {
        block: block.leaf,
        patterns,
        variable,
    }))
}

/// Whether `patterns ⋈ path` should look its triple patterns up at the `nodes` rows of the
/// completed path. Otherwise the patterns are evaluated on their own and joined in the
/// operand order.
///
/// Evaluated on their own, the patterns that lead to the shared variable read at least the
/// rows of the most selective one of them. With no more nodes than that, one lookup for each
/// node reads less. A selective pattern keeps its place in front of a path that reaches many
/// nodes.
pub(crate) fn seeds_patterns<D: DatasetView + Sync>(
    nodes: usize,
    path: &FixedEndPath<'_>,
    ctx: &EvalCtx<'_, D>,
) -> Result<bool, EvalError> {
    Ok(nodes <= 1
        || nodes as u64 <= crate::bgp::least_connected_read(path.patterns, path.variable, ctx)?)
}
