// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The targets that are EVALUATED rather than looked up: explicit shape targets
//! (`sh:shape` in the data graph), where targets (`sh:targetWhere`) and
//! node-expression node targets (a structured `sh:targetNode`).
//!
//! The Core targets keyed by a class or a predicate become membership indexes
//! (see `crate::engine`), because the question "is this node in the target?" is
//! one pattern lookup. None of the three here is: each is a fact about the data
//! graph as a whole, so each is resolved to an explicit node set once per
//! validation, exactly as a SHACL-SPARQL target is.
//!
//! # Explicit shape targets
//!
//! SHACL 1.2 Core, "Explicit shape targets (sh:shape)": "If s is a shape in a
//! shapes graph and n is a node in the data graph. If n has value s for sh:shape
//! in the data graph, then n is a target for s." And from "Targets":
//! "Furthermore, sh:shape triples can declare targets in the data graph." So the
//! declaration lives in the DATA graph and names the shape; a data node naming a
//! term the shapes graph does not hold as a shape targets nothing, because the
//! rule applies only to a shape.
//!
//! # Where targets
//!
//! SHACL 1.2 Core, "Where Targets (sh:targetWhere)": "If s is a shape in a shapes
//! graph SG and s has value w for sh:targetWhere in SG then the set of nodes in a
//! data graph DG that conform to w is a target from DG for s in SG."
//!
//! "Nodes in a data graph" is RDF 1.2 Concepts' term: "The set of nodes of an RDF
//! graph is the set of subjects and objects of the asserted triples of the graph."
//! A triple term that is an OBJECT is therefore a candidate, and a term that
//! occurs only INSIDE a triple term is not.
//!
//! The spec is candid about cost — "In the worst case, an engine will need to
//! iterate over all nodes in the data graph to filter them one-by-one" — and the
//! word is WORST: a node can conform to `w` only if it satisfies each of `w`'s
//! constraints, so a constraint that can only be satisfied by nodes of a known
//! set NARROWS the candidates to that set without changing the answer. Every
//! narrowed candidate is still checked against the whole of `w`, so a narrowing
//! can only remove nodes that could not have conformed. See [`narrowing`] for the
//! constraints that narrow and the conditions under which they may. When nothing
//! narrows, the scan is over [`ShaclData::graph_nodes`], built once per validation
//! and shared by every where target.
//!
//! # Node-expression node targets
//!
//! SHACL 1.2 Core, "Node targets (sh:targetNode)": "If s is a shape in a shapes
//! graph SG and s has value expr for sh:targetNode in SG, then the output nodes of
//! evalExpr(expr, data graph, s, {}) are targets for the data graph DG as focus
//! graph." The FOCUS NODE of that evaluation is the shape `s` itself, and the
//! focus graph is the data graph; there are no variable bindings.

use ::purrdf_rdf::{IdSet, TermId};
use purrdf_lex::allocation::{Memory, Resident};

use crate::constraints::conforms_with_id_depth;
use crate::data::{GraphFilter, ShaclData, quads_for_pattern_ids, resolve_id};
use crate::data_view::ShaclRead;
use crate::engine::FocusNode;
use crate::engine::ValidationOptions;
use crate::expression::NodeExpr;
use crate::model::sh;
use crate::shapes::{Constraint, Path, Shape};
use crate::term::{NamedNode, Term};

/// How deep [`narrowing`] descends through `sh:and` / `sh:node` looking for a
/// narrowing constraint. A bound on the search, not on the answer: past it the
/// candidates are simply not narrowed further.
const MAX_NARROWING_DEPTH: u32 = 8;

