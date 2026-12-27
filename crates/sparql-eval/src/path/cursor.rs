// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Shared path pair production; each reach unit finishes before its evidence escapes.

use super::account::Speculation;
use super::bound::{BoundNodes, PathEnd, bound_nodes, ordered_ends};
use super::{
    Cell, DatasetView, Endpoint, EvalCtx, EvalError, PathBag, PathCtx, PathMap, PathProgram,
    PathSet, PathStorage, PropertyPathExpression, ROOT_OP, RefCell, SolutionSeq, SolutionTerm,
    TermPattern, UNIVERSE_LOOKUPS, ViewTermId, bag_reach, in_node_universe, node_universe,
    path_schema, reach, resolve_end, visible_var,
};

enum Pair<I: ViewTermId> {
    Existing(I, I, Option<crate::RowEvidence>),
    AbsentIdentity(Option<crate::WorkspaceTerm>),
}

/// Subject and object of each row of a relation.
type IdPairs<I> = crate::AdmittedVec<(I, I)>;

enum Mode<I: ViewTermId> {
    Empty,
    Identity(Option<crate::WorkspaceTerm>),
    Bound(I, I),
    Forward(I),
    Backward(I),
    Universe {
        same: bool,
    },
    /// The complete relation at the bound objects, and the next pair to yield.
    Pairs(IdPairs<I>, usize),
}

/// The nodes an enclosing join binds the endpoints of a [`Mode::Universe`] path to.
struct Bounds<I: ViewTermId> {
    subjects: Option<BoundNodes<I>>,
    objects: Option<BoundNodes<I>>,
    /// Whether the rows of the path reach the result in their own order, so that the
    /// objects of one subject must come in the order the forward walk derives them.
    ordered: bool,
}

/// A backward walk from several objects may do this fraction of the dataset's quads in
/// machine steps, edges and frontier entries.
const BACKWARD_WORK_DIVISOR: u64 = 8;

/// A backward walk from one object may do this much work for each quad of the dataset. A
/// closure of one predicate takes two machine steps, an edge and a frontier entry for each
/// quad it reads, and a few steps to begin and end, so one that reads the whole dataset
/// still completes. A closure over a longer path takes more steps for each edge. Walked
/// forward, the same relation can take the square of that.
const SINGLE_OBJECT_WORK: u64 = 5;

trait PairSource<I: ViewTermId>: Send {
    fn next(&mut self) -> Result<Option<Pair<I>>, EvalError>;
}

impl<D: DatasetView + Sync> PathCtx<'_, D> {
    fn excludes_bound_pair(&self, from: D::Id, to: D::Id) -> Result<bool, EvalError> {
        use super::{GraphScope, PathOp};

        let GraphScope::One(graph) = self.scope else {
            return Ok(false);
        };
        if self.stopped() || (from == to && self.program.is_reflexive()) {
            return Ok(false);
        }
        let (root, forward) = self.program.normalize_direction(ROOT_OP, true);
        let (PathOp::OneOrMore(inner) | PathOp::ZeroOrMore(inner)) = self.program.ops[root] else {
            return Ok(false);
        };
        let (step, forward) = self.program.normalize_direction(inner, forward);
        let PathOp::Predicate(Some(predicate)) = self.program.ops[step] else {
            return Ok(false);
        };
        let (s, o) = if forward { (from, to) } else { (to, from) };
        self.dataset
            .excludes_positive_path(s, predicate, o, graph)
            .map_err(|error| self.workspace.source_error(error))
    }
}

/// The start nodes of a forward walk, ascending.
enum Starts<I: ViewTermId> {
    /// Nodes read from the active scope: every node, or the bound subjects it holds.
    Read(PathSet<I>),
    /// The bound subjects themselves, shared with their record rather than copied. Each
    /// is charged as the walk reaches it.
    Bound(BoundNodes<I>),
}

struct Pairs<'d, D: DatasetView + Sync> {
    ctx: PathCtx<'d, D>,
    mode: Mode<D::Id>,
    bag: bool,
    started: bool,
    bounds: Bounds<D::Id>,
    universe: Option<Starts<D::Id>>,
    universe_index: usize,
    start: Option<D::Id>,
    reached: Option<PathBag<D::Id>>,
    position: usize,
}

