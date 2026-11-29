// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The SHACL validation plan: the binding-time staging of a shapes graph.
//!
//! Validation has three binding times, and every derivation belongs to exactly
//! one of them. Naming them is the whole point of this module, because the defect
//! it replaces was a derivation running at the WRONG one — shape-constant work
//! repeated once per focus node, which is asymptotically correct and quietly costs
//! what the incremental change path exists to avoid.
//!
//! | Stage | Depends on | Holds |
//! |-------|------------|-------|
//! | **0** | the shapes graph alone | structure, the class analysis, and every shape-constant derivation |
//! | **1** | stage 0 × one dataset | [`TermId`] resolution, class membership, target indexes |
//! | **2** | × one focus node | the only work that may look at a focus node |
//!
//! * Stage 0 is [`LoweredShapes`]: ONE total walk over `Constraint`, `Path` and
//!   `NodeExpr` that both collects the class references (the [`ClassCatalog`]) and
//!   lowers every constraint into a [`LoweredConstraint`]. It is derived once per
//!   shapes graph and memoized, so a preparation restored from a prepared product
//!   pays for it exactly once — on its first bind — rather than never (which would
//!   leave its constraints silently unable to constrain) or on every restore.
//! * Stage 1 is [`DatasetBinding`]: the flat row of dataset identities the stage-0
//!   walk asked for, resolved once per bind. Every slot is an ARRAY INDEX the
//!   lowering recorded, never a dictionary lookup repeated per focus node.
//! * Stage 2 is the evaluator in [`crate::constraints`], which receives a
//!   [`ShapePlan`] and may not resolve anything the plan does not already hold.
//!
//! # The two negative answers
//!
//! A term the plan names but this DATA GRAPH does not intern is entirely ordinary:
//! a shapes graph may name an IRI the data never mentions, and the right answer is
//! "nothing can match", not a refusal. That is `None` in a
//! [`DatasetBinding`] slot and it stays soft forever.
//!
//! A term the EVALUATOR asks about that the LOWERING never recorded is the other
//! condition entirely: the walk failed to reach something the evaluator went on to
//! need, which is a defect in this crate rather than in a caller's data. Those are
//! `Err`, never a panic — a panic aborts across the PyO3 and C ABI boundaries where
//! no host has a frame to catch it.

use std::num::NonZeroU32;
use std::sync::{Arc, OnceLock};

use ::purrdf_rdf::{FastMap, FastSet, IdSet, TermId};

use crate::data::{ShaclData, resolve_id};
use crate::data_view::ShaclRead;
use crate::error::PreparationRefusal;
use crate::expression::{FnCall, NodeExpr, ShapeArg};
use crate::footprint::{Footprint, FootprintWalk, applies_to_current_node};
use crate::report::ConformanceDisallows;
use crate::shapes::{
    AnnotatedConstraint, ClosedMode, ComponentValidator, Constraint, ConstraintAnnotation,
    NodeKindValue, Path, PropertyShape, Shape, Target,
};

/// Live original domain and declaration identities; never serialized.
type FunctionKey = (usize, usize);
use crate::term::{NamedNode, Term};
use crate::unique_values::{UniqueGroups, UniqueSpec};

type LoweringResult<T> = Result<T, PreparationRefusal>;

/// Admit every recursive lowering frame before entering its computation.
fn admit_lowering() -> LoweringResult<()> {
    purrdf_stack::check_margin()
        .map_err(|cause| PreparationRefusal::stack_guard("SHACL plan lowering", cause))
}

/// Infallible footprint callbacks latch refusal in the same native walk scope.
fn scoped_lowering<T>(body: impl FnOnce() -> LoweringResult<T>) -> LoweringResult<T> {
    purrdf_stack::walk_with_cause(body)
        .map_err(|refusal| PreparationRefusal::stack_guard(refusal.construct, refusal.cause))?
}

// ── Slots ───────────────────────────────────────────────────────────────────────

/// The position of one term's dataset identity in a [`DatasetBinding`]'s row.
///
/// An index, not a key. The whole reason the lowering exists is that resolving a
/// shape constant is stage-1 work, so the evaluator must never hold anything it
/// could look a constant UP by.
pub(crate) type TermSlot = u32;

/// The position of one id SET in a [`DatasetBinding`]'s set row.
type SetSlot = u32;

/// The lowering of one `sh:closed sh:ByTypes` constraint.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LoweredByTypes {
    /// The slot of `rdf:type`, whose quads name the value node's types.
    rdf_type: TermSlot,
    /// The position of the shapes graph's type index in
    /// [`LoweredShapes::closed_types`].
    index: u32,
}

/// The lowering of one `sh:class` value (SHACL 1.2 Core §4.1.1).
///
/// Two forms, because the overwhelmingly common value names ONE class and must
/// cost what it cost before lists were admitted: a term slot resolves at bind to
/// an `Option<TermId>` in the binding's existing term row, where a set slot
/// builds one hash set per binding. A SHACL list of two or more classes takes the
/// set; a one-member list means exactly what the single IRI means and takes the
/// term slot.
#[derive(Debug, Clone, Copy)]
pub(crate) enum LoweredClasses {
    /// One class: the slot of its dataset identity.
    One(TermSlot),
    /// Two or more classes, any of which a value node may be an instance of: the
    /// slot of their identity set.
    AnyOf(SetSlot),
}

/// A [`crate::shapes::ClosedTypeIndex`], lowered: each type's slot, and the
/// [`LoweredShapes::terms`] range its collected properties occupy.
#[derive(Debug)]
struct LoweredTypeIndex {
    entries: Box<[(TermSlot, std::ops::Range<u32>)]>,
}

/// The position of one `sh:uniqueValuesFor` constraint's [`UniqueSpec`] in a
/// lowering, and of its grouping in a [`DatasetBinding`].
pub(crate) type UniqueSlot = u32;

// ── The class catalog ───────────────────────────────────────────────────────────

/// Dataset-independent class references from the complete, cycle-aware shape walk.
/// Dataset bindings retain only resolved IDs; class names are owned here once.
#[derive(Debug)]
pub(crate) struct ClassCatalog {
    indices: FastMap<NamedNode, usize>,
}

impl ClassCatalog {
    /// Every planned class with the position its resolved [`TermId`] occupies in a
    /// [`DatasetBinding`]'s class row, in unspecified order.
    ///
    /// `pub(crate)` for the prepared-product codec, which both WRITES these pairs
    /// into the artifact (`crate::product::ast`) and digests them into the
    /// product's identity (`crate::product::identity::class_catalog_digest`), so a
    /// restore can prove the body it carried is the analysis the identity pinned.
    /// The order is the backing map's and is therefore NOT a fact about the
    /// catalog — every consumer sorts.
    pub(crate) fn entries(&self) -> impl Iterator<Item = (&NamedNode, usize)> {
        self.indices
            .iter()
            .map(|(class, &position)| (class, position))
    }

    /// Rebuild a catalog from `(class, position)` pairs a prepared product carried,
    /// or `None` when those pairs are not a catalog any walk could have produced.
    ///
    /// This is the codec's re-entry point for the reusable analysis, and it is
    /// deliberately the narrowest possible gate: it checks only what the TYPE's own
    /// invariants require, and leaves the question of whether these are the RIGHT
    /// classes to the identity digest that already binds them.
    ///
    /// Two conditions are structural rather than a matter of taste, because
    /// [`LoweredShapes::bind`] indexes a `Vec` of exactly `indices.len()` slots by
    /// the position it reads back out, and [`DatasetBinding::class_id`] expects
    /// every class it is asked about to be present:
    ///
    /// * a class IRI may appear **once**, because a repeat would silently collapse
    ///   two entries into one and leave the binding row short by a slot; and
    /// * the positions must be a **permutation of `0..len`**, because a position at
    ///   or past the row's length is an out-of-bounds index — a panic, which is an
    ///   abort no caller of a decoder could handle, arriving from bytes a caller
    ///   supplied.
    ///
    /// What it deliberately does NOT check is that each class sits at the rank
    /// [`Self::from_walk`] would have given it. That rule belongs to the
    /// derivation, and re-stating it here would be a second transcription of the
    /// reachability rule inside the reader — the drift this codec spends a stage id
    /// preventing. A permutation that is not the derivation's own is caught where
    /// every other content claim is caught: the position is folded into
    /// `class_catalog_digest`, so a product carrying one is refused on the
    /// class-catalog dimension rather than restored.
    pub(crate) fn from_entries(entries: Vec<(NamedNode, usize)>) -> Option<Self> {
        let mut seen = vec![false; entries.len()];
        for &(_, position) in &entries {
            let slot = seen.get_mut(position)?;
            if std::mem::replace(slot, true) {
                return None;
            }
        }
        let indices: FastMap<NamedNode, usize> = entries.into_iter().collect();
        // A duplicate class IRI collapses in the map and is visible only as a
        // shortfall against the slots just proven to be a permutation.
        (indices.len() == seen.len()).then_some(Self { indices })
    }

    /// Assign each class the walk reached its binding-row position.
    ///
    /// The rule is total order on the IRI, then rank: the catalog travels inside a
    /// prepared product and is digested there, so a position that depended on the
    /// walk's arrival order — or on a hash iteration order — would make one shapes
    /// graph produce several different, equally valid analyses and no product would
    /// ever verify against another build of the same sources.
    pub(crate) fn from_walk(classes: FastSet<NamedNode>) -> Self {
        let mut classes: Vec<_> = classes.into_iter().collect();
        classes.sort_unstable();
        let indices = classes
            .into_iter()
            .enumerate()
            .map(|(position, class)| (class, position))
            .collect();
        Self { indices }
    }

    /// The binding-row position of `class`, or `None` when the walk never reached
    /// it.
    #[inline]
    pub(crate) fn position(&self, class: &NamedNode) -> Option<usize> {
        self.indices.get(class).copied()
    }

    /// How many classes the catalog holds — the width of a binding's class row.
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.indices.len()
    }
}

// ── Stage 0: the lowered shape tree ─────────────────────────────────────────────

/// The stage-0 lowering of one whole shapes graph: the single artifact the class
/// walk and the constraint lowering both produce.
///
/// Derived once per shapes graph. It is not tied to any dataset, holds no focus
/// node, and is shared across every bind by `Arc`, which is what lets a
/// preparation restored from a prepared product pay for the walk once rather than
/// once per restore.
#[derive(Debug)]
pub(crate) struct LoweredShapes {
    /// Every term whose dataset identity some lowered node names, by [`TermSlot`].
    ///
    /// Owned rather than borrowed from the AST because a binding resolves this row
    /// straight through without touching the shape tree at all: per-bind cost is a
    /// flat sweep, not a second traversal that could disagree with the first.
    terms: Box<[Term]>,
    /// Every id SET some lowered node names, as the [`Self::terms`] range its
    /// members occupy. `sh:in`'s members are already in `terms`, so a set is a
    /// range rather than a second copy of them.
    sets: Box<[std::ops::Range<u32>]>,
    /// One lowering per shape the walk was given, in the order it was given them.
    shapes: Box<[LoweredShape]>,
    /// The class references this same walk collected.
    ///
    /// Shared rather than owned so a preparation can hold the SAME catalog this
    /// derivation produced, instead of a second copy that could drift from it.
    classes: Arc<ClassCatalog>,
    /// The `sh:nodeByExpression` / `shnex:conformsToShape` shape indexes, lowered.
    indexes: Box<[LoweredIndex]>,
    /// The lowered body of every custom node-expression function the walk reached,
    /// by its original domain and declaration identity.
    ///
    /// A map rather than a subtree because SHACL 1.2 Node Expressions §6.1/§6.2
    /// hold a function body BY REFERENCE precisely so a body may call the function
    /// it belongs to. That cycle has no finite tree, so the body is lowered once
    /// in its original domain and every call site retains that key.
    bodies: FastMap<FunctionKey, LoweredFunction>,
    /// The empty target index every shape reached through a CONSTRAINT carries.
    ///
    /// One shared value rather than one per nested plan: `sh:not`, `sh:and`,
    /// `sh:node` and their siblings reach shapes that are never a target's shape,
    /// so they have no targets to index, and minting an empty index per descent
    /// would put an allocation back on the per-focus-node path this lowering
    /// exists to clear.
    no_targets: PreparedTargets,
    /// The dependency footprint this SAME walk derived: which graph changes can
    /// move which focus node's verdict.
    ///
    /// Here rather than in a derivation of its own because the reachability rule
    /// it needs is the one this walk already applies, and a second traversal would
    /// be a second transcription of that rule — the drift this module exists to
    /// prevent.
    footprint: Footprint,
    /// Every `sh:uniqueValuesFor` constraint the walk reached, by [`UniqueSlot`]:
    /// what the grouping of its shape's target set is built from.
    unique_values: Box<[UniqueSpec]>,
    /// Every `sh:closed sh:ByTypes` index the walk reached, by
    /// [`LoweredByTypes::index`] — one per shared index, however many
    /// constraints share it.
    closed_types: Box<[LoweredTypeIndex]>,
    /// Whether any lowered definition has a condition or dynamic deactivation.
    /// A shape reaching definitions by name takes this graph-wide answer.
    any_exhaustive_source: bool,
}

impl LoweredShapes {
    /// Admit the model domains before selecting focus nodes or a deactivation
    /// branch. A containing graph or decoded product may carry additional owners.
    pub(crate) fn admit_validation_model_law(
        &self,
        profile: crate::profile::ShaclProfile,
        other_validation_conditions: bool,
    ) -> Result<(), crate::error::ShapesError> {
        if !profile.reads_validation_conditions() {
            profile.admit_validation_conditions(
                other_validation_conditions
                    || self
                        .indexes
                        .iter()
                        .any(|domain| domain.owner.conditions.get().is_some()),
            )?;
        }
        self.admit_node_expression_grammar(profile)
    }

    pub(crate) fn admit_node_expression_grammar(
        &self,
        profile: crate::profile::ShaclProfile,
    ) -> Result<(), crate::error::ShapesError> {
        for domain in &self.indexes {
            domain.owner.admit_node_expression_grammar(profile)?;
        }
        Ok(())
    }

    /// The original lowering and resolved dataset row used to discover targets.
    pub(crate) fn target_binding<'a>(
        &'a self,
        binding: &'a DatasetBinding,
        classes: &'a ClassCatalog,
        model: Option<&'a Arc<crate::shapes::ModelOwner>>,
    ) -> TargetBinding<'a> {
        TargetBinding {
            graph: self,
            binding,
            classes,
            model,
        }
    }

    /// The class references this walk collected.
    ///
    /// The derivation's own answer, which a preparation restored from a prepared
    /// product deliberately does NOT use — it carries a catalog of its own, and the
    /// product's identity already proved that catalog is this derivation's output.
    /// The two are held to agreement by a test rather than by one silently
    /// overwriting the other.
    #[inline]
    pub(crate) fn classes(&self) -> &Arc<ClassCatalog> {
        &self.classes
    }

    /// Resolve every identity the lowering asked for against `dataset`, once.
    ///
    /// This is the whole of stage 1 for the constraint evaluator: a flat sweep of
    /// the slot row, with no second traversal of the shape tree that could reach a
    /// different set of terms than the walk did.
    ///
    /// `classes` is the catalog to bind the class row from — the one the
    /// preparation holds, which for a restored product is the catalog the product
    /// carried rather than [`Self::classes`].
    pub(crate) fn bind(&self, dataset: &impl ShaclRead, classes: &ClassCatalog) -> DatasetBinding {
        let terms: Box<[Option<TermId>]> = self
            .terms
            .iter()
            .map(|term| resolve_id(dataset, term))
            .collect();
        let sets: Box<[FastSet<TermId>]> = self
            .sets
            .iter()
            .map(|range| {
                // A member the data graph does not intern cannot equal an interned
                // value node, because the interner is injective. Dropping it here
                // is not a loss of the member: the evaluator keeps the AST's own
                // term list for the non-interned value-node fallback, which is the
                // only case in which a dropped member could still match.
                terms[range.start as usize..range.end as usize]
                    .iter()
                    .copied()
                    .flatten()
                    .collect()
            })
            .collect();
        let mut class_ids = vec![None; classes.len()].into_boxed_slice();
        for (class, position) in classes.entries() {
            class_ids[position] = dataset.term_id_by_iri(class.as_str());
        }
        // Each shape index, re-keyed by the identity THIS data graph gives the
        // shape nodes it interns. A `sh:nodeByExpression` computed out of the data
        // produces its shape nodes as identities, and without this row every one of
        // them would have to be materialized into a term before the index could be
        // asked about it — once per value node. A shape node the data graph does
        // not intern simply has no entry: it can never be the answer to a
        // data-derived production, and the term-keyed lookup still reaches it.
        // Static references already carry their model term and never probe this
        // data-id row. Retain positions up to the last computed domain only;
        // a static-only model therefore needs no binding allocation here.
        let indexed = self
            .indexes
            .iter()
            .rposition(|index| index.complete)
            .map_or(0, |position| position + 1);
        let indexes: Box<[FastMap<TermId, Term>]> = self.indexes[..indexed]
            .iter()
            .map(|index| {
                if !index.complete {
                    return FastMap::default();
                }
                index
                    .shapes
                    .keys()
                    .filter_map(|node| Some((resolve_id(dataset, node)?, node.clone())))
                    .collect()
            })
            .collect();
        // One EMPTY cell per `sh:uniqueValuesFor` constraint: a grouping is
        // built on first use (see `crate::unique_values`), so the bind does no
        // data-sized work for it and a shapes graph without one pays nothing.
        let unique_values = self.unique_values.iter().map(|_| OnceLock::new()).collect();
        // Each `sh:closed sh:ByTypes` index, keyed by the identity THIS data graph
        // gives each type. A type the data graph does not intern is the `rdf:type`
        // value of no quad in it, and a property it does not intern is the
        // predicate of none, so dropping either loses nothing a probe could ask.
        let closed_types = self
            .closed_types
            .iter()
            .map(|index| {
                index
                    .entries
                    .iter()
                    .filter_map(|(ty, range)| {
                        let ty = terms[*ty as usize]?;
                        let properties: FastSet<TermId> = terms
                            [range.start as usize..range.end as usize]
                            .iter()
                            .copied()
                            .flatten()
                            .collect();
                        (!properties.is_empty()).then_some((ty, properties))
                    })
                    .collect()
            })
            .collect();
        DatasetBinding {
            terms,
            sets,
            class_ids,
            indexes,
            unique_values,
            closed_types,
            request: crate::engine::ValidationRequest::default(),
        }
    }

    /// The plan for the `position`-th shape this lowering covers.
    ///
    /// # Errors
    /// Returns an error when `position` is past the shapes the walk lowered, which
    /// is a defect in the caller pairing a shape list with a lowering of a
    /// different one.
    pub(crate) fn plan<'a>(
        &'a self,
        shape: &'a Shape,
        position: usize,
        binding: &'a DatasetBinding,
        classes: &'a ClassCatalog,
        targets: &'a PreparedTargets,
    ) -> Result<ShapePlan<'a>, crate::error::ShapesError> {
        let lowered = self.shapes.get(position).ok_or_else(|| {
            crate::error::ShapesError::internal(format!(
                "internal validation-plan defect: shape {position} was evaluated against a \
                 lowering covering only {} shape(s), so the shape list and its lowering have \
                 diverged",
                self.shapes.len()
            ))
        })?;
        Ok(ShapePlan {
            owner: shape.owner.as_ref(),
            origin: shape.owner.as_ref(),
            shape,
            lowered,
            graph: self,
            binding,
            classes,
            targets,
            resolved: None,
        })
    }

    /// [`plan`](Self::plan) for a shape evaluated against its own focus nodes: the
    /// walk's own class catalog and the empty target index, which is what every
    /// caller that resolves its focus nodes itself passes.
    ///
    /// # Errors
    /// As [`plan`](Self::plan).
    pub(crate) fn untargeted_plan<'a>(
        &'a self,
        shape: &'a Shape,
        position: usize,
        binding: &'a DatasetBinding,
    ) -> Result<ShapePlan<'a>, crate::error::ShapesError> {
        self.plan(shape, position, binding, self.classes(), self.no_targets())
    }

    /// The empty target index nested plans carry.
    #[inline]
    pub(crate) fn no_targets(&self) -> &PreparedTargets {
        &self.no_targets
    }

    /// The dependency footprint this walk derived.
    #[inline]
    pub(crate) fn footprint(&self) -> &Footprint {
        &self.footprint
    }
}

/// Target discovery borrows the same lowering, class catalog and dataset row
/// as constraint evaluation. It never installs dataset answers in the lowering.
#[derive(Clone, Copy)]
pub(crate) struct TargetBinding<'a> {
    graph: &'a LoweredShapes,
    pub(crate) binding: &'a DatasetBinding,
    pub(crate) classes: &'a ClassCatalog,
    pub(crate) model: Option<&'a Arc<crate::shapes::ModelOwner>>,
}

impl<'a> TargetBinding<'a> {
    pub(crate) fn where_plan(
        self,
        target: &Shape,
    ) -> Result<ShapePlan<'a>, crate::error::ShapesError> {
        let original = self.model.and_then(|owner| {
            crate::recursion::closed::where_reference(target, Some(owner))?;
            let shape = owner.definition(&target.id)?;
            let lowered = self
                .graph
                .indexes
                .iter()
                .find(|index| {
                    Arc::ptr_eq(&index.owner, owner) && Arc::ptr_eq(&index.cell, &owner.index)
                })?
                .shapes
                .get(&target.id)?;
            Some((owner, shape, lowered))
        });
        let Some((owner, shape, lowered)) = original else {
            return Err(PreparationRefusal::UnqualifiedRecursion(
                crate::recursion::ClosedRecursionRefusal::new(
                    &target.id,
                    crate::model::sh::TARGET_WHERE,
                    self.model,
                    None,
                )?,
            )
            .into());
        };
        Ok(ShapePlan {
            owner: Some(owner),
            origin: Some(owner),
            shape,
            lowered,
            graph: self.graph,
            binding: self.binding,
            classes: self.classes,
            targets: self.graph.no_targets(),
            resolved: None,
        })
    }
}

/// One `sh:nodeByExpression` / `shnex:conformsToShape` shape index, lowered.
#[derive(Debug)]
struct LoweredIndex {
    /// The shared cell this lowering belongs to.
    ///
    /// Retained, not just addressed: the index is identified by the address of its
    /// `OnceLock` cell, and an address is only unique while the allocation is
    /// alive. Holding the `Arc` is what makes the key stable for as long as the
    /// lowering that uses it.
    cell: Arc<OnceLock<FastMap<Term, Shape>>>,
    /// Original function domain of these bare definitions.
    owner: Arc<crate::shapes::ModelOwner>,
    /// Native body identities already queued; no RDF key copies on cache hits.
    requested: FastMap<usize, usize>,
    footprint: usize,
    /// A computed reference has requested the complete resolution domain.
    complete: bool,
    /// The lowering of every shape the index can resolve to, keyed — like the
    /// cell beside it — by the shape's own identity term.
    shapes: FastMap<Term, LoweredShape>,
}

/// The stage-0 lowering of one shape: its own constraints and its property shapes.
///
/// Positionally parallel to the `Shape` it was lowered from — `constraints[i]` is
/// the lowering of `shape.constraints[i]` — and produced by the same walk, so the
/// pairing is established once, at construction, rather than re-derived by a second
/// traversal that could drift from the first.
#[derive(Debug)]
pub(crate) struct LoweredShape {
    /// One-based catalog ordinal, with zero reserved for no conditions.
    conditions_catalog: Option<NonZeroU32>,
    /// The lowered `sh:deactivated` expressions, one per entry of
    /// [`Shape::deactivated_when`].
    deactivated_when: Box<[LoweredExpr]>,
    /// The lowered reifier `sh:deactivated` expressions of each entry of
    /// [`Shape::constraint_annotations`], positionally parallel to it.
    annotation_deactivations: Box<[Box<[LoweredExpr]>]>,
    /// Whether the lowering of this shape, everything it nests included, met a
    /// validation condition or node-expression deactivation.
    requires_exhaustive: bool,
    /// Whether that lowering met a reference it cannot follow to a shape lowered
    /// here: a shape index resolved per value node, or a custom function body,
    /// which is lowered once however many calls name it.
    reaches_opaque: bool,
    constraints: Box<[LoweredConstraint]>,
    properties: Box<[LoweredProperty]>,
}

