// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Shared path pair production; each reach unit finishes before its evidence escapes.

use super::account::{Speculation, Walk};
use super::bound::{BoundNodes, PathEnd, bound_nodes, ordered_ends};
use super::{
    DatasetView, Endpoint, EvalCtx, EvalError, PathBag, PathCtx, PathMap, PathProgram, PathSet,
    PathStorage, PropertyPathExpression, ROOT_OP, RefCell, SolutionSeq, SolutionTerm, TermPattern,
    UNIVERSE_LOOKUPS, ViewTermId, bag_reach, in_node_universe, node_universe, path_schema, reach,
    resolve_end, visible_var,
};
use crate::governor::lift::{Evaluated, Truncation};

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
    Universe(Universe<I>),
}

/// A path between two variables: whether they are one, what binds them, and where the
/// walk is.
struct Universe<I: ViewTermId> {
    same: bool,
    bounds: Bounds<I>,
    starts: Starts<I>,
    /// The next start, or the next pair.
    index: usize,
}

/// The starts of a [`Mode::Universe`] path, or its relation.
enum Starts<I: ViewTermId> {
    /// Not chosen yet.
    Unread,
    /// The nodes of the active scope, ascending: every one, or with bound subjects those
    /// their record holds.
    Read(PathSet<I>),
    /// The bound subjects, read from their record, each charged as the walk reaches it.
    Bound,
    /// The complete relation at the bound objects.
    Pairs(IdPairs<I>),
}

/// The nodes an enclosing join binds the endpoints of a [`Mode::Universe`] path to.
struct Bounds<I: ViewTermId> {
    subjects: Option<BoundNodes<I>>,
    objects: Option<BoundNodes<I>>,
    /// Whether the rows of the path reach the result in their own order, so that the
    /// objects of one subject must come in the order the forward walk derives them.
    ordered: bool,
}

/// A speculative walk back may do this fraction of the active scope's quads in machine
/// steps, edges and frontier entries, and is begun only where the scope holds this fraction
/// of the dataset's quads at least.
const BACKWARD_WORK_DIVISOR: u64 = 8;

trait PairSource<I: ViewTermId>: Send {
    fn next(&mut self) -> Result<Option<Pair<I>>, EvalError>;

    /// Whether a pair that [`next`](Self::next) returned can have missing pairs before it.
    fn has_gaps(&self) -> bool;
}

impl<D: DatasetView + Sync> PathCtx<'_, D> {
    /// Whether a walk that a governor cuts short yields the first pairs of the complete one.
    ///
    /// Each step collects its nodes in identifier order. Only a predicate step in one graph
    /// of a view with a certified probe order also reads them in that order. Repetition
    /// yields the nodes of several steps together, and a step of length zero still yields
    /// its node after the stop.
    fn yields_as_read(&self) -> bool {
        use super::{GraphScope, PathOp};

        matches!(self.scope, GraphScope::One(_))
            && self.dataset.certifies_probe_order()
            && !self.program.has_repetition()
            && !self
                .program
                .ops
                .iter()
                .any(|op| matches!(op, PathOp::Negated(_) | PathOp::Wildcard(_)))
    }

    /// Whether a governor has stopped this execution where that leaves gaps in a walk.
    fn leaves_gaps(&self) -> bool {
        self.tripped() && !self.yields_as_read()
    }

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

struct Pairs<'d, D: DatasetView + Sync> {
    ctx: PathCtx<'d, D>,
    mode: Mode<D::Id>,
    bag: bool,
    started: bool,
    start: Option<D::Id>,
    reached: Option<PathBag<D::Id>>,
    position: usize,
    gaps: Gaps,
    /// Whether an operator above the path selects rows by position. Rows after a gap prove
    /// nothing there, so the path ends before the first of them.
    selected: bool,
}

/// Whether the pairs of a path can miss some between them.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Gaps {
    /// No governor has cut short a walk that leaves gaps.
    Absent,
    /// A governor cut short the node scan or a walk that does not yield its nodes as it
    /// reads them ([`PathCtx::yields_as_read`]), and no pair has followed.
    Ahead,
    /// A pair followed such a cut, where no operator above selects rows by position.
    Present,
}