/// The data-graph nodes that declare `shape` as their shape through `sh:shape`,
/// deduplicated, in first-seen order.
///
/// The 2017 Recommendation defines target declarations in the shapes graph
/// (§§2.1.3, 3.2 and 3.4). A data-side `sh:shape` triple is ordinary RDF,
/// not an explicit target.
/// Otherwise, empty when the data graph lacks either the predicate or shape —
/// the ordinary case, answered by two interner lookups.
pub(crate) fn declared_shape_targets(
    data: &ShaclData,
    shape: &Term,
    profile: crate::profile::ShaclProfile,
) -> Vec<TermId> {
    if !profile.reads_explicit_shape_targets() {
        return Vec::new();
    }
    let mut seen = IdSet::default();
    shape_target_subjects(data, shape)
        .filter(|&id| seen.insert(id))
        .collect()
}

fn shape_target_subjects<'a>(
    data: &'a ShaclData,
    shape: &Term,
) -> impl Iterator<Item = TermId> + 'a {
    let ds = data.core_view();
    ds.term_id_by_iri(sh::SHAPE)
        .zip(resolve_id(ds, shape))
        .into_iter()
        .flat_map(move |(predicate, shape)| {
            quads_for_pattern_ids(
                ds,
                None,
                Some(predicate),
                Some(shape),
                GraphFilter::AnyGraph,
            )
        })
        .map(|quad| quad.s)
}

pub(crate) fn inert_shape_target(
    data: &ShaclData,
    shape: &Term,
    profile: crate::profile::ShaclProfile,
) -> Result<Option<crate::report::InertProfileRole>, purrdf_lex::allocation::StorageError> {
    (!profile.reads_explicit_shape_targets() && shape_target_subjects(data, shape).next().is_some())
        .then(|| {
            crate::report::InertProfileRole::try_new(
                sh::SHAPE,
                shape,
                crate::report::InertRolePosition::DataTarget,
                profile,
                crate::report::InertRoleReason::NotInProfile,
            )
        })
        .transpose()
}

/// The nodes of the data graph that conform to `shape`, the value of one
/// `sh:targetWhere`, judged under the request's conformance law.
///
/// # Errors
///
/// Propagates a conformance check that hard-fails — a failure SHACL requires be
/// reported, never read as "does not conform".
pub(crate) fn where_targets(
    data: &ShaclData,
    shape: &Shape,
    targets: crate::plan::TargetBinding<'_>,
) -> Result<Vec<TermId>, crate::error::ShapesError> {
    let request = targets.binding.validation_request();
    if request.recursion.is_some() {
        return where_targets_with_plan(data, targets.where_plan(shape)?);
    }
    let model = targets.model;
    let lowered = crate::plan::lower_shapes_in_model(std::iter::once(shape), model)?;
    if let Some(owner) = model {
        owner.admit_node_expression_grammar(request.shacl_profile)?;
    }
    lowered.admit_node_expression_grammar(request.shacl_profile)?;
    let mut binding = lowered.bind(data.core_view(), lowered.classes());
    binding.set_validation_request(request);
    let mut plan = lowered.untargeted_plan(shape, 0, &binding)?;
    if let Some(owner) = model {
        plan = plan.with_origin(owner).with_model(owner);
    }
    where_targets_with_plan(data, plan)
}

fn where_targets_with_plan(
    data: &ShaclData,
    plan: crate::plan::ShapePlan<'_>,
) -> Result<Vec<TermId>, crate::error::ShapesError> {
    let request = plan.binding().validation_request();
    data.prepare_class_membership();
    // A nonconforming condition makes its owner conform, and an evaluation failure
    // must propagate even if another constraint could exclude this candidate.
    // The plan already tracks where nested conditions prevent short-circuiting.
    let narrowed = if request.shacl_profile.reads_validation_conditions() && plan.exhaustive() {
        None
    } else {
        narrowing(
            data,
            plan.shape(),
            request,
            plan.model().map(std::sync::Arc::as_ref),
            0,
        )?
    };
    let candidates: &[TermId] = match &narrowed {
        Some(ids) => ids,
        None => data.graph_nodes(),
    };
    if request.recursion.is_some() {
        return crate::constraints::fixed_point::conforming_targets(data, plan, candidates);
    }
    let mut out: Vec<TermId> = Vec::new();
    let mut resident = Resident;
    let mut memory = Memory::new(&mut resident);
    for &node in candidates {
        if conforms_with_id_depth(data, &FocusNode::Interned(node), plan, 0)? {
            memory.push(&mut out, node)?;
        }
    }
    Ok(out)
}