/// The stage-0 lowering of one property shape.
#[derive(Debug)]
pub(crate) struct LoweredProperty {
    /// One-based catalog ordinal, with zero reserved for no conditions.
    conditions_catalog: Option<NonZeroU32>,
    /// The lowered property path — every predicate step resolved to a slot.
    path: LoweredPath,
    /// The lowered `sh:values` expression, exactly when the property shape has one.
    values: Option<LoweredExpr>,
    /// The lowered `sh:defaultValue` expression, exactly when the property shape
    /// has one.
    default_value: Option<LoweredExpr>,
    /// The lowered `sh:deactivated` expressions, one per entry of
    /// [`PropertyShape::deactivated_when`].
    deactivated_when: Box<[LoweredExpr]>,
    /// The lowered reifier `sh:deactivated` expressions of each entry of
    /// [`PropertyShape::constraint_annotations`], positionally parallel to it.
    annotation_deactivations: Box<[Box<[LoweredExpr]>]>,
    constraints: Box<[LoweredConstraint]>,
    properties: Box<[Self]>,
    reifiers: Box<[LoweredShape]>,
}

/// The stage-0 lowering of one SHACL property path.
///
/// Self-sufficient: evaluating it needs the binding row and nothing else, so a path
/// step never re-hashes its predicate IRI per focus node.
#[derive(Debug)]
pub(crate) enum LoweredPath {
    /// A shared path in the footprint's sealed, acyclic path arena.
    Reference(usize),
    /// A path-arena entry with multiple incoming edges; evaluate each data pair once.
    SharedReference(usize),
    /// A predicate step, as the slot holding the predicate's dataset identity.
    Predicate(TermSlot),
    /// `sh:inversePath` over a plain predicate — the one inverse form that needs no
    /// structural rewriting, so it lowers to its predicate's slot directly.
    InversePredicate(TermSlot),
    /// `sh:inversePath` over a COMPOSITE path, ALREADY INVERTED.
    ///
    /// The inversion is a rewrite of the path STRUCTURE — `^(p/q)` becomes
    /// `^q/^p`, `^(p|q)` becomes `^p|^q`, and so on down the subtree — and the
    /// rewrite depends on nothing but the shapes graph, so it is stage-0 work. It
    /// used to be done inside the evaluator, which meant cloning the whole path
    /// subtree once per focus node and then resolving every predicate in the clone
    /// against the dataset dictionary, because a freshly built `Path` carries no
    /// slots. Inverting here instead means the clone happens once per shapes graph
    /// and the result is an ordinary lowered path whose predicates are slots like
    /// any other.
    ///
    /// It stays its own variant rather than collapsing into the lowering of the
    /// inverted path because the DECLARED path is still `sh:inversePath`, and the
    /// evaluator's totality check pairs a lowering against the declaration beside
    /// it: a bare `Sequence` here would claim the shape declared a sequence.
    InvertedComposite(Box<Self>),
    /// A sequence path — the frontier is folded through each step in order.
    Sequence(Box<[Self]>),
    /// An alternative path — the union of the branches.
    Alternative(Box<[Self]>),
    /// `sh:zeroOrMorePath` — the reflexive transitive closure of the inner path.
    ZeroOrMore(Box<Self>),
    /// `sh:oneOrMorePath` — the transitive closure of the inner path.
    OneOrMore(Box<Self>),
    /// `sh:zeroOrOnePath` — the inner path's values plus the focus node.
    ZeroOrOne(Box<Self>),
}

/// The stage-0 numeric parse of one range-facet bound (`sh:minInclusive` and its
/// three siblings).
///
/// The bound is a constant of the shape, so the strip-prefix, the datatype test
/// over the XSD numeric lattice and the `f64` parse that decide it are stage-0
/// work; they used to run once per VALUE NODE, on a term that never changed.
///
/// `None` means the bound is not an XSD numeric literal, or is one whose lexical
/// form does not parse in its datatype. **That is an ordinary shapes graph, not a
/// refusal.** [`crate::constraints`]'s range-facet comparison documents the rule
/// and this lowering preserves it verbatim: a comparison whose numeric half
/// yields nothing falls through to the XSD temporal value-space comparison, and
/// only when THAT also yields nothing is the pair incomparable — which every
/// facet reports as a violation, per spec. So an `xsd:dateTime` bound still
/// reaches its temporal comparison, and a lexically invalid numeric bound still
/// produces the violation it produces today. Turning either into a hard error
/// here would refuse shapes graphs that validate now, which is the exact mirror
/// of a silently dropped result.
///
/// The parse is the XSD value of any size ([`purrdf_xsd::XsdValue`]), so a bound
/// and a value node compare exactly however many digits they carry.
pub(crate) type BoundParse = Option<purrdf_xsd::XsdValue>;

/// The stage-0 lowering of one constraint.
///
/// There is one variant per `Constraint` variant and the walk's match over them
/// carries no wildcard, so a new constraint kind does not COMPILE until it is
/// lowered. That is deliberate and it is the only guard that works here: a
/// constraint the walk forgot would stop constraining while every existing test
/// still passed.
///
/// Several kinds carry no payload, and that is a fact about SHACL rather than an
/// omission — `sh:minCount` is a number, `sh:datatype` is compared as an IRI
/// string, `sh:pattern` caches its own compiled regex on the AST node. Each still
/// has its OWN variant rather than sharing an "other" arm, because the variant is
/// what lets the evaluator prove the lowering it was handed describes the
/// constraint it is evaluating.
#[derive(Debug)]
pub(crate) enum LoweredConstraint {
    Reference {
        catalog: u32,
    },
    PropertyReference {
        catalog: u32,
        deactivated_when: Box<[LoweredExpr]>,
    },
    /// `sh:class` — where the dataset identities of the value's classes are
    /// resolved: one term slot for a single class, one set slot for a list of them.
    ///
    /// A class this data graph does not intern resolves to no identity, and that
    /// is not a loss: a term with no dataset identity has no instance.
    Class(LoweredClasses),
    /// `sh:datatype` — compared as a datatype IRI string, never interned.
    Datatype,
    /// `sh:nodeKind` — a discriminant test on the value node.
    NodeKind,
    /// `sh:minCount` — a cardinality of the value-node set.
    MinCount,
    /// `sh:maxCount` — a cardinality of the value-node set.
    MaxCount,
    /// `sh:in` — the slot holding the allowed values' id set.
    In(SetSlot),
    /// `sh:hasValue` — the slot holding the required value's dataset identity.
    HasValue(TermSlot),
    /// `sh:pattern` — the compiled regex is cached on the constraint itself.
    Pattern,
    /// `sh:minLength` — a length of the value node's lexical form.
    MinLength,
    /// `sh:maxLength` — a length of the value node's lexical form.
    MaxLength,
    /// `sh:uniqueLang` — a comparison among the value nodes' language tags.
    UniqueLang,
    /// `sh:languageIn` — a comparison against literal language tags.
    LanguageIn,
    /// `sh:not` — the lowering of the negated shape.
    Not(Box<LoweredShape>),
    /// `sh:closed` — the slot holding the PERMITTED predicates' id set.
    ///
    /// The permitted set is the union of every simple-predicate `sh:path` among
    /// the owning shape's property shapes and every `sh:ignoredProperties` entry,
    /// which is a function of the shapes graph alone. It used to be rebuilt, as a
    /// set of borrowed IRI strings, once per focus node; here it is one id set
    /// resolved once per bind, and the evaluator probes it with the predicate id
    /// of a quad it never materializes.
    ///
    /// Dropping a permitted predicate this data graph does not intern is not a
    /// loss: an IRI with no dataset identity is the predicate of no quad in that
    /// dataset, so it can never be the predicate the probe is asking about.
    ///
    /// Under `sh:closed sh:ByTypes` the set holds `sh:ignoredProperties` and
    /// `rdf:type`, and `by_types` names the rest: the per-type property sets the
    /// value node's `rdf:type` values select.
    Closed {
        /// The properties permitted whatever the value node's types.
        permitted: SetSlot,
        /// The `sh:closed sh:ByTypes` lowering; `None` for `sh:closed true`.
        by_types: Option<LoweredByTypes>,
    },
    /// `sh:minInclusive` — the bound, with its numeric parse already done.
    MinInclusive(BoundParse),
    /// `sh:maxInclusive` — the bound, with its numeric parse already done.
    MaxInclusive(BoundParse),
    /// `sh:minExclusive` — the bound, with its numeric parse already done.
    MinExclusive(BoundParse),
    /// `sh:maxExclusive` — the bound, with its numeric parse already done.
    MaxExclusive(BoundParse),
    /// `sh:and` — the lowering of each conjunct, in declaration order.
    And(Box<[LoweredShape]>),
    /// `sh:or` — the lowering of each disjunct, in declaration order.
    Or(Box<[LoweredShape]>),
    /// `sh:xone` — the lowering of each alternative, in declaration order.
    Xone(Box<[LoweredShape]>),
    /// `sh:node` — the lowering of the referenced shape.
    Node(Box<LoweredShape>),
    /// `sh:sparql` — the query text is executed by the SPARQL engine.
    Sparql,
    /// `sh:equals` — the lowering of the compared path.
    Equals(LoweredPath),
    /// `sh:disjoint` — the lowering of the compared path.
    Disjoint(LoweredPath),
    /// `sh:subsetOf` — the lowering of the compared path.
    SubsetOf(LoweredPath),
    /// `sh:lessThan` — the lowering of the compared path.
    LessThan(LoweredPath),
    /// `sh:lessThanOrEquals` — the lowering of the compared path.
    LessThanOrEquals(LoweredPath),
    /// `sh:qualifiedValueShape` — the lowered qualified shape and its siblings.
    QualifiedValueShape {
        /// The lowering of the qualified value shape.
        shape: Box<LoweredShape>,
        /// The lowering of each sibling qualified value shape, in order.
        siblings: Box<[LoweredShape]>,
    },
    /// `sh:expression` — the lowered node expression.
    Expression(Box<LoweredExpr>),
    /// `sh:nodeByExpression` — the lowered node expression and its shape index.
    NodeByExpression {
        /// The lowering of the expression producing the shape IRIs.
        expr: Box<LoweredExpr>,
        /// The position of the lowered shape index in [`LoweredShapes::indexes`].
        index: u32,
    },
    /// `sh:minListLength` — a length of the value node's SHACL list.
    MinListLength,
    /// `sh:maxListLength` — a length of the value node's SHACL list.
    MaxListLength,
    /// `sh:uniqueMembers` — a comparison among the value node's list members.
    UniqueMembers,
    /// `sh:memberShape` — the lowering of the shape every list member must meet.
    MemberShape(Box<LoweredShape>),
    /// `sh:singleLine` — a scan of the value node's lexical form.
    SingleLine,
    /// `sh:rootClass` — the slot holding the dataset identities of the roots (one
    /// for an IRI value, one per member for a SHACL list value).
    ///
    /// A root this data graph does not intern is absent from the resolved set,
    /// and that is not a loss for the `rdfs:subClassOf+` half of the test: an IRI
    /// with no dataset identity is the object of no `rdfs:subClassOf` edge. The
    /// reflexive half compares against the declared IRIs themselves.
    RootClass(SetSlot),
    /// `sh:someValue` — the lowering of the shape one value node must meet.
    SomeValue(Box<LoweredShape>),
    /// `sh:uniqueValuesFor` — the position of its [`UniqueSpec`] in
    /// [`LoweredShapes::unique_values`], which is also the position of the
    /// grouping a binding builds for it.
    UniqueValuesFor(UniqueSlot),
    /// A SHACL-SPARQL custom constraint component — the validator is a query.
    Component,
}

/// The stage-0 lowering of one node expression.
///
/// A UNIFORM node rather than a mirror of every `NodeExpr` variant: the expression
/// grammar is thirty arms wide and only four of them name anything a dataset can
/// resolve, so a one-to-one mirror would be thirty variants of which twenty-six
/// carried nothing but their operands. The walk's own match over `NodeExpr` is
/// still wildcard-free — that is where a new expression kind fails to compile —
/// and it fills these four slots in DECLARATION ORDER, which is the order the
/// evaluator reads them back in.
#[derive(Debug, Default)]
pub(crate) struct LoweredExpr {
    /// The slot holding the dataset identity of the class this expression selects
    /// the instances of — a `shnex:instancesOf` whose operand is a constant IRI;
    /// `None` for every other kind, and for a `shnex:instancesOf` whose classes are
    /// computed at evaluation.
    class: Option<TermSlot>,
    /// The position of the shape index this expression resolves shape IRIs against
    /// (`shnex:conformsToShape` with a computed shape argument); `None` otherwise.
    index: Option<u32>,
    /// The original-domain identity of the function this expression calls, whose
    /// lowered body lives in [`LoweredShapes::bodies`]; `None` otherwise.
    body: Option<FunctionKey>,
    /// The rendered single-row SELECT that evaluates a FUNCTION CALL expression
    /// (`sh:expression` with a builtin, `sh:SPARQLFunction` or `sparql:NAME`
    /// callee); `None` for every other kind.
    ///
    /// A fifth thing the lowering resolves, and it resolves for the same reason the
    /// other four do: it is a constant of the shapes graph that the evaluator would
    /// otherwise recompute at every invocation. The callee and the `?a0 … ?an`
    /// placeholder list are both fixed when the call is lowered, so the query TEXT
    /// is too — and rendering it per invocation put a `format!` inside the
    /// cartesian product over argument tuples and minted a fresh plan-cache key on
    /// every pass.
    ///
    /// A `Box<str>` rather than a `String`: it is written once and never appended
    /// to, so the spare capacity a `String` carries is dead weight in every plan.
    query: Option<Box<str>>,
    /// The lowering of each PATH this expression names, in declaration order.
    paths: Box<[LoweredPath]>,
    /// The lowering of each SHAPE this expression names, in declaration order.
    shapes: Box<[LoweredShape]>,
    /// The lowering of each SUB-EXPRESSION, in declaration order.
    operands: Box<[Self]>,
}

/// One retained declaration and body per original function domain, rather than
/// a declaration pointer in every expression and argument record.
#[derive(Debug)]
pub(crate) struct LoweredFunction {
    pub(crate) declaration: Arc<crate::expression::CustomFunction>,
    pub(crate) body: LoweredExpr,
}

// ── Stage 1: the dataset binding ────────────────────────────────────────────────

/// Stage 0 × one dataset: every identity the lowering asked for, resolved once.
///
/// A row of arrays indexed by the slots the walk handed out. `None` in a slot means
/// this data graph interns no such term — an ordinary answer a shapes graph is
/// entitled to produce, read everywhere as "nothing can match".
#[derive(Debug)]
pub(crate) struct DatasetBinding {
    /// The dataset identity of every term the lowering named, by [`TermSlot`].
    terms: Box<[Option<TermId>]>,
    /// The dataset identity set of every set the lowering named, by [`SetSlot`].
    sets: Box<[FastSet<TermId>]>,
    /// The dataset identity of every catalogued class, by catalog position.
    ///
    /// Kept beside [`Self::terms`] rather than folded into it because the two have
    /// different CONSUMERS: the term row answers the constraint evaluator, and this
    /// row answers target resolution, which is given a class IRI by name out of a
    /// `Target` and has no slot to index with.
    class_ids: Box<[Option<TermId>]>,
    /// Each shape index's shape nodes, by the dataset identity this data graph
    /// gives them — positionally parallel to [`LoweredShapes::indexes`].
    ///
    /// The map is the WRONG WAY ROUND on purpose: it answers "which shape node is
    /// this identity", not "which identity is this shape node", because the
    /// question a `sh:nodeByExpression` asks per value node arrives as an identity
    /// the data graph produced and has to come back out as the term the index is
    /// keyed by. Empty for a shapes graph that names no shape index, so the row
    /// costs a shapes graph without one nothing at all.
    indexes: Box<[FastMap<TermId, Term>]>,
    /// The grouping of each `sh:uniqueValuesFor` constraint's target set, by
    /// [`UniqueSlot`] — empty until first use, then built once for this binding.
    unique_values: Box<[OnceLock<UniqueGroups>]>,
    /// Each `sh:closed sh:ByTypes` index, by [`LoweredByTypes::index`]: the
    /// identity of every type this data graph interns, with the identities of the
    /// properties it permits.
    closed_types: Box<[FastMap<TermId, FastSet<TermId>>]>,
    /// The complete shared validation request, whose conformance-disallow set every
    /// conformance check a plan over this binding performs — nested `sh:node`,
    /// `sh:not`, `sh:and`, `sh:or`, `sh:xone`, `sh:qualifiedValueShape`,
    /// `sh:someValue`, `sh:memberShape`, `sh:reifierShape`, `sh:filterShape` —
    /// judges a result's severity against. The default set unless the binding was
    /// made for a request that named another; it lives here, beside the
    /// dataset's identities, because a binding is one request's view and every
    /// plan descending from it reaches it with no argument to forget.
    request: crate::engine::ValidationRequest,
}

impl DatasetBinding {
    /// Bind every nested operation to this exact request law.
    pub(crate) fn set_validation_request(&mut self, request: &crate::engine::ValidationRequest) {
        self.request.clone_from(request);
    }

    pub(crate) fn validation_request(&self) -> &crate::engine::ValidationRequest {
        &self.request
    }

    /// The conformance-disallow set this binding judges against.
    #[inline]
    pub(crate) fn conformance_disallows(&self) -> &ConformanceDisallows {
        &self.request.conformance_disallows
    }

    /// The dataset identity of a planned class, by IRI.
    ///
    /// The two negative answers are DIFFERENT conditions and are deliberately
    /// spelled differently, because conflating them would turn an ordinary shapes
    /// graph into a refusal:
    ///
    /// * `Ok(None)` — the class IS planned, but this DATA GRAPH interns no term
    ///   for it. Entirely normal: a shapes graph may name a class the data never
    ///   mentions. Every caller reads it as "nothing is an instance", which is the
    ///   right answer, and it must never become an error.
    /// * `Err(_)` — the class is absent from the CATALOG, so the class-planning
    ///   walk failed to reach a class the evaluator went on to ask about. That is
    ///   a defect in the walk, never in the caller's data. It was an `expect`,
    ///   i.e. a panic — and a panic ABORTS across the PyO3 and C ABI boundaries,
    ///   where a host has no frame to catch it. Loud means an error.
    #[inline]
    pub(crate) fn class_id(
        &self,
        classes: &ClassCatalog,
        class: &NamedNode,
    ) -> Result<Option<TermId>, crate::error::ShapesError> {
        let position = classes.position(class).ok_or_else(|| {
            crate::error::ShapesError::internal(format!(
                "internal validation-plan defect: the class <{}> is reached during evaluation but \
                 was never collected by the class-planning walk, so its dataset identity was \
                 never resolved",
                class.as_str()
            ))
        })?;
        Ok(self.class_ids[position])
    }

    /// The dataset identity in `slot`.
    ///
    /// `Err` is the build defect — a slot the lowering never handed out — and
    /// `Ok(None)` is the ordinary "this data graph does not intern that term".
    ///
    /// # Errors
    /// Returns an error when the slot is not one the lowering allocated.
    #[inline]
    pub(crate) fn term(&self, slot: TermSlot) -> Result<Option<TermId>, crate::error::ShapesError> {
        self.terms
            .get(slot as usize)
            .copied()
            .ok_or_else(|| slot_defect("term", slot))
    }

    /// The dataset identity set in `slot`.
    #[inline]
    fn set(&self, slot: SetSlot) -> Result<&FastSet<TermId>, crate::error::ShapesError> {
        self.sets
            .get(slot as usize)
            .ok_or_else(|| slot_defect("id-set", slot))
    }

    /// The `index`-th `sh:closed sh:ByTypes` index, by type identity.
    #[inline]
    fn closed_types(
        &self,
        index: u32,
    ) -> Result<&FastMap<TermId, FastSet<TermId>>, crate::error::ShapesError> {
        self.closed_types
            .get(index as usize)
            .ok_or_else(|| slot_defect("closed-type-index", index))
    }

    /// The shape node the `index`-th shape index holds under the dataset identity
    /// `id`.
    ///
    /// `Ok(None)` is the ordinary answer for an identity that is not one of that
    /// index's shape nodes — including a shape node this data graph interned only
    /// after the binding was taken. It is NOT a refusal on its own: the caller
    /// still has the term-keyed lookup to fall back to, which is the one that
    /// decides whether the produced node names a shape.
    ///
    /// # Errors
    /// Returns an error when the index position is not one the lowering handed out.
    #[inline]
    pub(crate) fn indexed_node(
        &self,
        index: u32,
        id: TermId,
    ) -> Result<Option<&Term>, crate::error::ShapesError> {
        self.indexes
            .get(index as usize)
            .map(|nodes| nodes.get(&id))
            .ok_or_else(|| slot_defect("shape-index", index))
    }
}

/// The message a slot the lowering never handed out is refused with.
#[cold]
fn slot_defect(kind: &str, slot: u32) -> crate::error::ShapesError {
    crate::error::ShapesError::internal(format!(
        "internal validation-plan defect: the evaluator asked for {kind} slot {slot}, which the \
         shape lowering never allocated, so the constraint it belongs to was never lowered"
    ))
}

/// The message a lowering that does not describe the constraint beside it is
/// refused with.
#[cold]
pub(crate) fn lowering_defect(
    constraint: &str,
    lowered: &impl std::fmt::Debug,
) -> crate::error::ShapesError {
    crate::error::ShapesError::internal(format!(
        "internal validation-plan defect: the constraint {constraint} was paired with the \
         lowering {lowered:?}, which describes a different constraint kind, so the shape lowering \
         and the shape it lowered have diverged"
    ))
}

// ── The plan handed to the evaluator ────────────────────────────────────────────

/// **Everything about a shape that does not depend on the focus node.**
///
/// That sentence is the type's cohesion invariant, and it is stated here rather
/// than in a commit message because it is the only thing that keeps this from
/// growing into a god-struct: a field belongs here if, and only if, it is constant
/// across every focus node the shape is evaluated at. Its structure (stage 0), the
/// dataset identities that structure named (stage 1), the class analysis and the
/// prepared target index all qualify. A value node, a path result, a partial report
/// — none of them do, and none of them may be added.
///
/// It is a borrowed CURSOR rather than an owned tree, and deliberately `Copy`: the
/// owned halves live for the whole bind, so descending into a nested `sh:node` or
/// `sh:and` shape must not cost an allocation, which is exactly the growth term
/// this whole exercise removes.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ShapePlan<'a> {
    owner: Option<&'a Arc<crate::shapes::ModelOwner>>,
    /// The domain retaining the original occurrence. An incoming local handle
    /// can own a different domain for its named references.
    origin: Option<&'a Arc<crate::shapes::ModelOwner>>,
    /// The shape this plan lowered, paired with its lowering by construction.
    shape: &'a Shape,
    /// This shape's stage-0 lowering.
    lowered: &'a LoweredShape,
    /// The whole shapes graph's stage-0 lowering, for the shape indexes and custom
    /// node-expression bodies a constraint can only resolve by name.
    graph: &'a LoweredShapes,
    /// This dataset's stage-1 identities.
    binding: &'a DatasetBinding,
    /// The class analysis, shared with the preparation that derived or carried it.
    classes: &'a ClassCatalog,
    /// This shape's stage-1 target index. Empty for a shape reached through a
    /// constraint: only a top-level node shape has targets to resolve.
    targets: &'a PreparedTargets,
    /// This shape's constraints and property shapes resolved once for a whole run
    /// of focus nodes, when the caller built them (see [`Self::with_body`]).
    resolved: Option<&'a ResolvedBody<'a>>,
}