impl<D: DatasetView + Sync> Pairs<'_, D> {
    fn expire_completed_root(&self, node: D::Id, forward: bool) {
        if !self.ctx.stopped() {
            let (op, forward) = self.ctx.program.normalize_direction(ROOT_OP, forward);
            // Pre-order descendants never call their ancestor. Every external
            // start is unique (or fixed once), so this completed root is dead.
            // Its copied/pinned evidence survives; all descendant memos remain.
            self.ctx
                .reach_cache
                .borrow_mut()
                .entries
                .remove(&(op, node, forward));
        }
    }

    fn reach(&self, node: D::Id, forward: bool) -> Result<PathBag<D::Id>, EvalError> {
        if self.bag {
            return bag_reach(ROOT_OP, node, forward, &self.ctx);
        }
        let reached = reach(ROOT_OP, node, forward, &self.ctx)?;
        let mut nodes = PathBag::new(&self.ctx.growth);
        for &node in reached.iter() {
            nodes.push(node, reached.evidence.get(&node).cloned(), &self.ctx.growth)?;
        }
        self.expire_completed_root(node, forward);
        Ok(nodes)
    }

    /// The relation at the bound objects, walked backward from each and put in the order
    /// the forward walk yields it, or `None` to walk forward.
    ///
    /// From fewer objects than subjects the backward walk is usually the shorter one,
    /// but no statistic says so: the predecessors of a few objects can outnumber
    /// everything a forward walk visits, and closing over them can take the square of
    /// their number. So the walk is speculative ([`super::account`]): it charges its own
    /// account, and is given up in the middle of a traversal, at no charge to the query,
    /// once its work passes an allowance or its edges exceed the fuel that remains. A walk
    /// that completes is kept only if its edges do not outnumber the quads of the active
    /// scope. The allowance is a fraction of the dataset's quads, or for a single object
    /// enough for one linear closure. Every object takes a step at least, so more objects
    /// than the allowance are not begun at all.
    ///
    /// The pairs are sorted by subject and then object. For a path without repetition
    /// that is the forward order only where each subject has one object, so where the
    /// path's own order reaches the result, several objects are walked forward.
    fn backward(&self) -> Result<Option<IdPairs<D::Id>>, EvalError> {
        let Some(objects) = &self.bounds.objects else {
            return Ok(None);
        };
        if self
            .bounds
            .subjects
            .as_ref()
            .is_some_and(|subjects| subjects.len() <= objects.len())
            || self.bag && self.bounds.ordered && objects.len() > 1
        {
            return Ok(None);
        }
        let allowance = if objects.len() > 1 {
            self.quads() / BACKWARD_WORK_DIVISOR
        } else {
            self.quads().saturating_mul(SINGLE_OBJECT_WORK)
        };
        if objects.len() as u64 > allowance {
            return Ok(None);
        }
        self.ctx.begin_speculation(allowance);
        let pairs = self.predecessors(objects);
        let outcome = self.ctx.end_speculation();
        let mut pairs = pairs?;
        match outcome {
            Speculation::Kept => {}
            Speculation::GivenUp => {
                // The forward walk reads none of the reverse sets.
                *self.ctx.reach_cache.borrow_mut() = PathMap::new(&self.ctx.storage);
                return Ok(None);
            }
            // The budget is spent: the query stops, with none of these pairs.
            Speculation::Refused => return Ok(Some(crate::AdmittedVec::new(&self.ctx.growth))),
        }
        pairs.as_mut_slice().sort_unstable();
        Ok(Some(pairs))
    }

    /// The number of quads the dataset holds, or an estimate.
    fn quads(&self) -> u64 {
        let dataset = self.ctx.dataset;
        dataset.len_hint().unwrap_or_else(|| dataset.term_count())
    }

    /// The pairs of the relation at `objects`, as far as the walk came.
    fn predecessors(&self, objects: &[D::Id]) -> Result<IdPairs<D::Id>, EvalError> {
        let zero_length = self.ctx.program.takes_zero_length();
        let mut pairs = crate::AdmittedVec::new(&self.ctx.growth);
        for &object in objects {
            if self.ctx.stopped() {
                break;
            }
            if zero_length && !in_node_universe(object, &self.ctx) {
                continue;
            }
            for &subject in self.reach(object, false)?.iter() {
                pairs.push((subject, object))?;
            }
            self.ctx.storage.check()?;
        }
        Ok(pairs)
    }

    /// The start nodes of a forward walk, ascending: the bound subjects, or every node.
    ///
    /// Each bound start is charged: a path that can take a zero-length step looks it up
    /// as subject and as object in each graph of the scope, because such a step relates
    /// only the nodes of the active graph; any other path charges its probe of each
    /// graph. Where that would cost more than reading the active scope, or more than the
    /// fuel admits, the scope is read instead, as the walk over the whole relation reads
    /// it. The scope is counted only up to the charges it is compared with.
    fn starts(&self) -> Result<Starts<D::Id>, EvalError> {
        let Some(subjects) = &self.bounds.subjects else {
            return node_universe(&self.ctx).map(Starts::Read);
        };
        let per_graph = if self.ctx.program.takes_zero_length() {
            UNIVERSE_LOOKUPS
        } else {
            1
        };
        let lookups = subjects
            .len()
            .saturating_mul(self.ctx.scope.graphs().len())
            .saturating_mul(per_graph) as u64;
        // Lookups the fuel cannot pay for would stop the query, where the scan might fit.
        if lookups > self.ctx.fuel_room() || !self.ctx.scope_holds(lookups) {
            let universe = node_universe(&self.ctx)?;
            let known = subjects.iter().copied();
            let starts = PathSet::from_iter(
                known.filter(|node| universe.contains(node)),
                &self.ctx.storage,
            );
            self.ctx.storage.check()?;
            return Ok(Starts::Read(starts));
        }
        Ok(Starts::Bound(subjects.clone()))
    }

    /// Charge one bound start, and say whether a walk from it can find anything. A charge
    /// the budget refuses leaves the start out: a sound lower bound.
    fn admit_start(&self, node: D::Id) -> bool {
        if self.ctx.program.takes_zero_length() {
            in_node_universe(node, &self.ctx)
        } else {
            self.ctx.scope.graphs().all(|_| self.ctx.charge_candidate())
        }
    }

    /// The next start of the forward walk, or `None` when they are all walked or the
    /// execution has stopped.
    fn next_start(&mut self) -> Option<D::Id> {
        loop {
            let (node, bound) = match self.universe.as_ref()? {
                Starts::Read(nodes) => (*nodes.get(self.universe_index)?, false),
                Starts::Bound(nodes) => (*nodes.get(self.universe_index)?, true),
            };
            self.universe_index += 1;
            if !bound || self.admit_start(node) {
                return Some(node);
            }
            if self.ctx.halted() {
                return None;
            }
        }
    }

    fn next_inner(&mut self) -> Result<Option<Pair<D::Id>>, EvalError> {
        self.ctx.storage.check()?;
        loop {
            if let Some(reached) = &self.reached {
                while let Some(&target) = reached.get(self.position) {
                    let position = self.position;
                    self.position += 1;
                    let start = self
                        .start
                        .ok_or_else(|| EvalError::internal("path reach lost its start"))?;
                    let (subject, object) = match self.mode {
                        Mode::Bound(subject, object) if target == object => (subject, object),
                        Mode::Forward(subject) => (subject, target),
                        Mode::Backward(object) => (target, object),
                        Mode::Universe { same } if !same || target == start => (start, target),
                        _ => continue,
                    };
                    self.ctx.storage.check()?;
                    return Ok(Some(Pair::Existing(
                        subject,
                        object,
                        reached.evidence.get(&position).cloned(),
                    )));
                }
                self.reached = None;
            }
            let (node, forward) = match &mut self.mode {
                Mode::Empty => return Ok(None),
                Mode::Identity(term) => {
                    if self.started {
                        return Ok(None);
                    }
                    self.started = true;
                    return Ok(Some(Pair::AbsentIdentity(term.take())));
                }
                Mode::Bound(subject, object) => {
                    if self.started {
                        return Ok(None);
                    }
                    self.started = true;
                    if !self.bag {
                        let root = *subject;
                        if self.ctx.excludes_bound_pair(root, *object)? {
                            return Ok(None);
                        }
                        // A set membership probe keeps its original coalesced witness.
                        let reached = reach(ROOT_OP, *subject, true, &self.ctx)?;
                        self.ctx.storage.check()?;
                        let pair = reached.contains(object).then(|| {
                            Pair::Existing(*subject, *object, reached.evidence.get(object).cloned())
                        });
                        self.expire_completed_root(root, true);
                        return Ok(pair);
                    }
                    (*subject, true)
                }
                Mode::Forward(subject) => {
                    if self.started {
                        return Ok(None);
                    }
                    self.started = true;
                    (*subject, true)
                }
                Mode::Backward(object) => {
                    if self.started {
                        return Ok(None);
                    }
                    self.started = true;
                    (*object, false)
                }
                Mode::Universe { same } => {
                    let same = *same;
                    if self.universe.is_none() {
                        if let Some(pairs) = self.backward()? {
                            self.mode = Mode::Pairs(pairs, 0);
                            continue;
                        }
                        self.universe = Some(self.starts()?);
                    }
                    let Some(node) = self.next_start() else {
                        return Ok(None);
                    };
                    self.ctx.storage.check()?;
                    if same && self.ctx.program.is_reflexive() && self.ctx.evidence_input.is_none()
                    {
                        return Ok(Some(Pair::Existing(node, node, None)));
                    }
                    (node, true)
                }
                Mode::Pairs(pairs, next) => {
                    let Some(&(subject, object)) = pairs.get(*next) else {
                        return Ok(None);
                    };
                    *next += 1;
                    return Ok(Some(Pair::Existing(subject, object, None)));
                }
            };
            self.start = Some(node);
            self.position = 0;
            self.reached = Some(self.reach(node, forward)?);
            self.ctx.storage.check()?;
        }
    }
}