fn expire_completed_root<D: DatasetView + Sync>(ctx: &PathCtx<'_, D>, node: D::Id, forward: bool) {
    if !ctx.stopped() {
        let (op, forward) = ctx.program.normalize_direction(ROOT_OP, forward);
        // Pre-order descendants never call their ancestor. Every external
        // start is unique (or fixed once), so this completed root is dead.
        // Its copied/pinned evidence survives; all descendant memos remain.
        ctx.reach_cache
            .borrow_mut()
            .entries
            .remove(&(op, node, forward));
    }
}

/// The nodes the path reaches from `node`, under bag semantics when `bag` holds.
fn walk_reach<D: DatasetView + Sync>(
    ctx: &PathCtx<'_, D>,
    bag: bool,
    node: D::Id,
    forward: bool,
) -> Result<PathBag<D::Id>, EvalError> {
    if bag {
        return bag_reach(ROOT_OP, node, forward, ctx);
    }
    let reached = reach(ROOT_OP, node, forward, ctx)?;
    let mut nodes = PathBag::new(&ctx.growth);
    for &node in reached.iter() {
        nodes.push(node, reached.evidence.get(&node).cloned(), &ctx.growth)?;
    }
    expire_completed_root(ctx, node, forward);
    Ok(nodes)
}

/// The lookups that finding `ends` bound ends takes: as subject and as object in each
/// graph of the scope for a path that can take a zero-length step, because such a step
/// relates only the nodes of the active graph, and one probe in each graph otherwise. A
/// lookup stops at the first quad it finds, so these are the most it takes.
fn end_lookups<D: DatasetView + Sync>(ctx: &PathCtx<'_, D>, ends: usize) -> u64 {
    let per_graph = if ctx.program.takes_zero_length() {
        UNIVERSE_LOOKUPS
    } else {
        1
    };
    ends.saturating_mul(ctx.scope.graphs().len())
        .saturating_mul(per_graph) as u64
}

impl<D: DatasetView + Sync> Pairs<'_, D> {
    fn reach(&self, node: D::Id, forward: bool) -> Result<PathBag<D::Id>, EvalError> {
        walk_reach(&self.ctx, self.bag, node, forward)
    }
}