/// The output nodes of `evalExpr(expr, data graph, shape, {})`, the value of one
/// structured `sh:targetNode` on the shape whose node is `shape`.
///
/// # Errors
///
/// Propagates an evaluation failure: an unanswerable target is not an empty one.
pub(crate) fn node_expression_targets(
    data: &ShaclData,
    shape: &Term,
    expr: &NodeExpr,
    request: &crate::engine::ValidationRequest,
    model: Option<&std::sync::Arc<crate::shapes::ModelOwner>>,
) -> Result<Vec<Term>, crate::error::ShapesError> {
    crate::expression::eval_node_expr_in_run(data, shape, expr, request, model).map_err(|error| {
        error.context(&format!(
            "sh:targetNode node expression on shape {shape} failed: "
        ))
    })
}

/// A set of data-graph NODES that holds every node that can conform to `shape`,
/// or `None` when no constraint of `shape` bounds it (the caller then scans every
/// node).
///
/// A constraint narrows only when a node that violates it CANNOT conform to
/// `shape`. That holds when the constraint is live and its violation counts
/// against conformance: the shape (and, for a property shape, the property shape)
/// is not deactivated (by `sh:deactivated true`, or by a node expression that decides
/// it per focus node), its severity is in the run's conformance-disallow set, and
/// it carries no per-constraint reifier annotation, which could re-grade the
/// violation to a severity that does not count. Under those conditions:
///
/// * `sh:class` at node level — the focus node is its own value node, so it must
///   be a SHACL instance of one of the classes: the candidates are their
///   instances;
/// * `sh:hasValue v` at node level — the focus node must be `v`;
/// * `sh:in (…)` at node level — the focus node must be a member;
/// * a property shape on a predicate path `p` (or its inverse) with `sh:minCount`
///   at least 1 and no computed value nodes (`sh:values`, `sh:defaultValue`) —
///   the node must be a subject (object) of `p`;
/// * `sh:and` / `sh:node` — the node must conform to each operand, so any
///   operand's narrowing bounds it too.
///
/// Every set returned holds only nodes of the data graph: the `sh:hasValue` and
/// `sh:in` members are filtered by [`ShaclData::is_graph_node`], and instances and
/// subjects / objects of a predicate are nodes by construction. The smallest set
/// found is returned.
fn narrowing(
    data: &ShaclData,
    shape: &Shape,
    options: &ValidationOptions,
    model: Option<&crate::shapes::ModelOwner>,
    depth: u32,
) -> Result<Option<Vec<TermId>>, crate::PreparationRefusal> {
    if depth > MAX_NARROWING_DEPTH
        || shape.deactivated
        || !shape.deactivated_when.is_empty()
        || !options.severity_blocks_conformance(&shape.severity)
        || !shape.constraint_annotations.is_empty()
    {
        return Ok(None);
    }
    let model = shape.owner.as_deref().or(model);
    let mut best: Option<Vec<TermId>> = None;
    let mut offer = |candidate: Vec<TermId>| {
        if best
            .as_ref()
            .is_none_or(|current| candidate.len() < current.len())
        {
            best = Some(candidate);
        }
    };
    for constraint in &shape.constraints {
        match constraint {
            Constraint::Reference(target) => {
                let definition = model
                    .ok_or(crate::PreparationRefusal::UnboundReference)?
                    .definition_required(target)?;
                if let Some(ids) = narrowing(data, definition, options, model, depth + 1)? {
                    offer(ids);
                }
            }
            Constraint::Class(classes) => offer(instances_of_any(data, classes)),
            Constraint::HasValue(value) => offer(graph_nodes_among(data, std::iter::once(value))),
            Constraint::In(members) => offer(graph_nodes_among(data, members.iter())),
            Constraint::And(operands) => {
                for operand in operands {
                    if let Some(ids) = narrowing(data, operand, options, model, depth + 1)? {
                        offer(ids);
                    }
                }
            }
            Constraint::Node(operand) => {
                if let Some(ids) = narrowing(data, operand, options, model, depth + 1)? {
                    offer(ids);
                }
            }
            _ => {}
        }
    }
    for property in shape.properties_in(model) {
        if let Some(ids) = property_narrowing(data, property?, options) {
            offer(ids);
        }
    }
    Ok(best)
}