impl<D: DatasetView + Sync> PairSource<D::Id> for Pairs<'_, D> {
    fn next(&mut self) -> Result<Option<Pair<D::Id>>, EvalError> {
        let dataset = self.ctx.dataset;
        dataset
            .checked_read(|_| self.next_inner())
            .map_err(|error| self.ctx.workspace.source_error(error))?
    }
}

pub(crate) struct PathRows<'d, I: ViewTermId> {
    pub(crate) schema: crate::solution::SharedSchema,
    source: Option<crate::WorkspaceBox<dyn PairSource<I> + 'd>>,
    subject_column: Option<usize>,
    object_column: Option<usize>,
    produced: usize,
    semantic_ceiling: Option<usize>,
    cell_ceiling: Option<usize>,
}

impl<'d, I: ViewTermId> PathRows<'d, I> {
    pub(crate) fn new<D: DatasetView<Id = I> + Sync>(
        subject: &TermPattern,
        path: &PropertyPathExpression,
        object: &TermPattern,
        ctx: &EvalCtx<'d, D>,
    ) -> Result<Self, EvalError> {
        let schema = path_schema(subject, object, &ctx.growth)?;
        let subject_column = visible_var(subject).and_then(|variable| schema.index_of(&variable));
        let object_column = visible_var(object).and_then(|variable| schema.index_of(&variable));
        let subject = resolve_end(subject, ctx.dataset, &ctx.growth, |error| {
            ctx.workspace.source_error(error)
        })?;
        let object = resolve_end(object, ctx.dataset, &ctx.growth, |error| {
            ctx.workspace.source_error(error)
        })?;
        let storage = PathStorage::new(&ctx.growth)?;
        let pctx = PathCtx {
            dataset: ctx.dataset,
            evidence_input: ctx.evidence_input.clone(),
            scope: ctx.active_dataset.scope_for(ctx.active_graph),
            program: PathProgram::compile_admitted(path, ctx.dataset, &ctx.growth, |error| {
                ctx.workspace.source_error(error)
            })?,
            workspace: ctx.workspace.clone(),
            growth: ctx.growth.clone(),
            reach_cache: RefCell::new(PathMap::new(&storage)),
            work: Cell::new(0),
            allowance: Cell::new(u64::MAX),
            deferred: Cell::new(0),
            speculation_room: Cell::new(u64::MAX),
            scope_quads: Cell::default(),
            storage,
            governors: ctx.governor_state().cloned(),
            ledger: ctx
                .charge_ledger()
                .map(|ledger| (ledger.clone(), ctx.ledger_node)),
        };
        let bag = !pctx.program.has_repetition();
        let mode = match (subject, object) {
            (Endpoint::Bound(subject), Endpoint::Bound(object)) => Mode::Bound(subject, object),
            (Endpoint::BoundAbsent(subject), Endpoint::BoundAbsent(object)) => {
                if ctx.growth.terms_equal(&subject, &object)? && pctx.program.is_reflexive() {
                    Mode::Identity(None)
                } else {
                    Mode::Empty
                }
            }
            (Endpoint::Bound(_), Endpoint::BoundAbsent(_))
            | (Endpoint::BoundAbsent(_), Endpoint::Bound(_)) => Mode::Empty,
            (Endpoint::Bound(subject), Endpoint::Free { .. }) => Mode::Forward(subject),
            (Endpoint::Free { .. }, Endpoint::Bound(object)) => Mode::Backward(object),
            (Endpoint::BoundAbsent(term), Endpoint::Free { .. })
            | (Endpoint::Free { .. }, Endpoint::BoundAbsent(term)) => {
                if pctx.program.is_reflexive() {
                    Mode::Identity(Some(term))
                } else {
                    Mode::Empty
                }
            }
            (Endpoint::Free { var: subject }, Endpoint::Free { var: object }) => Mode::Universe {
                same: subject == object,
            },
        };
        let bounds = Bounds {
            subjects: bound_nodes(ctx.endpoint_frames.paths(), path, PathEnd::Subject),
            objects: bound_nodes(ctx.endpoint_frames.paths(), path, PathEnd::Object),
            ordered: ordered_ends(ctx.endpoint_frames.paths(), path),
        };
        ctx.note_cursor_buffer(crate::eval::CursorBufferReason::PathReachability);
        let source = crate::WorkspaceBox::new_admitted(
            Pairs {
                ctx: pctx,
                mode,
                bag,
                started: false,
                bounds,
                universe: None,
                universe_index: 0,
                start: None,
                reached: None,
                position: 0,
            },
            &ctx.growth,
        )?
        .coerce(|source| -> Box<dyn PairSource<I> + 'd> { source });
        let cell_ceiling = ctx.cell_row_ceiling(schema.len());
        Ok(Self {
            schema: schema.shared_admitted(&ctx.growth)?,
            source: Some(source),
            subject_column,
            object_column,
            produced: 0,
            semantic_ceiling: ctx.row_ceiling(),
            cell_ceiling,
        })
    }

    pub(crate) fn stop(&mut self) {
        self.source = None;
    }

    pub(crate) const fn produced(&self) -> usize {
        self.produced
    }

    pub(crate) fn next<D: DatasetView<Id = I> + Sync>(
        &mut self,
        ctx: &mut EvalCtx<'_, D>,
    ) -> Result<Option<crate::solution::RetainedRow<I>>, EvalError> {
        let Some(pair) = self
            .source
            .as_mut()
            .map(|source| source.next())
            .transpose()?
            .flatten()
        else {
            self.stop();
            return Ok(None);
        };
        let (subject, object, evidence) = match pair {
            Pair::Existing(subject, object, evidence) => (
                Some(SolutionTerm::Existing(subject)),
                Some(SolutionTerm::Existing(object)),
                evidence,
            ),
            Pair::AbsentIdentity(term) => {
                // An absent ground endpoint's zero-length identity is mandatory.
                let term = term
                    .map(|term| ctx.intern_workspace_term(term))
                    .transpose()?
                    .flatten();
                (term, term, None)
            }
        };
        // Preserve the original reach-unit and mandatory absent-term admission
        // before testing the output ceiling. A finite trip can depend on them.
        if self
            .semantic_ceiling
            .is_some_and(|cap| self.produced >= cap)
        {
            self.stop();
            return Ok(None);
        }
        if self.cell_ceiling.is_some_and(|cap| self.produced >= cap) {
            let _ = ctx.observe_cells(self.produced.saturating_add(1), self.schema.len());
            self.stop();
            return Ok(None);
        }
        let row = crate::solution::RetainedRow::try_build(self.schema.len(), &ctx.growth, |row| {
            if let Some(column) = self.subject_column {
                row[column] = subject;
            }
            if let Some(column) = self.object_column {
                row[column] = object;
            }
            Ok(())
        })?;
        let evidence = match &ctx.evidence_input {
            Some(input) => Some(input.found_witness(&evidence.unwrap_or_default(), &ctx.growth)?),
            None => evidence,
        };
        self.produced = self
            .produced
            .checked_add(1)
            .ok_or(EvalError::WorkspaceBoundOverflow)?;
        Ok(Some(row.with_optional_evidence(evidence, &ctx.growth)?))
    }
}

/// Evaluate the same ordered path pairs to the completed answer representation.
#[inline(never)]
pub(crate) fn eval_path<D: DatasetView + Sync>(
    subject: &TermPattern,
    path: &PropertyPathExpression,
    object: &TermPattern,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<SolutionSeq<D::Id>, EvalError> {
    let mut source = PathRows::new(subject, path, object, ctx)?;
    let mut rows = crate::solution::RowsBuilder::new(&ctx.growth);
    while let Some(row) = source.next(ctx)? {
        rows.push_row(row)?;
    }
    Ok(SolutionSeq {
        schema: source.schema,
        rows: rows.finish()?,
    })
}