impl<'a> ShapePlan<'a> {
    pub(crate) const fn model(&self) -> Option<&'a Arc<crate::shapes::ModelOwner>> {
        self.owner
    }

    pub(crate) const fn origin(&self) -> Option<&'a Arc<crate::shapes::ModelOwner>> {
        self.origin
    }

    pub(crate) fn with_origin(mut self, origin: &'a Arc<crate::shapes::ModelOwner>) -> Self {
        self.origin = Some(origin);
        self
    }

    pub(crate) fn with_model<'model>(
        self,
        owner: &'model Arc<crate::shapes::ModelOwner>,
    ) -> ShapePlan<'model>
    where
        'a: 'model,
    {
        let mut plan: ShapePlan<'model> = self;
        plan.owner = Some(owner);
        plan
    }
    /// The shape this plan describes.
    #[inline]
    pub(crate) fn shape(&self) -> &'a Shape {
        self.shape
    }

    /// The original body of an owning or context-bound reference handle,
    /// without copying it.
    pub(crate) fn definition(self) -> Result<Self, crate::error::ShapesError> {
        if self.owner.is_some()
            && let [Constraint::Reference(target)] = self.shape.constraints.as_slice()
            && *target == self.shape.id
            && self.shape.property_shapes.is_empty()
        {
            let (constraint, lowered) = self.constraints()?.next().ok_or_else(|| {
                crate::error::ShapesError::internal("owning shape handle has no prepared reference")
            })?;
            if let PlannedConstraint::Reference(definition) = self.planned(constraint, lowered)? {
                return Ok(definition);
            }
            return Err(crate::error::ShapesError::internal(
                "owning shape handle was not lowered as a reference",
            ));
        }
        Ok(self)
    }

    /// The plan a validation walks for this root: its original body when the root
    /// is a plain reference handle, otherwise the root itself.
    ///
    /// A plain handle states nothing of its own: no deactivation, no constraint
    /// reifiers, no box roles. Walking it only reaches the body through its one
    /// `Reference` constraint, so the catalog is asked once per shape here instead
    /// of once per focus node, and the body runs under the caller's own sink
    /// instead of one erased behind the reference.
    ///
    /// A recursive run keeps the handle, because the fixed point keys its
    /// questions on the plan it was started from.
    ///
    /// # Errors
    /// Returns an error when the handle was not lowered as a reference.
    pub(crate) fn walk_body(self) -> Result<Self, crate::error::ShapesError> {
        let shape = self.shape;
        if self.binding.validation_request().recursion.is_some()
            || shape.deactivated
            || !shape.deactivated_when.is_empty()
            || !shape.constraint_annotations.is_empty()
            || !shape.box_roles.is_empty()
        {
            return Ok(self);
        }
        self.definition()
    }

    /// Resolve one constraint of this shape: planned, and for a `sh:property` edge
    /// paired with the original property body it names.
    ///
    /// # Errors
    /// As [`Self::planned`], or when the edge names no property definition.
    pub(crate) fn resolve_constraint(
        &self,
        constraint: &'a Constraint,
        lowered: &'a LoweredConstraint,
    ) -> Result<ResolvedConstraint<'a>, crate::error::ShapesError> {
        Ok(match self.planned(constraint, lowered)? {
            PlannedConstraint::PropertyReference {
                definition,
                edge,
                deactivated_when,
            } => {
                let (property, plan) =
                    PropertyPlan::from_reference(definition, edge, deactivated_when)?;
                ResolvedConstraint::Property {
                    definition,
                    edge,
                    deactivated_when,
                    property,
                    plan,
                }
            }
            planned => ResolvedConstraint::Planned(planned),
        })
    }

    /// Resolve every constraint and property shape of this shape at once.
    ///
    /// Nothing here depends on a focus node, so a run over many focus nodes does it
    /// once per shape rather than once per focus node.
    ///
    /// # Errors
    /// As [`Self::resolve_constraint`], or when the shape and its lowering disagree.
    pub(crate) fn resolve_body(&self) -> Result<ResolvedBody<'a>, crate::error::ShapesError> {
        Ok(ResolvedBody {
            constraints: self
                .constraints()?
                .map(|(constraint, lowered)| self.resolve_constraint(constraint, lowered))
                .collect::<Result<_, _>>()?,
            properties: self.properties()?.collect(),
        })
    }

    /// This plan, walking `body` instead of resolving its shape's constraints at
    /// every focus node. `body` must be this plan's own [`Self::resolve_body`].
    pub(crate) fn with_body<'b>(self, body: &'b ResolvedBody<'b>) -> ShapePlan<'b>
    where
        'a: 'b,
    {
        ShapePlan {
            resolved: Some(body),
            ..self
        }
    }

    /// The body a caller resolved for this plan, if any.
    pub(crate) const fn resolved(&self) -> Option<&'a ResolvedBody<'a>> {
        self.resolved
    }

    /// The `sh:deactivated` expressions of the shape, each paired with its
    /// lowering.
    ///
    /// # Errors
    /// Returns an error when the shape and its lowering disagree on how many it has.
    pub(crate) fn deactivated_when(
        &self,
    ) -> Result<
        impl Iterator<Item = (&'a NodeExpr, &'a LoweredExpr)> + use<'a>,
        crate::error::ShapesError,
    > {
        pair(
            &self.shape.deactivated_when,
            &self.lowered.deactivated_when,
            "sh:deactivated",
        )
    }

    /// The reifier `sh:deactivated` expressions of the shape's constraint `which`,
    /// each paired with its lowering; none when no annotation states one.
    ///
    /// # Errors
    /// Returns an error when the annotations and their lowering disagree.
    pub(crate) fn constraint_deactivation(
        &self,
        which: AnnotatedConstraint,
    ) -> Result<
        impl Iterator<Item = (&'a NodeExpr, &'a LoweredExpr)> + use<'a>,
        crate::error::ShapesError,
    > {
        pair_annotation(
            &self.shape.constraint_annotations,
            &self.lowered.annotation_deactivations,
            which,
        )
    }

    /// Whether a conformance question about this shape must be answered by walking
    /// its whole reachable closure instead of stopping at the first answer.
    ///
    /// True exactly when the closure (`sh:or`, `sh:and`, `sh:xone`, `sh:not`,
    /// `sh:node`, `sh:property`, `sh:qualifiedValueShape`, filter and
    /// `shnex:conformsToShape` shapes, member and some-value shapes) holds a
    /// condition or node-expression `sh:deactivated`. A failure in either fails
    /// validation, so skipping it could make the verdict depend on member order.
    /// A shape that reaches shapes only through a name resolved at evaluation,
    /// or a function body, takes the graph-wide answer.
    ///
    /// The short-circuits it lifts are those over an unordered set of members: the
    /// member loops of `sh:and` and `sh:or`, the `sh:memberShape` loop, the sibling
    /// check of `sh:qualifiedValueShape`, and the conformance probe that stops at the
    /// first violation.
    ///
    /// It does not reach the two node-expression kinds that read an ORDERED sequence
    /// of input nodes. `shnex:findFirst` returns at the first conforming input node and
    /// `shnex:matchAll` at the first non-conforming one, so a deactivation expression
    /// in their filter shape is evaluated only at the input nodes up to that one. That
    /// is a decision, not an omission: each is defined by that node (the first input
    /// node that conforms; every input node conforms, which one failing settles), so
    /// the inputs after it are not part of the answer, and the order they are read in
    /// is the order of the sequence, which the expression's own result already depends
    /// on. Walking them would make a later input's ill-formed deactivation expression
    /// fail an expression whose value it cannot change.
    #[inline]
    pub(crate) fn exhaustive(&self) -> bool {
        self.lowered.requires_exhaustive
            || (self.lowered.reaches_opaque && self.graph.any_exhaustive_source)
    }

    /// Read a validation condition in the same retained model as its owner.
    pub(crate) fn conditions(
        self,
        id: &'a Term,
        catalog: Option<NonZeroU32>,
    ) -> Result<
        impl Iterator<Item = Result<Self, crate::error::ShapesError>> + 'a,
        crate::error::ShapesError,
    > {
        if catalog.is_some() {
            self.binding
                .validation_request()
                .shacl_profile
                .admit_validation_conditions(true)?;
        }
        Ok(catalog.into_iter().flat_map(move |catalog| {
            self.owner
                .map_or(&[][..], |owner| owner.conditions_of(id))
                .iter()
                .map(move |condition| {
                    self.indexed(catalog.get() - 1, condition)?.ok_or_else(|| {
                        crate::error::ShapesError::internal(
                            "a validation condition is absent from its lowered catalog",
                        )
                    })
                })
        }))
    }

    pub(crate) fn shape_conditions(
        self,
    ) -> Result<
        impl Iterator<Item = Result<Self, crate::error::ShapesError>> + 'a,
        crate::error::ShapesError,
    > {
        self.conditions(&self.shape.id, self.lowered.conditions_catalog)
    }

    /// This shape's prepared target index.
    #[inline]
    pub(crate) fn targets(&self) -> &'a PreparedTargets {
        self.targets
    }

    /// The dataset binding behind this plan.
    #[inline]
    pub(crate) fn binding(&self) -> &'a DatasetBinding {
        self.binding
    }

    /// The grouping of the `slot`-th `sh:uniqueValuesFor` constraint's target
    /// set in this binding, building it on first use.
    ///
    /// Built outside any lock and published with `OnceLock::set`, so a caller
    /// that reaches a grouping while another is being built — including one
    /// reached again from inside the build, through a target that evaluates —
    /// builds its own and keeps whichever was published first; the two are the
    /// same derivation over the same binding. The validation entry points warm
    /// every grouping before fanning out ([`Self::warm_unique_values`]), so the
    /// parallel path only ever reads.
    ///
    /// # Errors
    /// Returns an error when the slot is not one the lowering allocated, or when
    /// the shape's target set cannot be resolved.
    pub(crate) fn unique_groups(
        &self,
        data: &ShaclData,
        slot: UniqueSlot,
    ) -> Result<&'a UniqueGroups, crate::error::ShapesError> {
        let cell = self
            .binding
            .unique_values
            .get(slot as usize)
            .ok_or_else(|| slot_defect("unique-values", slot))?;
        if let Some(groups) = cell.get() {
            return Ok(groups);
        }
        let spec = self
            .graph
            .unique_values
            .get(slot as usize)
            .ok_or_else(|| slot_defect("unique-values", slot))?;
        let built = UniqueGroups::build(
            data,
            spec,
            self.graph
                .target_binding(self.binding, self.classes, spec.owner.as_ref()),
        )?;
        // A lost race publishes nothing and reads the winner's grouping.
        let _ = cell.set(built);
        cell.get().ok_or_else(|| slot_defect("unique-values", slot))
    }

    /// Whether the lowering this plan belongs to holds any `sh:uniqueValuesFor`
    /// constraint.
    #[inline]
    pub(crate) fn has_unique_values(&self) -> bool {
        !self.graph.unique_values.is_empty()
    }

    /// Build every `sh:uniqueValuesFor` grouping of the whole lowering this plan
    /// belongs to, if it is not built yet.
    ///
    /// Called once per shape evaluation, on the orchestrating thread and before
    /// focus nodes are handed to workers, so the workers find every grouping
    /// built. A shapes graph without the component returns at once.
    ///
    /// # Errors
    /// As [`Self::unique_groups`].
    pub(crate) fn warm_unique_values(
        &self,
        data: &ShaclData,
    ) -> Result<(), crate::error::ShapesError> {
        for slot in 0..self.graph.unique_values.len() {
            // Slots were handed out as `u32` at lowering time, so every position
            // of this row fits one.
            self.unique_groups(data, slot as UniqueSlot)?;
        }
        Ok(())
    }

    /// This shape's node-level constraints, each paired with its lowering.
    ///
    /// # Errors
    /// Returns an error when the shape and its lowering carry different numbers of
    /// constraints, which is a defect in the walk rather than in any input.
    pub(crate) fn constraints(
        &self,
    ) -> Result<
        impl Iterator<Item = (&'a Constraint, &'a LoweredConstraint)>,
        crate::error::ShapesError,
    > {
        pair(&self.shape.constraints, &self.lowered.constraints, "shape")
    }

    /// This shape's property shapes, each paired with its lowering.
    ///
    /// # Errors
    /// Returns an error when the shape and its lowering disagree on how many
    /// property shapes it has.
    pub(crate) fn properties(
        &self,
    ) -> Result<
        impl Iterator<Item = (&'a PropertyShape, PropertyPlan<'a>)>,
        crate::error::ShapesError,
    > {
        let plan = *self;
        Ok(pair(
            &self.shape.property_shapes,
            &self.lowered.properties,
            "shape",
        )?
        .map(move |(property, lowered)| {
            (
                property,
                PropertyPlan {
                    plan,
                    lowered,
                    edge: None,
                },
            )
        }))
    }

    /// Direct identity property edges, in source order, with borrowed bodies.
    pub(crate) fn referenced_properties(
        &self,
    ) -> Result<
        impl Iterator<Item = Result<(&'a PropertyShape, PropertyPlan<'a>), crate::error::ShapesError>>,
        crate::error::ShapesError,
    > {
        let plan = *self;
        Ok(self
            .constraints()?
            .filter_map(move |(constraint, lowered)| {
                if !matches!(constraint, Constraint::PropertyReference(_)) {
                    return None;
                }
                Some(plan.planned(constraint, lowered).and_then(|planned| {
                    if let PlannedConstraint::PropertyReference {
                        definition,
                        edge,
                        deactivated_when,
                    } = planned
                    {
                        PropertyPlan::from_reference(definition, edge, deactivated_when)
                    } else {
                        Err(crate::error::ShapesError::internal(
                            "property identity edge has a different prepared constraint",
                        ))
                    }
                }))
            }))
    }

    /// The compared side of a property-pair constraint: an IRI path keeps the
    /// one-hop read by its predicate's dataset identity, resolved here at bind,
    /// and every other path is walked from the focus node by the path evaluator.
    ///
    /// # Errors
    /// Returns an error when the lowering names a slot the walk never handed out.
    fn pair_path(
        &self,
        lowered: &'a LoweredPath,
    ) -> Result<PairPath<'a>, crate::error::ShapesError> {
        Ok(match lowered {
            LoweredPath::Predicate(slot) => PairPath::Predicate(self.binding.term(*slot)?),
            path => PairPath::Path(path),
        })
    }

    /// The plan for a shape reached through one of this shape's constraints.
    #[inline]
    pub(crate) fn nested(&self, shape: &'a Shape, lowered: &'a LoweredShape) -> Self {
        Self {
            owner: shape.owner.as_ref().or(self.owner),
            origin: self.origin,
            shape,
            lowered,
            graph: self.graph,
            binding: self.binding,
            classes: self.classes,
            // A shape reached through a constraint is never a target's shape, so it
            // has no target index of its own to carry.
            targets: &self.graph.no_targets,
            // Its constraints are resolved by the walk that reaches it.
            resolved: None,
        }
    }

    /// The plan for the shape a `sh:nodeByExpression` / `shnex:conformsToShape`
    /// index resolves the shape node `id` to.
    ///
    /// `None` when the index holds no such shape, which the evaluator already
    /// treats as an unresolved shape node.
    ///
    /// The key is the shape's IDENTITY TERM, not a rendering of it. Both maps are
    /// keyed that way, so a caller that already holds the produced node hands it
    /// over by reference: the lookup a node expression performs once per value
    /// node costs a hash of the term the caller already owns and nothing else.
    ///
    /// # Errors
    /// Returns an error when the index position is not one the lowering handed out.
    pub(crate) fn indexed(
        &self,
        index: u32,
        id: &Term,
    ) -> Result<Option<Self>, crate::error::ShapesError> {
        let lowered = self
            .graph
            .indexes
            .get(index as usize)
            .ok_or_else(|| slot_defect("shape-index", index))?;
        let shapes = lowered.cell.get().ok_or_else(|| {
            crate::error::ShapesError::internal("the shapes graph's shape index was never filled")
        })?;
        let (Some(shape), Some(lowered)) = (shapes.get(id), lowered.shapes.get(id)) else {
            return Ok(None);
        };
        Ok(Some(self.nested(shape, lowered)))
    }

    /// The lowered body of the custom node-expression function named `iri`.
    #[inline]
    pub(crate) fn function(
        &self,
        key: FunctionKey,
    ) -> Result<&'a LoweredFunction, crate::error::ShapesError> {
        self.graph.bodies.get(&key).ok_or_else(|| {
            crate::error::ShapesError::internal(
                "a custom call has no original lowered function record",
            )
        })
    }
}

/// One constraint of a shape with every derivation that does not depend on a focus
/// node already made.
#[derive(Clone, Copy, Debug)]
pub(crate) enum ResolvedConstraint<'a> {
    /// Any constraint other than a `sh:property` edge.
    Planned(PlannedConstraint<'a>),
    /// A `sh:property` edge and the original property body it names.
    Property {
        /// The shape holding the property definition.
        definition: ShapePlan<'a>,
        /// The edge.
        edge: &'a crate::shapes::PropertyReference,
        /// The edge's lowered `sh:deactivated` expressions.
        deactivated_when: &'a [LoweredExpr],
        /// The property definition.
        property: &'a PropertyShape,
        /// Its plan, carrying the edge's own overrides.
        plan: PropertyPlan<'a>,
    },
}

/// A shape's constraints and property shapes, resolved once for a run of focus
/// nodes; see [`ShapePlan::resolve_body`].
#[derive(Debug)]
pub(crate) struct ResolvedBody<'a> {
    // Inline, so resolving an ordinary shape allocates nothing: a validation's entry
    // cost does not grow with the resolution, only a shape past these counts spills.
    constraints: purrdf_core::SmallVec<[ResolvedConstraint<'a>; 8]>,
    properties: purrdf_core::SmallVec<[(&'a PropertyShape, PropertyPlan<'a>); 4]>,
}

impl<'a> ResolvedBody<'a> {
    /// The shape's constraints, in declaration order.
    pub(crate) fn constraints(&self) -> &[ResolvedConstraint<'a>] {
        &self.constraints[..]
    }

    /// The shape's own property shapes, in declaration order.
    pub(crate) fn properties(&self) -> &[(&'a PropertyShape, PropertyPlan<'a>)] {
        &self.properties[..]
    }
}

/// The focus-node-independent state of one property shape: its parent's plan plus
/// its own lowering.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PropertyPlan<'a> {
    edge: Option<(&'a crate::shapes::PropertyReference, &'a [LoweredExpr])>,
    plan: ShapePlan<'a>,
    lowered: &'a LoweredProperty,
}

impl<'a> PropertyPlan<'a> {
    pub(crate) fn conditions(
        self,
        property: &'a PropertyShape,
    ) -> Result<
        impl Iterator<Item = Result<ShapePlan<'a>, crate::error::ShapesError>> + 'a,
        crate::error::ShapesError,
    > {
        self.plan
            .conditions(&property.id, self.lowered.conditions_catalog)
    }

    /// The one prepared property body an identity edge names.
    pub(crate) fn from_reference(
        definition: ShapePlan<'a>,
        edge: &'a crate::shapes::PropertyReference,
        deactivated_when: &'a [LoweredExpr],
    ) -> Result<(&'a PropertyShape, Self), crate::error::ShapesError> {
        let (property, plan) = definition.properties()?.next().ok_or_else(|| {
            crate::error::ShapesError::internal(format!(
                "property reference {} has no prepared property definition",
                edge.target
            ))
        })?;
        Ok((property, plan.with_edge(edge, deactivated_when)))
    }
    pub(crate) fn with_edge(
        mut self,
        edge: &'a crate::shapes::PropertyReference,
        deactivated_when: &'a [LoweredExpr],
    ) -> Self {
        self.edge = Some((edge, deactivated_when));
        self
    }

    pub(crate) const fn edge(&self) -> Option<&'a crate::shapes::PropertyReference> {
        match self.edge {
            Some((edge, _)) => Some(edge),
            None => None,
        }
    }

    pub(crate) fn edge_deactivation(
        &self,
    ) -> impl Iterator<Item = (&'a NodeExpr, &'a LoweredExpr)> + use<'a> {
        self.edge
            .into_iter()
            .flat_map(|(edge, lowered)| edge.deactivated_when.iter().zip(lowered))
    }
    /// This property shape's lowered path.
    #[inline]
    pub(crate) fn path(&self) -> &'a LoweredPath {
        &self.lowered.path
    }

    /// The plan the property shape's own node expressions evaluate under: its
    /// parent's, since `sh:values` and `sh:defaultValue` are evaluated at the
    /// parent's focus node.
    #[inline]
    pub(crate) fn parent(&self) -> ShapePlan<'a> {
        self.plan
    }

    /// The `sh:values` expression paired with its lowering, when the property
    /// shape has one.
    ///
    /// # Errors
    /// Returns an error when the property shape and its lowering disagree on
    /// whether it has one.
    pub(crate) fn values(
        &self,
        property: &'a PropertyShape,
    ) -> Result<Option<(&'a NodeExpr, &'a LoweredExpr)>, crate::error::ShapesError> {
        pair_optional(
            property.values.as_ref(),
            self.lowered.values.as_ref(),
            "sh:values",
        )
    }

    /// The `sh:defaultValue` expression paired with its lowering, when the
    /// property shape has one.
    ///
    /// # Errors
    /// As [`Self::values`].
    pub(crate) fn default_value(
        &self,
        property: &'a PropertyShape,
    ) -> Result<Option<(&'a NodeExpr, &'a LoweredExpr)>, crate::error::ShapesError> {
        pair_optional(
            property.default_value.as_ref(),
            self.lowered.default_value.as_ref(),
            "sh:defaultValue",
        )
    }

    /// The `sh:deactivated` expressions of the property shape, each paired with its
    /// lowering. They are evaluated at the parent's focus node, like `sh:values`.
    ///
    /// # Errors
    /// Returns an error when the property shape and its lowering disagree on how
    /// many it has.
    pub(crate) fn deactivated_when(
        &self,
        property: &'a PropertyShape,
    ) -> Result<
        impl Iterator<Item = (&'a NodeExpr, &'a LoweredExpr)> + use<'a>,
        crate::error::ShapesError,
    > {
        pair(
            &property.deactivated_when,
            &self.lowered.deactivated_when,
            "sh:deactivated",
        )
    }

    /// The reifier `sh:deactivated` expressions of the property shape's constraint
    /// `which`, each paired with its lowering; none when no annotation states one.
    ///
    /// # Errors
    /// Returns an error when the annotations and their lowering disagree.
    pub(crate) fn constraint_deactivation(
        &self,
        property: &'a PropertyShape,
        which: AnnotatedConstraint,
    ) -> Result<
        impl Iterator<Item = (&'a NodeExpr, &'a LoweredExpr)> + use<'a>,
        crate::error::ShapesError,
    > {
        pair_annotation(
            &property.constraint_annotations,
            &self.lowered.annotation_deactivations,
            which,
        )
    }

    /// This property shape's constraints, each paired with its lowering.
    ///
    /// # Errors
    /// Returns an error when the property shape and its lowering disagree on how
    /// many constraints it has.
    pub(crate) fn constraints(
        &self,
        property: &'a PropertyShape,
    ) -> Result<
        impl Iterator<Item = (&'a Constraint, &'a LoweredConstraint)>,
        crate::error::ShapesError,
    > {
        pair(
            &property.constraints,
            &self.lowered.constraints,
            "property shape",
        )
    }

    /// The property shapes nested under this one, each paired with its lowering.
    ///
    /// # Errors
    /// Returns an error when the property shape and its lowering disagree on how
    /// many nested property shapes it has.
    pub(crate) fn properties(
        &self,
        property: &'a PropertyShape,
    ) -> Result<impl Iterator<Item = (&'a PropertyShape, Self)>, crate::error::ShapesError> {
        let plan = self.plan;
        Ok(pair(
            &property.property_shapes,
            &self.lowered.properties,
            "property shape",
        )?
        .map(move |(nested, lowered)| {
            (
                nested,
                Self {
                    plan,
                    lowered,
                    edge: None,
                },
            )
        }))
    }

    /// The reifier shapes of this property shape, each paired with its lowering.
    ///
    /// # Errors
    /// Returns an error when the property shape and its lowering disagree on how
    /// many reifier shapes it has.
    pub(crate) fn reifiers(
        &self,
        property: &'a PropertyShape,
    ) -> Result<impl Iterator<Item = (&'a Shape, ShapePlan<'a>)>, crate::error::ShapesError> {
        let plan = self.plan;
        Ok(pair(
            &property.reifier_shapes,
            &self.lowered.reifiers,
            "property shape",
        )?
        .map(move |(shape, lowered)| (shape, plan.nested(shape, lowered))))
    }
}

// ── The constraint the evaluator receives ───────────────────────────────────────