/// The relation at the bound objects, walked backward from each and put in the order the
/// forward walk yields it, or `None` to walk forward.
///
/// The walk back is taken in one of two ways ([`super::account`]).
///
/// - Certain: one object, and a path of one predicate step in either direction, bare or
///   under `+`, `*` or `?`. It expands each node it reaches once, with one lookup in each
///   graph that reads the quads of that node and predicate once. The walk over the whole
///   relation reads every quad of the scope and expands every node of it. So for `p` and
///   `p+` the walk back makes no more lookups and reads no more quads. For `p*` and `p?`
///   it first looks the object up as subject and as object in each graph of the scope,
///   which the zero-length step needs: at most two more lookups in each graph, each
///   reading one quad at most. The scope must hold at least that many quads. It has
///   no work allowance and ends early only for a stop or for the fuel.
/// - Speculative: every other path, and several objects. The predecessors of a few objects
///   can outnumber everything a forward walk visits, and closing over them can take the
///   square of their number, so the walk may do an eighth of the active scope's quads in
///   work, up to the fuel that remains, and is given up beyond that at no charge. Its
///   lookups use an index the dataset builds once over all of its quads, so it is begun
///   only where the scope holds an eighth of the dataset's quads at least, by
///   [`DatasetView::len_hint`]. A view without a size hint or indexed counts of
///   each graph is walked forward.
///
/// Neither walk is begun where the execution may not hold storage beyond its records
/// ([`crate::WorkspaceCapability::admits_extra_holdings`]), so none is begun under a
/// live-byte limit, nor where finding the objects alone would take more lookups than the
/// fuel admits. The walk runs on a context of its own; that context, with every reverse set
/// and memo it holds, is released before the forward walk begins.
///
/// The pairs are sorted by subject and then object. For a path without repetition that
/// is the forward order only where each subject has one object, so where the path's own
/// order reaches the result, several objects are walked forward.
fn backward<D: DatasetView + Sync>(
    ctx: &mut PathCtx<'_, D>,
    bag: bool,
    bounds: &Bounds<D::Id>,
) -> Result<Option<IdPairs<D::Id>>, EvalError> {
    let Some(objects) = &bounds.objects else {
        return Ok(None);
    };
    let certain = objects.len() == 1 && ctx.program.is_one_predicate_step();
    // Under a live-byte limit no walk back is begun. Its retained pairs cannot be bounded
    // before the walk runs, and a walk that is refused partway can leave the limit's
    // denial standing for the forward evaluation, so the forward path answers instead.
    if !ctx.growth.admits_extra_holdings()
        || bounds
            .subjects
            .as_ref()
            .is_some_and(|subjects| subjects.len() <= objects.len())
        || bag && bounds.ordered && objects.len() > 1
    {
        return Ok(None);
    }
    let lookups = end_lookups(ctx, objects.len());
    let fuel_room = ctx.fuel_room();
    if lookups > fuel_room {
        return Ok(None);
    }
    let (walk, quads) = if certain {
        if ctx.program.takes_zero_length() && !ctx.scope_holds(lookups) {
            return Ok(None);
        }
        (ctx.begin_walk(u64::MAX), None)
    } else {
        let Some(dataset_quads) = ctx.dataset.len_hint() else {
            return Ok(None);
        };
        let Some(quads) = ctx.indexed_scope_size() else {
            return Ok(None);
        };
        let allowance = quads.min(fuel_room) / BACKWARD_WORK_DIVISOR;
        if quads < dataset_quads / BACKWARD_WORK_DIVISOR || lookups > allowance {
            return Ok(None);
        }
        (ctx.begin_walk(allowance), Some(quads))
    };
    let found = walk_back(ctx, bag, objects, &walk);
    let outcome = ctx.end_walk(&walk, quads);
    let mut pairs = found?;
    match outcome {
        Speculation::Kept => {}
        Speculation::GivenUp => return Ok(None),
        // The budget is spent: the query stops, with none of these pairs.
        Speculation::Refused => return Ok(Some(crate::AdmittedVec::new(&ctx.growth))),
    }
    pairs.as_mut_slice().sort_unstable();
    Ok(Some(pairs))
}

/// The pairs of the relation at `objects`, as far as the walk came, found on a context
/// that has `walk` as its account and its own storage and memo. The compiled program is
/// lent to that context and returned to `ctx`; the rest of that context is dropped here.
fn walk_back<D: DatasetView + Sync>(
    ctx: &mut PathCtx<'_, D>,
    bag: bool,
    objects: &[D::Id],
    walk: &Walk,
) -> Result<IdPairs<D::Id>, EvalError> {
    let storage = PathStorage::new(&ctx.growth)?;
    let program = std::mem::replace(&mut ctx.program, PathProgram::lent(&ctx.growth));
    let speculative = PathCtx {
        dataset: ctx.dataset,
        evidence_input: None,
        scope: ctx.scope.clone(),
        program,
        workspace: ctx.workspace.clone(),
        growth: ctx.growth.clone(),
        reach_cache: RefCell::new(PathMap::new(&storage)),
        walk: Some(walk),
        storage,
        governors: ctx.governors.clone(),
        ledger: None,
    };
    let found = predecessors(&speculative, bag, objects);
    let PathCtx { program, .. } = speculative;
    ctx.program = program;
    found
}

fn predecessors<D: DatasetView + Sync>(
    ctx: &PathCtx<'_, D>,
    bag: bool,
    objects: &[D::Id],
) -> Result<IdPairs<D::Id>, EvalError> {
    let zero_length = ctx.program.takes_zero_length();
    let mut pairs = crate::AdmittedVec::new(&ctx.growth);
    for &object in objects {
        if ctx.stopped() {
            break;
        }
        if zero_length && !in_node_universe(object, ctx) {
            continue;
        }
        for &subject in walk_reach(ctx, bag, object, false)?.iter() {
            pairs.push((subject, object))?;
        }
        ctx.storage.check()?;
    }
    Ok(pairs)
}