/// The narrowing one property shape offers: the subjects (objects) of its
/// predicate (inverse predicate) path when it requires at least one value. See
/// [`narrowing`] for the conditions.
fn property_narrowing(
    data: &ShaclData,
    view: crate::shapes::PropertyView<'_>,
    options: &ValidationOptions,
) -> Option<Vec<TermId>> {
    let property = view.property;
    // A computed value node (`sh:values`, `sh:defaultValue`) satisfies
    // `sh:minCount` at a focus node that is no subject of the predicate at all, so
    // the predicate's subjects no longer bound the conforming nodes.
    if view.deactivated()
        || view
            .edge
            .is_some_and(|edge| !edge.deactivated_when.is_empty())
        || !property.deactivated_when.is_empty()
        || !options.severity_blocks_conformance(view.severity())
        || !property.constraint_annotations.is_empty()
        || property.values.is_some()
        || property.default_value.is_some()
    {
        return None;
    }
    let requires_a_value = property
        .constraints
        .iter()
        .any(|constraint| matches!(constraint, Constraint::MinCount(min) if *min >= 1));
    if !requires_a_value {
        return None;
    }
    let (predicate, subject_end) = match &property.path {
        Path::Predicate(predicate) => (predicate, true),
        Path::Inverse(inner) => match inner.as_ref() {
            Path::Predicate(predicate) => (predicate, false),
            _ => return None,
        },
        _ => return None,
    };
    Some(ends_of(data, predicate, subject_end))
}

/// The distinct subjects (`subject_end`) or objects of `predicate` in the data
/// graph.
fn ends_of(data: &ShaclData, predicate: &NamedNode, subject_end: bool) -> Vec<TermId> {
    let ds = data.core_view();
    let Some(predicate) = ds.term_id_by_iri(predicate.as_str()) else {
        return Vec::new();
    };
    let mut seen = IdSet::default();
    quads_for_pattern_ids(ds, None, Some(predicate), None, GraphFilter::AnyGraph)
        .map(|quad| if subject_end { quad.s } else { quad.o })
        .filter(|node| seen.insert(*node))
        .collect()
}

/// The SHACL instances, in the data graph, of any of `classes`.
fn instances_of_any(data: &ShaclData, classes: &[NamedNode]) -> Vec<TermId> {
    let ds = data.core_view();
    let mut seen = IdSet::default();
    let mut out: Vec<TermId> = Vec::new();
    for class in classes {
        let Some(class) = ds.term_id_by_iri(class.as_str()) else {
            continue;
        };
        for instance in data.class_view().instances_of(class) {
            if seen.insert(instance) {
                out.push(instance);
            }
        }
    }
    out
}

/// Those of `terms` that are nodes of the data graph.
fn graph_nodes_among<'t>(data: &ShaclData, terms: impl Iterator<Item = &'t Term>) -> Vec<TermId> {
    let ds = data.core_view();
    let mut seen = IdSet::default();
    terms
        .filter_map(|term| resolve_id(ds, term))
        .filter(|&node| data.is_graph_node(node) && seen.insert(node))
        .collect()
}