/// A list of shapes reached through one constraint, paired with its lowering.
///
/// Borrowed and `Copy`: `sh:and` over twenty shapes must not allocate a plan
/// vector once per focus node, which is exactly the growth term this lowering
/// removes.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ShapeList<'a> {
    shapes: &'a [Shape],
    lowered: &'a [LoweredShape],
}

impl<'a> ShapeList<'a> {
    pub(crate) fn disjoint_guards(&self, plan: ShapePlan<'a>) -> bool {
        crate::recursion::guards::xone_positive(
            plan.shape(),
            self.shapes,
            plan.model().map(Arc::as_ref),
        )
    }

    /// The plan for each shape of the list, in declaration order.
    #[inline]
    pub(crate) fn iter(&self, plan: ShapePlan<'a>) -> impl Iterator<Item = ShapePlan<'a>> {
        self.shapes
            .iter()
            .zip(self.lowered.iter())
            .map(move |(shape, lowered)| plan.nested(shape, lowered))
    }
}

/// The `sh:closed sh:ByTypes` half of a planned `sh:closed`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ClosedByTypes<'a> {
    /// The dataset identity of `rdf:type`; `None` when this data graph interns
    /// no `rdf:type`, so no value node has a type.
    pub(crate) rdf_type: Option<TermId>,
    /// Each type's permitted properties, by the type's dataset identity.
    pub(crate) types: &'a FastMap<TermId, FastSet<TermId>>,
}

/// One range-facet bound, paired with the numeric parse the lowering already did.
///
/// `Copy` and borrowed: a facet compared against a million value nodes reads the
/// same two fields a million times and parses nothing.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RangeBound<'a> {
    /// The DECLARED bound term, verbatim. Still carried because the temporal
    /// fall-through compares the bound as a term, and because a violation's
    /// message-free report never needs it but the comparison always does.
    term: &'a Term,
    /// Its stage-0 numeric parse — see [`BoundParse`] for why `None` is an
    /// ordinary answer and never an error.
    numeric: &'a BoundParse,
}

impl<'a> RangeBound<'a> {
    /// The declared bound term.
    #[inline]
    pub(crate) fn term(&self) -> &'a Term {
        self.term
    }

    /// The bound's numeric value, or `None` when it has none.
    #[inline]
    pub(crate) const fn numeric(&self) -> Option<&'a purrdf_xsd::XsdValue> {
        self.numeric.as_ref()
    }
}

/// The compared side of a property-pair constraint (SHACL 1.2 Core §7.6):
/// "the set of nodes that can be reached from the focus node via $path".
#[derive(Clone, Copy, Debug)]
pub(crate) enum PairPath<'a> {
    /// A predicate path: the IRI's dataset identity, resolved at bind. `None`
    /// means this data graph interns no such IRI, so the path reaches nothing.
    Predicate(Option<TermId>),
    /// Any other well-formed SHACL property path, evaluated from the focus node.
    Path(&'a LoweredPath),
}

/// The resolved classes of one `sh:class` value, in the form its lowering chose
/// (see [`LoweredClasses`]).
#[derive(Clone, Copy, Debug)]
pub(crate) enum PlannedClasses<'a> {
    /// One class's dataset identity; `None` when this data graph does not intern it.
    One(Option<TermId>),
    /// The interned identities of two or more classes.
    AnyOf(&'a FastSet<TermId>),
}

impl PlannedClasses<'_> {
    /// Whether no class resolved to a dataset identity, so nothing is an instance
    /// of any of them.
    #[inline]
    pub(crate) fn is_empty(self) -> bool {
        match self {
            Self::One(class) => class.is_none(),
            Self::AnyOf(classes) => classes.is_empty(),
        }
    }

    /// Whether `is_instance` holds for ANY resolved class — the disjunction SHACL
    /// 1.2 Core §4.1.1 states over the members of the value.
    #[inline]
    pub(crate) fn any(self, mut is_instance: impl FnMut(TermId) -> bool) -> bool {
        match self {
            Self::One(class) => class.is_some_and(is_instance),
            Self::AnyOf(classes) => classes.iter().any(|&class| is_instance(class)),
        }
    }
}