/// The starts of a forward walk: the bound subjects, or every node of the active scope.
///
/// Each bound start is charged, as [`end_lookups`] counts. Where that would cost more
/// than reading the active scope or more than the fuel admits, the scope is read instead,
/// as the walk over the whole relation reads it, and only the bound subjects it holds are
/// kept. The scope is also read once for several subjects that a zero-length step must
/// find in it where the view reads every quad for each lookup.
fn starts<D: DatasetView + Sync>(
    ctx: &PathCtx<'_, D>,
    bounds: &Bounds<D::Id>,
) -> Result<Starts<D::Id>, EvalError> {
    if let Some(subjects) = &bounds.subjects {
        let lookups = end_lookups(ctx, subjects.len());
        let one_read = subjects.len() > 1
            && ctx.program.takes_zero_length()
            && ctx.dataset.lookup_reads_every_quad();
        // Lookups the fuel cannot pay for would stop the query, where the scan might fit.
        if !one_read && lookups <= ctx.fuel_room() && ctx.scope_holds(lookups) {
            return Ok(Starts::Bound);
        }
    }
    node_universe(ctx, bounds.subjects.as_ref().map(|nodes| &nodes[..])).map(Starts::Read)
}

/// Charge one bound start, and say whether a walk from it can find anything. A charge the
/// budget refuses leaves the start out: a sound lower bound.
fn admit_start<D: DatasetView + Sync>(ctx: &PathCtx<'_, D>, node: D::Id) -> bool {
    if ctx.program.takes_zero_length() {
        in_node_universe(node, ctx)
    } else {
        ctx.scope.graphs().all(|_| ctx.charge_candidate())
    }
}

/// The next start of the forward walk, or `None` when they are all walked or the
/// execution has stopped.
fn next_start<D: DatasetView + Sync>(
    ctx: &PathCtx<'_, D>,
    universe: &mut Universe<D::Id>,
) -> Option<D::Id> {
    loop {
        let index = universe.index;
        match &universe.starts {
            Starts::Read(nodes) => {
                let node = *nodes.get(index)?;
                universe.index += 1;
                return Some(node);
            }
            Starts::Bound => {
                let node = *universe.bounds.subjects.as_ref()?.get(index)?;
                universe.index += 1;
                if admit_start(ctx, node) {
                    return Some(node);
                }
                if ctx.halted() {
                    return None;
                }
            }
            Starts::Unread | Starts::Pairs(_) => return None,
        }
    }
}

impl<D: DatasetView + Sync> Pairs<'_, D> {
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
                    let (subject, object) = match &self.mode {
                        Mode::Bound(subject, object) if target == *object => (*subject, *object),
                        Mode::Forward(subject) => (*subject, target),
                        Mode::Backward(object) => (target, *object),
                        Mode::Universe(universe) if !universe.same || target == start => {
                            (start, target)
                        }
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
                        expire_completed_root(&self.ctx, root, true);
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
                Mode::Universe(universe) => {
                    if matches!(universe.starts, Starts::Unread) {
                        universe.starts = match backward(&mut self.ctx, self.bag, &universe.bounds)?
                        {
                            Some(pairs) => Starts::Pairs(pairs),
                            None => starts(&self.ctx, &universe.bounds)?,
                        };
                        if self.ctx.leaves_gaps() {
                            self.gaps = Gaps::Ahead;
                        }
                    }
                    if let Starts::Pairs(pairs) = &universe.starts {
                        let Some(&(subject, object)) = pairs.get(universe.index) else {
                            return Ok(None);
                        };
                        universe.index += 1;
                        return Ok(Some(Pair::Existing(subject, object, None)));
                    }
                    let Some(node) = next_start(&self.ctx, universe) else {
                        return Ok(None);
                    };
                    self.ctx.storage.check()?;
                    if universe.same
                        && self.ctx.program.is_reflexive()
                        && self.ctx.evidence_input.is_none()
                    {
                        return Ok(Some(Pair::Existing(node, node, None)));
                    }
                    (node, true)
                }
            };
            self.start = Some(node);
            self.position = 0;
            self.reached = Some(self.reach(node, forward)?);
            if self.gaps == Gaps::Absent && self.ctx.leaves_gaps() {
                self.gaps = Gaps::Ahead;
            }
            self.ctx.storage.check()?;
        }
    }
}