/// ONE constraint, with every derivation it needs that does not depend on the
/// focus node already resolved.
///
/// This is what stage 2 is allowed to see. There is no dataset in it and no way to
/// reach one: an `sh:in` arrives as the interned id set, an `sh:class` as the
/// class's identity, a property-pair constraint as its predicate's identity. A
/// constraint evaluated against a million focus nodes resolves each of those
/// exactly once, at bind, because there is nothing left here to re-resolve them
/// FROM.
#[derive(Clone, Copy, Debug)]
pub(crate) enum PlannedConstraint<'a> {
    /// An identity reference into an already lowered shared definition table.
    Reference(ShapePlan<'a>),
    PropertyReference {
        definition: ShapePlan<'a>,
        edge: &'a crate::shapes::PropertyReference,
        deactivated_when: &'a [LoweredExpr],
    },
    /// `sh:class` — the dataset identities of the value's classes, resolved at
    /// bind; a value node conforms when it is an instance of ANY of them.
    ///
    /// An EMPTY resolution means this data graph interns no term for any of the
    /// classes, so nothing can be an instance of them and every value node
    /// violates. That is a verdict, not a failure to compute one.
    Class(PlannedClasses<'a>),
    /// `sh:datatype` — the permitted datatype IRIs (any one matches).
    Datatype(&'a [NamedNode]),
    /// `sh:nodeKind` — the permitted node kinds (any one matches).
    NodeKind(&'a [NodeKindValue]),
    /// `sh:minCount` — the minimum value-node count.
    MinCount(u64),
    /// `sh:maxCount` — the maximum value-node count.
    MaxCount(u64),
    /// `sh:in` — the allowed values and their interned identities.
    In {
        /// The declared allowed values, for the non-interned value-node fallback.
        allowed: &'a [Term],
        /// The interned identities of those values. A member this data graph does
        /// not intern is absent, which is correct: the interner is injective, so it
        /// could not have equalled an interned value node anyway, and the only
        /// value node it could still match falls back to term equality on
        /// [`Self::In::allowed`].
        ids: &'a FastSet<TermId>,
    },
    /// `sh:hasValue` — the required value and its identity.
    HasValue {
        /// The declared required value.
        required: &'a Term,
        /// Its dataset identity; `None` when this data graph interns no such term.
        id: Option<TermId>,
    },
    /// `sh:pattern` — the regex, its flags and the constraint's own compiled cache.
    Pattern {
        /// The regex source text.
        regex: &'a str,
        /// The optional regex flags.
        flags: Option<&'a String>,
        /// The once-compiled regex cache carried by the constraint itself.
        compiled: &'a OnceLock<
            Result<purrdf_core::xsd_regex::CompiledPattern, purrdf_core::xsd_regex::XsdRegexError>,
        >,
    },
    /// `sh:minLength` — the minimum lexical length.
    MinLength(u64),
    /// `sh:maxLength` — the maximum lexical length.
    MaxLength(u64),
    /// `sh:uniqueLang` — whether uniqueness of language tags is required.
    UniqueLang(bool),
    /// `sh:languageIn` — the permitted language tags.
    LanguageIn(&'a [String]),
    /// `sh:not` — the plan of the shape the node must NOT conform to.
    Not(ShapePlan<'a>),
    /// `sh:closed` — the identities of every predicate the shape permits.
    Closed {
        /// The dataset identity of every predicate permitted whatever the value
        /// node's types: under `sh:closed true` the shape's simple-predicate
        /// property paths together with `sh:ignoredProperties`, under
        /// `sh:closed sh:ByTypes` `sh:ignoredProperties` and `rdf:type` — unioned
        /// at stage 0 and resolved at stage 1. Probed by the predicate id of a
        /// focus node's outgoing quad, so nothing is materialized to decide
        /// whether that quad is permitted.
        permitted: &'a FastSet<TermId>,
        /// The `sh:closed sh:ByTypes` half; `None` under `sh:closed true`.
        by_types: Option<ClosedByTypes<'a>>,
    },
    /// `sh:minInclusive` — the declared bound and its stage-0 numeric parse.
    MinInclusive(RangeBound<'a>),
    /// `sh:maxInclusive` — the declared bound and its stage-0 numeric parse.
    MaxInclusive(RangeBound<'a>),
    /// `sh:minExclusive` — the declared bound and its stage-0 numeric parse.
    MinExclusive(RangeBound<'a>),
    /// `sh:maxExclusive` — the declared bound and its stage-0 numeric parse.
    MaxExclusive(RangeBound<'a>),
    /// `sh:and` — the plans of the conjuncts.
    And(ShapeList<'a>),
    /// `sh:or` — the plans of the disjuncts.
    Or(ShapeList<'a>),
    /// `sh:xone` — the plans of the alternatives.
    Xone(ShapeList<'a>),
    /// `sh:node` — the plan of the referenced shape.
    Node(ShapePlan<'a>),
    /// `sh:sparql` — the query text and its overrides.
    Sparql {
        /// The SPARQL SELECT query text.
        select: &'a str,
        /// The per-constraint message overrides (empty for none).
        messages: &'a [crate::term::Literal],
        /// The per-constraint severity override.
        severity: &'a Option<crate::report::Severity>,
        /// The result annotations the constraint declares.
        annotations: &'a [crate::shapes::ResultAnnotation],
    },
    /// `sh:equals` — the compared path.
    Equals(PairPath<'a>),
    /// `sh:disjoint` — the compared path.
    Disjoint(PairPath<'a>),
    /// `sh:subsetOf` — the compared path.
    SubsetOf(PairPath<'a>),
    /// `sh:lessThan` — the compared path.
    LessThan(PairPath<'a>),
    /// `sh:lessThanOrEquals` — the compared path.
    LessThanOrEquals(PairPath<'a>),
    /// `sh:qualifiedValueShape` — the qualified shape's plan and its counts.
    QualifiedValueShape {
        /// The plan of the qualified value shape.
        shape: ShapePlan<'a>,
        /// The plans of the sibling qualified value shapes.
        siblings: ShapeList<'a>,
        /// `sh:qualifiedMinCount`.
        min_count: Option<u64>,
        /// `sh:qualifiedMaxCount`.
        max_count: Option<u64>,
        /// `sh:qualifiedValueShapesDisjoint`.
        disjoint: bool,
    },
    /// `sh:expression` — the expression, its lowering and its overrides.
    Expression {
        /// The declared node expression.
        expr: &'a NodeExpr,
        /// Its lowering.
        lowered: &'a LoweredExpr,
        /// The per-constraint message overrides (empty for none).
        messages: &'a [crate::term::Literal],
        /// The per-constraint severity override.
        severity: &'a Option<crate::report::Severity>,
    },
    /// `sh:nodeByExpression` — the expression, its lowering, and its shape index.
    NodeByExpression {
        /// The declared node expression producing shape IRIs.
        expr: &'a NodeExpr,
        /// Its lowering.
        lowered: &'a LoweredExpr,
        /// The position of that index's lowering.
        index: u32,
        /// The per-constraint message overrides (empty for none).
        messages: &'a [crate::term::Literal],
        /// The per-constraint severity override.
        severity: &'a Option<crate::report::Severity>,
    },
    /// `sh:minListLength` — the minimum number of list members.
    MinListLength(u64),
    /// `sh:maxListLength` — the maximum number of list members.
    MaxListLength(u64),
    /// `sh:uniqueMembers` — whether list members must be pairwise distinct.
    UniqueMembers(bool),
    /// `sh:memberShape` — the plan of the shape every list member must meet.
    MemberShape(ShapePlan<'a>),
    /// `sh:singleLine` — whether literal value nodes must hold no line break.
    SingleLine(bool),
    /// `sh:rootClass` — the declared roots and their dataset identities,
    /// resolved at bind; a value node conforms when it is an IRI that is a root
    /// or reaches one through `rdfs:subClassOf+`.
    RootClass {
        /// The declared root class IRIs (the reflexive half of `rdfs:subClassOf*`).
        roots: &'a [NamedNode],
        /// The roots this data graph interns.
        ids: &'a FastSet<TermId>,
    },
    /// `sh:someValue` — the plan of the shape at least one value node must meet.
    SomeValue(ShapePlan<'a>),
    /// `sh:uniqueValuesFor` — the slot of the grouping of its shape's target set,
    /// which [`ShapePlan::unique_groups`] resolves against the bound dataset.
    UniqueValuesFor(UniqueSlot),
    /// A SHACL-SPARQL custom constraint component usage.
    Component {
        /// The component IRI.
        component: &'a NamedNode,
        /// The shape node that sourced this usage.
        source_shape: &'a Term,
        /// The parameter bindings.
        bindings: &'a [(String, Term)],
        /// The selected validator.
        validator: &'a ComponentValidator,
        /// The message overrides (empty for none).
        messages: &'a [crate::term::Literal],
        /// The severity override.
        severity: &'a Option<crate::report::Severity>,
        /// The result annotations the selected validator declares.
        annotations: &'a [crate::shapes::ResultAnnotation],
    },
}

impl<'a> ShapePlan<'a> {
    /// Pair one constraint with its lowering, resolving every stage-1 derivation.
    ///
    /// This is the ONE place the declaration and the lowering are matched against
    /// each other, and the match is total over both: a lowering that does not
    /// describe the constraint beside it is refused loudly, because the two are
    /// produced by one walk and consumed by index, so a disagreement is a defect in
    /// this crate rather than in any input.
    ///
    /// # Errors
    /// Returns an error when the lowering does not describe the constraint, or when
    /// it names a slot the walk never handed out.
    #[expect(
        clippy::too_many_lines,
        reason = "one arm per SHACL constraint kind: the list is the point, and splitting it \
                  would hide which kinds are covered"
    )]
    pub(crate) fn planned(
        &self,
        constraint: &'a Constraint,
        lowered: &'a LoweredConstraint,
    ) -> Result<PlannedConstraint<'a>, crate::error::ShapesError> {
        Ok(match (constraint, lowered) {
            (
                Constraint::PropertyReference(edge),
                LoweredConstraint::PropertyReference {
                    catalog,
                    deactivated_when,
                },
            ) => PlannedConstraint::PropertyReference {
                definition: self.indexed(*catalog, &edge.target)?.ok_or_else(|| {
                    format!(
                        "property reference {} is absent from its catalog",
                        edge.target
                    )
                })?,
                edge,
                deactivated_when,
            },
            (Constraint::Reference(target), LoweredConstraint::Reference { catalog }) => {
                PlannedConstraint::Reference(self.indexed(*catalog, target)?.ok_or_else(|| {
                    format!("shape reference {target} is absent from its catalog")
                })?)
            }
            (Constraint::Class(_), LoweredConstraint::Class(LoweredClasses::One(slot))) => {
                PlannedConstraint::Class(PlannedClasses::One(self.binding.term(*slot)?))
            }
            (Constraint::Class(_), LoweredConstraint::Class(LoweredClasses::AnyOf(slot))) => {
                PlannedConstraint::Class(PlannedClasses::AnyOf(self.binding.set(*slot)?))
            }
            (Constraint::Datatype(datatypes), LoweredConstraint::Datatype) => {
                PlannedConstraint::Datatype(datatypes)
            }
            (Constraint::NodeKind(kinds), LoweredConstraint::NodeKind) => {
                PlannedConstraint::NodeKind(kinds)
            }
            (Constraint::MinListLength(n), LoweredConstraint::MinListLength) => {
                PlannedConstraint::MinListLength(*n)
            }
            (Constraint::MaxListLength(n), LoweredConstraint::MaxListLength) => {
                PlannedConstraint::MaxListLength(*n)
            }
            (Constraint::UniqueMembers(unique), LoweredConstraint::UniqueMembers) => {
                PlannedConstraint::UniqueMembers(*unique)
            }
            (Constraint::MemberShape(shape), LoweredConstraint::MemberShape(lowered)) => {
                PlannedConstraint::MemberShape(self.nested(shape, lowered))
            }
            (Constraint::SingleLine(flag), LoweredConstraint::SingleLine) => {
                PlannedConstraint::SingleLine(*flag)
            }
            (Constraint::RootClass(roots), LoweredConstraint::RootClass(slot)) => {
                PlannedConstraint::RootClass {
                    roots,
                    ids: self.binding.set(*slot)?,
                }
            }
            (Constraint::SomeValue(shape), LoweredConstraint::SomeValue(lowered)) => {
                PlannedConstraint::SomeValue(self.nested(shape, lowered))
            }
            (Constraint::UniqueValuesFor { .. }, LoweredConstraint::UniqueValuesFor(slot)) => {
                PlannedConstraint::UniqueValuesFor(*slot)
            }
            (Constraint::MinCount(n), LoweredConstraint::MinCount) => {
                PlannedConstraint::MinCount(*n)
            }
            (Constraint::MaxCount(n), LoweredConstraint::MaxCount) => {
                PlannedConstraint::MaxCount(*n)
            }
            (Constraint::In(allowed), LoweredConstraint::In(slot)) => PlannedConstraint::In {
                allowed,
                ids: self.binding.set(*slot)?,
            },
            (Constraint::HasValue(required), LoweredConstraint::HasValue(slot)) => {
                PlannedConstraint::HasValue {
                    required,
                    id: self.binding.term(*slot)?,
                }
            }
            (
                Constraint::Pattern {
                    regex,
                    flags,
                    compiled,
                },
                LoweredConstraint::Pattern,
            ) => PlannedConstraint::Pattern {
                regex,
                flags: flags.as_ref(),
                compiled,
            },
            (Constraint::MinLength(n), LoweredConstraint::MinLength) => {
                PlannedConstraint::MinLength(*n)
            }
            (Constraint::MaxLength(n), LoweredConstraint::MaxLength) => {
                PlannedConstraint::MaxLength(*n)
            }
            (Constraint::UniqueLang(unique), LoweredConstraint::UniqueLang) => {
                PlannedConstraint::UniqueLang(*unique)
            }
            (Constraint::LanguageIn(tags), LoweredConstraint::LanguageIn) => {
                PlannedConstraint::LanguageIn(tags)
            }
            (Constraint::Not(shape), LoweredConstraint::Not(lowered)) => {
                PlannedConstraint::Not(self.nested(shape, lowered))
            }
            (
                Constraint::Closed { .. },
                LoweredConstraint::Closed {
                    permitted,
                    by_types,
                },
            ) => PlannedConstraint::Closed {
                permitted: self.binding.set(*permitted)?,
                by_types: match by_types {
                    None => None,
                    Some(lowered) => Some(ClosedByTypes {
                        rdf_type: self.binding.term(lowered.rdf_type)?,
                        types: self.binding.closed_types(lowered.index)?,
                    }),
                },
            },
            (Constraint::MinInclusive(bound), LoweredConstraint::MinInclusive(numeric)) => {
                PlannedConstraint::MinInclusive(RangeBound {
                    term: bound,
                    numeric,
                })
            }
            (Constraint::MaxInclusive(bound), LoweredConstraint::MaxInclusive(numeric)) => {
                PlannedConstraint::MaxInclusive(RangeBound {
                    term: bound,
                    numeric,
                })
            }
            (Constraint::MinExclusive(bound), LoweredConstraint::MinExclusive(numeric)) => {
                PlannedConstraint::MinExclusive(RangeBound {
                    term: bound,
                    numeric,
                })
            }
            (Constraint::MaxExclusive(bound), LoweredConstraint::MaxExclusive(numeric)) => {
                PlannedConstraint::MaxExclusive(RangeBound {
                    term: bound,
                    numeric,
                })
            }
            (Constraint::And(shapes), LoweredConstraint::And(lowered)) => {
                PlannedConstraint::And(shape_list(shapes, lowered)?)
            }
            (Constraint::Or(shapes), LoweredConstraint::Or(lowered)) => {
                PlannedConstraint::Or(shape_list(shapes, lowered)?)
            }
            (Constraint::Xone(shapes), LoweredConstraint::Xone(lowered)) => {
                PlannedConstraint::Xone(shape_list(shapes, lowered)?)
            }
            (Constraint::Node(shape), LoweredConstraint::Node(lowered)) => {
                PlannedConstraint::Node(self.nested(shape, lowered))
            }
            (
                Constraint::Sparql {
                    select,
                    messages,
                    severity,
                    annotations,
                },
                LoweredConstraint::Sparql,
            ) => PlannedConstraint::Sparql {
                select,
                messages,
                severity,
                annotations,
            },
            (Constraint::Equals(_), LoweredConstraint::Equals(path)) => {
                PlannedConstraint::Equals(self.pair_path(path)?)
            }
            (Constraint::Disjoint(_), LoweredConstraint::Disjoint(path)) => {
                PlannedConstraint::Disjoint(self.pair_path(path)?)
            }
            (Constraint::SubsetOf(_), LoweredConstraint::SubsetOf(path)) => {
                PlannedConstraint::SubsetOf(self.pair_path(path)?)
            }
            (Constraint::LessThan(_), LoweredConstraint::LessThan(path)) => {
                PlannedConstraint::LessThan(self.pair_path(path)?)
            }
            (Constraint::LessThanOrEquals(_), LoweredConstraint::LessThanOrEquals(path)) => {
                PlannedConstraint::LessThanOrEquals(self.pair_path(path)?)
            }
            (
                Constraint::QualifiedValueShape {
                    shape,
                    siblings,
                    min_count,
                    max_count,
                    disjoint,
                },
                LoweredConstraint::QualifiedValueShape {
                    shape: lowered_shape,
                    siblings: lowered_siblings,
                },
            ) => PlannedConstraint::QualifiedValueShape {
                shape: self.nested(shape, lowered_shape),
                siblings: shape_list(siblings, lowered_siblings)?,
                min_count: *min_count,
                max_count: *max_count,
                disjoint: *disjoint,
            },
            (
                Constraint::Expression {
                    expr,
                    messages,
                    severity,
                },
                LoweredConstraint::Expression(lowered),
            ) => PlannedConstraint::Expression {
                expr,
                lowered,
                messages,
                severity,
            },
            (
                Constraint::NodeByExpression {
                    expr,
                    messages,
                    severity,
                    ..
                },
                LoweredConstraint::NodeByExpression {
                    expr: lowered,
                    index,
                },
            ) => {
                let retained = self
                    .graph
                    .indexes
                    .get(*index as usize)
                    .ok_or_else(|| slot_defect("shape-index", *index))?;
                if retained.cell.get().is_none() {
                    return Err(crate::error::ShapesError::internal(
                        "the shapes graph's shape index was never filled",
                    ));
                }
                PlannedConstraint::NodeByExpression {
                    expr,
                    lowered,
                    index: *index,
                    messages,
                    severity,
                }
            }
            (
                Constraint::Component {
                    component,
                    source_shape,
                    bindings,
                    validator,
                    messages,
                    severity,
                    annotations,
                },
                LoweredConstraint::Component,
            ) => PlannedConstraint::Component {
                component,
                source_shape,
                bindings,
                validator,
                messages,
                severity,
                annotations,
            },
            (constraint, lowered) => {
                return Err(lowering_defect(constraint_kind(constraint), lowered));
            }
        })
    }
}

/// Pair a shape list with its lowering, refusing a length mismatch loudly.
fn shape_list<'a>(
    shapes: &'a [Shape],
    lowered: &'a [LoweredShape],
) -> Result<ShapeList<'a>, crate::error::ShapesError> {
    if shapes.len() != lowered.len() {
        return Err(crate::error::ShapesError::internal(format!(
            "internal validation-plan defect: a constraint declares {} shape(s) but its lowering \
             holds {}, so the shape lowering and the shape it lowered have diverged",
            shapes.len(),
            lowered.len()
        )));
    }
    Ok(ShapeList { shapes, lowered })
}

/// The SHACL spelling of a constraint kind, for a plan-defect message.
///
/// Wildcard-free so a new constraint kind has to be named here too: a defect
/// message that could not say WHICH constraint diverged would send a reader back
/// to the shapes graph rather than to the walk.
fn constraint_kind(constraint: &Constraint) -> &'static str {
    match constraint {
        Constraint::Reference(_) => "a shape identity reference",
        Constraint::PropertyReference(_) => "sh:property",
        Constraint::Class(_) => "sh:class",
        Constraint::Datatype(_) => "sh:datatype",
        Constraint::NodeKind(_) => "sh:nodeKind",
        Constraint::MinCount(_) => "sh:minCount",
        Constraint::MaxCount(_) => "sh:maxCount",
        Constraint::In(_) => "sh:in",
        Constraint::HasValue(_) => "sh:hasValue",
        Constraint::Pattern { .. } => "sh:pattern",
        Constraint::MinLength(_) => "sh:minLength",
        Constraint::MaxLength(_) => "sh:maxLength",
        Constraint::UniqueLang(_) => "sh:uniqueLang",
        Constraint::LanguageIn(_) => "sh:languageIn",
        Constraint::Not(_) => "sh:not",
        Constraint::Closed { .. } => "sh:closed",
        Constraint::MinInclusive(_) => "sh:minInclusive",
        Constraint::MaxInclusive(_) => "sh:maxInclusive",
        Constraint::MinExclusive(_) => "sh:minExclusive",
        Constraint::MaxExclusive(_) => "sh:maxExclusive",
        Constraint::And(_) => "sh:and",
        Constraint::Or(_) => "sh:or",
        Constraint::Xone(_) => "sh:xone",
        Constraint::Node(_) => "sh:node",
        Constraint::Sparql { .. } => "sh:sparql",
        Constraint::Equals(_) => "sh:equals",
        Constraint::Disjoint(_) => "sh:disjoint",
        Constraint::SubsetOf(_) => "sh:subsetOf",
        Constraint::LessThan(_) => "sh:lessThan",
        Constraint::LessThanOrEquals(_) => "sh:lessThanOrEquals",
        Constraint::QualifiedValueShape { .. } => "sh:qualifiedValueShape",
        Constraint::Expression { .. } => "sh:expression",
        Constraint::NodeByExpression { .. } => "sh:nodeByExpression",
        Constraint::MinListLength(_) => "sh:minListLength",
        Constraint::MaxListLength(_) => "sh:maxListLength",
        Constraint::UniqueMembers(_) => "sh:uniqueMembers",
        Constraint::MemberShape(_) => "sh:memberShape",
        Constraint::SingleLine(_) => "sh:singleLine",
        Constraint::RootClass(_) => "sh:rootClass",
        Constraint::SomeValue(_) => "sh:someValue",
        Constraint::UniqueValuesFor { .. } => "sh:uniqueValuesFor",
        Constraint::Component { .. } => "a SHACL-SPARQL constraint component",
    }
}

// ── The lowered node expression, as the expression evaluator reads it ───────────

impl LoweredExpr {
    /// Whether this lowering recorded a CONSTANT class — a `shnex:instancesOf`
    /// whose operand is an IRI, resolved at bind — rather than one computed at
    /// evaluation.
    #[inline]
    pub(crate) const fn has_constant_class(&self) -> bool {
        self.class.is_some()
    }

    /// The identity of the constant class this lowering recorded, or `None` when
    /// the data graph interns no such class (which has no instances).
    ///
    /// # Errors
    /// Returns an error when this lowering recorded no constant class (see
    /// [`Self::has_constant_class`]), or when its slot is not one the binding
    /// holds — both defects in the walk.
    #[inline]
    pub(crate) fn constant_class_id(
        &self,
        plan: ShapePlan<'_>,
    ) -> Result<Option<TermId>, crate::error::ShapesError> {
        let slot = self.class.ok_or_else(|| {
            crate::error::ShapesError::internal(
                "internal validation-plan defect: a constant shnex:instancesOf class was read from a \
             lowering that records none",
            )
        })?;
        plan.binding.term(slot)
    }

    /// The `position`-th path this expression names.
    ///
    /// # Errors
    /// Returns an error when the lowering holds no such path.
    #[inline]
    pub(crate) fn path(&self, position: usize) -> Result<&LoweredPath, crate::error::ShapesError> {
        self.paths
            .get(position)
            .ok_or_else(|| expr_defect("path", position, self.paths.len()))
    }

    /// The `position`-th shape this expression names, as a plan under `plan`.
    ///
    /// # Errors
    /// Returns an error when the lowering holds no such shape.
    #[inline]
    pub(crate) fn shape<'a>(
        &'a self,
        plan: ShapePlan<'a>,
        position: usize,
        shape: &'a Shape,
    ) -> Result<ShapePlan<'a>, crate::error::ShapesError> {
        let lowered = self
            .shapes
            .get(position)
            .ok_or_else(|| expr_defect("shape", position, self.shapes.len()))?;
        Ok(plan.nested(shape, lowered))
    }

    /// The `position`-th sub-expression's lowering.
    ///
    /// # Errors
    /// Returns an error when the lowering holds no such operand.
    #[inline]
    pub(crate) fn operand(&self, position: usize) -> Result<&Self, crate::error::ShapesError> {
        self.operands
            .get(position)
            .ok_or_else(|| expr_defect("operand", position, self.operands.len()))
    }

    /// The position of the shape index this expression resolves IRIs against.
    ///
    /// # Errors
    /// Returns an error when the lowering records none.
    #[inline]
    pub(crate) fn index(&self) -> Result<u32, crate::error::ShapesError> {
        self.index.ok_or_else(|| {
            crate::error::ShapesError::internal(
                "internal validation-plan defect: a computed shape argument was evaluated against a \
             lowering that records no shape index, so the shapes it resolves to were never lowered",
            )
        })
    }

    /// The rendered single-row SELECT that evaluates this function-call
    /// expression.
    ///
    /// # Errors
    /// Returns an error when the lowering beside a function call records no query
    /// text, which — like every other slot here — is a defect in the walk rather
    /// than anything an input can cause.
    #[inline]
    pub(crate) fn scalar_query(&self) -> Result<&str, crate::error::ShapesError> {
        self.query.as_deref().ok_or_else(|| {
            crate::error::ShapesError::internal(
                "internal validation-plan defect: a function-call node expression was evaluated \
             against a lowering that records no query text, so its callee was never rendered",
            )
        })
    }

    /// The original-domain identity of the function this expression calls.
    ///
    /// # Errors
    /// Returns an error when the lowering records none.
    #[inline]
    pub(crate) fn body_key(&self) -> Result<FunctionKey, crate::error::ShapesError> {
        self.body.ok_or_else(|| {
            crate::error::ShapesError::internal(
                "internal validation-plan defect: a custom node-expression call was evaluated against \
             a lowering that records no function IRI, so its body was never lowered",
            )
        })
    }
}

/// The message an expression lowering that is short of an operand is refused with.
#[cold]
fn expr_defect(what: &str, position: usize, held: usize) -> crate::error::ShapesError {
    crate::error::ShapesError::internal(format!(
        "internal validation-plan defect: a node expression asked for {what} {position} of a \
         lowering holding {held}, so the expression and its lowering have diverged"
    ))
}

/// Pair an AST slice with its lowering, refusing a length mismatch loudly.
///
/// A mismatch is a defect in the walk — the two are produced together and consumed
/// by index — so it is an `Err` rather than a truncating `zip`, which would silently
/// stop evaluating the constraints past the shorter of the two.
fn pair<'a, A, B>(
    ast: &'a [A],
    lowered: &'a [B],
    what: &str,
) -> Result<impl Iterator<Item = (&'a A, &'a B)>, crate::error::ShapesError> {
    if ast.len() != lowered.len() {
        return Err(crate::error::ShapesError::internal(format!(
            "internal validation-plan defect: a {what} declares {} item(s) but its lowering holds \
             {}, so the shape lowering and the shape it lowered have diverged",
            ast.len(),
            lowered.len()
        )));
    }
    Ok(ast.iter().zip(lowered.iter()))
}

/// The reifier `sh:deactivated` expressions of the annotation of constraint `which`,
/// paired with their lowerings; none when no annotation names `which`.
///
/// `lowered` is positionally parallel to `annotations`.
fn pair_annotation<'a>(
    annotations: &'a [ConstraintAnnotation],
    lowered: &'a [Box<[LoweredExpr]>],
    which: AnnotatedConstraint,
) -> Result<
    impl Iterator<Item = (&'a NodeExpr, &'a LoweredExpr)> + use<'a>,
    crate::error::ShapesError,
> {
    if annotations.len() != lowered.len() {
        return Err(crate::error::ShapesError::internal(format!(
            "internal validation-plan defect: a shape declares {} constraint annotation(s) but \
             its lowering holds {}, so the shape lowering and the shape it lowered have diverged",
            annotations.len(),
            lowered.len()
        )));
    }
    match annotations
        .iter()
        .zip(lowered.iter())
        .find(|(annotation, _)| annotation.constraint == which)
    {
        Some((annotation, lowered)) => pair(
            &annotation.deactivated_when,
            lowered,
            "reifier sh:deactivated",
        ),
        None => pair(&[], &[], "reifier sh:deactivated"),
    }
}

/// Pair an optional AST node with its optional lowering, refusing when exactly one
/// of the two is present — the single-item twin of [`pair`].
fn pair_optional<'a, A, B>(
    ast: Option<&'a A>,
    lowered: Option<&'a B>,
    what: &str,
) -> Result<Option<(&'a A, &'a B)>, crate::error::ShapesError> {
    match (ast, lowered) {
        (Some(ast), Some(lowered)) => Ok(Some((ast, lowered))),
        (None, None) => Ok(None),
        (ast, _) => Err(crate::error::ShapesError::internal(format!(
            "internal validation-plan defect: a shape {} {what} but its lowering {}, so \
             the shape lowering and the shape it lowered have diverged",
            if ast.is_some() {
                "declares"
            } else {
                "declares no"
            },
            if ast.is_some() {
                "holds none"
            } else {
                "holds one"
            },
        ))),
    }
}

// ── Prepared targets ────────────────────────────────────────────────────────────

/// Dataset-bound target predicates used by a prepared validator.
///
/// Core targets are retained as compact membership indexes instead of eagerly
/// expanding every target node. A bounded request can therefore test only its
/// supplied candidates. Explicit, SHACL-SPARQL, where (`sh:targetWhere`),
/// node-expression (`sh:targetNode [ … ]`) and explicit-shape (`sh:shape` in the
/// data graph) target results are resolved once at preparation, into
/// `explicit_ids` / `explicit_foreign`, because none of them can be answered
/// through a Core pattern lookup.
///
/// A SHACL-SPARQL target that declares `sh:ask` is the exception (SHACL-AF §3.1): its
/// SELECT still defines the target nodes a whole validation enumerates, held in
/// `enumerated_ids` / `enumerated_foreign`, but a CANDIDATE is a target node exactly
/// when its ASK, with `$this` pre-bound to the candidate, is true — so candidate
/// membership reads `asks`. The ASK's answer is confirmed against that target's own
/// SELECT results ([`crate::engine::AskTarget`]): the two state one target, and a
/// disagreement is refused rather than decided by either.
#[derive(Debug, Default)]
pub(crate) struct PreparedTargets {
    pub(crate) explicit_ids: IdSet,
    pub(crate) explicit_foreign: FastSet<Term>,
    pub(crate) target_class_ids: IdSet,
    pub(crate) subject_predicates: IdSet,
    pub(crate) object_predicates: IdSet,
    /// The SELECT results of every SHACL-SPARQL target that declares `sh:ask`: what a
    /// whole validation enumerates, and nothing a candidate check reads.
    pub(crate) enumerated_ids: IdSet,
    /// [`Self::enumerated_ids`]' results the dataset does not intern.
    pub(crate) enumerated_foreign: FastSet<Term>,
    /// Every SHACL-SPARQL target that declares `sh:ask`: its ASK, which a candidate check
    /// runs with `$this` pre-bound to the candidate, paired with its own SELECT's result
    /// set, which the ASK's answer is confirmed against.
    pub(crate) asks: Vec<Arc<crate::engine::AskTarget>>,
}

// ── The walk ────────────────────────────────────────────────────────────────────

/// The accumulator the one total shape walk carries.
///
/// It is a struct rather than a bare set because the walk has to be cycle-safe: a
/// custom node-expression function's `sh:bodyExpression` may CALL the very function
/// it belongs to (SHACL 1.2 Node Expressions §6.1/§6.2 hold the body by reference
/// precisely so that is expressible), so the IR genuinely contains a cycle. Walking
/// it without a record of the bodies already entered would recurse until the native
/// stack was exhausted — an ABORT, not an error any caller could handle.
#[derive(Default)]
struct ShapeWalk {
    owner: Option<Arc<crate::shapes::ModelOwner>>,
    /// The catalog whose bare definitions are currently being lowered.
    current_catalog: Option<u32>,
    definition_footprints: purrdf_core::SmallVec<[FootprintWalk; 2]>,
    root_targets: bool,
    /// Bare definitions waiting to be lowered, without recursive graph descent.
    pending_definitions: purrdf_lex::walk::WorkList<(u32, Term), 16>,
    /// Every class IRI the walk has reached.
    classes: FastSet<NamedNode>,
    /// Every term whose dataset identity a lowered node will need, in slot order.
    terms: Vec<Term>,
    /// Every id set a lowered node will need, as a range over [`Self::terms`].
    sets: Vec<std::ops::Range<u32>>,
    /// The `sh:nodeByExpression` / `shnex:conformsToShape` shape indexes already
    /// walked, in the order their positions were handed out.
    ///
    /// A shapes graph has exactly one such index, shared by `Arc` across every
    /// constraint that resolves against it — including the constraints of the
    /// shapes the index itself holds. Walking it a second time from one of those
    /// would not terminate, so it is entered once per walk and every later
    /// constraint is handed the position of the entry already made.
    indexes: Vec<LoweredIndex>,
    /// The custom node-expression function bodies already lowered, by domain and declaration. A body
    /// names the same classes and resolves the same terms at every call site, so
    /// once is enough — and once is also all a cyclic body can be given.
    bodies: FastMap<FunctionKey, LoweredFunction>,
    /// The function identities whose bodies are currently being lowered, so a body that
    /// calls its own function records the call and stops rather than recursing.
    in_flight: Vec<FunctionKey>,
    /// The dependency footprint accumulating alongside the lowering. It drives no
    /// recursion of its own: every visit below hands it what the lowering walk
    /// just reached, at the node the lowering walk is standing on.
    footprint: FootprintWalk,
    /// Every `sh:uniqueValuesFor` constraint lowered so far, in slot order.
    unique_values: Vec<UniqueSpec>,
    /// Every `sh:closed sh:ByTypes` index lowered so far, in position order.
    closed_types: Vec<LoweredTypeIndex>,
    /// Counts conditions and dynamic deactivations that can fail before validation.
    /// A shape's closure holds one exactly when this grew while it was lowered.
    exhaustive_sources: usize,
    /// How many references to a shape or body not lowered inline the walk has met
    /// (see [`LoweredShape::reaches_opaque`]).
    opaque_references: usize,
    /// The position each shared `sh:closed sh:ByTypes` index was lowered at, by
    /// the address of its `Arc` allocation — so a shapes graph's one index is
    /// lowered once however many constraints share it.
    closed_type_positions: FastMap<usize, u32>,
}

impl ShapeWalk {
    fn reference_index(
        &mut self,
        reference: &crate::shapes::link::ShapeIndexRef,
    ) -> LoweringResult<u32> {
        let model = self
            .owner
            .as_ref()
            .ok_or(PreparationRefusal::UnboundModel)?;
        let index = reference
            .upgrade()
            .ok_or(PreparationRefusal::ExpiredIndex)?;
        if !Arc::ptr_eq(&model.index, &index) {
            return Err(PreparationRefusal::ForeignIndex);
        }
        self.index_position(&index, false)
    }
    /// Record `term` and hand back the slot its dataset identity will occupy.
    fn slot(&mut self, term: Term) -> TermSlot {
        let slot = self.terms.len();
        self.terms.push(term);
        // The row is indexed by a `u32`, so a shapes graph naming more than four
        // billion distinct constants would silently alias two of them. No parse can
        // reach that from any input a machine can hold, and the alternative to
        // saying so is an index type that costs eight bytes in every lowered node.
        debug_assert!(
            u32::try_from(slot).is_ok(),
            "term slot row overflowed a u32"
        );
        slot as TermSlot
    }

    /// Record an id SET over `terms` and hand back its slot.
    fn set_slot(&mut self, terms: impl IntoIterator<Item = Term>) -> SetSlot {
        let start = self.terms.len() as u32;
        self.terms.extend(terms);
        let end = self.terms.len() as u32;
        let slot = self.sets.len();
        self.sets.push(start..end);
        slot as SetSlot
    }

    /// Lower a `sh:closed sh:ByTypes` index — once per shared allocation — and
    /// hand back its position.
    fn closed_type_index(&mut self, index: &Arc<crate::shapes::ClosedTypeIndex>) -> u32 {
        // The address is a stable identity only while the allocation lives, and
        // it does: the walk borrows the shapes that hold every such `Arc`.
        let address = Arc::as_ptr(index).addr();
        if let Some(&position) = self.closed_type_positions.get(&address) {
            return position;
        }
        let mut entries = Vec::with_capacity(index.entries().len());
        for (ty, properties) in index.entries() {
            let ty = self.slot(ty.clone());
            let start = self.terms.len() as u32;
            self.terms.extend(
                properties
                    .iter()
                    .map(|property| Term::NamedNode(property.clone())),
            );
            let end = self.terms.len() as u32;
            entries.push((ty, start..end));
        }
        let position = self.closed_types.len() as u32;
        self.closed_types.push(LoweredTypeIndex {
            entries: entries.into_boxed_slice(),
        });
        self.closed_type_positions.insert(address, position);
        position
    }

    /// Record `class` as a planned class AND hand back the slot its own dataset
    /// identity will occupy.
    ///
    /// Both, from one call, because the two answers have different consumers and
    /// deriving them separately is precisely how the two would come to disagree:
    /// the catalog answers target resolution by IRI, the slot answers the
    /// constraint evaluator by index, and §8's binding test exists to keep them
    /// honest about being one walk's output.
    fn class_slot(&mut self, class: &NamedNode) -> TermSlot {
        self.classes.insert(class.clone());
        self.slot(Term::NamedNode(class.clone()))
    }

    /// Record every member of one `sh:class` value as a planned class AND hand
    /// back where their identities resolve — [`Self::class_slot`] for a value
    /// that names one class or a SHACL list of them: a term slot for one class,
    /// the slot of their identity SET for two or more.
    fn class_slots(&mut self, classes: &[NamedNode]) -> LoweredClasses {
        if let [class] = classes {
            return LoweredClasses::One(self.class_slot(class));
        }
        for class in classes {
            self.classes.insert(class.clone());
        }
        LoweredClasses::AnyOf(
            self.set_slot(classes.iter().map(|class| Term::NamedNode(class.clone()))),
        )
    }

    /// Seal the walk into the lowering it produced.
    fn finish(mut self, shapes: Vec<LoweredShape>) -> LoweringResult<LoweredShapes> {
        self.lower_pending_definitions()?;
        for index in &mut self.indexes {
            index.requested = FastMap::default();
        }
        // Reverse and lower every trigger chain HERE, once per shapes graph.
        //
        // The change expansion runs a trigger backwards, and the reversal is a
        // rewrite of the path STRUCTURE — `^(a/b)` becomes `^b/^a` — that depends on
        // the shapes graph alone. Doing it at expansion time instead rebuilt the
        // whole `Path` subtree once per trigger and then walked the rebuilt clone
        // with the `Path`-driven evaluator, re-hashing each predicate IRI into the
        // dataset dictionary at every step of every changed row. Reversing into a
        // `LoweredPath` means the expansion reads the same binding-row slots the
        // validation hot path reads, on the same evaluator.
        let mut main = std::mem::take(&mut self.footprint);
        let mut definitions = std::mem::take(&mut self.definition_footprints);
        let footprint = crate::footprint::resolve(&mut main, &mut definitions, |chain| {
            lower_path(&crate::path::invert(chain), &mut self)
        })?;
        Ok(LoweredShapes {
            terms: self.terms.into_boxed_slice(),
            sets: self.sets.into_boxed_slice(),
            shapes: shapes.into_boxed_slice(),
            classes: Arc::new(ClassCatalog::from_walk(self.classes)),
            indexes: self.indexes.into_boxed_slice(),
            bodies: self.bodies,
            no_targets: PreparedTargets::default(),
            footprint,
            unique_values: self.unique_values.into_boxed_slice(),
            closed_types: self.closed_types.into_boxed_slice(),
            any_exhaustive_source: self.exhaustive_sources > 0,
        })
    }

    /// Register an original domain. Static references request only their actual
    /// destination; computed references admit every possible destination once.
    fn index_position(
        &mut self,
        index: &Arc<OnceLock<FastMap<Term, Shape>>>,
        definitions: bool,
    ) -> LoweringResult<u32> {
        if !definitions {
            // A computed reference chooses its destination at evaluation.
            self.opaque_references += 1;
        }
        let owner = self.owner.clone().ok_or(PreparationRefusal::UnboundModel)?;
        if !Arc::ptr_eq(&owner.index, index) {
            return Err(PreparationRefusal::ForeignIndex);
        }
        let cell = Arc::as_ptr(index).addr();
        let position = if let Some(position) = self.indexes.iter().position(|entry| {
            Arc::as_ptr(&entry.cell).addr() == cell && Arc::ptr_eq(&entry.owner, &owner)
        }) {
            position as u32
        } else {
            let position = self.indexes.len() as u32;
            if self.indexes.is_empty() {
                self.indexes.reserve_exact(1);
            }
            let footprint = self.definition_footprints.len();
            self.definition_footprints.push(FootprintWalk::definition());
            self.indexes.push(LoweredIndex {
                cell: Arc::clone(index),
                owner,
                requested: FastMap::default(),
                footprint,
                complete: false,
                shapes: FastMap::default(),
            });
            position
        };
        if !definitions {
            self.footprint
                .reference(self.indexes[position as usize].footprint, true);
        }
        if !definitions && !self.indexes[position as usize].complete {
            self.indexes[position as usize].complete = true;
            let shapes = index.get().ok_or(PreparationRefusal::UnboundReference)?;
            for target in shapes.keys() {
                let member = self.request_definition(position, target, false)?;
                let catalog = self.indexes[position as usize].footprint;
                self.definition_footprints[catalog].catalog_member(member);
            }
        }
        Ok(position)
    }

    fn request_definition(
        &mut self,
        catalog: u32,
        target: &Term,
        property: bool,
    ) -> LoweringResult<usize> {
        let index = &mut self.indexes[catalog as usize];
        let definition = index
            .cell
            .get()
            .ok_or(PreparationRefusal::UnboundReference)?
            .get(target)
            .ok_or_else(|| PreparationRefusal::UnknownReference(Arc::new(target.clone())))?;
        if property && definition.as_property().is_none() {
            return Err(PreparationRefusal::ExpectedProperty(Arc::new(
                target.clone(),
            )));
        }
        let address = std::ptr::from_ref(definition).addr();
        if let Some(&footprint) = index.requested.get(&address) {
            return Ok(footprint);
        }
        let footprint = self.definition_footprints.len();
        self.definition_footprints.push(FootprintWalk::definition());
        index.requested.insert(address, footprint);
        self.pending_definitions.push((catalog, target.clone()));
        Ok(footprint)
    }

    fn lower_pending_definitions(&mut self) -> LoweringResult<()> {
        while let Some((catalog, target)) = self.pending_definitions.pop() {
            let owner = Arc::clone(&self.indexes[catalog as usize].owner);
            let definition = owner.definition_required(&target)?;
            let previous_owner = self.owner.replace(Arc::clone(&owner));
            let previous_catalog = self.current_catalog.replace(catalog);
            let footprint =
                self.indexes[catalog as usize].requested[&std::ptr::from_ref(definition).addr()];
            let relative = std::mem::take(&mut self.definition_footprints[footprint]);
            let previous = std::mem::replace(&mut self.footprint, relative);
            let lowered = lower_shape(definition, self)?;
            self.definition_footprints[footprint] =
                std::mem::replace(&mut self.footprint, previous);
            self.current_catalog = previous_catalog;
            self.owner = previous_owner;
            self.indexes[catalog as usize]
                .shapes
                .insert(target, lowered);
        }
        Ok(())
    }
}

/// THE WALK: lower every shape in `shapes`, collecting the class references and the
/// dataset identities the lowering will need in ONE traversal.
///
/// This is the single derivation that used to be a class scan and a per-focus-node
/// re-resolution. Both answers come out of the same visit to each node, so a class
/// IRI is reached once and a constraint constant is recorded once.
pub(crate) fn lower_shapes<'a>(
    shapes: impl IntoIterator<Item = &'a Shape>,
) -> LoweringResult<LoweredShapes> {
    lower_shapes_in_model(shapes, None)
}

/// Lower borrowed roots in the original domain held by their calling driver.
pub(crate) fn lower_shapes_in_model<'a>(
    shapes: impl IntoIterator<Item = &'a Shape>,
    model: Option<&Arc<crate::shapes::ModelOwner>>,
) -> LoweringResult<LoweredShapes> {
    scoped_lowering(|| {
        let mut walk = ShapeWalk {
            owner: model.cloned(),
            ..ShapeWalk::default()
        };
        let lowered: Vec<LoweredShape> = shapes
            .into_iter()
            .enumerate()
            .map(|(position, shape)| {
                walk.footprint.enter_root(position);
                walk.root_targets = true;
                // Recorded for every top-level shape, deactivated or not, exactly as
                // its declared targets are: the walk describes the shapes graph, and
                // validation decides which shapes run.
                walk.footprint.record_declared_targets();
                lower_shape(shape, &mut walk)
            })
            .collect::<LoweringResult<_>>()?;
        walk.finish(lowered)
    })
}

/// Lower one expression for a caller holding its original model without a shared
/// preparation. Authored argument expressions use this entry when read. The
/// direct SPARQL value boundary lowers its declared body here and borrows the
/// already evaluated arguments separately.
pub(crate) fn lower_standalone_expression(
    expr: &NodeExpr,
    model: Option<&Arc<crate::shapes::ModelOwner>>,
) -> LoweringResult<StandaloneLowering> {
    scoped_lowering(|| {
        let mut walk = ShapeWalk::default();
        let (expr, owner) = expr.in_model();
        walk.owner = owner.or(model).cloned();
        let lowered = lower_expression(expr, &mut walk)?;
        let mut root = standalone_root();
        root.owner.clone_from(&walk.owner);
        Ok(StandaloneLowering {
            graph: walk.finish(Vec::new())?,
            expr: lowered,
            root,
            root_lowered: LoweredShape {
                conditions_catalog: None,
                deactivated_when: Box::new([]),
                annotation_deactivations: Box::new([]),
                requires_exhaustive: false,
                reaches_opaque: false,
                constraints: Box::new([]),
                properties: Box::new([]),
            },
        })
    })
}

/// The lowering of one standalone node expression, with the values a
/// [`ShapePlan`] borrows.
#[derive(Debug)]
pub(crate) struct StandaloneLowering {
    graph: LoweredShapes,
    expr: LoweredExpr,
    /// The shape a standalone expression's plan is ROOTED on.
    ///
    /// A node expression is not a shape, and this one declares nothing — no
    /// target, no constraint, no property. It exists because a [`ShapePlan`] is
    /// the plan OF a shape, and the expression evaluator needs one in hand to
    /// descend into the shapes its own expression names. Nothing reads it: every
    /// shape the evaluation reaches arrives through
    /// [`ShapePlan::nested`], which replaces it.
    root: Shape,
    root_lowered: LoweredShape,
}

impl StandaloneLowering {
    /// Admit the retained source grammar before resolving this expression.
    pub(crate) fn bind(
        &self,
        dataset: &impl ShaclRead,
        request: &crate::engine::ValidationRequest,
    ) -> Result<DatasetBinding, crate::error::ShapesError> {
        let profile = request.shacl_profile;
        if let Some(owner) = &self.root.owner {
            owner.admit_node_expression_grammar(profile)?;
        }
        self.graph.admit_node_expression_grammar(profile)?;
        let mut binding = self.graph.bind(dataset, &self.graph.classes);
        binding.set_validation_request(request);
        Ok(binding)
    }

    /// The expression's own lowering.
    #[inline]
    pub(crate) fn expr(&self) -> &LoweredExpr {
        &self.expr
    }

    /// The plan an evaluation of this expression runs under.
    #[inline]
    pub(crate) fn plan<'a>(&'a self, binding: &'a DatasetBinding) -> ShapePlan<'a> {
        ShapePlan {
            owner: self.root.owner.as_ref(),
            origin: self.root.owner.as_ref(),
            shape: &self.root,
            lowered: &self.root_lowered,
            graph: &self.graph,
            binding,
            classes: &self.graph.classes,
            targets: &self.graph.no_targets,
            resolved: None,
        }
    }
}

/// Lower one SHACL property path that no shapes-graph walk lowered.
///
/// The counterpart of [`lower_standalone_expression`], for the same reason and by
/// the same route: [`crate::path`]'s public entry points are handed a parsed
/// [`Path`] by a caller who holds no preparation, so there is no stage-0 lowering to
/// evaluate against and one is made here. Every predicate step gets a slot exactly
/// as it would inside a shapes graph, so the caller runs the SAME evaluator the
/// validation hot path runs rather than a second traversal that could drift from it.
pub(crate) fn lower_standalone_path(path: &Path) -> LoweringResult<StandalonePath> {
    scoped_lowering(|| {
        let mut walk = ShapeWalk::default();
        let lowered = lower_path(path, &mut walk)?;
        Ok(StandalonePath {
            graph: walk.finish(Vec::new())?,
            path: lowered,
        })
    })
}

/// The lowering of one standalone property path, with the slot row it indexes.
#[derive(Debug)]
pub(crate) struct StandalonePath {
    graph: LoweredShapes,
    path: LoweredPath,
}

impl StandalonePath {
    /// Resolve this lowering's slot row against `dataset`.
    ///
    /// The row has exactly one entry per slot [`lower_standalone_path`] handed out,
    /// because both come from the one walk, so every slot [`Self::path`] names
    /// indexes it.
    pub(crate) fn bind(&self, dataset: &impl ShaclRead) -> DatasetBinding {
        self.graph.bind(dataset, &self.graph.classes)
    }

    /// The path's own lowering.
    #[inline]
    pub(crate) fn path(&self) -> &LoweredPath {
        &self.path
    }
}

/// The shape a standalone node-expression plan is rooted on — see
/// [`StandaloneLowering::root`].
fn standalone_root() -> Shape {
    Shape {
        owner: None,
        id: Term::BlankNode("standalone-node-expression".to_owned()),
        targets: Vec::new(),
        constraints: Vec::new(),
        property_shapes: Vec::new(),
        severity: crate::report::Severity::Violation,
        messages: Vec::new(),
        constraint_annotations: vec![],
        deactivated: false,
        deactivated_when: Vec::new(),
        box_roles: Vec::new(),
        rules: Vec::new(),
    }
}

/// Lower one shape: its targets' classes, its own constraints and its property
/// shapes.
fn lower_shape(shape: &Shape, walk: &mut ShapeWalk) -> LoweringResult<LoweredShape> {
    admit_lowering()?;
    let exhaustive_sources = walk.exhaustive_sources;
    let opaque_references = walk.opaque_references;
    let previous_owner = walk.owner.clone();
    if let Some(owner) = &shape.owner {
        walk.owner = Some(Arc::clone(owner));
    }
    let previous_catalog = walk.current_catalog;
    if let Some(owner) = &shape.owner {
        walk.current_catalog = Some(walk.index_position(&owner.index, true)?);
    }
    let scope = walk.footprint.enter_shape();
    // A property root's wrapper delegates to the property evaluator, which
    // checks these on the focus before moving to the property's value nodes.
    let conditions_catalog = lower_conditions(|owner| owner.shape_conditions(shape), walk)?;
    if std::mem::take(&mut walk.root_targets) {
        for target in &shape.targets {
            walk.footprint.record_target(target);
            match target {
                Target::Class(class) | Target::ImplicitClass(Term::NamedNode(class)) => {
                    walk.classes.insert(class.clone());
                }
                Target::SubjectsOf(_)
                | Target::ObjectsOf(_)
                | Target::Node(_)
                | Target::ImplicitClass(_)
                | Target::Sparql { .. }
                | Target::NodeExpression(_) => {}
                Target::Where(target) => {
                    if crate::recursion::closed::where_reference(target, walk.owner.as_ref())
                        .is_some()
                    {
                        lower_reference(&target.id, false, walk)?;
                    }
                }
            }
        }
    }
    // Deactivation expressions read from the shape's own focus node.
    let deactivated_when = lower_expressions(&shape.deactivated_when, walk)?;
    let annotation_deactivations =
        lower_annotation_deactivations(&shape.constraint_annotations, walk)?;
    walk.exhaustive_sources += shape.deactivated_when.len()
        + shape
            .constraint_annotations
            .iter()
            .map(|annotation| annotation.deactivated_when.len())
            .sum::<usize>();
    let constraints = lower_constraints(&shape.constraints, &shape.property_shapes, walk)?;
    let properties = shape
        .property_shapes
        .iter()
        .map(|property| lower_property(property, walk))
        .collect::<LoweringResult<_>>()?;
    let lowered = LoweredShape {
        conditions_catalog,
        deactivated_when,
        annotation_deactivations,
        requires_exhaustive: walk.exhaustive_sources > exhaustive_sources,
        reaches_opaque: walk.opaque_references > opaque_references,
        constraints,
        properties,
    };
    walk.footprint.leave(scope);
    // Rules have their own shape/condition plans and stay outside this walk.
    walk.current_catalog = previous_catalog;
    walk.owner = previous_owner;
    Ok(lowered)
}

/// Lower one property shape: its path, its constraints, its nested property shapes
/// and its reifier shapes.
fn lower_property(
    property: &PropertyShape,
    walk: &mut ShapeWalk,
) -> LoweringResult<LoweredProperty> {
    admit_lowering()?;
    let conditions_catalog = lower_conditions(|owner| owner.property_conditions(property), walk)?;
    let path = lower_path(&property.path, walk)?;
    // `sh:values` and `sh:defaultValue` are evaluated at the FOCUS node — "the
    // output nodes of evalExpr(e, data graph, focus node, {})" — so they are
    // lowered here, before the walk moves to the value nodes, and their reads are
    // recorded from the node the walk stands on.
    let values = property
        .values
        .as_ref()
        .map(|expr| lower_expression(expr, walk))
        .transpose()?;
    let default_value = property
        .default_value
        .as_ref()
        .map(|expr| lower_expression(expr, walk))
        .transpose()?;
    // Property deactivation also evaluates at its declaring focus node.
    let deactivated_when = lower_expressions(&property.deactivated_when, walk)?;
    let annotation_deactivations =
        lower_annotation_deactivations(&property.constraint_annotations, walk)?;
    walk.exhaustive_sources += property.deactivated_when.len()
        + property
            .constraint_annotations
            .iter()
            .map(|annotation| annotation.deactivated_when.len())
            .sum::<usize>();
    // Every step of the path is a read, and everything below applies to the nodes
    // the path arrives at — so the footprint moves to those value nodes here, while
    // remembering the declaring node the property-pair comparands are read from.
    let scope = walk.footprint.enter_values(&property.path);
    // A computed value node is an expression's OUTPUT, not a node the path reaches,
    // so with either expression present the value nodes are no longer all
    // describable by a path from the focus node: what the constraints below read
    // there is recorded unrooted, which turns the footprint TOP exactly when one of
    // them actually reads a triple at a value node.
    let computed =
        (values.is_some() || default_value.is_some()).then(|| walk.footprint.enter_unrooted());
    let constraints = lower_constraints(&property.constraints, &property.property_shapes, walk)?;
    let properties: Box<[LoweredProperty]> = property
        .property_shapes
        .iter()
        .map(|nested| lower_property(nested, walk))
        .collect::<LoweringResult<_>>()?;
    // Finding the reifiers of `<<( focus path value )>>` is itself a read, and it is
    // the read both `sh:reifierShape` and `sh:reificationRequired` start from — the
    // same pair the evaluator gates its whole reification arm on. It is recorded
    // BEFORE the unrooted scope below because the question is asked at the declaring
    // node, which this walk can still name; only the answer lands somewhere it
    // cannot.
    if !property.reifier_shapes.is_empty() || property.reification_required {
        walk.footprint.record_reification();
    }
    // A reifier shape constrains the REIFIER of the triple this path traversed, and
    // a reifier is not reached from the focus node by a SHACL path — it is found
    // through the RDF 1.2 statement overlay. Unrooted, therefore: a reifier shape
    // that reads a triple makes the footprint say it cannot bound the reads rather
    // than describing them from a chain that does not lead there.
    let reified = walk.footprint.enter_unrooted();
    let reifiers: Box<[LoweredShape]> = property
        .reifier_shapes
        .iter()
        .map(|reifier| lower_shape(reifier, walk))
        .collect::<LoweringResult<_>>()?;
    walk.footprint.leave(reified);
    if let Some(computed) = computed {
        walk.footprint.leave(computed);
    }
    walk.footprint.leave(scope);
    Ok(LoweredProperty {
        conditions_catalog,
        path,
        values,
        default_value,
        deactivated_when,
        annotation_deactivations,
        constraints,
        properties,
        reifiers,
    })
}

/// Lower each of `exprs`, in order.
fn lower_expressions(
    exprs: &[NodeExpr],
    walk: &mut ShapeWalk,
) -> LoweringResult<Box<[LoweredExpr]>> {
    exprs
        .iter()
        .map(|expr| lower_expression(expr, walk))
        .collect()
}

/// Lower the reifier `sh:deactivated` expressions of each of `annotations`,
/// positionally parallel to it.
fn lower_annotation_deactivations(
    annotations: &[ConstraintAnnotation],
    walk: &mut ShapeWalk,
) -> LoweringResult<Box<[Box<[LoweredExpr]>]>> {
    annotations
        .iter()
        .map(|annotation| lower_expressions(&annotation.deactivated_when, walk))
        .collect()
}

/// Lower one SHACL property path, resolving every predicate step to a slot.
fn lower_path(path: &Path, walk: &mut ShapeWalk) -> LoweringResult<LoweredPath> {
    admit_lowering()?;
    Ok(match path {
        Path::Predicate(predicate) => {
            LoweredPath::Predicate(walk.slot(Term::NamedNode(predicate.clone())))
        }
        Path::Inverse(inner) => match inner.as_ref() {
            Path::Predicate(predicate) => {
                LoweredPath::InversePredicate(walk.slot(Term::NamedNode(predicate.clone())))
            }
            // Invert the composite ONCE, here, and lower the result: the rewrite
            // depends on the shapes graph alone, and the path it produces is an
            // ordinary lowered path whose predicates are slots. Doing it in the
            // evaluator instead cloned this subtree, and re-resolved every
            // predicate in the clone, once per focus node.
            composite => LoweredPath::InvertedComposite(Box::new(lower_path(
                &crate::path::invert(composite),
                walk,
            )?)),
        },
        Path::Sequence(parts) => LoweredPath::Sequence(
            parts
                .iter()
                .map(|part| lower_path(part, walk))
                .collect::<LoweringResult<_>>()?,
        ),
        Path::Alternative(parts) => LoweredPath::Alternative(
            parts
                .iter()
                .map(|part| lower_path(part, walk))
                .collect::<LoweringResult<_>>()?,
        ),
        Path::ZeroOrMore(inner) => LoweredPath::ZeroOrMore(Box::new(lower_path(inner, walk)?)),
        Path::OneOrMore(inner) => LoweredPath::OneOrMore(Box::new(lower_path(inner, walk)?)),
        Path::ZeroOrOne(inner) => LoweredPath::ZeroOrOne(Box::new(lower_path(inner, walk)?)),
    })
}

fn lower_reference(target: &Term, property: bool, walk: &mut ShapeWalk) -> LoweringResult<u32> {
    let catalog = if let Some(position) = walk.current_catalog
        && walk
            .owner
            .as_ref()
            .is_some_and(|owner| Arc::ptr_eq(owner, &walk.indexes[position as usize].owner))
    {
        position
    } else {
        let index = walk
            .owner
            .as_ref()
            .map(|owner| Arc::clone(&owner.index))
            .ok_or(PreparationRefusal::UnboundReference)?;
        walk.index_position(&index, true)?
    };
    let footprint = walk.request_definition(catalog, target, property)?;
    walk.footprint.reference(footprint, false);
    // Its body is shared rather than inline. Until that closure is lowered,
    // preserve the existing exhaustive-deactivation guard for indirect reads.
    walk.opaque_references += 1;
    Ok(catalog)
}

fn lower_conditions(
    conditions: impl FnOnce(&crate::shapes::ModelOwner) -> &[Term],
    walk: &mut ShapeWalk,
) -> LoweringResult<Option<NonZeroU32>> {
    let Some(owner) = walk
        .owner
        .as_ref()
        .filter(|owner| owner.conditions.get().is_some())
        .cloned()
    else {
        return Ok(None);
    };
    let operands = conditions(&owner);
    let overflow = PreparationRefusal::Storage(purrdf_lex::allocation::StorageError::SizeOverflow);
    // The common reference lookup narrows catalog positions to u32. Refuse
    // before that can truncate a position needed by a condition.
    if !operands.is_empty() && u32::try_from(walk.indexes.len()).is_err() {
        return Err(overflow);
    }
    let mut catalog = None;
    for condition in operands {
        catalog = Some(lower_reference(condition, false, walk)?);
    }
    // Like deactivation, a failing condition must not be skipped by
    // conformance short-circuits over otherwise unordered constraints.
    walk.exhaustive_sources += usize::from(catalog.is_some());
    catalog
        .map(|position| {
            position
                .checked_add(1)
                .and_then(NonZeroU32::new)
                .ok_or(overflow)
        })
        .transpose()
}

/// Lower a constraint list, in declaration order.
///
/// `siblings` are the property shapes of whatever DECLARED these constraints, and
/// they are here for exactly one kind: `sh:closed` is the only SHACL constraint
/// whose meaning is a function of its declaring shape's other children, because
/// the set of predicates it permits is read off their `sh:path`s.
fn lower_constraints(
    constraints: &[Constraint],
    siblings: &[PropertyShape],
    walk: &mut ShapeWalk,
) -> LoweringResult<Box<[LoweredConstraint]>> {
    constraints
        .iter()
        .map(|constraint| lower_constraint(constraint, constraints, siblings, walk))
        .collect()
}

/// Lower ONE constraint.
///
/// The match carries no wildcard on purpose: this is the list of every SHACL
/// constraint kind, and a new one has to be added here before the crate compiles.
/// A kind that were silently omitted would evaluate against a lowering that did not
/// describe it, and the evaluator would refuse it — a constraint that stopped
/// constraining, with every existing test still green.
fn lower_constraint(
    constraint: &Constraint,
    declaring_constraints: &[Constraint],
    siblings: &[PropertyShape],
    walk: &mut ShapeWalk,
) -> LoweringResult<LoweredConstraint> {
    admit_lowering()?;
    // The footprint's own visit of this constraint, at the node the walk is
    // standing on. It records only what the constraint reads DIRECTLY; everything
    // it reaches is reached again below, by this same walk.
    walk.footprint.record_constraint(constraint);
    Ok(match constraint {
        Constraint::Reference(target) => LoweredConstraint::Reference {
            catalog: lower_reference(target, false, walk)?,
        },
        Constraint::PropertyReference(edge) => lower_property_reference(edge, walk)?,
        Constraint::Class(classes) => LoweredConstraint::Class(walk.class_slots(classes)),
        Constraint::Datatype(_) => LoweredConstraint::Datatype,
        Constraint::NodeKind(_) => LoweredConstraint::NodeKind,
        Constraint::MinCount(_) => LoweredConstraint::MinCount,
        Constraint::MaxCount(_) => LoweredConstraint::MaxCount,
        Constraint::In(allowed) => LoweredConstraint::In(walk.set_slot(allowed.iter().cloned())),
        Constraint::HasValue(required) => LoweredConstraint::HasValue(walk.slot(required.clone())),
        Constraint::Pattern { .. } => LoweredConstraint::Pattern,
        Constraint::MinLength(_) => LoweredConstraint::MinLength,
        Constraint::MaxLength(_) => LoweredConstraint::MaxLength,
        Constraint::UniqueLang(_) => LoweredConstraint::UniqueLang,
        Constraint::LanguageIn(_) => LoweredConstraint::LanguageIn,
        Constraint::Not(shape) => LoweredConstraint::Not(Box::new(lower_shape(shape, walk)?)),
        // The permitted-predicate set, unioned once here rather than rebuilt per
        // focus node. The membership rule is the evaluator's, restated nowhere: an
        // INVERSE path constrains incoming triples and therefore permits no
        // outgoing predicate, and under `sh:closed true` `rdf:type` is permitted
        // only when a shape lists it in `sh:ignoredProperties` (W3C
        // `core/node/closed-001` vs `-002`).
        Constraint::Closed {
            ignored,
            mode: ClosedMode::Declared,
        } => {
            let domain = walk
                .current_catalog
                .map(|position| Arc::clone(&walk.indexes[position as usize].cell))
                .or_else(|| walk.owner.as_ref().map(|owner| Arc::clone(&owner.index)));
            let referenced = declaring_constraints.iter().filter_map(|constraint| {
                let Constraint::PropertyReference(edge) = constraint else {
                    return None;
                };
                let definition = domain.as_ref()?.get()?.get(&edge.target)?;
                match &definition.property_shapes.first()?.path {
                    Path::Predicate(predicate) => Some(Term::NamedNode(predicate.clone())),
                    _ => None,
                }
            });
            LoweredConstraint::Closed {
                permitted: walk.set_slot(
                    siblings
                        .iter()
                        .filter_map(|sibling| match &sibling.path {
                            Path::Predicate(predicate) => Some(Term::NamedNode(predicate.clone())),
                            Path::Inverse(_)
                            | Path::Sequence(_)
                            | Path::Alternative(_)
                            | Path::ZeroOrMore(_)
                            | Path::OneOrMore(_)
                            | Path::ZeroOrOne(_) => None,
                        })
                        .chain(referenced)
                        .chain(
                            ignored
                                .iter()
                                .map(|predicate| Term::NamedNode(predicate.clone())),
                        ),
                ),
                by_types: None,
            }
        }
        // SHACL 1.2 Core §7.9.1: under `sh:ByTypes`, "P is the set of IRI
        // properties that can be reached from the value node via the following
        // algorithm, plus rdf:type" — and the shape's OWN `sh:property` paths are
        // not in it unless that algorithm reaches the shape. `rdf:type` and
        // `sh:ignoredProperties` form the type-independent set; the rest is the
        // shared type index, lowered once however many constraints share it.
        Constraint::Closed {
            ignored,
            mode: ClosedMode::ByTypes(index),
        } => {
            let rdf_type = Term::NamedNode(NamedNode::new_unchecked(crate::model::rdf::TYPE));
            let permitted = walk.set_slot(
                std::iter::once(rdf_type.clone()).chain(
                    ignored
                        .iter()
                        .map(|predicate| Term::NamedNode(predicate.clone())),
                ),
            );
            let rdf_type = walk.slot(rdf_type);
            let index = walk.closed_type_index(index);
            LoweredConstraint::Closed {
                permitted,
                by_types: Some(LoweredByTypes { rdf_type, index }),
            }
        }
        Constraint::MinInclusive(bound) => {
            LoweredConstraint::MinInclusive(crate::constraints::numeric_value(bound))
        }
        Constraint::MaxInclusive(bound) => {
            LoweredConstraint::MaxInclusive(crate::constraints::numeric_value(bound))
        }
        Constraint::MinExclusive(bound) => {
            LoweredConstraint::MinExclusive(crate::constraints::numeric_value(bound))
        }
        Constraint::MaxExclusive(bound) => {
            LoweredConstraint::MaxExclusive(crate::constraints::numeric_value(bound))
        }
        Constraint::And(shapes) => LoweredConstraint::And(lower_shape_list(shapes, walk)?),
        Constraint::Or(shapes) => LoweredConstraint::Or(lower_shape_list(shapes, walk)?),
        Constraint::Xone(shapes) => LoweredConstraint::Xone(lower_shape_list(shapes, walk)?),
        Constraint::Node(shape) => LoweredConstraint::Node(Box::new(lower_shape(shape, walk)?)),
        Constraint::Sparql { .. } => LoweredConstraint::Sparql,
        // An IRI value lowers to `LoweredPath::Predicate` over one slot for the
        // IRI — the one slot these constraints always took.
        Constraint::Equals(path) => LoweredConstraint::Equals(lower_path(path, walk)?),
        Constraint::Disjoint(path) => LoweredConstraint::Disjoint(lower_path(path, walk)?),
        Constraint::SubsetOf(path) => LoweredConstraint::SubsetOf(lower_path(path, walk)?),
        Constraint::LessThan(path) => LoweredConstraint::LessThan(lower_path(path, walk)?),
        Constraint::LessThanOrEquals(path) => {
            LoweredConstraint::LessThanOrEquals(lower_path(path, walk)?)
        }
        Constraint::QualifiedValueShape {
            shape, siblings, ..
        } => LoweredConstraint::QualifiedValueShape {
            shape: Box::new(lower_shape(shape, walk)?),
            siblings: lower_shape_list(siblings, walk)?,
        },
        Constraint::Expression { expr, .. } => {
            let scope = walk.footprint.enter_expression_focus();
            let lowered = lower_expression(expr, walk);
            walk.footprint.leave(scope);
            LoweredConstraint::Expression(Box::new(lowered?))
        }
        // `sh:nodeByExpression` (Node Expressions §7.2) judges each value node
        // against shapes the expression NAMES BY IRI, resolved per value node
        // against the shared shape index. The expression walk reaches the
        // IRI-producing computation, never the shapes it lands on, so the index
        // has to be entered here or a plan built for a single shape — the one
        // `conforms` and `conforms_with_depth` build — would leave the resolved
        // shape unlowered.
        Constraint::NodeByExpression { expr, shapes, .. } => {
            let expr = Box::new(lower_expression(expr, walk)?);
            LoweredConstraint::NodeByExpression {
                expr,
                index: walk.reference_index(shapes)?,
            }
        }
        Constraint::MinListLength(_) => LoweredConstraint::MinListLength,
        Constraint::MaxListLength(_) => LoweredConstraint::MaxListLength,
        Constraint::UniqueMembers(_) => LoweredConstraint::UniqueMembers,
        // The member shape judges each list MEMBER, so its reads are anchored at
        // the nodes `rdf:rest*/rdf:first` reaches from the value node.
        Constraint::MemberShape(shape) => {
            let saved = walk
                .footprint
                .enter_values(&crate::footprint::list_member_path());
            let lowered = lower_shape(shape, walk)?;
            walk.footprint.leave(saved);
            LoweredConstraint::MemberShape(Box::new(lowered))
        }
        Constraint::SingleLine(_) => LoweredConstraint::SingleLine,
        // A plain id set, NOT `class_set_slot`: a root class is compared along
        // `rdfs:subClassOf`, never used as an `rdf:type` object, so it is no
        // planned class for target resolution or the class-membership catalog.
        Constraint::RootClass(roots) => LoweredConstraint::RootClass(
            walk.set_slot(roots.iter().map(|root| Term::NamedNode(root.clone()))),
        ),
        // The shape judges each value node itself, as `sh:node`'s does.
        Constraint::SomeValue(shape) => {
            LoweredConstraint::SomeValue(Box::new(lower_shape(shape, walk)?))
        }
        // The grouping is built from the declaring shape's OWN target
        // declarations, so their classes are planned exactly as a top-level
        // shape's are: target resolution asks the catalog for them by IRI.
        Constraint::UniqueValuesFor {
            properties,
            shape,
            targets,
        } => {
            for target in targets {
                if let Target::Class(class) | Target::ImplicitClass(Term::NamedNode(class)) = target
                {
                    walk.classes.insert(class.clone());
                }
            }
            let properties = properties
                .iter()
                .map(|property| walk.slot(Term::NamedNode(property.clone())))
                .collect();
            let slot = walk.unique_values.len();
            walk.unique_values.push(UniqueSpec {
                owner: walk.owner.clone(),
                shape: shape.clone(),
                targets: targets.clone().into_boxed_slice(),
                properties,
            });
            LoweredConstraint::UniqueValuesFor(slot as UniqueSlot)
        }
        Constraint::Component { .. } => LoweredConstraint::Component,
    })
}

fn lower_property_reference(
    edge: &crate::shapes::PropertyReference,
    walk: &mut ShapeWalk,
) -> LoweringResult<LoweredConstraint> {
    let catalog = lower_reference(&edge.target, true, walk)?;
    let deactivated_when = edge
        .deactivated_when
        .iter()
        .map(|expression| lower_expression(expression, walk))
        .collect::<LoweringResult<_>>()?;
    walk.exhaustive_sources += edge.deactivated_when.len();
    Ok(LoweredConstraint::PropertyReference {
        catalog,
        deactivated_when,
    })
}

/// Lower a shape that judges the nodes `nodes` produces.
///
/// Identical to [`lower_shape`] except in what the FOOTPRINT records: the shape's
/// reads start at the judged nodes, which are the node the walk stands on only when
/// `nodes` is `shnex:this`.
fn lower_shape_at_nodes(
    shape: &Shape,
    nodes: &NodeExpr,
    walk: &mut ShapeWalk,
) -> LoweringResult<LoweredShape> {
    if applies_to_current_node(nodes) {
        return lower_shape(shape, walk);
    }
    lower_shape_unrooted(shape, walk)
}

/// Lower a shape whose focus node the footprint cannot reach from a focus node by
/// any path.
fn lower_shape_unrooted(shape: &Shape, walk: &mut ShapeWalk) -> LoweringResult<LoweredShape> {
    let scope = walk.footprint.enter_unrooted();
    let lowered = lower_shape(shape, walk);
    walk.footprint.leave(scope);
    lowered
}

/// Lower an expression that is re-evaluated with each node `nodes` produced as its
/// focus — the footprint twin of [`lower_shape_at_nodes`].
fn lower_expression_at_nodes(
    expr: &NodeExpr,
    nodes: &NodeExpr,
    walk: &mut ShapeWalk,
) -> LoweringResult<LoweredExpr> {
    if applies_to_current_node(nodes) {
        return lower_expression(expr, walk);
    }
    let scope = walk.footprint.enter_unrooted();
    let lowered = lower_expression(expr, walk);
    walk.footprint.leave(scope);
    lowered
}

/// Lower a list of shapes reached through one constraint, in declaration order.
fn lower_shape_list(shapes: &[Shape], walk: &mut ShapeWalk) -> LoweringResult<Box<[LoweredShape]>> {
    shapes
        .iter()
        .map(|shape| lower_shape(shape, walk))
        .collect()
}

/// Lower ONE node expression.
///
/// The match carries no wildcard for the same reason [`lower_constraint`]'s does
/// not. Only four expression kinds name something a dataset can resolve; every
/// other arm exists to reach its operands, and the ones that reach a SHAPE are the
/// ones that would otherwise leave an `sh:class` inside a `sh:filterShape`
/// unplanned.
fn lower_expression(expr: &NodeExpr, walk: &mut ShapeWalk) -> LoweringResult<LoweredExpr> {
    admit_lowering()?;
    // The footprint's own visit, for the same reason [`lower_constraint`] has one.
    walk.footprint.record_expression(expr);
    Ok(match expr {
        NodeExpr::Constant(_)
        | NodeExpr::This
        | NodeExpr::Empty
        | NodeExpr::Var(_)
        | NodeExpr::List(_)
        // A SPARQL-based node expression (SPARQL Extensions §6.1/§6.2) names its
        // classes inside opaque query TEXT, which this walk does not read. The
        // membership view it would want is the SPARQL engine's own, not the
        // validation plan's, so there is nothing here to pre-resolve.
        | NodeExpr::Select { .. }
        // `shnex:arg` (§6.3) resolves to an argument expression bound at the call
        // site, which this walk already visited there.
        | NodeExpr::Arg(_) => LoweredExpr::default(),
        NodeExpr::Path(path) => LoweredExpr {
            paths: Box::new([lower_path(path, walk)?]),
            ..LoweredExpr::default()
        },
        NodeExpr::PathValues { focus, path } => LoweredExpr {
            paths: Box::new([lower_path(path, walk)?]),
            operands: Box::new([lower_expression(focus, walk)?]),
            ..LoweredExpr::default()
        },
        // `shnex:instancesOf` (Node Expressions §4.5.1) selects the SHACL instances
        // of the classes its operand produces. The authored constant form names
        // its class outright, so that class is resolved in the validation plan
        // exactly like an `sh:class` constraint; a computed operand is lowered like
        // any other operand and resolves its classes at evaluation.
        NodeExpr::InstancesOf(types) => LoweredExpr {
            class: match types.as_ref() {
                NodeExpr::Constant(Term::NamedNode(class)) => Some(walk.class_slot(class)),
                _ => None,
            },
            operands: Box::new([lower_expression(types, walk)?]),
            ..LoweredExpr::default()
        },
        NodeExpr::Filter { nodes, shape }
        | NodeExpr::FindFirst { nodes, shape }
        | NodeExpr::MatchAll { nodes, shape } => LoweredExpr {
            // The shape judges the nodes `nodes` produces, so its reads start
            // there — at the current node when `nodes` is `shnex:this`, and at a
            // node the footprint cannot name otherwise.
            shapes: Box::new([lower_shape_at_nodes(shape, nodes, walk)?]),
            operands: Box::new([lower_expression(nodes, walk)?]),
            ..LoweredExpr::default()
        },
        NodeExpr::NodesMatching(shape) => LoweredExpr {
            // Graph-wide: the shape is matched against every node in the data, so
            // no chain from a focus node describes where it reads.
            shapes: Box::new([lower_shape_unrooted(shape, walk)?]),
            ..LoweredExpr::default()
        },
        NodeExpr::ConformsToShape {
            node: node_expr,
            shape,
        } => {
            let node = lower_expression(node_expr, walk)?;
            match shape {
                // A NAMED shape argument is only reachable through this
                // expression, so what its constraints mention has to be lowered
                // here or it would go unresolved in the plan.
                ShapeArg::Named(shape) => LoweredExpr {
                    shapes: Box::new([lower_shape_at_nodes(shape, node_expr, walk)?]),
                    operands: Box::new([node]),
                    ..LoweredExpr::default()
                },
                // A COMPUTED one resolves, at evaluation, to a shape out of the
                // shapes graph's own top-level index. That index is lowered here
                // rather than assumed already covered: the assumption holds only
                // for a plan built over the WHOLE shape list, and the single-shape
                // plans `conforms` / `conforms_with_depth` build are exactly the
                // ones that would come up short. The expression computing the IRI
                // is lowered for the same reason every other operand is.
                ShapeArg::Computed { expr, shapes } => {
                    let expr = lower_expression(expr, walk)?;
                    LoweredExpr {
                        index: Some(walk.reference_index(shapes)?),
                        operands: Box::new([node, expr]),
                        ..LoweredExpr::default()
                    }
                }
            }
        }
        NodeExpr::Remove { nodes, remove } => LoweredExpr {
            operands: Box::new([lower_expression(nodes, walk)?, lower_expression(remove, walk)?]),
            ..LoweredExpr::default()
        },
        NodeExpr::FlatMap { nodes, map } => LoweredExpr {
            // `map` is re-evaluated with each node `nodes` produced as its focus,
            // so its reads start there rather than here.
            operands: Box::new([
                lower_expression(nodes, walk)?,
                lower_expression_at_nodes(map, nodes, walk)?,
            ]),
            ..LoweredExpr::default()
        },
        // A custom node-expression function call (Node Expressions §6.1/§6.2): what
        // its BODY names must be pre-resolved too, because the body is what
        // actually evaluates. The arguments are lowered for the same reason every
        // other operand is.
        NodeExpr::CustomCall { func, args } => {
            let owner = walk.owner.as_ref()
                .ok_or_else(|| PreparationRefusal::UnknownFunction(func.clone()))?;
            let function = owner.function(func)
                .cloned()
                .ok_or_else(|| PreparationRefusal::UnknownFunction(func.clone()))?;
            let key = (Arc::as_ptr(owner).addr(), Arc::as_ptr(&function).addr());
            let body = function.body.get()
                .ok_or_else(|| PreparationRefusal::MissingFunctionBody(func.clone()))?;
            let operands: Box<[LoweredExpr]> = args
                .iter()
                .map(|(_, arg)| lower_expression(arg, walk))
                .collect::<LoweringResult<_>>()?;
            // A shared function body can reach shapes not lowered at this call site.
            walk.opaque_references += 1;
            // The body is lowered ONCE per function: it is shared by `Arc` and
            // names the same terms at every call site, and it may call this very
            // function, so re-entering it would not terminate. The in-flight list
            // is what stops that re-entry; the map alone could not, because the
            // entry is only made once the body has finished lowering.
            if !walk.bodies.contains_key(&key)
                && !walk.in_flight.contains(&key)
            {
                walk.in_flight.push(key);
                // A body evaluates in its own argument scope, with the function's
                // IRI as its focus node — not with the focus node of whatever shape
                // called it. Nothing this walk can name reaches it, so its reads
                // are recorded unrooted.
                let scope = walk.footprint.enter_unrooted();
                let lowered = lower_expression(body, walk)?;
                walk.footprint.leave(scope);
                walk.in_flight.pop();
                walk.bodies.insert(key, LoweredFunction { declaration: Arc::clone(&function), body: lowered });
            }
            LoweredExpr {
                body: Some(key),
                operands,
                ..LoweredExpr::default()
            }
        }
        NodeExpr::Owned { expr, owner } => {
            let previous = walk.owner.replace(Arc::clone(owner));
            if owner.node_expression_grammar.get().is_some() {
                // The expression carries a separate source domain even if it
                // contains no reference that would otherwise enter its index.
                walk.index_position(&owner.index, true)?;
            }
            let lowered = lower_expression(expr, walk)?;
            walk.owner = previous;
            lowered
        }
        NodeExpr::Union(items) | NodeExpr::Intersection(items) | NodeExpr::Concat(items) => {
            LoweredExpr {
                operands: items
                    .iter()
                    .map(|item| lower_expression(item, walk))
                    .collect::<LoweringResult<_>>()?,
                ..LoweredExpr::default()
            }
        }
        NodeExpr::If { cond, then, els } => LoweredExpr {
            operands: Box::new([
                lower_expression(cond, walk)?,
                lower_expression(then, walk)?,
                lower_expression(els, walk)?,
            ]),
            ..LoweredExpr::default()
        },
        NodeExpr::Count { of, .. }
        | NodeExpr::Distinct(of)
        | NodeExpr::Min(of)
        | NodeExpr::Max(of)
        | NodeExpr::Sum(of)
        | NodeExpr::Limit { of, .. }
        | NodeExpr::Offset { of, .. }
        | NodeExpr::Exists(of) => LoweredExpr {
            operands: Box::new([lower_expression(of, walk)?]),
            ..LoweredExpr::default()
        },
        NodeExpr::OrderBy { of, key, .. } => LoweredExpr {
            // The sort key is evaluated once per node `of` produced, with that node
            // as its focus — the same relocation `shnex:flatMap` performs.
            operands: Box::new([
                lower_expression(of, walk)?,
                lower_expression_at_nodes(key, of, walk)?,
            ]),
            ..LoweredExpr::default()
        },
        NodeExpr::Call(call) => {
            let args = match call {
                FnCall::Builtin { args, .. }
                | FnCall::UserDefined { args, .. }
                | FnCall::Sparql { args, .. } => args,
            };
            LoweredExpr {
                // The call's query text, rendered here and never again; see
                // `LoweredExpr::query`.
                query: Some(crate::expression::scalar_call_query(call).into_boxed_str()),
                operands: args.iter().map(|arg| lower_expression(arg, walk)).collect::<LoweringResult<_>>()?,
                ..LoweredExpr::default()
            }
        }
    })
}

// ── Tests ───────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{
        ClassCatalog, LoweredConstraint, PlannedConstraint, PreparedTargets, ShapePlan,
        lower_shapes, lower_standalone_expression,
    };
    use crate::engine::parse_shapes;
    use crate::expression::NodeExpr;
    use crate::shapes::{Constraint, Shape, Shapes};
    use crate::term::{NamedNode, Term};

    /// Fixture IRIs are under `example.org`: PurRDF mints no vocabulary IRIs.
    const PREFIXES: &str = r"
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix shnex: <http://www.w3.org/ns/shacl-node-expr#> .
@prefix ex: <http://example.org/ns#> .
";

    #[test]
    fn function_preparation_checks_original_declarations_and_keeps_distinct_domains() {
        use crate::PreparationRefusal;
        use crate::expression::{CustomFnKind, CustomFunction};
        use crate::shapes::ModelOwner;
        use std::sync::OnceLock;

        let iri = NamedNode::new_unchecked("http://example.org/function");
        let declaration = |body: Option<NodeExpr>| {
            Arc::new(CustomFunction {
                iri: iri.clone(),
                kind: CustomFnKind::ListParameter,
                params: Vec::new(),
                required: 0,
                body: body.map_or_else(OnceLock::new, OnceLock::from),
            })
        };
        let call = || NodeExpr::CustomCall {
            func: iri.clone(),
            args: Vec::new(),
        };
        assert!(matches!(
            lower_standalone_expression(&call(), None),
            Err(PreparationRefusal::UnknownFunction(found)) if found == iri
        ));
        let missing =
            ModelOwner::from_declarations(Arc::default(), vec![declaration(None)]).unwrap();
        assert!(matches!(
            lower_standalone_expression(&call(), Some(&missing)),
            Err(PreparationRefusal::MissingFunctionBody(found)) if found == iri
        ));
        let first = declaration(Some(NodeExpr::This));
        let second = declaration(Some(NodeExpr::Empty));
        assert!(matches!(
            ModelOwner::from_declarations(Arc::default(), vec![Arc::clone(&first), Arc::clone(&second)]),
            Err(PreparationRefusal::DuplicateFunction(found)) if found == iri
        ));
        let domain = |function| NodeExpr::Owned {
            expr: Box::new(call()),
            owner: ModelOwner::from_declarations(Arc::default(), vec![function]).unwrap(),
        };
        let shared = NodeExpr::Union(vec![domain(Arc::clone(&first)), domain(Arc::clone(&first))]);
        lower_standalone_expression(&shared, None)
            .expect("shared declarations keep their original body");
        let distinct = NodeExpr::Union(vec![domain(first), domain(second)]);
        lower_standalone_expression(&distinct, None)
            .expect("separate explicit domains may use the same function IRI");
    }

    /// A shapes graph reaching a class by every route the walk has to cover: a
    /// `sh:targetClass`, an `sh:class` on a property shape, a class inside a
    /// logical constraint, one inside a `sh:qualifiedValueShape`, one behind a
    /// reifier shape, and one a `shnex:instancesOf` node expression selects.
    fn every_route_shapes() -> Shapes {
        parse_shapes(
            &format!(
                r"{PREFIXES}
ex:RootShape a sh:NodeShape ;
    sh:targetClass ex:Target ;
    sh:property [
        sh:path ex:direct ;
        sh:class ex:Direct ;
        sh:qualifiedValueShape [ sh:class ex:Qualified ] ;
        sh:qualifiedMinCount 1 ;
        sh:reifierShape [ sh:class ex:Reified ] ;
    ] ;
    sh:not [ sh:class ex:Negated ] ;
    sh:and ( [ sh:class ex:Conjunct ] ) ;
    sh:property [
        sh:path ex:computed ;
        sh:expression [
            shnex:count [ shnex:instancesOf ex:Selected ]
        ] ;
    ] .
"
            ),
            None,
        )
        .expect("the fixture shapes parse")
    }

    /// **The class catalog and the lowered plan agree on every class IRI.**
    ///
    /// Two resolvers answer "what is this class's dataset identity?" — the catalog,
    /// which target resolution asks BY IRI, and the lowered constraint, which the
    /// evaluator reads BY SLOT — and nothing else in the crate makes them the same
    /// answer. They are the same answer only because one walk hands them out
    /// together, in [`ShapeWalk::class_slot`], and a refactor that split that call
    /// in two would make this seam the next place a class silently goes unresolved:
    /// the constraint would read a slot that was never a class, the catalog would
    /// keep a class no constraint indexes, and every existing test would pass.
    ///
    /// So the two are bound here. Every class IRI the walk recorded a SLOT for must
    /// be in the catalog, and every class in the catalog must be reachable from the
    /// shape tree the walk was given.
    ///
    /// [`ShapeWalk::class_slot`]: super::ShapeWalk::class_slot
    #[test]
    fn class_catalog_and_lowered_plan_agree_on_every_class_iri() {
        let shapes = every_route_shapes();
        let lowered = lower_shapes(shapes.node_shapes.iter()).unwrap();

        // Every route really is exercised, or the agreement below would be an
        // agreement about a much smaller set than the one that matters.
        let mut catalogued: Vec<&str> = lowered
            .classes()
            .entries()
            .map(|(class, _)| class.as_str())
            .collect();
        catalogued.sort_unstable();
        assert_eq!(
            catalogued,
            vec![
                "http://example.org/ns#Conjunct",
                "http://example.org/ns#Direct",
                "http://example.org/ns#Negated",
                "http://example.org/ns#Qualified",
                "http://example.org/ns#Reified",
                "http://example.org/ns#Selected",
                "http://example.org/ns#Target",
            ],
            "the fixture no longer reaches every route the walk covers, so this test agrees \
             about less than it claims to"
        );

        // The slot side: every term the walk recorded for a CLASS constraint names
        // an IRI the catalog also holds, at a position inside the binding row.
        let mut slotted: Vec<&str> = Vec::new();
        collect_class_slots(&lowered, &mut slotted);
        slotted.sort_unstable();
        slotted.dedup();
        assert_eq!(
            slotted,
            vec![
                "http://example.org/ns#Conjunct",
                "http://example.org/ns#Direct",
                "http://example.org/ns#Negated",
                "http://example.org/ns#Qualified",
                "http://example.org/ns#Reified",
                "http://example.org/ns#Selected",
            ],
            "every class a CONSTRAINT names must have a slot; `ex:Target` is named only by a \
             `sh:targetClass`, which target resolution answers from the catalog by IRI and never \
             from a slot, so it is the one catalogued class with no slot and its absence here is \
             the shape of the two resolvers' division of labour"
        );
        for class in &slotted {
            let position = lowered
                .classes()
                .position(&NamedNode::new_unchecked(*class))
                .unwrap_or_else(|| {
                    panic!(
                        "the lowered plan resolves <{class}> but the class catalog has never \
                         heard of it, so the two resolvers disagree"
                    )
                });
            assert!(
                position < lowered.classes().len(),
                "<{class}> sits at position {position} of a {}-slot binding row",
                lowered.classes().len()
            );
        }

        // …and the catalog side: a class in the catalog that no route reaches would
        // be a catalog the walk did not derive.
        for (class, _) in lowered.classes().entries() {
            assert!(
                catalogued.contains(&class.as_str()),
                "the catalog holds <{}>, which the shape tree does not reach",
                class.as_str()
            );
        }
    }

    /// A `sh:SPARQLFunction` body's footprint is the same however the extension
    /// environment is configured, because it is TOP either way.
    ///
    /// This is the invariant that makes `footprint`'s `OPAQUE_QUERY_TEXT` for a
    /// user-defined call CORRECT rather than merely cautious, and the one a future
    /// "let's read the body and be precise" change would break. A footprint is
    /// derived here, at plan time, from a `Shapes` value with no environment in
    /// scope, and it is cached on a `PreparedShapes` and reused across validations
    /// that may each install a different relation registry. A footprint that varied
    /// with the environment would therefore be consumed under an environment it was
    /// not derived under — a change-path analysis silently wrong for the validation
    /// using it, which is the same load-time-versus-validation-time split that made
    /// a load-parsed function body unable to reach a relation at all.
    ///
    /// The fixture's body names an IRI a host might well register as a relation. The
    /// assertion is that this makes no difference: lowering takes no environment, so
    /// there is no environment for the answer to depend on.
    #[test]
    fn a_function_body_s_footprint_does_not_depend_on_the_environment() {
        let shapes = parse_shapes(
            &format!(
                r#"{PREFIXES}
ex:isFlagged a sh:SPARQLFunction ;
    sh:parameter [ sh:path ex:node ; sh:nodeKind sh:IRI ] ;
    sh:ask "ASK {{ ?node <http://example.org/rel/flagged> ?why }}" .

ex:FlagShape a sh:NodeShape ;
    sh:targetNode ex:a ;
    sh:expression [ ex:isFlagged ( sh:this ) ] .
"#
            ),
            None,
        )
        .expect("the fixture parses");

        let lowered = lower_shapes(shapes.node_shapes.iter()).unwrap();
        let footprint = lowered.footprint();
        assert_eq!(
            footprint.opaque(),
            Some(crate::footprint::OPAQUE_QUERY_TEXT),
            "a body reachable through a user-defined call is TOP, which is the only \
             answer correct under every environment at once",
        );

        // Now vary the thing the claim is about. The fixture's body names
        // `<http://example.org/rel/flagged>`, so an environment that REGISTERS that
        // IRI is precisely the environment under which the body means something
        // different — a relation call rather than an ordinary triple pattern. If the
        // walk ever started reading bound bodies, this is the input that would move
        // the answer.
        //
        // Lowering the same shapes a second time under that registry and asserting
        // the identical footprint is the falsifiable form of "does not depend on the
        // environment". Re-lowering under no registry, as this used to do, compares a
        // pure function against itself and cannot fail.
        let registry = {
            let mut registry = purrdf_sparql_eval::PropertyFunctionRegistry::default();
            registry.register(
                "http://example.org/rel/flagged",
                Arc::new(
                    purrdf_sparql_eval::MemoryRelation::new(1, 1, Vec::new())
                        .expect("a relation over no rows is well-formed"),
                ),
            );
            registry
        };
        let under_registry = {
            let _scope = crate::sparql::enter_property_function_scope(Arc::new(registry));
            lower_shapes(shapes.node_shapes.iter())
                .unwrap()
                .footprint()
                .opaque()
        };
        assert_eq!(
            under_registry,
            footprint.opaque(),
            "registering the IRI the body names must not move the footprint: lowering \
             takes no environment, and a footprint cached on a PreparedShapes is reused \
             across validations that each install a different one",
        );
    }

    /// Every class IRI a `LoweredConstraint::Class` names, read back out of the
    /// term row the walk filled.
    fn collect_class_slots<'a>(lowered: &'a super::LoweredShapes, out: &mut Vec<&'a str>) {
        for shape in &lowered.shapes {
            collect_shape_class_slots(lowered, shape, out);
        }
        for index in &lowered.indexes {
            for shape in index.shapes.values() {
                collect_shape_class_slots(lowered, shape, out);
            }
        }
    }

    fn collect_shape_class_slots<'a>(
        lowered: &'a super::LoweredShapes,
        shape: &super::LoweredShape,
        out: &mut Vec<&'a str>,
    ) {
        for expr in shape
            .deactivated_when
            .iter()
            .chain(shape.annotation_deactivations.iter().flatten())
        {
            collect_expr_class_slots(lowered, expr, out);
        }
        for constraint in &shape.constraints {
            collect_constraint_class_slots(lowered, constraint, out);
        }
        for property in &shape.properties {
            collect_property_class_slots(lowered, property, out);
        }
    }

    fn collect_property_class_slots<'a>(
        lowered: &'a super::LoweredShapes,
        property: &super::LoweredProperty,
        out: &mut Vec<&'a str>,
    ) {
        for expr in property
            .values
            .iter()
            .chain(&property.default_value)
            .chain(&property.deactivated_when)
            .chain(property.annotation_deactivations.iter().flatten())
        {
            collect_expr_class_slots(lowered, expr, out);
        }
        for constraint in &property.constraints {
            collect_constraint_class_slots(lowered, constraint, out);
        }
        for nested in &property.properties {
            collect_property_class_slots(lowered, nested, out);
        }
        for reifier in &property.reifiers {
            collect_shape_class_slots(lowered, reifier, out);
        }
    }

    /// The same wildcard-free discipline as the walk itself, and for the same
    /// reason: a new constraint kind that could reach a shape — or a class — must
    /// not be able to slip past the test that binds the two resolvers together. A
    /// wildcard here would make this agreement quietly narrower than it claims,
    /// which is the exact failure mode it exists to catch.
    fn collect_constraint_class_slots<'a>(
        lowered: &'a super::LoweredShapes,
        constraint: &LoweredConstraint,
        out: &mut Vec<&'a str>,
    ) {
        match constraint {
            LoweredConstraint::Class(classes) => {
                let range = match *classes {
                    super::LoweredClasses::One(slot) => slot..slot + 1,
                    super::LoweredClasses::AnyOf(slot) => lowered.sets[slot as usize].clone(),
                };
                for term in &lowered.terms[range.start as usize..range.end as usize] {
                    let Term::NamedNode(class) = term else {
                        panic!("an sh:class slot holds something other than an IRI");
                    };
                    out.push(class.as_str());
                }
            }
            LoweredConstraint::Not(shape)
            | LoweredConstraint::Node(shape)
            | LoweredConstraint::MemberShape(shape)
            | LoweredConstraint::SomeValue(shape) => {
                collect_shape_class_slots(lowered, shape, out);
            }
            LoweredConstraint::And(shapes)
            | LoweredConstraint::Or(shapes)
            | LoweredConstraint::Xone(shapes) => {
                for shape in shapes {
                    collect_shape_class_slots(lowered, shape, out);
                }
            }
            LoweredConstraint::QualifiedValueShape { shape, siblings } => {
                collect_shape_class_slots(lowered, shape, out);
                for sibling in siblings {
                    collect_shape_class_slots(lowered, sibling, out);
                }
            }
            // Reference catalogs are visited once by collect_class_slots, rather
            // than recursively following backedges from this constraint.
            LoweredConstraint::Reference { .. } | LoweredConstraint::PropertyReference { .. } => {}
            // Kinds that name neither a class nor a shape.
            LoweredConstraint::Datatype
            | LoweredConstraint::NodeKind
            | LoweredConstraint::MinListLength
            | LoweredConstraint::MaxListLength
            | LoweredConstraint::UniqueMembers
            | LoweredConstraint::SingleLine
            | LoweredConstraint::RootClass(_)
            | LoweredConstraint::UniqueValuesFor(_)
            | LoweredConstraint::MinCount
            | LoweredConstraint::MaxCount
            | LoweredConstraint::In(_)
            | LoweredConstraint::HasValue(_)
            | LoweredConstraint::Pattern
            | LoweredConstraint::MinLength
            | LoweredConstraint::MaxLength
            | LoweredConstraint::UniqueLang
            | LoweredConstraint::LanguageIn
            | LoweredConstraint::Closed { .. }
            | LoweredConstraint::MinInclusive(_)
            | LoweredConstraint::MaxInclusive(_)
            | LoweredConstraint::MinExclusive(_)
            | LoweredConstraint::MaxExclusive(_)
            | LoweredConstraint::Sparql
            | LoweredConstraint::Equals(_)
            | LoweredConstraint::Disjoint(_)
            | LoweredConstraint::SubsetOf(_)
            | LoweredConstraint::LessThan(_)
            | LoweredConstraint::LessThanOrEquals(_)
            | LoweredConstraint::Component => {}
            // The two expression-bearing kinds reach their shapes and classes
            // through a `LoweredExpr`, which is walked here rather than skipped.
            LoweredConstraint::Expression(expr) => {
                collect_expr_class_slots(lowered, expr, out);
            }
            LoweredConstraint::NodeByExpression { expr, index } => {
                collect_expr_class_slots(lowered, expr, out);
                for shape in lowered.indexes[*index as usize].shapes.values() {
                    collect_shape_class_slots(lowered, shape, out);
                }
            }
        }
    }

    /// Every class slot a lowered node expression reaches, its operands and the
    /// shapes it names included.
    fn collect_expr_class_slots<'a>(
        lowered: &'a super::LoweredShapes,
        expr: &super::LoweredExpr,
        out: &mut Vec<&'a str>,
    ) {
        if let Some(slot) = expr.class {
            let Term::NamedNode(class) = &lowered.terms[slot as usize] else {
                panic!("a shnex:instancesOf slot holds something other than an IRI");
            };
            out.push(class.as_str());
        }
        for shape in &expr.shapes {
            collect_shape_class_slots(lowered, shape, out);
        }
        for operand in &expr.operands {
            collect_expr_class_slots(lowered, operand, out);
        }
    }

    /// A `shnex:instancesOf` over a CONSTANT class the walk lowered really carries
    /// that class's slot, and one whose classes are COMPUTED carries none and
    /// resolves them at evaluation instead.
    ///
    /// The slot is the constant form's fast path, not its only path: a lowering
    /// that records no class sends the evaluator through the operand, which for a
    /// constant IRI yields the same class. So a missing slot costs a lookup, never
    /// an answer — which is why the two readings are checked against each other
    /// here rather than one of them being a refusal.
    #[test]
    fn a_constant_instances_of_carries_its_class_and_a_computed_one_does_not() {
        let constant = lower_standalone_expression(
            &NodeExpr::InstancesOf(Box::new(NodeExpr::Constant(Term::NamedNode(
                NamedNode::new_unchecked("http://example.org/ns#Selected"),
            )))),
            None,
        )
        .unwrap();
        let data = crate::text_ingest::parse_turtle_to_dataset(
            "<http://example.org/ns#a> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> \
             <http://example.org/ns#Selected> .",
            None,
        )
        .expect("the fixture data parses");
        let request = crate::engine::ValidationRequest::default();
        let binding = constant.bind(data.as_ref(), &request).unwrap();
        assert!(constant.expr().has_constant_class());
        let resolved = constant
            .expr()
            .constant_class_id(constant.plan(&binding))
            .expect("a lowered slot is one the binding holds");
        assert!(
            resolved.is_some(),
            "the fixture data interns the class, so the constant form carries its identity"
        );

        // A computed class operand records no constant slot; the class it will
        // produce is not known until evaluation.
        let computed = lower_standalone_expression(
            &NodeExpr::InstancesOf(Box::new(NodeExpr::Var("class".to_owned()))),
            None,
        )
        .unwrap();
        let computed_binding = computed.bind(data.as_ref(), &request).unwrap();
        assert!(
            !computed.expr().has_constant_class(),
            "a computed class operand has no bind-time identity"
        );
        let error = computed
            .expr()
            .constant_class_id(computed.plan(&computed_binding))
            .expect_err("asking a computed lowering for a constant class is a defect")
            .to_string();
        assert!(error.contains("records none"), "got: {error}");

        // …and the neighbouring case: the constant form over a data graph that
        // interns no such class is a soft "no identity", never a refusal. A shapes
        // graph is entitled to name a class its data lacks.
        let bare = crate::text_ingest::parse_turtle_to_dataset(
            "<http://example.org/ns#a> <http://example.org/ns#p> <http://example.org/ns#b> .",
            None,
        )
        .expect("the fixture data parses");
        let bare_binding = constant.bind(bare.as_ref(), &request).unwrap();
        assert_eq!(
            constant
                .expr()
                .constant_class_id(constant.plan(&bare_binding)),
            Ok(None),
            "a class the data graph never names is 'nothing is an instance', not a refusal"
        );
    }

    /// A lowering that describes a DIFFERENT constraint kind from the one beside it
    /// is refused, naming both.
    ///
    /// The pairing is made by one walk and consumed by index, so a disagreement is a
    /// defect in this crate and never in a caller's data. An evaluator that read
    /// past it would evaluate `sh:in` against an `sh:hasValue`'s identity — a
    /// constraint that still runs and no longer means what the shapes graph says.
    #[test]
    fn a_lowering_that_describes_another_constraint_is_refused_loudly() {
        let shapes = parse_shapes(
            &format!(
                r"{PREFIXES}
ex:Shape a sh:NodeShape ;
    sh:targetNode ex:a ;
    sh:property [ sh:path ex:p ; sh:in ( ex:x ) ] .
"
            ),
            None,
        )
        .expect("the fixture shapes parse");
        let lowered = lower_shapes(shapes.node_shapes.iter()).unwrap();
        let data = crate::text_ingest::parse_turtle_to_dataset(
            "<http://example.org/ns#a> <http://example.org/ns#p> <http://example.org/ns#x> .",
            None,
        )
        .expect("the fixture data parses");
        let binding = lowered.bind(data.as_ref(), lowered.classes());
        let targets = PreparedTargets::default();
        let plan: ShapePlan<'_> = lowered
            .plan(
                &shapes.node_shapes[0],
                0,
                &binding,
                lowered.classes(),
                &targets,
            )
            .expect("the fixture shape has a lowering");

        // The honest pairing resolves.
        let (property, property_plan) = plan
            .definition()
            .unwrap()
            .referenced_properties()
            .expect("the original shape's property references pair with their lowerings")
            .next()
            .expect("the fixture declares one property shape")
            .unwrap();
        let (constraint, lowering) = property_plan
            .constraints(property)
            .expect("the property shape's constraints pair with their lowerings")
            .next()
            .expect("the fixture declares one constraint");
        assert!(
            matches!(constraint, Constraint::In(_)),
            "the fixture's one constraint is an sh:in"
        );
        let plan = property_plan.parent();
        plan.planned(constraint, lowering)
            .expect("an sh:in beside its own lowering resolves");

        // A DIFFERENT declaration beside that lowering does not.
        let other = Constraint::HasValue(Term::NamedNode(NamedNode::new_unchecked(
            "http://example.org/ns#x",
        )));
        let error = plan
            .planned(&other, lowering)
            .expect_err("an sh:hasValue beside an sh:in's lowering is a plan defect")
            .to_string();
        assert!(
            error.contains("sh:hasValue") && error.contains("In("),
            "the refusal must name the constraint and the lowering it was paired with, got: \
             {error}"
        );
    }

    /// A catalog rebuilt from the walk's own entries is the walk's own catalog.
    ///
    /// The decoder's gate ([`ClassCatalog::from_entries`]) and the derivation
    /// ([`ClassCatalog::from_walk`]) are different code; this is the standing check
    /// that a product carrying the derivation's output is one the decoder accepts.
    #[test]
    fn the_decoder_accepts_the_walks_own_catalog() {
        let shapes = every_route_shapes();
        let lowered = lower_shapes(shapes.node_shapes.iter()).unwrap();
        let entries: Vec<(NamedNode, usize)> = lowered
            .classes()
            .entries()
            .map(|(class, position)| (class.clone(), position))
            .collect();
        let rebuilt = ClassCatalog::from_entries(entries).expect("the walk's own catalog decodes");
        for (class, position) in lowered.classes().entries() {
            assert_eq!(rebuilt.position(class), Some(position));
        }
    }

    /// A shape the lowering does not cover is refused rather than evaluated against
    /// another shape's lowering.
    #[test]
    fn a_shape_past_the_lowering_is_refused_loudly() {
        let shapes = every_route_shapes();
        let lowered = lower_shapes(shapes.node_shapes.iter()).unwrap();
        let data = crate::text_ingest::parse_turtle_to_dataset("", None)
            .expect("an empty data graph parses");
        let binding = lowered.bind(data.as_ref(), lowered.classes());
        let targets = PreparedTargets::default();
        let stray: &Shape = &shapes.node_shapes[0];
        let error = lowered
            .plan(stray, 99, &binding, lowered.classes(), &targets)
            .expect_err("position 99 is past the shapes this lowering covers");
        assert!(
            matches!(
                error.as_processor(),
                Some(crate::error::ProcessorFailure::Internal { .. })
            ),
            "a plan defect is an internal processor failure, never an evaluation failure: {error:?}"
        );
        let error = error.to_string();
        assert!(
            error.contains("diverged"),
            "the refusal must say the shape list and its lowering disagree, got: {error}"
        );
    }

    /// The lowering reaches shapes held ONLY by a `sh:nodeByExpression` index.
    #[test]
    fn the_shape_index_is_lowered_once_and_reachable() {
        let shapes = parse_shapes(
            &format!(
                r"{PREFIXES}
ex:Outer a sh:NodeShape ;
    sh:targetNode ex:a ;
    sh:nodeByExpression ex:Inner .

ex:Inner a sh:NodeShape ;
    sh:class ex:Indexed .
"
            ),
            None,
        )
        .expect("the fixture shapes parse");
        let lowered = lower_shapes(shapes.node_shapes.iter()).unwrap();
        assert_eq!(
            lowered.indexes.len(),
            1,
            "a shapes graph has exactly one shape index, entered exactly once"
        );
        assert!(
            lowered
                .classes()
                .position(&NamedNode::new_unchecked("http://example.org/ns#Indexed"))
                .is_some(),
            "a class reachable only through the shape index must still be catalogued"
        );
    }

    /// A lowering is shareable across rayon workers: it is immutable behind `&`.
    #[test]
    fn a_lowering_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<super::LoweredShapes>();
        assert_send_sync::<super::DatasetBinding>();
        assert_send_sync::<Arc<super::LoweredShapes>>();
        assert_send_sync::<ShapePlan<'static>>();
    }

    // -----------------------------------------------------------------------
    // Constraint-kind totality: every `PlannedConstraint` variant names itself
    // -----------------------------------------------------------------------

    /// Declare, in ONE place, both the exhaustive kind-name match and the list
    /// of names it produces — so the two can never drift from each other, only
    /// from [`COMMITTED_KIND_NAMES`] below, which is typed out separately.
    ///
    /// # Why a macro rather than calling the match on real values
    ///
    /// Building a real [`PlannedConstraint`] for all thirty-one variants would
    /// mean fabricating a [`ShapePlan`], a `LoweredExpr`, a `ComponentValidator`
    /// and more for variants that carry no data this check needs. A `match` is
    /// exhaustiveness-checked by the compiler as soon as it is compiled,
    /// independent of whether it is ever called with a value — so the arm list
    /// alone, expanded twice by this macro, gives both the COMPILE-TIME
    /// guarantee (no `_` arm, no top-level `..`, so an added variant fails the
    /// build) and a genuine RUNTIME list to assert against, with no value
    /// construction required.
    macro_rules! planned_constraint_kind_names {
        ($($pattern:pat => $name:literal),+ $(,)?) => {
            /// One arm per [`PlannedConstraint`] variant, mapping it to the
            /// stable kind name `tests/change_path_alloc.rs` names its
            /// allocation cases with.
            ///
            /// Deliberately no `_` arm and no top-level `..`: a `..` INSIDE one
            /// arm's own field pattern (e.g. `In { .. }`) is fine, it discards
            /// that variant's fields, not the exhaustiveness check over
            /// variants.
            #[expect(
                dead_code,
                reason = "exercised for its COMPILE-TIME exhaustiveness check; PRODUCED_KIND_NAMES \
                          below is the runtime witness of the same arm list"
            )]
            const fn kind_name(constraint: &PlannedConstraint<'_>) -> &'static str {
                match constraint {
                    $($pattern => $name),+
                }
            }

            /// The names [`kind_name`]'s arms produce, in declaration order —
            /// expanded from the exact same arm list, so it cannot say anything
            /// the match does not.
            const PRODUCED_KIND_NAMES: &[&str] = &[$($name),+];
        };
    }

    planned_constraint_kind_names! {
        PlannedConstraint::Reference(_) => "reference",
        PlannedConstraint::PropertyReference { .. } => "property_reference",
        PlannedConstraint::Class(_) => "class",
        PlannedConstraint::Datatype(_) => "datatype",
        PlannedConstraint::NodeKind(_) => "node_kind",
        PlannedConstraint::MinCount(_) => "min_count",
        PlannedConstraint::MaxCount(_) => "max_count",
        PlannedConstraint::In { .. } => "in",
        PlannedConstraint::HasValue { .. } => "has_value",
        PlannedConstraint::Pattern { .. } => "pattern",
        PlannedConstraint::MinLength(_) => "min_length",
        PlannedConstraint::MaxLength(_) => "max_length",
        PlannedConstraint::UniqueLang(_) => "unique_lang",
        PlannedConstraint::LanguageIn(_) => "language_in",
        PlannedConstraint::Not(_) => "not",
        PlannedConstraint::Closed { .. } => "closed",
        PlannedConstraint::MinInclusive(_) => "min_inclusive",
        PlannedConstraint::MaxInclusive(_) => "max_inclusive",
        PlannedConstraint::MinExclusive(_) => "min_exclusive",
        PlannedConstraint::MaxExclusive(_) => "max_exclusive",
        PlannedConstraint::And(_) => "and",
        PlannedConstraint::Or(_) => "or",
        PlannedConstraint::Xone(_) => "xone",
        PlannedConstraint::Node(_) => "node",
        PlannedConstraint::Sparql { .. } => "sparql",
        PlannedConstraint::Equals(_) => "equals",
        PlannedConstraint::Disjoint(_) => "disjoint",
        PlannedConstraint::SubsetOf(_) => "subset_of",
        PlannedConstraint::LessThan(_) => "less_than",
        PlannedConstraint::LessThanOrEquals(_) => "less_than_or_equals",
        PlannedConstraint::QualifiedValueShape { .. } => "qualified_value_shape",
        PlannedConstraint::Expression { .. } => "expression",
        PlannedConstraint::NodeByExpression { .. } => "node_by_expression",
        PlannedConstraint::MinListLength(_) => "min_list_length",
        PlannedConstraint::MaxListLength(_) => "max_list_length",
        PlannedConstraint::UniqueMembers(_) => "unique_members",
        PlannedConstraint::MemberShape(_) => "member_shape",
        PlannedConstraint::SingleLine(_) => "single_line",
        PlannedConstraint::RootClass { .. } => "root_class",
        PlannedConstraint::SomeValue(_) => "some_value",
        PlannedConstraint::UniqueValuesFor(_) => "unique_values_for",
        PlannedConstraint::Component { .. } => "component",
    }

    /// The committed list [`PRODUCED_KIND_NAMES`] is expected to equal, sorted.
    ///
    /// Typed out independently of the macro invocation above, so an editor who
    /// changes an arm's name (or adds/removes an arm) must, as a SEPARATE and
    /// deliberate act, update this list for the test below to pass again — a
    /// silent rename would otherwise sail through unnoticed since nothing else
    /// in this module reads these strings back. `tests/change_path_alloc.rs`
    /// reads this same set of names by scanning `PlannedConstraint`'s
    /// declaration directly (it cannot see this `pub(crate)` type otherwise),
    /// so drift here is drift against that file's coverage guard too.
    const COMMITTED_KIND_NAMES: &[&str] = &[
        "and",
        "class",
        "closed",
        "component",
        "datatype",
        "disjoint",
        "equals",
        "expression",
        "has_value",
        "in",
        "language_in",
        "less_than",
        "less_than_or_equals",
        "max_count",
        "max_exclusive",
        "max_inclusive",
        "max_length",
        "max_list_length",
        "member_shape",
        "min_count",
        "min_exclusive",
        "min_inclusive",
        "min_length",
        "min_list_length",
        "node",
        "node_by_expression",
        "node_kind",
        "not",
        "or",
        "pattern",
        "property_reference",
        "qualified_value_shape",
        "reference",
        "root_class",
        "single_line",
        "some_value",
        "sparql",
        "subset_of",
        "unique_lang",
        "unique_members",
        "unique_values_for",
        "xone",
    ];

    /// **The kind names an exhaustive match over every `PlannedConstraint`
    /// variant produces are exactly [`COMMITTED_KIND_NAMES`], no more, no
    /// fewer, no different spelling.**
    ///
    /// [`kind_name`]'s match already refuses to COMPILE over a variant with no
    /// arm (the exhaustiveness check fires unconditionally, whether or not the
    /// function is called), so adding a variant and forgetting this list is
    /// already a build failure. What this test catches is the other kind of
    /// drift a compiler cannot: an arm whose STRING was mistyped or renamed
    /// (still exhaustive, still compiles, still wrong), or a duplicate name two
    /// different variants were accidentally given. Source order in the enum is
    /// not asserted — only the SET, sorted, is — because reordering variants is
    /// not a semantic change and should not be able to redden this test.
    #[test]
    fn every_planned_constraint_variant_has_a_stable_committed_kind_name() {
        let mut produced: Vec<&str> = PRODUCED_KIND_NAMES.to_vec();
        produced.sort_unstable();
        let mut deduped = produced.clone();
        deduped.dedup();
        assert_eq!(
            deduped.len(),
            produced.len(),
            "two PlannedConstraint variants produce the same kind name"
        );
        let mut committed: Vec<&str> = COMMITTED_KIND_NAMES.to_vec();
        committed.sort_unstable();
        assert_eq!(
            produced, committed,
            "the kind names PlannedConstraint's exhaustive match produces no longer match the \
             committed list; if this is a deliberate rename or a genuinely new variant, update \
             COMMITTED_KIND_NAMES here AND the equivalent list `tests/change_path_alloc.rs` scans \
             `plan.rs` to compute"
        );
    }
}