impl<D: DatasetView + Sync> PairSource<D::Id> for Pairs<'_, D> {
    fn next(&mut self) -> Result<Option<Pair<D::Id>>, EvalError> {
        let dataset = self.ctx.dataset;
        let pair = dataset
            .checked_read(|_| self.next_inner())
            .map_err(|error| self.ctx.workspace.source_error(error))??;
        if self.gaps == Gaps::Ahead && pair.is_some() {
            if self.selected {
                return Ok(None);
            }
            self.gaps = Gaps::Present;
        }
        Ok(pair)
    }

    fn has_gaps(&self) -> bool {
        self.gaps == Gaps::Present
    }
}

pub(crate) struct PathRows<'d, I: ViewTermId> {
    pub(crate) schema: crate::solution::SharedSchema,
    source: Option<crate::WorkspaceBox<dyn PairSource<I> + 'd>>,
    subject_column: Option<usize>,
    object_column: Option<usize>,
    produced: usize,
    has_gaps: bool,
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
            walk: None,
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
            (Endpoint::Free { var: subject }, Endpoint::Free { var: object }) => {
                let frames = &ctx.endpoint_frames;
                let subjects = bound_nodes(frames.paths(), path, PathEnd::Subject);
                let objects = bound_nodes(frames.paths(), path, PathEnd::Object);
                Mode::Universe(Universe {
                    same: subject == object,
                    bounds: Bounds {
                        subjects,
                        objects,
                        ordered: ordered_ends(frames.paths(), path),
                    },
                    starts: Starts::Unread,
                    index: 0,
                })
            }
        };
        ctx.note_cursor_buffer(crate::eval::CursorBufferReason::PathReachability);
        let source = crate::WorkspaceBox::new_admitted(
            Pairs {
                ctx: pctx,
                mode,
                bag,
                started: false,
                start: None,
                reached: None,
                position: 0,
                gaps: Gaps::Absent,
                selected: ctx.under_positional_selection(),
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
            has_gaps: false,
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

    /// `rows` as the outcome of this path, once it has ended. Rows that a governor left
    /// gaps between are some of the path's rows and not its first ones; any other outcome
    /// is for the node that holds the path to certify.
    pub(crate) fn outcome<D: DatasetView<Id = I> + Sync>(
        &self,
        rows: SolutionSeq<I>,
        ctx: &EvalCtx<'_, D>,
    ) -> Evaluated<I> {
        match ctx.governor_state().and_then(|state| state.tripped()) {
            Some(tripped) if self.has_gaps => {
                Evaluated::Truncated(Truncation::bag_only_origin(rows, tripped))
            }
            _ => Evaluated::Complete(rows),
        }
    }

    pub(crate) fn next<D: DatasetView<Id = I> + Sync>(
        &mut self,
        ctx: &mut EvalCtx<'_, D>,
    ) -> Result<Option<crate::solution::RetainedRow<I>>, EvalError> {
        let pair = match &mut self.source {
            Some(source) => {
                let pair = source.next()?;
                self.has_gaps = source.has_gaps();
                pair
            }
            None => None,
        };
        let Some(pair) = pair else {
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
) -> Result<Evaluated<D::Id>, EvalError> {
    let mut source = PathRows::new(subject, path, object, ctx)?;
    let mut rows = crate::solution::RowsBuilder::new(&ctx.growth);
    while let Some(row) = source.next(ctx)? {
        rows.push_row(row)?;
    }
    let rows = SolutionSeq {
        schema: source.schema.clone(),
        rows: rows.finish()?,
    };
    Ok(source.outcome(rows, ctx))
}
