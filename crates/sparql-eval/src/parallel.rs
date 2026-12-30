// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Deterministic two-phase parallel evaluation primitives.
//!
//! [`crate::bgp`]'s per-batch evaluation, `binop`'s `Join`/`LeftJoin`/`MINUS`/
//! `Union`, `expr::eval_filter`/`eval_extend`, `binop::left_outer_join_filtered`,
//! and `modifier::eval_group`'s per-group aggregates are all wired to the
//! fork-join model below. The two phases, always in this order:
//!
//! 1. **Fork.** [`crate::eval::EvalCtx::fork_for_worker`] gives each worker a
//!    `Send` child context with its own scratch/constructed state, so workers
//!    never contend on a lock or share mutable evaluation state.
//! 2. **Join.** [`par_chunk_try_map_init`]/[`par_retain`] run
//!    the workers over a fixed chunk plan of `purrdf-par` (never an unordered
//!    adaptor) and then reduce
//!    strictly in source-index order: successes retain chunk (hence source)
//!    order and the first `Err` **by chunk index** wins, regardless of
//!    which worker finished first.
//!
//! A read-only FILTER predicate discards its child's scratch mints entirely (the
//! surviving rows are the original rows, nothing new escapes). A **minting** node
//! — `UNION`, per-group aggregates, `BIND`/`Extend` — is different: its output
//! rows can carry a cell the child *just interned*, and the child (and its
//! scratch) is dropped the moment the fork-join call returns, so that cell's
//! `ScratchId` cannot be resolved against the child after the fact. Those callers
//! instead materialize each escaping row to a dataset-independent
//! ([`PortableTerm`]) form **while the child is still alive** ([`portable_row`])
//! and the node re-interns it against the **parent** scratch afterwards, strictly
//! in source-index order ([`reintern_portable_row`]) — see those two functions'
//! doc comments for the base-aware id rule that makes this exact, not just
//! value-equal, to the sequential path.
//!
//! Note there is no `constructed`-merging counterpart here: the parallel minting
//! path only ever runs when [`is_parallel_safe`]/[`is_parallel_safe_pattern`]
//! passes, which excludes every builtin that pushes to
//! [`crate::eval::EvalCtx::constructed`] (the blank-minting list constructors) —
//! so a forked child on this path never populates `constructed`, and there is
//! nothing to fold back.
//!
//! [`is_parallel_safe`] is the gate deciding whether an expression may run under
//! this model at all: any builtin whose result depends on the per-query mutable
//! `bnode_counter`/`rng_state` (or that mints into [`crate::eval::EvalCtx::constructed`])
//! is excluded, because the fork model gives every worker an *independent* copy of
//! that state rather than a shared, ordered one — running such a builtin under
//! fork-join would make its result depend on worker scheduling, not just row
//! content. [`Function::Custom`] — a caller-injected user function resolved
//! against a [`UserFunctionRegistry`] — is likewise excluded unless the registry
//! attests the callee is safe: a native function is safe only when registered
//! [`Volatility::Stable`], and a SPARQL-bodied function is conservatively always
//! unsafe (its body can itself reach `RAND`/`UUID`/`BNODE`/the list constructors,
//! and that per-call state would merge into a forked child instead of `ctx`).

use purrdf_core::{DatasetView, TermId, TermValue, ViewTermId};
use purrdf_sparql_algebra::{Expression, Function, GraphPattern};

use crate::agg_fn::AggregateRegistry;
use crate::error::EvalError;
use crate::governor::ItemCharge;
use crate::governor::soundness::{
    ExpressionPart, PatternPart, visit_expression_parts, visit_pattern_parts,
};
use crate::property_fn::PropertyFunctionRegistry;
use crate::scratch::{ScratchInterner, SolutionTerm};
use crate::solution::Solution;
use crate::user_fn::{UserFunctionRegistry, Volatility};

/// The caller-injected tables the parallel-safety walk consults when it reaches a
/// host-supplied callee: a [`Function::Custom`] expression call, or a
/// [`GraphPattern::PropertyFunction`] node.
///
/// Carried as one `Copy` value rather than as two arguments so a future third table is
/// threaded through the recursion once instead of at every call site — and so a call
/// site cannot pass the two in the wrong order. Every field is non-optional
/// (`Registry::EMPTY` — the canonical "no such table" value — stands in for the old
/// `None` spelling); the two classifications below still read an EMPTY function table
/// and an EMPTY relation table DIFFERENTLY, and deliberately: an unresolvable function
/// IRI is a deterministic XSD cast or a hard error (safe), while an unresolvable
/// relation is a callee whose volatility is unknown (unsafe). See
/// [`function_is_unsafe`] and [`property_function_is_unsafe`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct SafetyRegistries<'a> {
    /// The SHACL-AF / native function table (`EvalCtx::user_functions`).
    pub(crate) functions: &'a UserFunctionRegistry,
    /// The property-function table (`EvalCtx::property_functions`).
    pub(crate) relations: &'a PropertyFunctionRegistry<'a>,
    /// The custom-aggregate table (`EvalCtx::aggregates`), consulted by
    /// [`crate::eval::EvalCtx::may_fork_aggregate`] rather than by the
    /// expression/pattern walks above — a `Custom` aggregate is not an
    /// `Expression` node, so it never reaches [`function_is_unsafe`] or
    /// [`property_function_is_unsafe`]. Carried here anyway so this struct stays
    /// the ONE place every registry the fork-join safety decision needs is
    /// paired, per the type's own doc.
    pub(crate) aggregates: &'a AggregateRegistry,
}

/// Rows/groups at or below this stay sequential (thread spin-up would dominate
/// the work for small inputs). Tuned against the benches in
/// `crates/sparql-eval/benches/`, which are report-only and assert no timing.
pub(crate) const PARALLEL_MIN_ROWS: usize = 1024;

/// Floor on a chunk's item count: below this, splitting further would hand
/// pool workers slivers dominated by per-chunk overhead (the fork, the `Vec`
/// staging) rather than real work. Mirrors the byte-based floor
/// `purrdf_rdf::native_codecs::text_parse::PARALLEL_MIN_CHUNK_BYTES` applies to
/// the parser's chunk geometry, just in item-count terms.
const PARALLEL_MIN_CHUNK_ITEMS: usize = 16;

/// The chunk size for a [`par_chunk_map_metered`]/
/// [`par_chunk_try_map_init`]/[`par_retain`] run over `len` items: aim for
/// roughly four chunks per pool worker thread, so the threads that finish early claim
/// more slices and balance ragged per-item costs (a BGP pattern whose candidate
/// count varies row to row, a GROUP BY group whose size varies group to
/// group) without handing every thread only one coarse-grained slice. Clamped
/// below by [`PARALLEL_MIN_CHUNK_ITEMS`] so a small-but-still-parallel input
/// (just over [`PARALLEL_MIN_ROWS`]) on a many-thread machine never
/// degenerates into chunks of a handful of items each — mirrors the parser's
/// `len / (threads * 4)` geometry.
///
/// **Not** used by [`par_chunk_reduce_init`] — see [`aggregate_chunk_size_for`]
/// for why the within-group aggregate fold needs a chunk plan that does NOT
/// track the live thread count. Every caller this function DOES serve is safe
/// to scale with `purrdf_par::current_num_threads()` because none of them folds
/// chunk-local state back together: [`par_chunk_try_map_init`]/
/// [`par_retain`] each emit one independent output row per input item (a chunk
/// boundary changes scheduling, never the result), and [`par_chunk_map_metered`]
/// charges its governor **per item**, not per chunk (see that function's docs),
/// so a chunk boundary never moves where a ceiling trips either.
fn chunk_size_for(len: usize) -> usize {
    #[cfg(test)]
    if let Some(forced) = FORCE_CHUNK_SIZE.with(std::cell::Cell::get) {
        return forced.max(1);
    }
    chunk_len_for_threads(
        len,
        purrdf_par::current_num_threads(),
        PARALLEL_MIN_CHUNK_ITEMS,
    )
}

/// The fork-join chunk geometry every parallel engine shares, from its one home in `purrdf-par`.
pub use purrdf_par::chunk_len_for_threads;

/// The fixed reference parallelism [`aggregate_chunk_size_for`] assumes in place of
/// `purrdf_par::current_num_threads()`. Chosen, not measured — any constant makes the plan a
/// pure function of `len`, and this one keeps the chunk COUNT in the same rough range
/// [`chunk_size_for`]'s live-thread-count formula already produced on a modestly
/// parallel host, so admission behaviour for an existing deployment does not jump.
const AGGREGATE_CHUNK_REFERENCE_THREADS: usize = 8;

/// The chunk size for a [`par_chunk_reduce_init`] within-GROUP aggregate fold over `len`
/// already-DISTINCT-resolved survivor values.
///
/// # Why this is a separate function from [`chunk_size_for`]
///
/// [`chunk_size_for`] deliberately tracks the live host's `purrdf_par::current_num_threads()`.
/// That is harmless for its own callers (see its doc comment) because none of them folds
/// chunk-local state back together. [`par_chunk_reduce_init`] is exactly that: it reduces
/// every chunk's partial accumulator into one final accumulator through
/// [`crate::agg_fn::AggregateAccumulator::combine`] — every built-in aggregate in
/// [`crate::modifier`] implements that SAME trait now, so this applies identically
/// whether the accumulator is a built-in's or a registered custom aggregate's — strictly
/// in chunk order. That makes the chunk COUNT part of the observable computation rather
/// than merely its schedule, in two ways `crate::modifier::eval_custom_aggregate` and
/// `crate::modifier::NumericFold` both rely on being fixed:
///
/// - a custom accumulator's declared [`crate::agg_fn::CustomAggregate::state_bound`] is
///   charged once per LIVE chunk accumulator (`chunk_count - 1` beyond the first,
///   admitted separately) — [`par_chunk_reduce_init`] really does collect every chunk's
///   finished accumulator into one `Vec` before folding them down (see its own doc
///   comment), so a bigger chunk count is a bigger real peak allocation, not an
///   approximation of one;
/// - a bounded-arithmetic fold (`SUM`/`AVG`, or any other accumulator whose `combine` is
///   not exactly reassociation-proof) sees a different sequence of intermediate values
///   depending on exactly where the chunk boundaries fall.
///
/// A chunk count that tracked `purrdf_par::current_num_threads()` therefore made both the
/// governor's CHARGE and, for some accumulators, the query's ANSWER depend on the machine
/// the query happened to run on — the same (query, data, ceiling) triple could be admitted
/// on a small box and refused on a big one. That is a portability break `.goals`' MAXIMAL
/// PORTABILITY forbids, so this planner assumes a FIXED reference parallelism
/// ([`AGGREGATE_CHUNK_REFERENCE_THREADS`]) instead of reading the live thread count: the
/// chunk size (hence the chunk count, hence the exact `combine` sequence, hence the
/// charge) becomes a pure function of `len` alone — identical on a 1-thread host, a
/// 32-thread host, and wasm32 (which has no threads at all, and so already computed
/// today's formula's `threads == 1` case every time — this makes every OTHER host match
/// wasm32's plan instead of the other way around).
///
/// Real parallelism is unaffected: [`par_chunk_reduce_init`] still hands the resulting
/// chunks to the pool, whose threads claim them across however many threads the
/// host actually has. A fixed PLAN is a fixed grouping of rows into the partials that
/// execution folds — it says nothing about how many of those partials run concurrently,
/// which is exactly what claiming chunks from one counter is for.
fn aggregate_chunk_size_for(len: usize) -> usize {
    #[cfg(test)]
    if let Some(forced) = FORCE_CHUNK_SIZE.with(std::cell::Cell::get) {
        return forced.max(1);
    }
    chunk_len_for_threads(
        len,
        AGGREGATE_CHUNK_REFERENCE_THREADS,
        PARALLEL_MIN_CHUNK_ITEMS,
    )
}

#[cfg(test)]
std::thread_local! {
    /// Test-only override for [`should_parallelize`], so a bench/test can force
    /// the parallel or sequential branch regardless of `work_items`. Never
    /// consulted outside `cfg(test)` — the shipping decision is purely
    /// `work_items > PARALLEL_MIN_ROWS`.
    static FORCE_PARALLEL: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Force [`should_parallelize`] to always return `force` for the current thread
/// until the returned guard is dropped (restores the prior override). Test-only.
///
/// `false` also holds every evaluation on the thread sequential through
/// `EvalCtx::sequential_operation_required`, the `UNION` fork included, so one guard
/// drives the whole evaluation onto its sequential implementation.
#[cfg(test)]
#[must_use]
pub(crate) fn force_parallel_for_test(force: bool) -> ForceParallelGuard {
    let previous = FORCE_PARALLEL.with(|cell| cell.replace(Some(force)));
    ForceParallelGuard { previous }
}

#[cfg(test)]
std::thread_local! {
    /// Test-only: hold every governed `FILTER`/`BIND`/`GROUP BY`/`OPTIONAL`-filter loop on
    /// its direct, unforked loop.
    static DIRECT_ROW_LOOPS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Hold every governed `FILTER`/`BIND`/`GROUP BY`/`OPTIONAL`-filter loop on the current
/// thread on its in-order loop on the evaluation's own context until the returned guard
/// drops.
/// Test-only.
#[cfg(test)]
#[must_use]
pub(crate) fn force_direct_row_loops_for_test() -> DirectRowLoopsGuard {
    DirectRowLoopsGuard {
        previous: DIRECT_ROW_LOOPS.with(|cell| cell.replace(true)),
    }
}

/// Whether [`force_direct_row_loops_for_test`] holds the current thread's row loops.
#[cfg(test)]
pub(crate) fn direct_row_loops_forced_for_test() -> bool {
    DIRECT_ROW_LOOPS.with(std::cell::Cell::get)
}

/// RAII guard restoring the prior [`DIRECT_ROW_LOOPS`] setting on drop.
#[cfg(test)]
pub(crate) struct DirectRowLoopsGuard {
    previous: bool,
}

#[cfg(test)]
impl Drop for DirectRowLoopsGuard {
    fn drop(&mut self) {
        DIRECT_ROW_LOOPS.with(|cell| cell.set(self.previous));
    }
}

/// The override [`force_parallel_for_test`] installed on the current thread, if any.
#[cfg(test)]
pub(crate) fn forced_parallel_for_test() -> Option<bool> {
    FORCE_PARALLEL.with(std::cell::Cell::get)
}

/// RAII guard restoring the prior [`FORCE_PARALLEL`] override on drop.
#[cfg(test)]
pub(crate) struct ForceParallelGuard {
    previous: Option<bool>,
}

#[cfg(test)]
impl Drop for ForceParallelGuard {
    fn drop(&mut self) {
        FORCE_PARALLEL.with(|cell| cell.set(self.previous));
    }
}

#[cfg(test)]
std::thread_local! {
    /// Test-only override for [`chunk_size_for`]'s AND [`aggregate_chunk_size_for`]'s
    /// result, so a test can pin an exact chunk size (hence an exact chunk count)
    /// regardless of `purrdf_par::current_num_threads()` (which varies by machine/CI runner)
    /// or of [`AGGREGATE_CHUNK_REFERENCE_THREADS`]. Shared between the two functions
    /// rather than given a second cell, because a test that wants an exact chunk count
    /// never cares which of the two chunked primitives it is pinning. Never consulted
    /// outside `cfg(test)`.
    static FORCE_CHUNK_SIZE: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// Force [`chunk_size_for`] and [`aggregate_chunk_size_for`] to always return `size` for
/// the current thread until the returned guard is dropped (restores the prior override).
/// Test-only — lets a test span an exact number of chunks deterministically.
#[cfg(test)]
#[must_use]
pub(crate) fn force_chunk_size_for_test(size: usize) -> ForceChunkSizeGuard {
    let previous = FORCE_CHUNK_SIZE.with(|cell| cell.replace(Some(size)));
    ForceChunkSizeGuard { previous }
}

/// RAII guard restoring the prior [`FORCE_CHUNK_SIZE`] override on drop.
#[cfg(test)]
pub(crate) struct ForceChunkSizeGuard {
    previous: Option<usize>,
}

#[cfg(test)]
impl Drop for ForceChunkSizeGuard {
    fn drop(&mut self) {
        FORCE_CHUNK_SIZE.with(|cell| cell.set(self.previous));
    }
}

/// The exact number of chunks a [`par_chunk_reduce_init`] call over `len` items will
/// actually create: `1` when [`should_parallelize`] declines (the sequential fallback —
/// `init` runs exactly once), else `len.div_ceil(aggregate_chunk_size_for(len))`.
/// `sequential` is the evaluation's own decision
/// (`EvalCtx::sequential_operation_required`), the same value the fold is handed.
///
/// Exposed so a caller that must METER a per-chunk cost BEFORE folding — a custom
/// aggregate's declared per-accumulator [`crate::agg_fn::CustomAggregate::state_bound`],
/// charged once per accumulator chunking actually creates — charges the exact count
/// rather than an estimate that could drift from what [`par_chunk_reduce_init`] does at
/// runtime (both read the same [`should_parallelize`]/[`aggregate_chunk_size_for`] pair,
/// so there is only one source of truth for "how many chunks"). Named for the ONE caller
/// of [`par_chunk_reduce_init`] this crate has — the within-group aggregate fold — rather
/// than generically: [`aggregate_chunk_size_for`]'s doc comment is where the reasoning for
/// a fixed, host-independent plan lives, and this function must never drift onto
/// [`chunk_size_for`]'s live-thread-count formula, which every OTHER fork-join primitive
/// still correctly uses.
pub(crate) fn planned_aggregate_chunk_count(sequential: bool, len: usize) -> usize {
    if !should_parallelize(sequential, len) {
        return 1;
    }
    len.div_ceil(aggregate_chunk_size_for(len))
}

/// Whether a batch of `work_items` (rows, groups, branches) should run in
/// parallel rather than sequentially. Small inputs stay sequential because
/// the cost of handing work to pool threads would dominate the actual work.
///
/// `sequential` is the running evaluation's own decision
/// (`EvalCtx::sequential_operation_required`: the evaluation was opened sequential), and
/// it outranks every other gate here, the test override included. It is a field of the evaluation context rather
/// than per-thread state, so an evaluation suspended on a thread and another run on it
/// in the meantime never read each other's decision.
pub(crate) fn should_parallelize(sequential: bool, work_items: usize) -> bool {
    if sequential {
        return false;
    }
    #[cfg(test)]
    if let Some(forced) = FORCE_PARALLEL.with(std::cell::Cell::get) {
        return forced;
    }
    work_items > PARALLEL_MIN_ROWS
}

/// Whether `expr` (and everything it recursively contains, including nested
/// `EXISTS` patterns) is safe to evaluate under the fork-join parallel model.
///
/// Unsafe means the expression can reach a builtin whose result depends on
/// per-query mutable counter/RNG/mint state that [`crate::eval::EvalCtx::fork_for_worker`]
/// deliberately does NOT share across workers:
///
/// - [`Function::Rand`], [`Function::Uuid`], [`Function::StrUuid`] — draw from
///   `EvalCtx::rng_state`, which advances per call; forked workers would each
///   restart from the same seed and diverge from (or duplicate) the sequential
///   stream.
/// - [`Function::BNode`] (**every** arity, including `BNODE(?x)`) — mints from
///   `EvalCtx::bnode_counter`. Even the one-argument form is unsafe here: SPARQL
///   only requires "same argument value within one query ⇒ same blank node", but
///   under the fork model each worker has its own independent counter, so two
///   workers minting for the *same* argument value would produce two different
///   labels. A worker-local counter cannot honor that invariant across workers.
/// - The PurRDF list constructors `listSlice`/`listConcat`
///   ([`purrdf_sparql_algebra::PurrdfFn::ListSlice`] /
///   [`purrdf_sparql_algebra::PurrdfFn::ListConcat`], reached through
///   [`Function::Purrdf`]) — `crate::list_fn::materialize_list` both mints
///   fresh blank nodes from the shared `bnode_counter` (so a list cell's label
///   never collides with a `BNODE()` or CONSTRUCT-template blank) AND pushes
///   the new cell quads onto `EvalCtx::constructed`. `constructed` is
///   dataset-independent so the cells themselves would fold back
///   deterministically if ever needed, but the *label* is only collision-free
///   against the single shared counter; two forked workers each minting from
///   their own fresh `bnode_counter` could produce colliding cell labels. (In
///   practice this whole builtin is excluded from the parallel path anyway —
///   see the module docs' note on why no `constructed`-merge exists here.)
///
/// Every other reader-only PurRDF list function (`listLength`/`listGet`/
/// `listIndexOf`/`listContains`) and `heldIn` touch neither counter, so they are
/// left safe. When in doubt this walk flags UNSAFE — a sequential fallback is
/// always a correct (if slower) answer.
///
/// `registries` carries the caller's injected tables (see [`SafetyRegistries`]); they
/// are consulted only when the walk reaches a host-supplied callee — a
/// [`Function::Custom`] call ([`function_is_unsafe`]) or, inside an `EXISTS` pattern, a
/// property-function node ([`property_function_is_unsafe`]).
pub(crate) fn is_parallel_safe(expr: &Expression, registries: SafetyRegistries<'_>) -> bool {
    !expr_reaches_unsafe_builtin(expr, registries, &|_| None)
}

/// A judgment of one `EXISTS` body the fork-safety walks consult before walking it:
/// `Some(unsafe)` decides the body without entering it, `None` walks it as written. See
/// [`is_parallel_safe_with`]. A lateral placeholder
/// (`crate::deferred_exists::lateral_placeholder_with_memory`) is offered to it too, and one it
/// answers `None` for is unsafe: there is nothing behind a placeholder to walk.
pub(crate) type ExistsVerdict<'h> = &'h dyn Fn(&GraphPattern) -> Option<bool>;

/// [`is_parallel_safe`], with every `EXISTS` body first offered to `verdict`: a
/// substituted copy's placeholder stands for a body the walk cannot see, and `verdict`
/// answers for it (`crate::eval::EvalCtx::may_fork_row_loop`).
pub(crate) fn is_parallel_safe_with(
    expr: &Expression,
    registries: SafetyRegistries<'_>,
    verdict: ExistsVerdict<'_>,
) -> bool {
    !expr_reaches_unsafe_builtin(expr, registries, verdict)
}

/// Whether evaluating `expr` for one row can **re-enter whole-pattern evaluation**, and
/// therefore charge a governor, from inside a forked worker.
///
/// # Why this question is asked separately from [`is_parallel_safe`]
///
/// The two fork lanes account for a budget in fundamentally different ways.
/// [`par_chunk_map_metered`] hands each chunk a private, atomic-free
/// [`ItemCharge`] ledger and the caller folds those in source-item order, so its reported
/// consumption is a pure function of `(query, data, budget)`. The fork-per-worker lane
/// ([`par_chunk_try_map_init`]) has no ledger at all: each worker forks a child
/// [`EvalCtx`](crate::eval::EvalCtx) that shares one `Arc<GovernorState>`, so anything the
/// closure charges goes straight into shared atomics with no ordering.
///
/// For every expression that stays *within* expression evaluation that is harmless,
/// because expression evaluation charges nothing — the row's whole cost is charged once,
/// before the loop, at the operator's own `row-expression-evaluation` charge point on the
/// main thread. Exactly one construct escapes that: an expression-embedded `EXISTS`, which
/// calls back into `eval_evaluated` and charges the full per-node schedule for its inner
/// pattern. A worker's `exists_inner_cache` starts empty, so a forked loop would evaluate
/// the inner pattern once per chunk, and the chunk count is derived from
/// `purrdf_par::current_num_threads()`. The reported fuel would
/// then be a function of the machine's thread count, which is exactly the dependence the
/// ordered fold exists to remove; measured on a 1500-row `FILTER EXISTS`, one worker
/// reported 13507 fuel and eight reported 57036 for the identical query and data.
///
/// A SPARQL-bodied user function is the other construct that re-enters evaluation, and it
/// needs no mention here because [`function_is_unsafe`] already classifies it UNSAFE
/// outright, so it never reaches a worker on any path.
///
/// So the rule the evaluator applies is: **no execution forks a row loop whose expression
/// can re-enter evaluation**, with or without a governor. An expression that cannot
/// re-enter keeps full parallelism (it charges nothing from a worker), and the narrow
/// remainder runs in row order on one context, where the charge order is the row order
/// by construction and every `EXISTS` answer the evaluation holds is at hand.
///
/// The walk keeps its own work list of the expression parts still to read, popped in
/// the order a depth-first reading yields them, and stops at the first `EXISTS` it
/// meets; an expression of any depth is classified without a machine-stack frame per
/// level.
pub(crate) fn expression_re_enters_evaluation(expr: &Expression) -> bool {
    expression_reaches_boundary(expr, false)
}

/// A witness filter may move predicate evaluation across rows only when it
/// uses expression operators without calls or nested graph evaluation. A
/// parallel-safe host call can still return a different first hard error.
pub(crate) fn is_operator_only_filter(expr: &Expression) -> bool {
    !expression_reaches_boundary(expr, true)
}

fn expression_reaches_boundary(expr: &Expression, include_calls: bool) -> bool {
    let mut pending =
        purrdf_lex::walk::WorkList::<ExpressionPart<'_>, 32>::with(ExpressionPart::Sub(expr));
    while let Some(part) = pending.pop() {
        match part {
            ExpressionPart::Sub(expr) => push_expression_parts(expr, &mut pending),
            ExpressionPart::Call(_) if include_calls => return true,
            ExpressionPart::Call(_) => {}
            ExpressionPart::Exists(_) => return true,
        }
    }
    false
}

/// Push every part of `expr` onto `pending` so that they pop in the order
/// [`visit_expression_parts`] yields them: a call's function before its arguments, an
/// operator's operands left to right.
fn push_expression_parts<'a>(
    expr: &'a Expression,
    pending: &mut purrdf_lex::walk::WorkList<ExpressionPart<'a>, 32>,
) {
    let first = pending.len();
    visit_expression_parts(expr, &mut |part| {
        pending.push(part);
        // `false` keeps the visit going; every part is collected.
        false
    });
    pending.reverse_top(pending.len() - first);
}

/// Whether `pattern` (recursively) is safe to evaluate under the fork-join
/// parallel model — the pattern-level twin of [`is_parallel_safe`], for callers
/// (e.g. `UNION`) that must gate a whole sub-pattern rather than a single
/// expression. Exposes the same walk [`is_parallel_safe`] already runs
/// internally for `EXISTS`. `registries` is threaded through exactly as in
/// [`is_parallel_safe`].
pub(crate) fn is_parallel_safe_pattern(
    pattern: &GraphPattern,
    registries: SafetyRegistries<'_>,
) -> bool {
    !pattern_reaches_unsafe_builtin(pattern, registries, &|_| None)
}

/// [`is_parallel_safe_pattern`] with [`is_parallel_safe_with`]'s `verdict`.
pub(crate) fn is_parallel_safe_pattern_with(
    pattern: &GraphPattern,
    registries: SafetyRegistries<'_>,
    verdict: ExistsVerdict<'_>,
) -> bool {
    !pattern_reaches_unsafe_builtin(pattern, registries, verdict)
}

/// `true` iff `expr` (recursively) reaches an unsafe builtin — see
/// [`is_parallel_safe`].
///
/// The structural decomposition is [`crate::governor::soundness`]'s, not this
/// module's: the walk ([`reaches_unsafe_builtin`]) only decides what to *do* at
/// each part. That module owns the single exhaustive, wildcard-free match over
/// [`Expression`], so a new expression variant is one compile error there rather
/// than a silent omission here (which would classify an unsafe builtin SAFE and
/// let it run under fork-join). The walk stops at the first unsafe part it
/// reaches, in the order a depth-first reading yields them, so the answer is
/// identical to the `||` chain over the same parts, including for expressions
/// whose later arms are never read.
fn expr_reaches_unsafe_builtin(
    expr: &Expression,
    registries: SafetyRegistries<'_>,
    verdict: ExistsVerdict<'_>,
) -> bool {
    reaches_unsafe_builtin(Reach::Expression(expr), registries, verdict)
}

/// One item of [`reaches_unsafe_builtin`]'s work list: a node still to decompose, or a
/// part whose verdict is read when it pops.
enum Reach<'a> {
    /// An expression whose parts are still to be read.
    Expression(&'a Expression),
    /// A pattern whose parts are still to be read — or, for a property-function node,
    /// whose callee decides it.
    Pattern(&'a GraphPattern),
    /// The function a call names.
    Call(&'a Function),
    /// An `EXISTS` body, offered to the verdict before it is entered.
    Exists(&'a GraphPattern),
}

/// The walk behind [`expr_reaches_unsafe_builtin`] and [`pattern_reaches_unsafe_builtin`]:
/// `true` iff anything reachable from `root` is an unsafe builtin.
///
/// The work list holds the parts still to be read, pushed so that they pop in the order
/// [`visit_expression_parts`] and [`visit_pattern_parts`] yield them — a call's function
/// before its arguments, a node's children before its attached expressions, each part's
/// whole subtree before the next part. A part is judged when it pops: a function by
/// [`function_is_unsafe`], an `EXISTS` body by `verdict` (a `Some` decides it without
/// entering it; `None` enters it as a pattern), a property-function node by
/// [`property_function_is_unsafe`] — it is a leaf for the shared decomposition, with
/// neither a child pattern nor an attached expression, so the visitor yields nothing for
/// it and it is decided here instead of classified safe by omission. The first unsafe
/// part ends the walk, so a tree of any depth is classified without a machine-stack frame
/// per level, reading exactly the parts a depth-first `||` chain reads.
fn reaches_unsafe_builtin(
    root: Reach<'_>,
    registries: SafetyRegistries<'_>,
    verdict: ExistsVerdict<'_>,
) -> bool {
    reaches_unsafe_builtin_admitted(
        root,
        registries,
        verdict,
        &crate::WorkspaceCapability::resident(),
    )
    .expect("resident safety scan allocation failed")
}

/// Whether `f` is one of the engine's OWN stateful-mint builtins — the
/// registry-INDEPENDENT half of [`is_parallel_safe`]'s classification (see that
/// function's doc comment for the full per-builtin rationale: `RAND`/`UUID`/
/// `STRUUID` draw from `rng_state`, `BNODE` and the PurRDF list constructors mint
/// from `bnode_counter`).
///
/// Split out from [`function_is_unsafe`] so `crate::governor::soundness`'s
/// prepare-time stateful-builtin-presence analysis (Part B of the `EXISTS`
/// decorrelation redesign) can cite this SAME classification rather than
/// re-enumerating the builtin list: that analysis runs before any per-evaluation
/// [`UserFunctionRegistry`] is available (a caller may supply a DIFFERENT registry
/// to each evaluation of the same prepared plan — see
/// [`crate::engine::QueryOptions::functions`]'s doc), so it can only ever answer
/// the registry-independent question this function answers. A `Function::Custom`
/// call's volatility is registry-dependent and therefore NOT decided here — see
/// [`function_is_unsafe`]'s own `Custom` arm, and
/// `crate::governor::soundness::analyze_expr`'s doc for how that analysis
/// compensates (treating ANY `Custom` call as conservatively stateful, since
/// under-reporting statefulness would be the unsound direction, while
/// over-reporting only costs a fallback to the always-correct per-row path).
///
/// # Exhaustive over [`Function`] — no wildcard arm
///
/// Both readers of this function's answer (fork-safety in [`is_parallel_safe`] and
/// probe admission in `crate::governor::soundness::expr_probe_admissible`) treat
/// `false` as "safe to run once, unconstrained, or in parallel" — the UNSOUND
/// default for anything actually stateful. A wildcard arm here would silently
/// classify a NEW [`Function`] variant `false` until someone remembered to add it
/// above; matching every variant (and, inside the `Purrdf` arm, every
/// [`purrdf_sparql_algebra::PurrdfFn`] variant) by name instead makes a future
/// addition to either enum a compile error at this exact match, not a silent
/// unsound default.
pub(crate) fn function_is_builtin_stateful(f: &Function) -> bool {
    match f {
        Function::Rand | Function::Uuid | Function::StrUuid | Function::BNode => true,
        Function::Purrdf(call) => match call.fn_kind {
            purrdf_sparql_algebra::PurrdfFn::ListSlice
            | purrdf_sparql_algebra::PurrdfFn::ListConcat => true,
            purrdf_sparql_algebra::PurrdfFn::HeldIn
            | purrdf_sparql_algebra::PurrdfFn::ListLength
            | purrdf_sparql_algebra::PurrdfFn::ListGet
            | purrdf_sparql_algebra::PurrdfFn::ListIndexOf
            | purrdf_sparql_algebra::PurrdfFn::ListContains => false,
        },
        // Registry-independent builtins with no mutable engine state — see this
        // function's own doc comment (above the `# Exhaustive` section) for why
        // `Custom` belongs in this `false` group too: its volatility is
        // registry-dependent and decided separately, by `function_is_unsafe`'s own
        // `Custom` arm, never here.
        //
        // Every SEP-0009 composite function belongs here as well, INCLUDING the two
        // constructors. Unlike `PurrdfFn::ListSlice`/`ListConcat`, which mint fresh
        // `rdf:List` cells from the shared `bnode_counter`, a composite value is
        // carried entirely inside one literal's lexical form: `crate::cdt_fn`
        // touches neither `bnode_counter` nor `rng_state`, and the canonical form it
        // mints is a pure function of the argument terms. Two evaluations of
        // `cdt:List()` are the same term by construction — which is exactly what
        // `list-functions/sameterm-01.rq` requires — so a forked child computes the
        // same answer as the sequential stream.
        Function::Cdt(_)
        | Function::Str
        | Function::Lang
        | Function::LangMatches
        | Function::Datatype
        | Function::Iri
        | Function::Uri
        | Function::Abs
        | Function::Ceil
        | Function::Floor
        | Function::Round
        | Function::Concat
        | Function::SubStr
        | Function::StrLen
        | Function::Replace
        | Function::UCase
        | Function::LCase
        | Function::EncodeForUri
        | Function::Contains
        | Function::StrStarts
        | Function::StrEnds
        | Function::StrBefore
        | Function::StrAfter
        | Function::Year
        | Function::Month
        | Function::Day
        | Function::Hours
        | Function::Minutes
        | Function::Seconds
        | Function::Timezone
        | Function::Tz
        | Function::Adjust
        | Function::Now
        | Function::Md5
        | Function::Sha1
        | Function::Sha256
        | Function::Sha384
        | Function::Sha512
        | Function::Sha3_224
        | Function::Sha3_256
        | Function::Sha3_384
        | Function::Sha3_512
        | Function::StrLang
        | Function::StrDt
        | Function::IsIri
        | Function::IsUri
        | Function::IsBlank
        | Function::IsLiteral
        | Function::IsNumeric
        | Function::Regex
        | Function::Triple
        | Function::Subject
        | Function::Predicate
        | Function::Object
        | Function::IsTriple
        | Function::LangDir
        | Function::StrLangDir
        | Function::HasLang
        | Function::HasLangDir
        | Function::Custom(_) => false,
    }
}

/// Whether `f` is itself one of the stateful-mint builtins (see
/// [`is_parallel_safe`]'s doc comment for the full rationale), or an unsafe
/// [`Function::Custom`] user-function call.
///
/// A `Custom(iri)` call is resolved against `registry` (`ctx.user_functions`):
///
/// - No registry, or the IRI resolves to neither custom kind (an XSD cast, or an
///   undefined-function hard error) — deterministic, so safe.
/// - Resolves to a **native** function — safe iff its declared
///   [`Volatility`] is NOT [`Volatile`](Volatility::Volatile): `Stable` is
///   deterministic for the lifetime of the query, so it may run across
///   fork-join workers exactly like a pure builtin.
/// - Resolves to a **SPARQL-bodied** [`crate::user_fn::UserFunction`] —
///   ALWAYS unsafe, conservatively: its body is itself an arbitrary SPARQL
///   query that can mint `RAND`/`UUID`/`BNODE`/list cells, and that per-call
///   state would merge into a forked child (see
///   `crate::user_fn::eval_user_function`'s state merge-back) rather than the
///   real `ctx` — silently diverging from the sequential stream exactly like
///   the builtins above. A sequential fallback is always correct.
/// - Resolves to an **expression-bodied** [`crate::user_fn::ExprFunction`] —
///   ALWAYS unsafe, for the same reason and one more: its body is a SHACL node
///   expression over the focus graph that may re-enter a whole evaluator, and it
///   carries no volatility declaration to be judged by.
fn function_is_unsafe(f: &Function, registry: &UserFunctionRegistry) -> bool {
    if function_is_builtin_stateful(f) {
        return true;
    }
    match f {
        Function::Custom(iri) => {
            // An EMPTY registry resolves neither kind, naturally falling through to
            // `false` below — exactly the old "no registry configured" fallback,
            // with no separate absent-registry branch needed now that there is only
            // one spelling of "nothing registered".
            if let Some(native) = registry.resolve_native(iri.as_str()) {
                // Native fn: unsafe iff declared Volatile; Stable is
                // deterministic-within-query, hence fork-join safe. (Wildcard
                // arm — Volatility is `#[non_exhaustive]`.)
                return matches!(native.volatility, Volatility::Volatile);
            }
            // A SPARQL-bodied user function's body may mint RAND/UUID/BNODE/list
            // cells whose per-query state merges into a *forked* child and is
            // then discarded — silently diverging from the sequential stream.
            // Classify it UNSAFE (conservative + correct; sequential is always
            // right). An IRI resolving to neither custom kind is an XSD cast or
            // a hard error — both deterministic — so it stays safe.
            //
            // An expression-bodied function is unsafe for the same reason and one
            // more: its body is a SHACL node expression that reads the focus graph
            // and may re-enter a whole evaluator, so it inherits every hazard the
            // SPARQL-bodied kind has and offers no volatility declaration to
            // distinguish itself with.
            registry.resolve(iri.as_str()).is_some()
                || registry.resolve_expr(iri.as_str()).is_some()
        }
        _ => false,
    }
}

/// `true` iff `pattern` (recursively) reaches an unsafe builtin through any
/// expression-bearing variant — see [`is_parallel_safe`].
///
/// Expressed in terms of [`crate::governor::soundness::visit_pattern_parts`],
/// the one exhaustive, wildcard-free walk over [`GraphPattern`] this crate owns.
/// The [`ChildEdge`](crate::governor::soundness::ChildEdge) that walk attaches to
/// each child is the answer-completeness certificate's business, not this gate's,
/// so it is discarded here: parallel safety is a property of the builtins a
/// subtree can reach, and every child can reach them regardless of how a
/// truncation would propagate through it. Sharing the *decomposition* is the
/// point — a new algebra variant must be one compile error, not three
/// independent edits of which only two get found.
///
/// A property-function node is a leaf for that decomposition and its callee is host
/// Rust — exactly the case this gate exists for — so [`reaches_unsafe_builtin`] decides
/// it by [`property_function_is_unsafe`] wherever it is reached, this root included.
fn pattern_reaches_unsafe_builtin(
    pattern: &GraphPattern,
    registries: SafetyRegistries<'_>,
    verdict: ExistsVerdict<'_>,
) -> bool {
    reaches_unsafe_builtin(Reach::Pattern(pattern), registries, verdict)
}

/// Whether a property-function call on `iri` is unsafe to evaluate from a forked
/// worker.
///
/// Safe in exactly one case: the registry is present, it resolves `iri`, and the
/// resolved relation declares [`Volatility::Stable`] — deterministic for the lifetime
/// of the query, hence identical whichever worker runs it, exactly like a `Stable`
/// native function.
///
/// Every other case is UNSAFE, including the two absences. This is the reverse of
/// [`function_is_unsafe`]'s treatment of an unresolvable IRI, and the asymmetry is the
/// point: an unresolved *function* IRI has a defined deterministic meaning (an XSD cast,
/// or a hard error), so nothing can diverge; an unresolved *relation* IRI has no
/// meaning yet, and classifying an unknown callee's volatility as `Stable` would be a
/// guess in the one direction that can silently change an answer. A sequential fallback
/// is always correct, so "when in doubt, UNSAFE".
fn property_function_is_unsafe(iri: &str, relations: &PropertyFunctionRegistry<'_>) -> bool {
    resolved_is_unsafe(relations.resolve(iri).map(|relation| relation.volatility()))
}

/// Whether a registered callee whose resolution gave `declared` is unsafe to run from a
/// forked worker: safe only when it resolved and declared [`Volatility::Stable`].
///
/// The one verdict behind [`property_function_is_unsafe`] and [`aggregate_is_unsafe`].
/// Wildcard-shaped — `Volatility` is `#[non_exhaustive]`, and a class added later must
/// be unsafe here until it is deliberately admitted.
const fn resolved_is_unsafe(declared: Option<Volatility>) -> bool {
    !matches!(declared, Some(Volatility::Stable))
}

/// Whether a `Custom` aggregate call on `iri` is unsafe to fold from a forked
/// per-GROUP worker — the aggregate twin of [`property_function_is_unsafe`], read
/// by [`crate::eval::EvalCtx::may_fork_aggregate`] rather than by the
/// expression/pattern walks above (an `AggregateFunction` is not an `Expression`
/// node, so it never reaches [`function_is_unsafe`]).
///
/// Safe in exactly one case: `aggregates` resolves `iri`, and the resolved
/// aggregate declares [`Volatility::Stable`] — deterministic for the lifetime of
/// the query, hence identical whichever worker folds the group.
///
/// Every other case is UNSAFE, including an EMPTY registry (which resolves
/// nothing) — the SAME conservative treatment [`property_function_is_unsafe`]
/// gives an unresolved relation, and the DELIBERATE OPPOSITE of
/// [`function_is_unsafe`]'s treatment of
/// an unresolved scalar `Custom` function IRI: an unresolved scalar function has
/// a defined deterministic meaning (an XSD cast, or a hard error), so nothing can
/// diverge, while an unresolved aggregate's volatility is simply unknown, and
/// guessing `Stable` would be a guess in the one direction that can silently
/// change an answer. A sequential fallback is always correct, so "when in doubt,
/// UNSAFE".
pub(crate) fn aggregate_is_unsafe(iri: &str, aggregates: &AggregateRegistry) -> bool {
    resolved_is_unsafe(
        aggregates
            .resolve(iri)
            .map(|aggregate| aggregate.volatility()),
    )
}

/// The output accumulator an operator's row loop pushes into, carrying the row ceiling the
/// answer-cap pushdown put on this node.
///
/// # Why an accumulator type rather than a `Vec` and a length check
///
/// The pushdown has to stop a scan **inside** one input item, not merely between items:
/// the plan that motivates it is `SELECT * WHERE { ?s ?p ?o } LIMIT 10`, whose row loop has
/// exactly **one** input item — the all-unbound seed row — and whose entire cost is the
/// index scan that item performs. A driver that could only stop between items would save
/// nothing at all on precisely the query the cap exists to protect.
///
/// So the ceiling travels with the accumulator and the operator asks it, and the two
/// drivers below differ only in whether the ceiling is finite. The unbounded sink compiles
/// to the `Vec` push it replaces plus one `usize` compare against `usize::MAX`.
#[derive(Debug)]
pub(crate) struct RowSink<'a, R> {
    /// The rows accumulated for the current chunk.
    out: &'a mut crate::workspace::AdmittedVec<R>,
    /// The total this sink will accept. `usize::MAX` is "no ceiling".
    ceiling: usize,
    /// Whether reaching the ceiling itself closes the sink (semantic LIMIT/answer-cap
    /// pushdown), or whether the sink stays open until a further row is refused
    /// (intermediate-cell governance, whose inclusive boundary must distinguish exactly
    /// full from overflowing).
    stop_when_full: bool,
    /// A qualifying row was offered after `ceiling` rows were already stored.
    overflowed: bool,
    failure: Option<EvalError>,
}

impl<'a, R> RowSink<'a, R> {
    /// A sink that accepts every row.
    fn unbounded(out: &'a mut crate::workspace::AdmittedVec<R>) -> Self {
        Self {
            out,
            ceiling: usize::MAX,
            stop_when_full: true,
            overflowed: false,
            failure: None,
        }
    }

    /// A sink that accepts rows until `out` holds `ceiling` of them.
    fn bounded(out: &'a mut crate::workspace::AdmittedVec<R>, ceiling: usize) -> Self {
        Self {
            out,
            ceiling,
            stop_when_full: true,
            overflowed: false,
            failure: None,
        }
    }

    /// A sink for an inclusive allocation ceiling: retain at most `ceiling` rows, but keep
    /// probing until a qualifying row beyond it is offered. The refused row is never
    /// stored, and its existence is the proof that the exactly-full bag was not complete.
    fn overflow_bounded(out: &'a mut crate::workspace::AdmittedVec<R>, ceiling: usize) -> Self {
        Self {
            out,
            ceiling,
            stop_when_full: false,
            overflowed: false,
            failure: None,
        }
    }

    /// Accept `row`, unless this sink is already full.
    ///
    /// Silently dropping the row past the ceiling rather than returning a refusal is the
    /// right shape here: a caller that ignores [`Self::is_full`] then produces exactly the
    /// ceiling's worth of rows, which is a prefix of what it would have produced — never a
    /// different bag.
    /// Reports whether this sink retained the row, including inclusive overflow
    /// refusal and physical allocation failure.
    #[inline]
    pub(crate) fn push(&mut self, row: R) -> bool {
        if self.failure.is_some() {
            return false;
        }
        if self.out.len() < self.ceiling {
            if let Err(error) = self.out.push(row) {
                self.fail(error);
                return false;
            }
            true
        } else {
            self.overflowed = true;
            false
        }
    }

    /// Whether this sink has reached its ceiling, so the loop feeding it may stop.
    #[inline]
    pub(crate) fn is_full(&self) -> bool {
        if self.failure.is_some() {
            return true;
        }
        if self.stop_when_full {
            self.out.len() >= self.ceiling
        } else {
            self.overflowed
        }
    }

    /// Whether this sink refused a qualifying row beyond its inclusive ceiling.
    #[inline]
    fn overflowed(&self) -> bool {
        self.overflowed
    }

    pub(crate) fn fail(&mut self, error: EvalError) {
        if self.failure.is_none() {
            self.failure = Some(error);
        }
    }
}

type MeteredRows<R> = (
    crate::workspace::AdmittedVec<R>,
    crate::workspace::AdmittedVec<ItemCharge>,
    bool,
);

/// One ordered driver for semantic caps, inclusive governor caps and an
/// unbounded chunk. Local failure outranks ledger/partial construction.
fn sequential_chunk_map_metered<T, R>(
    items: &[T],
    metered: bool,
    ceiling: usize,
    stop_when_full: bool,
    workspace: &crate::WorkspaceCapability,
    push: &impl Fn(&mut RowSink<'_, R>, &mut u64, &T),
) -> Result<MeteredRows<R>, EvalError> {
    let mut out = crate::workspace::AdmittedVec::new(workspace);
    let mut ledger = crate::workspace::AdmittedVec::new(workspace);
    let mut overflowed = false;
    for item in items {
        if stop_when_full && out.len() >= ceiling {
            break;
        }
        let before = out.len();
        let mut fuel = 0;
        let mut sink = if ceiling == usize::MAX {
            RowSink::unbounded(&mut out)
        } else if stop_when_full {
            RowSink::bounded(&mut out, ceiling)
        } else {
            RowSink::overflow_bounded(&mut out, ceiling)
        };
        push(&mut sink, &mut fuel, item);
        if let Some(error) = sink.failure.take() {
            return Err(error);
        }
        overflowed = sink.overflowed();
        if metered {
            ledger.push(ItemCharge {
                fuel,
                committed: (out.len() - before) as u64,
            })?;
        }
        if overflowed {
            break;
        }
    }
    Ok((out, ledger, overflowed))
}

/// The **bounded, sequential** sibling of [`par_chunk_map_metered`]: fold `items` in source
/// order into at most `ceiling` output rows, stopping the moment the ceiling is reached.
///
/// Sequential on purpose. Parallel chunks would each have to be given the whole ceiling —
/// no worker can know how many rows the chunks before it produced — so the ceiling would
/// stop nothing until the chunks were concatenated, which is the materialisation it exists
/// to prevent. The bounded path is entered only when the plan proved a ceiling applies, so
/// the work it forgoes parallelising is bounded by that ceiling.
///
/// The returned ledger covers exactly the items that were folded, so the caller's
/// [`crate::governor::GovernorState::commit_ordered_items`] charges for the work that was
/// actually done and no more.
pub(crate) fn bounded_chunk_map_metered<T, R>(
    items: &[T],
    metered: bool,
    ceiling: usize,
    workspace: &crate::WorkspaceCapability,
    push: impl Fn(&mut RowSink<'_, R>, &mut u64, &T),
) -> Result<
    (
        crate::workspace::AdmittedVec<R>,
        crate::workspace::AdmittedVec<ItemCharge>,
    ),
    EvalError,
> {
    sequential_chunk_map_metered(items, metered, ceiling, true, workspace, &push)
        .map(|(rows, ledger, _)| (rows, ledger))
}

/// The allocation-ceiling sibling of [`bounded_chunk_map_metered`]. It is sequential for
/// the same reason, but reaching `ceiling` does not itself stop the fold: an inclusive
/// ceiling admits an exactly-full bag. The fold stops only when the producer offers one
/// further qualifying row; that row is refused before vector growth and `true` is returned
/// as the overflow flag.
pub(crate) fn cell_bounded_chunk_map_metered<T, R>(
    items: &[T],
    metered: bool,
    ceiling: usize,
    workspace: &crate::WorkspaceCapability,
    push: impl Fn(&mut RowSink<'_, R>, &mut u64, &T),
) -> Result<MeteredRows<R>, EvalError> {
    sequential_chunk_map_metered(items, metered, ceiling, false, workspace, &push)
}

/// Chunk-based parallel collect with a **deterministic charge meter**: alongside its output rows,
/// each chunk worker records what every input item spent, so a governed caller can find
/// the exact item at which a ceiling is crossed.
///
/// # How a governed parallel run stays deterministic
///
/// A shared atomic counter would make the *total* correct and the *trip point* a lottery:
/// whichever worker reached the counter first would decide which item was blamed. What is
/// recorded here instead is per-item and chunk-local — no atomics, no contention, and no
/// shared counter to double-charge — and the chunk ledgers concatenate in chunk (hence
/// source) order exactly like the rows do. The caller then folds them through
/// [`crate::governor::GovernorState::commit_ordered_items`], which walks that one fixed sequence on one
/// thread. The trip point is therefore a pure function of `(query, data, budget)`:
/// independent of worker count, of chunk geometry, and of scheduling.
///
/// `metered` is the caller's short-circuit. When it is `false` — an ungoverned execution,
/// or one whose fuel dimension carries no ceiling — the returned ledger is empty and this
/// function keeps the same indexed chunk geometry and row order: the `&mut u64`
/// handed to `push` is a stack local, so no per-item record or ledger allocation is made.
///
/// The ledger costs two `u64` per input item on the metered path, which is why it is a
/// dedicated compact record rather than a full per-item resource vector — see
/// [`ItemCharge`] for both halves of that reasoning.
pub(crate) fn par_chunk_map_metered<T, R>(
    sequential: bool,
    items: &[T],
    metered: bool,
    workspace: &crate::WorkspaceCapability,
    push: impl Fn(&mut RowSink<'_, R>, &mut u64, &T) + Sync,
) -> Result<
    (
        crate::workspace::AdmittedVec<R>,
        crate::workspace::AdmittedVec<ItemCharge>,
    ),
    EvalError,
>
where
    T: Sync,
    R: Send,
{
    if workspace.is_bounded() || !should_parallelize(sequential, items.len()) {
        return sequential_chunk_map_metered(items, metered, usize::MAX, true, workspace, &push)
            .map(|(rows, ledger, _)| (rows, ledger));
    }

    let size = chunk_size_for(items.len());
    let per_chunk: Vec<MeteredRows<R>> = purrdf_par::map_chunks(items, size, |_, chunk| {
        sequential_chunk_map_metered(chunk, metered, usize::MAX, true, workspace, &push)
    })
    .into_iter()
    .collect::<Result<_, _>>()?;

    let mut rows = crate::workspace::AdmittedVec::new(workspace);
    let mut ledger = crate::workspace::AdmittedVec::new(workspace);
    for (chunk_rows, chunk_ledger, _) in per_chunk {
        for row in chunk_rows {
            rows.push(row)?;
        }
        for charge in chunk_ledger {
            ledger.push(charge)?;
        }
    }
    Ok((rows, ledger))
}

/// The position of `item` in `items`, for a [`par_chunk_try_map_init`] step that must know
/// which item it was handed: the items are borrowed from `items` itself, so the address
/// difference is the index.
pub(crate) fn index_in<T>(items: &[T], item: &T) -> usize {
    let offset = core::ptr::from_ref(item)
        .addr()
        .wrapping_sub(items.as_ptr().addr());
    offset / size_of::<T>().max(1)
}

/// Fallible, fork-per-worker chunk collection: each pool
/// *chunk* worker first runs `init` **once** to build its own `S` (e.g. an
/// `EvalCtx::fork_for_worker` child), then folds `push` over every item of its
/// chunk into one `Vec<R>` accumulator, short-circuiting the chunk on the
/// first `Err`. This forks one child per CHUNK, not per item — the fork
/// (the child's own tables and its shares of the parent's state) is real, if
/// cheap, work that should happen a handful of times, not once per row — and
/// gives the chunk exactly one output allocation instead of one per item.
///
/// Internally gated on [`should_parallelize`]: at or below [`PARALLEL_MIN_ROWS`],
/// `init` runs exactly once and every item folds sequentially over that single
/// state into one `Vec` (bit-identical to a hand-written sequential loop, no
/// hand-off to the pool, no extra `init` calls); above it, a fixed chunk plan over
/// `items` (an order-preserving split) runs each chunk to completion,
/// collecting `Vec<Result<Vec<R>, EvalError>>` in chunk order, then reduces
/// strictly in that order: successes concatenate in chunk (hence source)
/// order and the first `Err` **by chunk index** wins regardless of which
/// worker finished first — so a fast late chunk can never race ahead of an
/// earlier chunk's diagnostic (mirrors
/// `purrdf_rdf::native_codecs::text_parse::parse_lines_parallel_with_chunk_size`'s
/// phase 2 reduce). Within a chunk, items are folded in source order, so the
/// overall output is exactly source order.
///
/// Generic over the returned element type `R` (not just [`Solution`]): a
/// minting caller (e.g. `eval_extend`, `eval_group`'s per-group compute) can
/// push [`MintedRow`]s instead, since the worker's forked child (and its
/// scratch) is gone by the time the caller can re-intern against the parent.
///
/// Each chunk's state is additionally **harvested** once its items have all been folded:
/// `harvest` runs on that chunk's state, on the worker that owns it, and the results
/// come back beside the rows in chunk-index order.
///
/// # Why a fork-per-chunk primitive harvests at all
///
/// A forked [`crate::eval::EvalCtx`] child is not purely scratch. Most of what it
/// accumulates is genuinely private and dies with it, but some of it is a fact ABOUT the
/// evaluation that the parent owes its caller — a relation's attestation
/// ([`crate::witness::RelationWitness`]) is the motivating one. Before this, the only
/// way out of a chunk was the `Vec<R>` of rows, so such a fact had two possible fates:
/// silently lost, or carried in a shared lock taken once per row. A per-chunk harvest is
/// neither — it is read once per chunk, on the worker that owns the state, with no
/// synchronization at all.
///
/// The harvests come back in **chunk-index order**, the same order the rows reduce in.
/// A caller folding a commutative, associative accumulator (which
/// [`crate::witness::RelationWitness::merge`] is, deliberately) does not depend on that
/// order; one that is not commutative must, and gets it.
///
/// A chunk that short-circuits on an `Err` is NOT harvested: its state is dropped with
/// the error. That is the honest outcome, because the reduce below discards that chunk's
/// rows too — an evaluation that failed has no partial evidence to report, only a
/// diagnostic.
///
/// A caller with nothing to harvest passes `|_| ()` and ignores the second half of the
/// pair; the harvest is a parameter rather than a second primitive so there is exactly
/// ONE implementation of the chunking, the per-chunk `init`, the short-circuit and the
/// chunk-index-ordered reduce.
///
/// The harvests come back in a [`purrdf_core::SmallVec`] holding one inline, not a `Vec`, and that
/// is a measured choice rather than a stylistic one. Below the parallel threshold
/// there is exactly one chunk and therefore exactly one harvest, and that is the
/// common case: a per-focus-node SHACL query evaluates its `FILTER`s over a handful of
/// rows, once per focus node. A `Vec` of one element is a heap allocation per call
/// whose whole content is one (almost always empty) witness — one more allocation on
/// a path whose per-focus-node allocation count is pinned exactly by the shapes
/// crate's test suite, which is how it was found.
pub(crate) fn par_chunk_try_map_init<T, S, R, H>(
    sequential: bool,
    items: &[T],
    init: impl Fn() -> S + Sync,
    push: impl Fn(&mut S, &mut Vec<R>, &T) -> Result<(), EvalError> + Sync,
    harvest: impl Fn(&mut S) -> H + Sync,
) -> Result<(Vec<R>, purrdf_core::SmallVec<[H; 1]>), EvalError>
where
    T: Sync,
    R: Send,
    H: Send,
{
    par_chunk_try_map_init_fallible(sequential, items, || Ok(init()), push, harvest)
}

/// Worker-owned row buffers in source order, without a second full output bag.
#[derive(Debug)]
pub(crate) struct OrderedRows<R> {
    chunks: purrdf_core::SmallVec<[Vec<R>; 1]>,
    len: usize,
}

impl<R> OrderedRows<R> {
    /// Keep a sequential worker's allocation in the inline chunk slot.
    fn single(rows: Vec<R>) -> Self {
        Self {
            len: rows.len(),
            chunks: purrdf_core::smallvec![rows],
        }
    }

    /// The checked number of rows across all original worker buffers.
    pub(crate) const fn len(&self) -> usize {
        self.len
    }
}

/// Consumes original worker buffers while retaining their checked total length.
pub(crate) struct OrderedRowIter<R> {
    rows: core::iter::Flatten<<purrdf_core::SmallVec<[Vec<R>; 1]> as IntoIterator>::IntoIter>,
    remaining: usize,
}

impl<R> Iterator for OrderedRowIter<R> {
    type Item = R;

    /// Yield the next source row and reduce the exact remaining count.
    fn next(&mut self) -> Option<R> {
        let row = self.rows.next()?;
        self.remaining -= 1;
        Some(row)
    }

    /// Report the same checked remaining count as both bounds.
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl<R> ExactSizeIterator for OrderedRowIter<R> {}

impl<R> IntoIterator for OrderedRows<R> {
    type Item = R;
    type IntoIter = OrderedRowIter<R>;

    /// Consume original buffers in worker order without joining their storage.
    fn into_iter(self) -> Self::IntoIter {
        OrderedRowIter {
            rows: self.chunks.into_iter().flatten(),
            remaining: self.len,
        }
    }
}

/// Select the first operational error before checked sizing or output admission.
fn ordered_chunks<R, H>(
    mut chunks: Vec<Result<(Vec<R>, H), EvalError>>,
) -> Result<(OrderedRows<R>, purrdf_core::SmallVec<[H; 1]>), EvalError> {
    check_chunk_errors(&mut chunks)?;
    let len = checked_row_count(chunks.iter().map(|chunk| {
        chunk
            .as_ref()
            .expect("worker errors already selected")
            .0
            .len()
    }))?;
    let mut rows = OrderedRows {
        chunks: purrdf_core::SmallVec::new(),
        len,
    };
    rows.chunks
        .try_reserve_exact(chunks.len())
        .map_err(|_| EvalError::AllocationFailed {
            construct: "parallel solutions",
        })?;
    let mut harvests = purrdf_core::SmallVec::with_capacity(chunks.len());
    for chunk_result in chunks {
        let (chunk, harvested) = chunk_result?;
        rows.chunks.push(chunk);
        harvests.push(harvested);
    }
    Ok((rows, harvests))
}

/// Return the first worker error before sizing or admitting output storage.
fn check_chunk_errors<R, H>(
    chunks: &mut Vec<Result<(Vec<R>, H), EvalError>>,
) -> Result<(), EvalError> {
    if let Some(index) = chunks.iter().position(Result::is_err) {
        let Err(error) = chunks.swap_remove(index) else {
            unreachable!("the first error was just selected");
        };
        return Err(error);
    }
    Ok(())
}

/// Flat callers retain their original fallible concatenation and allocation shape.
fn concatenate_chunks<R, H>(
    mut chunks: Vec<Result<(Vec<R>, H), EvalError>>,
) -> Result<(Vec<R>, purrdf_core::SmallVec<[H; 1]>), EvalError> {
    check_chunk_errors(&mut chunks)?;
    let mut out = reserve_concatenated_rows(
        Vec::new(),
        chunks.iter().map(|chunk| {
            let Ok((rows, _)) = chunk else {
                unreachable!("operational errors returned before output allocation");
            };
            rows.len()
        }),
    )?;
    let mut harvests = purrdf_core::SmallVec::with_capacity(chunks.len());
    for chunk_result in chunks {
        let (rows, harvested) = chunk_result?;
        out.extend(rows);
        harvests.push(harvested);
    }
    Ok((out, harvests))
}

/// A scheduler's output ownership, chosen before running the shared workers.
pub(crate) trait WorkerRows<R>: Sized {
    /// Retain a sequential worker's rows in this adapter's ownership form.
    fn single(rows: Vec<R>) -> Self;

    /// Select worker errors, then retain successful outputs in source order.
    fn from_chunks<H>(
        chunks: Vec<Result<(Vec<R>, H), EvalError>>,
    ) -> Result<(Self, purrdf_core::SmallVec<[H; 1]>), EvalError>;
}

impl<R> WorkerRows<R> for Vec<R> {
    /// Keep the worker's already-flat allocation.
    fn single(rows: Self) -> Self {
        rows
    }

    /// Use the existing fallible concatenation for flat-output callers.
    fn from_chunks<H>(
        chunks: Vec<Result<(Self, H), EvalError>>,
    ) -> Result<(Self, purrdf_core::SmallVec<[H; 1]>), EvalError> {
        concatenate_chunks(chunks)
    }
}

impl<R> WorkerRows<R> for OrderedRows<R> {
    /// Place the original worker allocation in the inline descriptor slot.
    fn single(rows: Vec<R>) -> Self {
        Self::single(rows)
    }

    /// Retain successful original buffers and their checked total length.
    fn from_chunks<H>(
        chunks: Vec<Result<(Vec<R>, H), EvalError>>,
    ) -> Result<(Self, purrdf_core::SmallVec<[H; 1]>), EvalError> {
        ordered_chunks(chunks)
    }
}

/// Reserve the joined output using actual chunk lengths, reusing a typed buffer
/// when it already has enough capacity. Its old contents are cleared only after
/// checked sizing and successful reservation. Overflow, an unrepresentable layout
/// or an allocator refusal returns a typed failure.
pub(crate) fn reserve_concatenated_rows<R>(
    mut out: Vec<R>,
    lengths: impl IntoIterator<Item = usize>,
) -> Result<Vec<R>, EvalError> {
    let total = checked_row_count(lengths)?;
    out.try_reserve_exact(total.saturating_sub(out.len()))
        .map_err(|_| EvalError::AllocationFailed {
            construct: "parallel solutions",
        })?;
    out.clear();
    Ok(out)
}

/// Sum worker cardinalities, returning typed overflow before any reservation.
fn checked_row_count(lengths: impl IntoIterator<Item = usize>) -> Result<usize, EvalError> {
    lengths.into_iter().try_fold(0_usize, |total, len| {
        total.checked_add(len).ok_or(EvalError::AllocationFailed {
            construct: "parallel solutions",
        })
    })
}

/// [`par_blocks_try_map_owned`] under a caller's fuel or scratch ceiling,
/// [`par_chunk_try_map_init`] otherwise. Cancellation and unlimited metering keep the
/// chunked fork; their checkpoints and ordered ledgers still observe each item.
#[cfg(test)]
pub(crate) fn par_loop_try_map_init<T, S, R, H>(
    bounded: bool,
    sequential: bool,
    items: &[T],
    init: impl Fn() -> S + Sync,
    push: impl Fn(&mut S, &mut Vec<R>, &T) -> Result<(), EvalError> + Sync,
    harvest: impl Fn(&mut S) -> H + Sync,
) -> Result<(Vec<R>, purrdf_core::SmallVec<[H; 1]>), EvalError>
where
    T: Sync,
    R: Send,
    H: Send,
{
    par_loop_try_map_init_fallible(bounded, sequential, items, || Ok(init()), push, harvest)
}

/// One block's outcome in [`par_blocks_try_map_owned`], once a worker has run it.
type BlockSlot<R, H> = std::sync::Mutex<Option<Result<(Vec<R>, H), EvalError>>>;

/// Blocks per worker [`par_blocks_try_map_owned`] cuts its items into.
const ORDERED_BLOCKS_PER_THREAD: usize = 64;

/// Enough items to amortize a block's context, program links and harvest. Workers still
/// settle and check shared headroom at every item; this does not delay bounded stopping.
const ORDERED_MIN_BLOCK_LEN: usize = 64;

/// The reducing sibling of [`par_chunk_try_map_init`]: rather than flattening
/// every chunk's pushed items into one `Vec<R>`, each chunk folds down to
/// exactly ONE accumulator `S` (`init` once per chunk, `step` once per item),
/// and the per-chunk accumulators are then **reduced left-to-right, strictly
/// in chunk-index order**, via `combine` — never reassociated, never merged
/// out of order. That fixed order is what makes this primitive safe for a
/// NON-commutative fold (string concatenation, "first value wins", a running
/// extreme under a non-total order).
///
/// # The law
///
/// Order is all this primitive preserves; association is the accumulator's
/// business. The result is byte-identical to a plain sequential
/// `init(); for item in items { step(&mut s, item); }` fold over the same
/// `items` in source order EXACTLY when the accumulator satisfies
/// `combine(fold(A), fold(B)) == fold(A ++ B)` for adjacent runs `A`, `B` —
/// true for a count, a list join, a first-wins sample, a running extreme, and
/// exact (`BigInt`, overflow-free decimal) addition, and FALSE for a combine
/// that adds two rounded partial sums: over `xsd:double`, `(a+b)+(c+d)` is not
/// the value of any left-to-right chain in general. `SUM`/`AVG`
/// (`crate::modifier::fold_numeric`) therefore do not fold through a partial-
/// sum combine: their chunk state (`crate::modifier`'s `NumericSummary`)
/// satisfies the law by construction — it merges only exact partials whose
/// merge provably equals the chain, and hands every row from the first
/// `float`/`double` operand on to an in-order replay — so the parallel and
/// sequential `SUM`/`AVG` agree bit for bit. See
/// `crate::agg_fn::AlgebraicClass`'s module docs, whose `combine`-in-chunk-order
/// contract this primitive is the evaluator-side counterpart of; a registered
/// custom aggregate whose `combine` breaks the law gets a chunk-dependent
/// answer, which is why the chunk plan below is a pure function of
/// `items.len()`.
///
/// Used by `modifier::eval_aggregate`/`eval_custom_aggregate` to fold ONE
/// `GROUP BY` group's (already-evaluated, already-`DISTINCT`-deduped) values
/// in parallel when the group itself is large — the fork [`par_chunk_try_map_init`]
/// drives in `modifier::eval_group` parallelizes ACROSS groups; this
/// primitive parallelizes WITHIN one group's fold, the case a single huge
/// group (one `GROUP BY` key, millions of rows) never benefits from the
/// across-groups fork at all. Deliberately given NO [`crate::eval::EvalCtx`]
/// access: every item this primitive folds is already a plain, dataset-
/// independent value (a [`crate::scratch::SolutionTerm`] minted by the
/// UNCHANGED sequential row-evaluation loop that runs before chunking even
/// begins), so `step`/`combine` here touch no governor, no scratch interner,
/// no `EXISTS` re-entrancy — none of [`par_chunk_try_map_init`]'s fork-per-
/// chunk `EvalCtx` machinery is needed, because nothing here evaluates an
/// expression or charges a fuel point. That is also why charging stays
/// byte-identical between the sequential and chunked fold: every charge this
/// aggregate's row loop makes happens in that unchanged pre-chunking pass,
/// never in here.
///
/// Internally gated on [`should_parallelize`], mirroring [`par_chunk_try_map_init`]
/// exactly: at or below [`PARALLEL_MIN_ROWS`], `init` runs once and every item
/// folds directly into that one state (`combine` is never called) — bit-
/// identical to a hand-written sequential loop; above it, a fixed chunk plan over
/// `items` folds each chunk independently and the results are reduced in chunk order.
/// `items.is_empty()` is `init()`'s state with no `step` at all, exactly the
/// same empty-group answer either branch gives.
///
/// The chunk size is [`aggregate_chunk_size_for`], NOT [`chunk_size_for`] — see the
/// former's doc comment for why this one primitive needs a chunk plan that is a pure
/// function of `items.len()` rather than of the live host's thread count.
pub(crate) fn par_chunk_reduce_init<T, S>(
    sequential: bool,
    items: &[T],
    init: impl Fn() -> Result<S, EvalError> + Sync,
    step: impl Fn(&mut S, &T) -> Result<(), EvalError> + Sync,
    combine: impl Fn(&mut S, S) -> Result<(), EvalError>,
) -> Result<S, EvalError>
where
    T: Sync,
    S: Send,
{
    par_chunk_reduce_init_admitted(
        sequential,
        items,
        &crate::WorkspaceCapability::resident(),
        init,
        step,
        combine,
    )
}

/// The same indexed fold with execution-owned native chunk collection.
/// The chunk results' array is admitted before the pool writes it, is allocated fallibly
/// with the pool's slots, and remains owned through ordered reduction, including the first
/// chunk-index error.
pub(crate) fn par_chunk_reduce_init_admitted<T, S>(
    sequential: bool,
    items: &[T],
    workspace: &crate::WorkspaceCapability,
    init: impl Fn() -> Result<S, EvalError> + Sync,
    step: impl Fn(&mut S, &T) -> Result<(), EvalError> + Sync,
    combine: impl Fn(&mut S, S) -> Result<(), EvalError>,
) -> Result<S, EvalError>
where
    T: Sync,
    S: Send,
{
    let run_sequentially = || {
        let mut state = init()?;
        for item in items {
            step(&mut state, item)?;
        }
        Ok(state)
    };
    if !should_parallelize(sequential, items.len()) {
        return run_sequentially();
    }

    let size = aggregate_chunk_size_for(items.len());
    // The pool's peak allocation for the collection: its per-chunk slots and the result
    // vector, live together while the chunks run.
    let footprint = purrdf_par::try_map_chunks_footprint::<Result<S, EvalError>>(items.len(), size)
        .ok_or(EvalError::WorkspaceBoundOverflow)?;
    // Declared before the array/iterator so their complete payload dies first.
    let _collection = workspace
        .charge(u64::try_from(footprint).map_err(|_| EvalError::WorkspaceBoundOverflow)?)?;
    let per_chunk: Vec<Result<S, EvalError>> =
        purrdf_par::try_map_chunks(items, size, |_, chunk| {
            let mut state = init()?;
            for item in chunk {
                step(&mut state, item)?;
            }
            Ok(state)
        })
        .map_err(|_| EvalError::AllocationFailed {
            construct: "aggregate chunk collection",
        })?;

    // Reduce strictly in chunk-index order: the first `Err` **by chunk index**
    // wins (via `?` on the sequential `for` below), regardless of which worker
    // finished first — mirrors `par_chunk_try_map_init`'s reduce exactly.
    let mut iter = per_chunk.into_iter();
    let mut acc = match iter.next() {
        Some(first) => first?,
        None => init()?,
    };
    for chunk_result in iter {
        combine(&mut acc, chunk_result?)?;
    }
    Ok(acc)
}

/// An order-stable, internally-gated parallel filter-clone: keep every item of
/// `items` for which `keep` returns `true`, cloning it into the output in
/// source order. Sequential at/below [`PARALLEL_MIN_ROWS`] (a plain retain);
/// above it, a fixed chunk plan whose per-chunk results are concatenated in chunk order,
/// which preserves source order exactly like the sequential path. Used by `MINUS`, whose predicate is a pure read-only
/// compatibility check.
pub(crate) fn par_retain<T, F>(sequential: bool, items: &[T], keep: F) -> Vec<T>
where
    T: Clone + Sync + Send,
    F: Fn(&T) -> bool + Sync + Send,
{
    if !should_parallelize(sequential, items.len()) {
        return items.iter().filter(|item| keep(item)).cloned().collect();
    }

    purrdf_par::map_chunks(items, chunk_size_for(items.len()), |_, chunk| {
        chunk
            .iter()
            .filter(|item| keep(item))
            .cloned()
            .collect::<Vec<T>>()
    })
    .into_iter()
    .flatten()
    .collect()
}

/// One cell of a minting node's output row, materialized to a form that
/// survives the forked child (and its scratch) being dropped.
///
/// A forked child's scratch **extends** the parent's as it is at fork time (see
/// [`crate::eval::EvalCtx::fork_for_worker`]), so a [`crate::scratch::SolutionTerm::Computed`]
/// id already carries meaning independent of *which* scratch resolves it, as
/// long as that id was minted before the fork: `base` (the parent's
/// [`ScratchInterner::computed_count`] at fork time) is the dividing line.
///
/// - `sid < base` — already a valid PARENT id (the child reads it in the
///   parent's arena); pass it through unchanged as [`PortableTerm::Parent`].
/// - `sid >= base` — a term the CHILD freshly minted after the fork; the
///   parent has never seen it, so it is captured as its dataset-independent
///   [`TermValue`] ([`PortableTerm::Fresh`]) while the child (and its scratch)
///   is still alive, for the caller to re-intern against the parent later.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum PortableTerm<I = TermId> {
    /// A term already valid in the parent's id space: an `Existing` dataset
    /// term, or a `Computed` id minted before the fork.
    Parent(SolutionTerm<I>),
    /// A value the child minted after the fork; not yet interned anywhere but
    /// the child's own (about-to-be-dropped) scratch.
    Fresh(TermValue),
}

/// Materialize one output `row` produced against a forked child's `local`
/// scratch into a portable form, while `local` is still alive. `base` is the
/// parent's [`ScratchInterner::computed_count`] captured **at fork time** —
/// see [`PortableTerm`] for the id rule this relies on.
pub(crate) fn portable_row<I: ViewTermId>(
    local: &ScratchInterner,
    base: usize,
    row: &Solution<I>,
) -> Vec<Option<PortableTerm<I>>> {
    row.iter()
        .map(|cell| match cell {
            None => None,
            Some(SolutionTerm::Computed(sid)) if sid.index() >= base => {
                Some(PortableTerm::Fresh(local.computed_value(*sid).clone()))
            }
            Some(term) => Some(PortableTerm::Parent(*term)),
        })
        .collect()
}

/// Re-intern a [`portable_row`] output back into the `main` (parent) scratch:
/// a [`PortableTerm::Parent`] cell passes through unchanged (already valid in
/// `main`'s id space); a [`PortableTerm::Fresh`] cell is interned against
/// `main`/`dataset`, deduplicating against anything `main` (or an
/// earlier-reinterned sibling row, when the caller processes rows in source
/// order as required) already holds.
///
/// Callers MUST invoke this once per row **in source-index order** across all
/// workers — that ordering, not anything in this function, is what makes two
/// workers minting the same fresh value converge on the same parent id
/// deterministically (whichever reinterns first wins the id; the same value
/// reinterned again is deduplicated against it, not re-minted).
pub(crate) fn reintern_portable_row<D: DatasetView>(
    main: &mut ScratchInterner,
    dataset: &D,
    prow: Vec<Option<PortableTerm<D::Id>>>,
) -> Result<Solution<D::Id>, EvalError> {
    prow.into_iter()
        .map(|cell| match cell {
            None => Ok(None),
            Some(PortableTerm::Parent(term)) => Ok(Some(term)),
            // The child's own scratch already put this value through the same
            // gate to mint the id being re-interned, and the verdict is a pure
            // function of the value, so this call cannot refuse what the child
            // accepted. Propagating the `Option` rather than asserting keeps the
            // cell shape honest if that ever stops being true.
            Some(PortableTerm::Fresh(value)) => main
                .try_intern_checked(dataset, value)
                .map_err(EvalError::source_read),
        })
        .collect()
}

/// One row escaping a minting fork-join worker (a `UNION` branch, a GROUP BY
/// group, a `BIND`): either already valid in the PARENT id space, or one that
/// must be re-interned via a [`portable_row`] captured while the minting
/// child's scratch is still alive.
///
/// This is the "no-mint fast path": a `Computed(sid)` cell with `sid < base`
/// is already a valid parent id (the child reads it in the arena the
/// parent lent — see [`PortableTerm`]'s doc comment for the exact rule), so
/// a row none of whose cells is a POST-fork mint needs no remap at all — the
/// [`portable_row`]/[`reintern_portable_row`] round trip would be a correct
/// no-op that still pays a per-cell match and a `Vec<Option<PortableTerm>>`
/// allocation. This matters most for a UNION branch that is pure BGP (mints
/// nothing) or a `MIN`/`MAX`/`SAMPLE` group (whose result is an existing bound
/// value passed through) — `BIND`/most aggregates mint a genuinely new value
/// and always take the `Portable` arm, exactly as before this fast path.
pub(crate) struct MintedRow<I = TermId> {
    cells: MintedCells<I>,
    evidence: crate::evidence_exec::RowEvidence,
}

enum MintedCells<I = TermId> {
    /// No cell of this row is a post-fork mint — pass it through untouched.
    Direct(Solution<I>),
    /// At least one cell was freshly minted by the child after the fork;
    /// captured in portable form for [`reintern_minted_row`] to re-intern.
    Portable(Vec<Option<PortableTerm<I>>>),
}

/// Classify one worker-produced `row` into a [`MintedRow`]: `Direct` iff no
/// cell is a `Computed(sid)` with `sid >= base` (a post-fork mint), else
/// `Portable` (materialized against `local` — the minting child's scratch —
/// while it is still alive). See [`MintedRow`] for the reasoning.
pub(crate) fn minted_row<I: ViewTermId>(
    local: &ScratchInterner,
    base: usize,
    row: crate::solution::RetainedRow<I>,
) -> Result<MintedRow<I>, EvalError> {
    let (row, evidence) = row.into_resident_parts().map_err(|_| {
        EvalError::WorkspaceUnpriced("forked worker cell transport requires resident cells")
    })?;
    let has_fresh_mint = row
        .iter()
        .any(|cell| matches!(cell, Some(SolutionTerm::Computed(sid)) if sid.index() >= base));
    let cells = if has_fresh_mint {
        MintedCells::Portable(portable_row(local, base, &row))
    } else {
        MintedCells::Direct(row)
    };
    Ok(MintedRow { cells, evidence })
}

/// Re-intern one [`MintedRow`] back into the parent (`main`) scratch: a
/// `Direct` row passes through unchanged; a `Portable` row goes through
/// [`reintern_portable_row`]. Callers MUST invoke this once per row in
/// source-index order across all workers — see [`reintern_portable_row`]'s doc
/// comment for why that ordering (not anything in this function) is what makes
/// the result deterministic.
pub(crate) fn reintern_minted_row<D: DatasetView>(
    main: &mut ScratchInterner,
    dataset: &D,
    row: MintedRow<D::Id>,
    workspace: &crate::WorkspaceCapability,
) -> Result<crate::solution::RetainedRow<D::Id>, EvalError> {
    let cells = match row.cells {
        MintedCells::Direct(solution) => solution,
        MintedCells::Portable(prow) => reintern_portable_row(main, dataset, prow)?,
    };
    crate::solution::RetainedRow::from_resident(cells).with_evidence(row.evidence, workspace)
}

#[cfg(test)]
mod tests {
    use super::*;
    use purrdf_core::RdfDatasetBuilder;
    use purrdf_sparql_algebra::Child;
    use purrdf_sparql_algebra::{
        ArithmeticOperator, Literal, NamedNode, PurrdfCall, PurrdfFn, TriplePattern,
    };

    // ---- chunk geometry ------------------------------------------------------

    #[test]
    fn chunk_len_aims_for_four_chunks_per_thread_above_the_floor() {
        assert_eq!(chunk_len_for_threads(4_096, 8, 16), 128);
        assert_eq!(chunk_len_for_threads(4_096, 8, 1_024), 1_024);
        assert_eq!(chunk_len_for_threads(0, 8, 16), 16);
        // No worker count is read as one worker, never as a division by zero.
        assert_eq!(chunk_len_for_threads(400, 0, 1), 100);
        assert_eq!(
            chunk_len_for_threads(400, 0, 1),
            chunk_len_for_threads(400, 1, 1)
        );
    }

    // ---- should_parallelize -------------------------------------------------

    #[test]
    fn should_parallelize_boundary() {
        assert!(!should_parallelize(false, PARALLEL_MIN_ROWS));
        assert!(should_parallelize(false, PARALLEL_MIN_ROWS + 1));
    }

    #[test]
    fn should_parallelize_force_seam() {
        {
            let _guard = force_parallel_for_test(true);
            assert!(should_parallelize(false, 0));
        }
        {
            let _guard = force_parallel_for_test(false);
            assert!(!should_parallelize(false, usize::MAX));
        }
        // Guard dropped: back to the real threshold.
        assert!(!should_parallelize(false, 1));
    }

    /// The evaluation's own sequential decision outranks the test override: an operation
    /// that must stay sequential (a fallible lazy view) stays sequential however the
    /// thread is driven.
    #[test]
    fn a_sequential_evaluation_overrides_forced_parallelism() {
        let _parallel = force_parallel_for_test(true);
        assert!(
            should_parallelize(false, 0),
            "test seam forces parallel first"
        );
        assert!(
            !should_parallelize(true, usize::MAX),
            "operation completeness takes precedence over every fork gate"
        );
        assert!(
            should_parallelize(false, 0),
            "another evaluation on the same thread keeps the test override"
        );
    }

    /// `force_parallel_for_test(false)` reaches the evaluation context's decision, so one
    /// guard drives a whole evaluation — the `UNION` fork included — onto its sequential
    /// implementation.
    #[test]
    fn forcing_sequential_for_test_reaches_the_evaluation_context() {
        let ds = RdfDatasetBuilder::new()
            .freeze()
            .expect("an empty dataset freezes");
        let ctx = crate::eval::EvalCtx::new(&ds);
        assert!(!ctx.sequential_operation_required());
        {
            let _guard = force_parallel_for_test(false);
            assert!(ctx.sequential_operation_required());
        }
        assert!(!ctx.sequential_operation_required());
        let mut forced = crate::eval::EvalCtx::new(&ds);
        forced.options.force_sequential = true;
        assert!(forced.sequential_operation_required());
    }

    // ---- is_parallel_safe ----------------------------------------------------

    /// No caller-injected table of either kind — every registry the canonical
    /// `EMPTY` value, exactly what [`crate::eval::EvalCtx::new`] carries before any
    /// `with_*` setter runs.
    const NONE: SafetyRegistries<'static> = SafetyRegistries {
        functions: &UserFunctionRegistry::EMPTY,
        relations: &PropertyFunctionRegistry::EMPTY,
        aggregates: &AggregateRegistry::EMPTY,
    };

    /// Only a function table configured.
    fn fns(registry: &UserFunctionRegistry) -> SafetyRegistries<'_> {
        SafetyRegistries {
            functions: registry,
            relations: NONE.relations,
            aggregates: NONE.aggregates,
        }
    }

    /// Only a relation table configured.
    fn relations<'a>(registry: &'a PropertyFunctionRegistry<'a>) -> SafetyRegistries<'a> {
        SafetyRegistries {
            functions: NONE.functions,
            relations: registry,
            aggregates: NONE.aggregates,
        }
    }

    fn call(f: Function, args: Vec<Expression>) -> Expression {
        Expression::FunctionCall(f, args.into())
    }

    #[test]
    fn plain_arithmetic_and_regex_are_safe() {
        let arith = Expression::arithmetic(
            Expression::Literal(Literal::new_simple("1")),
            ArithmeticOperator::Add,
            Expression::Literal(Literal::new_simple("2")),
        );
        assert!(is_parallel_safe(&arith, NONE));

        let regex = call(
            Function::Regex,
            vec![
                Expression::Variable(purrdf_sparql_algebra::Variable::new("x")),
                Expression::Literal(Literal::new_simple("^a")),
            ],
        );
        assert!(is_parallel_safe(&regex, NONE));
    }

    #[test]
    fn rand_uuid_struuid_bnode_are_unsafe() {
        assert!(!is_parallel_safe(&call(Function::Rand, vec![]), NONE));
        assert!(!is_parallel_safe(&call(Function::Uuid, vec![]), NONE));
        assert!(!is_parallel_safe(&call(Function::StrUuid, vec![]), NONE));
        assert!(!is_parallel_safe(&call(Function::BNode, vec![]), NONE));
        assert!(!is_parallel_safe(
            &call(
                Function::BNode,
                vec![Expression::Variable(purrdf_sparql_algebra::Variable::new(
                    "x"
                ))]
            ),
            NONE
        ));
    }

    #[test]
    fn list_constructors_are_unsafe_readers_are_safe() {
        let mk = |kind: PurrdfFn, iri: &str| {
            call(
                Function::Purrdf(PurrdfCall {
                    fn_kind: kind,
                    iri: iri.to_owned(),
                }),
                vec![],
            )
        };
        assert!(!is_parallel_safe(
            &mk(PurrdfFn::ListSlice, "http://ex/listSlice"),
            NONE
        ));
        assert!(!is_parallel_safe(
            &mk(PurrdfFn::ListConcat, "http://ex/listConcat"),
            NONE
        ));
        assert!(is_parallel_safe(
            &mk(PurrdfFn::ListLength, "http://ex/listLength"),
            NONE
        ));
        assert!(is_parallel_safe(
            &mk(PurrdfFn::HeldIn, "http://ex/heldIn"),
            NONE
        ));
    }

    #[test]
    fn unsafe_nested_in_if_coalesce_and_function_args_is_detected() {
        let cond = Expression::Bound(purrdf_sparql_algebra::Variable::new("x"));
        let rand = call(Function::Rand, vec![]);
        let safe = Expression::Literal(Literal::new_simple("ok"));

        let in_if = Expression::If(
            Child::new(cond),
            Child::new(safe.clone()),
            Child::new(rand.clone()),
        );
        assert!(!is_parallel_safe(&in_if, NONE));

        let in_coalesce = Expression::Coalesce(vec![safe.clone(), rand.clone()].into());
        assert!(!is_parallel_safe(&in_coalesce, NONE));

        let in_fn_args = call(Function::Concat, vec![safe, rand]);
        assert!(!is_parallel_safe(&in_fn_args, NONE));
    }

    #[test]
    fn unsafe_inside_nested_exists_filter_is_detected() {
        let vp = |n: &str| {
            purrdf_sparql_algebra::TermPattern::Variable(purrdf_sparql_algebra::Variable::new(n))
        };
        let pred = |iri: &str| {
            purrdf_sparql_algebra::NamedNodePattern::NamedNode(NamedNode::new_unchecked(iri))
        };
        let inner_bgp = GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: vp("s"),
                predicate: pred("http://ex/p"),
                object: vp("o"),
            }],
        };
        let filtered_inner = GraphPattern::Filter {
            expr: call(Function::Rand, vec![]),
            inner: Child::new(inner_bgp),
        };
        let exists = Expression::Exists(Child::new(filtered_inner));
        assert!(!is_parallel_safe(&exists, NONE));

        // Sanity: the same shape without RAND() is safe.
        let inner_bgp2 = GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: vp("s"),
                predicate: pred("http://ex/p"),
                object: vp("o"),
            }],
        };
        let safe_exists = Expression::Exists(Child::new(inner_bgp2));
        assert!(is_parallel_safe(&safe_exists, NONE));
    }

    // ---- is_parallel_safe: Function::Custom / UserFunctionRegistry ----------

    const CUSTOM_NATIVE_IRI: &str = "http://example.org/ns#customNative";
    const CUSTOM_SPARQL_IRI: &str = "http://example.org/ns#customSparql";
    const CUSTOM_UNKNOWN_IRI: &str = "http://example.org/ns#customUnknown";

    fn custom_call(iri: &str) -> Expression {
        call(Function::Custom(NamedNode::new_unchecked(iri)), Vec::new())
    }

    fn trivial_native_body() -> crate::user_fn::NativeFnBody {
        std::sync::Arc::new(|_args: &[&TermValue]| {
            Ok(Some(TermValue::typed_literal(
                "1",
                "http://www.w3.org/2001/XMLSchema#integer",
            )))
        })
    }

    fn trivial_sparql_function() -> crate::user_fn::UserFunction {
        crate::user_fn::UserFunction {
            params: Vec::new(),
            required: 0,
            body: std::sync::Arc::from("SELECT (1 AS ?result) WHERE {}"),
            kind: crate::user_fn::UserFnBody::Select,
            return_constraint: crate::user_fn::TypeConstraint::default(),
        }
    }

    #[test]
    fn native_stable_custom_is_parallel_safe() {
        let mut reg = UserFunctionRegistry::default();
        reg.register_native(
            CUSTOM_NATIVE_IRI,
            crate::user_fn::Arity::Exact(0),
            Volatility::Stable,
            trivial_native_body(),
        );
        assert!(is_parallel_safe(&custom_call(CUSTOM_NATIVE_IRI), fns(&reg)));
    }

    #[test]
    fn native_volatile_custom_is_parallel_unsafe() {
        let mut reg = UserFunctionRegistry::default();
        reg.register_native(
            CUSTOM_NATIVE_IRI,
            crate::user_fn::Arity::Exact(0),
            Volatility::Volatile,
            trivial_native_body(),
        );
        assert!(!is_parallel_safe(
            &custom_call(CUSTOM_NATIVE_IRI),
            fns(&reg)
        ));
    }

    #[test]
    fn sparql_bodied_custom_is_parallel_unsafe() {
        let mut reg = UserFunctionRegistry::default();
        reg.insert(CUSTOM_SPARQL_IRI, trivial_sparql_function());
        assert!(!is_parallel_safe(
            &custom_call(CUSTOM_SPARQL_IRI),
            fns(&reg)
        ));
    }

    #[test]
    fn unknown_custom_without_registry_stays_safe() {
        assert!(is_parallel_safe(&custom_call(CUSTOM_UNKNOWN_IRI), NONE));

        let reg = UserFunctionRegistry::default();
        assert!(is_parallel_safe(
            &custom_call(CUSTOM_UNKNOWN_IRI),
            fns(&reg)
        ));
    }

    // ---- is_parallel_safe_pattern: property functions ----------------------

    const RELATION_IRI: &str = "http://example.org/ns#split";

    /// A one-subject/one-object property-function call node.
    fn property_function_call() -> GraphPattern {
        GraphPattern::PropertyFunction(purrdf_sparql_algebra::PropertyFunctionCall {
            iri: RELATION_IRI.to_owned(),
            subject_args: vec![purrdf_sparql_algebra::TermPattern::Variable(
                purrdf_sparql_algebra::Variable::new("s"),
            )],
            object_args: vec![purrdf_sparql_algebra::TermPattern::Variable(
                purrdf_sparql_algebra::Variable::new("o"),
            )],
        })
    }

    /// A relation whose declared volatility is `volatility`, with no rows.
    #[derive(Debug)]
    struct DeclaredRelation {
        volatility: Volatility,
        modes: [purrdf_core::binding_pattern::BindingPattern; 1],
    }

    impl DeclaredRelation {
        fn new(volatility: Volatility) -> Self {
            Self {
                volatility,
                modes: [crate::property_fn::PfArity::new(1, 1).all_free_mode()],
            }
        }
    }

    impl crate::property_fn::PropertyFunction for DeclaredRelation {
        fn volatility(&self) -> Volatility {
            self.volatility
        }

        fn arity(&self) -> crate::property_fn::PfArity {
            crate::property_fn::PfArity::new(1, 1)
        }

        fn modes(&self) -> &[purrdf_core::binding_pattern::BindingPattern] {
            &self.modes
        }

        fn rows_per_invocation(&self, _mode: purrdf_core::binding_pattern::BindingPattern) -> u64 {
            0
        }

        fn open<'cursor>(
            &self,
            _args: &crate::property_fn::PfArgs<'_>,
            _ceiling: Option<u64>,
        ) -> Result<Box<dyn crate::property_fn::PfCursor + 'cursor>, EvalError>
        where
            Self: 'cursor,
        {
            Err(EvalError::function("not invoked by the safety gate"))
        }
    }

    fn registry_with(volatility: Volatility) -> PropertyFunctionRegistry<'static> {
        let mut registry = PropertyFunctionRegistry::new();
        registry.register(
            RELATION_IRI,
            std::sync::Arc::new(DeclaredRelation::new(volatility)),
        );
        registry
    }

    #[test]
    fn stable_property_function_is_parallel_safe() {
        let registry = registry_with(Volatility::Stable);
        assert!(is_parallel_safe_pattern(
            &property_function_call(),
            relations(&registry)
        ));
    }

    #[test]
    fn volatile_property_function_is_parallel_unsafe() {
        let registry = registry_with(Volatility::Volatile);
        assert!(!is_parallel_safe_pattern(
            &property_function_call(),
            relations(&registry)
        ));
    }

    #[test]
    fn property_function_without_a_registry_is_parallel_unsafe() {
        // Both absences: no registry at all, and a registry that does not resolve the
        // IRI. An unknown relation's volatility is unknown, so the gate refuses.
        assert!(!is_parallel_safe_pattern(&property_function_call(), NONE));
        let empty = PropertyFunctionRegistry::new();
        assert!(!is_parallel_safe_pattern(
            &property_function_call(),
            relations(&empty)
        ));
    }

    #[test]
    fn an_unsafe_property_function_taints_the_enclosing_pattern() {
        // The classification must survive being nested: a `UNION` arm containing the
        // call is unsafe, and so is an `EXISTS` whose inner pattern contains it.
        let volatile = registry_with(Volatility::Volatile);
        let union = GraphPattern::union(
            GraphPattern::Bgp {
                patterns: Vec::new(),
            },
            property_function_call(),
        );
        assert!(!is_parallel_safe_pattern(&union, relations(&volatile)));

        let exists = Expression::Exists(Child::new(property_function_call()));
        assert!(!is_parallel_safe(&exists, relations(&volatile)));

        let stable = registry_with(Volatility::Stable);
        assert!(is_parallel_safe_pattern(&union, relations(&stable)));
        assert!(is_parallel_safe(&exists, relations(&stable)));
    }

    // ---- Does the pattern walk descend into EXISTS pattern positions, not just
    // an EXISTS's own top-level node? ----
    //
    // `unsafe_inside_nested_exists_filter_is_detected` and
    // `an_unsafe_property_function_taints_the_enclosing_pattern` above already
    // answer this — `pattern_reaches_unsafe_builtin`'s
    // `ExpressionPart::Exists(pattern) => pattern_reaches_unsafe_builtin(pattern,
    // ..)` arm recurses into the inner pattern exactly like any other pattern, so
    // the walk already descends (the variable-widening fix `expr_vars`'s `Exists`
    // arm needed elsewhere in this crate does not have a sibling gap in THIS
    // walk's decomposition, which is a boolean OR over `visit_pattern_parts`/
    // `visit_expression_parts`, not a variable SET). These two tests exist purely
    // as non-regression pins, nested one level deeper (behind a `Join`) than
    // either test above, so a future change that stops the descent — even one
    // that only breaks multi-hop recursion — trips a test immediately.
    #[test]
    fn parallel_safety_descends_into_exists_pattern_positions() {
        let vp = |n: &str| {
            purrdf_sparql_algebra::TermPattern::Variable(purrdf_sparql_algebra::Variable::new(n))
        };
        let pred = |iri: &str| {
            purrdf_sparql_algebra::NamedNodePattern::NamedNode(NamedNode::new_unchecked(iri))
        };
        let safe_bgp = GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: vp("s"),
                predicate: pred("http://ex/p"),
                object: vp("o"),
            }],
        };

        // `BIND(RAND() AS ?r)`, two pattern levels below the EXISTS inner's own top
        // node (behind a `Join`) — the ONLY unsafe construct anywhere in the tree.
        let bind_rand = GraphPattern::Extend {
            inner: Child::new(GraphPattern::Bgp {
                patterns: Vec::new(),
            }),
            variable: purrdf_sparql_algebra::Variable::new("r"),
            expression: call(Function::Rand, vec![]),
        };
        let buried_builtin = GraphPattern::Join {
            left: Child::new(safe_bgp.clone()),
            right: Child::new(bind_rand),
        };
        let exists_builtin = Expression::Exists(Child::new(buried_builtin));
        assert!(
            !is_parallel_safe(&exists_builtin, NONE),
            "RAND() buried two pattern levels below the EXISTS inner (behind a \
             Join) must still taint the enclosing expression"
        );

        // Same shape, an unsafe PROPERTY FUNCTION instead of a stateful builtin —
        // buried the same two levels down, behind the same kind of `Join`.
        let buried_relation = GraphPattern::Join {
            left: Child::new(safe_bgp),
            right: Child::new(property_function_call()),
        };
        let volatile = registry_with(Volatility::Volatile);
        let exists_relation = Expression::Exists(Child::new(buried_relation));
        assert!(
            !is_parallel_safe(&exists_relation, relations(&volatile)),
            "an unsafe property-function call buried behind a Join inside the \
             EXISTS inner must still taint the enclosing expression"
        );
    }

    /// The positive twin: the SAME nested shape (a `Join` two levels below the
    /// EXISTS inner) with no unsafe construct anywhere stays parallel-safe.
    #[test]
    fn parallel_safety_pure_exists_inner_stays_safe() {
        let vp = |n: &str| {
            purrdf_sparql_algebra::TermPattern::Variable(purrdf_sparql_algebra::Variable::new(n))
        };
        let pred = |iri: &str| {
            purrdf_sparql_algebra::NamedNodePattern::NamedNode(NamedNode::new_unchecked(iri))
        };
        let safe_bgp = GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: vp("s"),
                predicate: pred("http://ex/p"),
                object: vp("o"),
            }],
        };
        let bind_pure = GraphPattern::Extend {
            inner: Child::new(GraphPattern::Bgp {
                patterns: Vec::new(),
            }),
            variable: purrdf_sparql_algebra::Variable::new("r"),
            expression: call(
                Function::Abs,
                vec![Expression::Variable(purrdf_sparql_algebra::Variable::new(
                    "s",
                ))],
            ),
        };
        let pure = GraphPattern::Join {
            left: Child::new(safe_bgp),
            right: Child::new(bind_pure),
        };
        let exists = Expression::Exists(Child::new(pure));
        assert!(
            is_parallel_safe(&exists, NONE),
            "a fully-pure EXISTS inner (no stateful builtin, no unsafe relation \
             anywhere in the nested pattern) must stay parallel-safe"
        );
    }

    // ---- aggregate_is_unsafe: custom-aggregate fork-gate volatility --------

    const AGG_IRI: &str = "http://example.org/agg#custom";

    /// A no-op accumulator — never actually driven by these gate-classification
    /// tests, which read only [`crate::agg_fn::CustomAggregate::volatility`].
    struct NoOpAccumulator;
    impl crate::agg_fn::AggregateAccumulator for NoOpAccumulator {
        fn step(&mut self, _args: &[TermValue]) -> Result<(), EvalError> {
            Ok(())
        }
        fn combine(
            &mut self,
            _other: Box<dyn crate::agg_fn::AggregateAccumulator>,
        ) -> Result<(), EvalError> {
            Ok(())
        }
        fn into_any(self: Box<Self>) -> Box<dyn std::any::Any + Send> {
            self
        }
        fn finish(self: Box<Self>) -> Result<Option<TermValue>, EvalError> {
            Ok(None)
        }
    }

    /// A custom aggregate whose declared volatility is `volatility`.
    struct DeclaredAggregate {
        volatility: Volatility,
    }

    impl crate::agg_fn::CustomAggregate for DeclaredAggregate {
        fn arity(&self) -> crate::user_fn::Arity {
            crate::user_fn::Arity::Exact(1)
        }
        fn volatility(&self) -> Volatility {
            self.volatility
        }
        fn algebraic_class(&self) -> crate::agg_fn::AlgebraicClass {
            crate::agg_fn::AlgebraicClass::Commutative
        }
        fn state_bound(&self) -> u64 {
            0
        }
        fn init(
            &self,
            _scalarvals: &[(String, TermValue)],
        ) -> Box<dyn crate::agg_fn::AggregateAccumulator> {
            Box::new(NoOpAccumulator)
        }
    }

    fn agg_registry_with(volatility: Volatility) -> AggregateRegistry {
        let mut registry = AggregateRegistry::default();
        registry.register(
            AGG_IRI,
            std::sync::Arc::new(DeclaredAggregate { volatility }),
        );
        registry
    }

    #[test]
    fn stable_custom_aggregate_is_parallel_safe() {
        let registry = agg_registry_with(Volatility::Stable);
        assert!(!aggregate_is_unsafe(AGG_IRI, &registry));
    }

    #[test]
    fn volatile_custom_aggregate_is_parallel_unsafe() {
        let registry = agg_registry_with(Volatility::Volatile);
        assert!(aggregate_is_unsafe(AGG_IRI, &registry));
    }

    /// `aggregate_is_unsafe` takes `&AggregateRegistry`, never
    /// `Option<&AggregateRegistry>` — there is no "absent registry" call this could
    /// exercise as a case DISTINCT from an empty one, which makes "a `None`-shaped
    /// call and a `Some(&AggregateRegistry::default())`-shaped call behave identically"
    /// structurally impossible to violate rather than merely tested: the type
    /// system admits only the one spelling. [`AggregateRegistry::EMPTY`]
    /// and a freshly built, still-empty [`AggregateRegistry::default`] both resolve
    /// `AGG_IRI` to nothing, so the gate refuses under either — the SAME
    /// conservative treatment an unresolved property function gets
    /// (`property_function_without_a_registry_is_parallel_unsafe`), never the
    /// scalar-function treatment (`unknown_custom_without_registry_stays_safe`).
    #[test]
    fn custom_aggregate_without_a_registry_is_parallel_unsafe() {
        assert!(aggregate_is_unsafe(AGG_IRI, &AggregateRegistry::EMPTY));
        let empty = AggregateRegistry::default();
        assert!(aggregate_is_unsafe(AGG_IRI, &empty));
    }

    // ---- par_chunk_try_map_init ---------------------------------------------

    #[test]
    fn ordered_rows_preserve_worker_storage_order_and_exact_remaining_count() {
        let first = vec![11_u64, 12];
        let second = vec![21_u64, 22, 23];
        let original = [first.as_ptr(), second.as_ptr()];
        let (rows, harvests) =
            ordered_chunks(vec![Ok((first, 1)), Ok((Vec::new(), 2)), Ok((second, 3))]).unwrap();
        assert_eq!(rows.len(), 5);
        assert_eq!(rows.chunks[0].as_ptr(), original[0]);
        assert_eq!(rows.chunks[2].as_ptr(), original[1]);
        assert_eq!(&*harvests, &[1, 2, 3]);
        let mut rows = rows.into_iter();
        for (index, expected) in [11, 12, 21, 22, 23].into_iter().enumerate() {
            assert_eq!(rows.len(), 5 - index);
            assert_eq!(rows.next(), Some(expected));
        }
        assert_eq!(rows.len(), 0);
        assert_eq!(rows.next(), None);
        assert_eq!(rows.next(), None);
        assert_eq!(OrderedRows::<u64>::single(Vec::new()).into_iter().len(), 0);
    }

    #[test]
    fn ordered_rows_select_source_errors_before_checked_capacity() {
        assert_eq!(
            ordered_chunks(vec![
                Ok((vec![(); usize::MAX], ())),
                Ok((vec![()], ())),
                Err(EvalError::internal("first worker error")),
                Err(EvalError::internal("later worker error")),
            ])
            .unwrap_err(),
            EvalError::internal("first worker error")
        );
        assert_eq!(
            ordered_chunks(vec![Ok((vec![(); usize::MAX], ())), Ok((vec![()], ()))]).unwrap_err(),
            EvalError::AllocationFailed {
                construct: "parallel solutions",
            }
        );
    }

    #[test]
    fn parallel_concatenation_capacity_overflow_is_typed_without_allocating() {
        // A zero-sized vector can represent these lengths without allocating host
        // memory. Their joined row count still has to fit usize.
        let chunks = vec![Ok((vec![(); usize::MAX], ())), Ok((vec![()], ()))];
        assert_eq!(
            concatenate_chunks(chunks).expect_err("joined length overflows"),
            EvalError::AllocationFailed {
                construct: "parallel solutions",
            }
        );
        assert_eq!(
            reserve_concatenated_rows::<Solution>(Vec::new(), [usize::MAX])
                .expect_err("solution layout is unrepresentable"),
            EvalError::AllocationFailed {
                construct: "parallel solutions",
            }
        );
    }

    #[test]
    fn parallel_concatenation_selects_source_error_before_capacity_overflow() {
        let chunks = vec![
            Ok((vec![(); usize::MAX], ())),
            Ok((vec![()], ())),
            Err(EvalError::internal("first source error")),
            Err(EvalError::internal("later source error")),
        ];
        assert_eq!(
            concatenate_chunks(chunks).expect_err("source error outranks allocation"),
            EvalError::internal("first source error")
        );
    }

    #[test]
    fn bounded_loop_selection_preserves_unlimited_metering_and_stop_only_forks() {
        use crate::{CancellationFlag, GovernorState, QueryGovernors};
        let ds = RdfDatasetBuilder::new().freeze().expect("empty dataset");
        for (governors, bounded, may_fork) in [
            (QueryGovernors::UNBOUNDED, false, true),
            (QueryGovernors::METERED, false, true),
            (
                QueryGovernors::UNBOUNDED
                    .with_stop_signal(std::sync::Arc::new(CancellationFlag::new())),
                false,
                true,
            ),
            (QueryGovernors::UNBOUNDED.with_fuel(17), true, true),
            (
                QueryGovernors::METERED.with_max_scratch_bytes(17),
                true,
                true,
            ),
            (
                QueryGovernors::METERED.with_max_intermediate_cells(17),
                false,
                false,
            ),
        ] {
            let ctx = crate::eval::EvalCtx::new(&ds)
                .with_governors(std::sync::Arc::new(GovernorState::new(&governors)));
            assert_eq!(ctx.needs_bounded_loop_blocks(), bounded, "{governors:?}");
            assert_eq!(ctx.may_fork_governed_loop(), may_fork, "{governors:?}");
        }
    }

    /// Scheduling geometry changes only the number of worker contexts; every item and
    /// every harvest remains in input order at the floor and worker-count neighbours.
    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn bounded_blocks_amortize_contexts_without_reordering_items_or_harvests() {
        for threads in [1, 4, 32] {
            let pool = purrdf_par::Pool::builder()
                .threads(threads)
                .build()
                .expect("pool");
            for len in [127_usize, 128, 129, 1_025, 16_384] {
                pool.install(|| {
                    let _guard = force_parallel_for_test(true);
                    let calls = std::sync::atomic::AtomicUsize::new(0);
                    let items: Vec<_> = (0..len).collect();
                    let (out, harvests) = par_loop_try_map_init(
                        true,
                        false,
                        &items,
                        || {
                            calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            Vec::new()
                        },
                        |state, out, &item| {
                            if item % 7 == 0 {
                                std::thread::yield_now();
                            }
                            state.push(item);
                            out.push(item);
                            Ok(())
                        },
                        core::mem::take,
                    )
                    .expect("all items admitted");
                    assert_eq!(out, items);
                    assert_eq!(
                        harvests.iter().flatten().copied().collect::<Vec<_>>(),
                        items
                    );
                    assert_eq!(
                        harvests.len(),
                        calls.load(std::sync::atomic::Ordering::Relaxed)
                    );
                    assert!(harvests.len() <= len.div_ceil(ORDERED_MIN_BLOCK_LEN));
                })
                .expect("the pool is installed from outside every pool");
            }
        }
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn bounded_blocks_return_the_first_input_error_under_later_worker_failure() {
        let pool = purrdf_par::Pool::builder()
            .threads(32)
            .build()
            .expect("pool");
        pool.install(|| {
            let _guard = force_parallel_for_test(true);
            let items: Vec<_> = (0..16_384).collect();
            let result = par_loop_try_map_init(
                true,
                false,
                &items,
                || (),
                |(), out, &item| {
                    if item == 129 || item == 6_000 {
                        return Err(EvalError::internal(format!("error at {item}")));
                    }
                    out.push(item);
                    Ok(())
                },
                |()| (),
            );
            assert_eq!(result.unwrap_err(), EvalError::internal("error at 129"));
        })
        .expect("the pool is installed from outside every pool");
    }

    #[test]
    fn par_chunk_try_map_init_flattens_in_index_order_one_chunk() {
        let _parallel_guard = force_parallel_for_test(true);
        let _chunk_guard = force_chunk_size_for_test(1000);
        let init_calls = std::sync::atomic::AtomicUsize::new(0);
        let items: Vec<usize> = (0..64).collect();
        let result = par_chunk_try_map_init(
            false,
            &items,
            || {
                init_calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                0_u64 // per-chunk state: unused counter, just proves init ran.
            },
            |_state, acc, &item| {
                if item % 7 != 0 {
                    std::thread::yield_now();
                }
                acc.push(vec![Some(SolutionTerm::Existing(
                    TermId::from_index(item as u32).expect("stored term index is representable"),
                ))]);
                Ok(())
            },
            |state| *state,
        )
        .expect("no errors");
        let (result, harvests) = result;
        assert_eq!(
            harvests.len(),
            init_calls.load(std::sync::atomic::Ordering::Relaxed),
            "every chunk that ran `init` is harvested exactly once"
        );
        let indices: Vec<u32> = result
            .iter()
            .map(|row| match row[0] {
                Some(SolutionTerm::Existing(id)) => id.index() as u32,
                _ => unreachable!(),
            })
            .collect();
        let expected: Vec<u32> = (0..64).collect();
        assert_eq!(indices, expected);
        // A single chunk ⇒ `init` runs exactly once.
        assert_eq!(init_calls.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    #[test]
    fn par_chunk_try_map_init_flattens_in_index_order_many_chunks() {
        let _parallel_guard = force_parallel_for_test(true);
        let _chunk_guard = force_chunk_size_for_test(7);
        let init_calls = std::sync::atomic::AtomicUsize::new(0);
        let items: Vec<usize> = (0..100).collect();
        let result = par_chunk_try_map_init(
            false,
            &items,
            || {
                init_calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                0_u64
            },
            |_state, acc, &item| {
                if item % 3 == 0 {
                    std::thread::yield_now();
                }
                acc.push(vec![Some(SolutionTerm::Existing(
                    TermId::from_index(item as u32).expect("stored term index is representable"),
                ))]);
                Ok(())
            },
            |state| *state,
        )
        .expect("no errors");
        let (result, harvests) = result;
        assert_eq!(
            harvests.len(),
            init_calls.load(std::sync::atomic::Ordering::Relaxed),
            "every chunk that ran `init` is harvested exactly once"
        );
        let indices: Vec<u32> = result
            .iter()
            .map(|row| match row[0] {
                Some(SolutionTerm::Existing(id)) => id.index() as u32,
                _ => unreachable!(),
            })
            .collect();
        let expected: Vec<u32> = (0..100).collect();
        assert_eq!(indices, expected);
        // 100 items / chunk size 7 ⇒ 15 chunks, so `init` ran more than once but
        // never once per item.
        let inits = init_calls.load(std::sync::atomic::Ordering::Relaxed);
        assert!((1..=15).contains(&inits), "inits={inits}");
    }

    #[test]
    fn par_chunk_try_map_init_forced_sequential_runs_init_exactly_once() {
        let _guard = force_parallel_for_test(false);
        let init_calls = std::sync::atomic::AtomicUsize::new(0);
        let items: Vec<usize> = (0..64).collect();
        let result = par_chunk_try_map_init(
            false,
            &items,
            || {
                init_calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                0_u64
            },
            |_state, acc, &item| {
                acc.push(vec![Some(SolutionTerm::Existing(
                    TermId::from_index(item as u32).expect("stored term index is representable"),
                ))]);
                Ok(())
            },
            |state| *state,
        )
        .expect("no errors");
        let (result, harvests) = result;
        assert_eq!(
            harvests.len(),
            init_calls.load(std::sync::atomic::Ordering::Relaxed),
            "every chunk that ran `init` is harvested exactly once"
        );
        let indices: Vec<u32> = result
            .iter()
            .map(|row| match row[0] {
                Some(SolutionTerm::Existing(id)) => id.index() as u32,
                _ => unreachable!(),
            })
            .collect();
        let expected: Vec<u32> = (0..64).collect();
        assert_eq!(indices, expected);
        assert_eq!(init_calls.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    #[test]
    fn par_chunk_try_map_init_surfaces_the_lower_chunk_indexed_error() {
        // Chunk size 5 over 40 items ⇒ 8 chunks; index 22 (chunk 4) and index 6
        // (chunk 1) both error, index 22's chunk is nudged to finish first via
        // `yield_now`, but the chunk-index-ordered reduce must still surface
        // chunk 1's (index 6's) error, never chunk 4's.
        let _parallel_guard = force_parallel_for_test(true);
        let _chunk_guard = force_chunk_size_for_test(5);
        let items: Vec<usize> = (0..40).collect();
        let result: Result<(Vec<Solution>, purrdf_core::SmallVec<[(); 1]>), EvalError> =
            par_chunk_try_map_init(
                false,
                &items,
                || (),
                |(), _acc, &i| {
                    if i == 22 {
                        std::thread::yield_now();
                        return Err(EvalError::internal("error at 22"));
                    }
                    if i == 6 {
                        return Err(EvalError::internal("error at 6"));
                    }
                    Ok(())
                },
                |()| (),
            );
        let err = result.unwrap_err();
        assert_eq!(err, EvalError::internal("error at 6"));
    }

    // ---- par_retain -------------------------------------------------------

    #[test]
    fn par_retain_preserves_order_forced_parallel() {
        let _guard = force_parallel_for_test(true);
        let items: Vec<usize> = (0..64).collect();
        let kept = par_retain(false, &items, |&i| i % 3 == 0);
        let expected: Vec<usize> = (0..64).filter(|i| i % 3 == 0).collect();
        assert_eq!(kept, expected);
    }

    #[test]
    fn par_retain_preserves_order_forced_sequential() {
        let _guard = force_parallel_for_test(false);
        let items: Vec<usize> = (0..64).collect();
        let kept = par_retain(false, &items, |&i| i % 3 == 0);
        let expected: Vec<usize> = (0..64).filter(|i| i % 3 == 0).collect();
        assert_eq!(kept, expected);
    }

    // ---- fork_for_worker + portable_row/reintern_portable_row -----------------

    fn lit(s: &str) -> TermValue {
        TermValue::Literal {
            lexical_form: s.to_owned(),
            datatype: "http://www.w3.org/2001/XMLSchema#string".to_owned(),
            language: None,
            direction: None,
        }
    }

    #[test]
    fn portable_row_round_trips_fresh_and_pre_fork_and_existing_and_none() {
        let ds = RdfDatasetBuilder::new()
            .freeze()
            .expect("freeze empty dataset");
        let mut parent = crate::eval::EvalCtx::new(&ds);

        // Seed the PARENT scratch with an already-minted value BEFORE forking, so
        // an input row carrying that `Computed` id (as a real parallel worker's
        // input rows would) is something the fork must be able to resolve, and
        // `portable_row` must classify it as `Parent` (sid < base), not `Fresh`.
        let pre_fork_value = lit("already minted");
        let pre_fork_term = parent.scratch.intern(&ds, pre_fork_value.clone());
        let base = parent.scratch.computed_count();

        let mut child = parent
            .fork_copy_for_test()
            .expect("resident worker owner admission");
        assert_eq!(
            child.scratch.value_of(&ds, pre_fork_term),
            pre_fork_value,
            "child must resolve a Computed id it inherited from the parent scratch"
        );

        // The child mints a NEW value (not known to the parent at fork time) —
        // `portable_row` must classify this as `Fresh` (sid >= base).
        let fresh_value = lit("hello parallel");
        let fresh_term = child.scratch.intern(&ds, fresh_value.clone());
        let row: Solution = purrdf_core::smallvec![None, Some(pre_fork_term), Some(fresh_term)];

        let prow = portable_row(&child.scratch, base, &row);
        assert_eq!(prow[0], None);
        assert_eq!(prow[1], Some(PortableTerm::Parent(pre_fork_term)));
        assert_eq!(prow[2], Some(PortableTerm::Fresh(fresh_value.clone())));

        let reinterned = reintern_portable_row(&mut parent.scratch, &ds, prow).unwrap();
        assert_eq!(reinterned[0], None);
        // The pre-fork term passes through unchanged and still resolves in the
        // parent (which already owned it).
        assert_eq!(reinterned[1], Some(pre_fork_term));
        assert_eq!(
            parent.scratch.value_of(&ds, reinterned[1].unwrap()),
            pre_fork_value
        );
        // The child's fresh mint is folded into the parent's id space and
        // resolves to the same value there.
        let reinterned_fresh = reinterned[2].expect("cell present");
        assert_eq!(parent.scratch.value_of(&ds, reinterned_fresh), fresh_value);
    }

    #[test]
    fn reintern_portable_row_dedups_two_children_minting_the_same_value() {
        let ds = RdfDatasetBuilder::new()
            .freeze()
            .expect("freeze empty dataset");
        let mut parent = crate::eval::EvalCtx::new(&ds);
        let base = parent.scratch.computed_count();

        let mut child_a = parent
            .fork_copy_for_test()
            .expect("resident worker owner admission");
        let mut child_b = parent
            .fork_copy_for_test()
            .expect("resident worker owner admission");
        let shared_value = lit("same value from two workers");
        let term_a = child_a.scratch.intern(&ds, shared_value.clone());
        let term_b = child_b.scratch.intern(&ds, shared_value);

        let row_a: Solution = purrdf_core::smallvec![Some(term_a)];
        let row_b: Solution = purrdf_core::smallvec![Some(term_b)];
        let prow_a = portable_row(&child_a.scratch, base, &row_a);
        let prow_b = portable_row(&child_b.scratch, base, &row_b);

        let reinterned_a = reintern_portable_row(&mut parent.scratch, &ds, prow_a).unwrap();
        let reinterned_b = reintern_portable_row(&mut parent.scratch, &ds, prow_b).unwrap();

        assert_eq!(
            reinterned_a[0], reinterned_b[0],
            "two workers minting the same fresh value must reintern to the same parent id"
        );
    }
}

/// The work-list walks against recursive readings of the same expressions and patterns,
/// over generated shapes and every registry and verdict configuration, and at a depth no
/// recursive reading could reach on a small stack.
#[cfg(test)]
mod walk_tests {
    use purrdf_sparql_algebra::{
        Chain, Child, Expression, Function, GraphPattern, Literal, NamedNode, NamedNodePattern,
        PropertyFunctionCall, TermPattern, TriplePattern, Variable,
    };

    use super::{
        ExistsVerdict, ExpressionPart, PatternPart, SafetyRegistries, expr_reaches_unsafe_builtin,
        expression_re_enters_evaluation, function_is_unsafe, pattern_reaches_unsafe_builtin,
        property_function_is_unsafe, visit_expression_parts, visit_pattern_parts,
    };
    use crate::agg_fn::AggregateRegistry;
    use crate::property_fn::PropertyFunctionRegistry;
    use crate::user_fn::{UserFunctionRegistry, Volatility};

    // ── The recursive references ───────────────────────────────────────────────────

    fn reference_re_enters(expr: &Expression) -> bool {
        let mut found = false;
        visit_expression_parts(expr, &mut |part| {
            found |= match part {
                ExpressionPart::Sub(sub) => reference_re_enters(sub),
                ExpressionPart::Call(_) => false,
                ExpressionPart::Exists(_) => true,
            };
            found
        });
        found
    }

    fn reference_expr_reaches(
        expr: &Expression,
        registries: SafetyRegistries<'_>,
        verdict: ExistsVerdict<'_>,
    ) -> bool {
        let mut found = false;
        visit_expression_parts(expr, &mut |part| {
            found |= match part {
                ExpressionPart::Sub(sub) => reference_expr_reaches(sub, registries, verdict),
                ExpressionPart::Call(f) => function_is_unsafe(f, registries.functions),
                ExpressionPart::Exists(pattern) => verdict(pattern)
                    .unwrap_or_else(|| reference_pattern_reaches(pattern, registries, verdict)),
            };
            found
        });
        found
    }

    fn reference_pattern_reaches(
        pattern: &GraphPattern,
        registries: SafetyRegistries<'_>,
        verdict: ExistsVerdict<'_>,
    ) -> bool {
        if let GraphPattern::PropertyFunction(call) = pattern {
            return property_function_is_unsafe(&call.iri, registries.relations);
        }
        let mut found = false;
        visit_pattern_parts(pattern, &mut |part| {
            found |= match part {
                PatternPart::Child(child, _edge) => {
                    reference_pattern_reaches(child, registries, verdict)
                }
                PatternPart::Expression(expr) => reference_expr_reaches(expr, registries, verdict),
            };
            found
        });
        found
    }

    // ── The registries and verdicts ────────────────────────────────────────────────

    const NATIVE_STABLE: &str = "http://example.org/fn#stable";
    const NATIVE_VOLATILE: &str = "http://example.org/fn#volatile";
    const SPARQL_BODIED: &str = "http://example.org/fn#bodied";
    const UNKNOWN_FUNCTION: &str = "http://example.org/fn#unknown";
    const RELATION_STABLE: &str = "http://example.org/rel#stable";
    const RELATION_VOLATILE: &str = "http://example.org/rel#volatile";
    const RELATION_UNKNOWN: &str = "http://example.org/rel#unknown";

    fn native_body() -> crate::user_fn::NativeFnBody {
        std::sync::Arc::new(|_args: &[&purrdf_core::TermValue]| {
            Ok(Some(purrdf_core::TermValue::typed_literal(
                "1",
                "http://www.w3.org/2001/XMLSchema#integer",
            )))
        })
    }

    fn functions() -> UserFunctionRegistry {
        let mut registry = UserFunctionRegistry::default();
        registry.register_native(
            NATIVE_STABLE,
            crate::user_fn::Arity::Exact(0),
            Volatility::Stable,
            native_body(),
        );
        registry.register_native(
            NATIVE_VOLATILE,
            crate::user_fn::Arity::Exact(0),
            Volatility::Volatile,
            native_body(),
        );
        registry.insert(
            SPARQL_BODIED,
            crate::user_fn::UserFunction {
                params: Vec::new(),
                required: 0,
                body: std::sync::Arc::from("SELECT (1 AS ?result) WHERE {}"),
                kind: crate::user_fn::UserFnBody::Select,
                return_constraint: crate::user_fn::TypeConstraint::default(),
            },
        );
        registry
    }

    /// A relation whose declared volatility is `volatility`, with no rows.
    #[derive(Debug)]
    struct DeclaredRelation {
        volatility: Volatility,
        modes: [purrdf_core::binding_pattern::BindingPattern; 1],
    }

    impl crate::property_fn::PropertyFunction for DeclaredRelation {
        fn volatility(&self) -> Volatility {
            self.volatility
        }

        fn arity(&self) -> crate::property_fn::PfArity {
            crate::property_fn::PfArity::new(1, 1)
        }

        fn modes(&self) -> &[purrdf_core::binding_pattern::BindingPattern] {
            &self.modes
        }

        fn rows_per_invocation(&self, _mode: purrdf_core::binding_pattern::BindingPattern) -> u64 {
            0
        }

        fn open<'cursor>(
            &self,
            _args: &crate::property_fn::PfArgs<'_>,
            _ceiling: Option<u64>,
        ) -> Result<Box<dyn crate::property_fn::PfCursor + 'cursor>, crate::error::EvalError>
        where
            Self: 'cursor,
        {
            Err(crate::error::EvalError::function(
                "not invoked by the safety gate",
            ))
        }
    }

    fn relations() -> PropertyFunctionRegistry<'static> {
        let mut registry = PropertyFunctionRegistry::new();
        for (iri, volatility) in [
            (RELATION_STABLE, Volatility::Stable),
            (RELATION_VOLATILE, Volatility::Volatile),
        ] {
            registry.register(
                iri,
                std::sync::Arc::new(DeclaredRelation {
                    volatility,
                    modes: [crate::property_fn::PfArity::new(1, 1).all_free_mode()],
                }),
            );
        }
        registry
    }

    /// No table configured.
    const NONE: SafetyRegistries<'static> = SafetyRegistries {
        functions: &UserFunctionRegistry::EMPTY,
        relations: &PropertyFunctionRegistry::EMPTY,
        aggregates: &AggregateRegistry::EMPTY,
    };

    /// Both tables configured.
    fn configured<'a>(
        functions: &'a UserFunctionRegistry,
        relations: &'a PropertyFunctionRegistry<'_>,
    ) -> SafetyRegistries<'a> {
        SafetyRegistries {
            functions,
            relations,
            aggregates: NONE.aggregates,
        }
    }

    /// A verdict that decides a `Bgp` body safe and a `Union` body unsafe without
    /// entering either, and enters everything else.
    fn deciding_verdict(body: &GraphPattern) -> Option<bool> {
        match body {
            GraphPattern::Bgp { .. } => Some(false),
            GraphPattern::Union { .. } => Some(true),
            _ => None,
        }
    }

    // ── A deterministic shape generator ────────────────────────────────────────────

    struct Choices {
        state: purrdf_testkit::rng::SplitMix64,
        budget: usize,
    }

    impl Choices {
        const fn new(seed: u64) -> Self {
            Self {
                state: purrdf_testkit::rng::SplitMix64::new(seed),
                budget: 30,
            }
        }

        fn choose(&mut self, options: usize) -> usize {
            self.state.below_usize(options)
        }

        fn spend(&mut self) -> bool {
            if self.budget == 0 {
                return false;
            }
            self.budget -= 1;
            true
        }
    }

    fn call(function: Function, args: Vec<Expression>) -> Expression {
        Expression::FunctionCall(function, args.into())
    }

    fn custom(iri: &str) -> Function {
        Function::Custom(NamedNode::new_unchecked(iri))
    }

    fn function(choices: &mut Choices) -> Function {
        match choices.choose(10) {
            0..=2 => Function::Str,
            3 => Function::Regex,
            4 => Function::Rand,
            5 => Function::BNode,
            6 => custom(NATIVE_STABLE),
            7 => custom(NATIVE_VOLATILE),
            8 => custom(SPARQL_BODIED),
            _ => custom(UNKNOWN_FUNCTION),
        }
    }

    fn expression(choices: &mut Choices) -> Expression {
        if !choices.spend() {
            return Expression::Variable(Variable::new("v"));
        }
        match choices.choose(8) {
            0 => Expression::Literal(Literal::new_simple("x")),
            1 => Expression::Not(Child::new(expression(choices))),
            2 => Expression::And(
                Chain::try_from(vec![expression(choices), expression(choices)]).expect("two"),
            ),
            3 => Expression::If(
                Child::new(expression(choices)),
                Child::new(expression(choices)),
                Child::new(expression(choices)),
            ),
            4 | 5 => {
                let function = function(choices);
                let args = (0..choices.choose(3))
                    .map(|_| expression(choices))
                    .collect();
                call(function, args)
            }
            _ => Expression::Exists(Child::new(pattern(choices))),
        }
    }

    fn bgp() -> GraphPattern {
        GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: TermPattern::Variable(Variable::new("s")),
                predicate: NamedNodePattern::NamedNode(NamedNode::new_unchecked(
                    "http://example.org/p",
                )),
                object: TermPattern::Variable(Variable::new("o")),
            }],
        }
    }

    fn relation_call(iri: &str) -> GraphPattern {
        GraphPattern::PropertyFunction(PropertyFunctionCall {
            iri: iri.to_owned(),
            subject_args: vec![TermPattern::Variable(Variable::new("s"))],
            object_args: vec![TermPattern::Variable(Variable::new("o"))],
        })
    }

    fn pattern(choices: &mut Choices) -> GraphPattern {
        if !choices.spend() {
            return bgp();
        }
        match choices.choose(14) {
            0..=4 => bgp(),
            5 => relation_call(RELATION_STABLE),
            6 => relation_call(RELATION_VOLATILE),
            7 => relation_call(RELATION_UNKNOWN),
            8 => GraphPattern::Join {
                left: Child::new(pattern(choices)),
                right: Child::new(pattern(choices)),
            },
            9 => GraphPattern::LeftJoin {
                left: Child::new(pattern(choices)),
                right: Child::new(pattern(choices)),
                expression: (choices.choose(2) == 0).then(|| expression(choices)),
            },
            10 => GraphPattern::Filter {
                expr: expression(choices),
                inner: Child::new(pattern(choices)),
            },
            11 => GraphPattern::Union {
                arms: Chain::try_from(vec![pattern(choices), pattern(choices)]).expect("two"),
            },
            12 => GraphPattern::Minus {
                left: Child::new(pattern(choices)),
                right: Child::new(pattern(choices)),
            },
            _ => GraphPattern::Extend {
                inner: Child::new(pattern(choices)),
                variable: Variable::new("x"),
                expression: expression(choices),
            },
        }
    }

    // ── The tests ──────────────────────────────────────────────────────────────────

    /// Every walk answers exactly what its recursive reference answers, for every
    /// generated expression and pattern, under both registry configurations and both
    /// verdicts — and the generator produces both answers of each.
    #[test]
    fn the_walks_agree_with_their_recursive_references_on_generated_shapes() {
        let functions = functions();
        let relations = relations();
        let registries = [NONE, configured(&functions, &relations)];
        let verdicts: [ExistsVerdict<'_>; 2] = [&|_| None, &deciding_verdict];
        let mut unsafe_expressions = 0;
        let mut unsafe_patterns = 0;
        let mut re_entering = 0;
        for seed in 0..400_u64 {
            let mut choices = Choices::new(seed);
            let expr = expression(&mut choices);
            let mut choices = Choices::new(seed.wrapping_mul(7919));
            let pattern = pattern(&mut choices);

            let re_enters = expression_re_enters_evaluation(&expr);
            assert_eq!(
                re_enters,
                reference_re_enters(&expr),
                "seed {seed}: {expr:?}"
            );
            re_entering += usize::from(re_enters);

            for registries in registries {
                for verdict in verdicts {
                    let reaches = expr_reaches_unsafe_builtin(&expr, registries, verdict);
                    assert_eq!(
                        reaches,
                        reference_expr_reaches(&expr, registries, verdict),
                        "seed {seed}: {expr:?}"
                    );
                    unsafe_expressions += usize::from(reaches);
                    let reaches = pattern_reaches_unsafe_builtin(&pattern, registries, verdict);
                    assert_eq!(
                        reaches,
                        reference_pattern_reaches(&pattern, registries, verdict),
                        "seed {seed}: {pattern:?}"
                    );
                    unsafe_patterns += usize::from(reaches);
                }
            }
        }
        for (name, count, total) in [
            ("unsafe expressions", unsafe_expressions, 1600),
            ("unsafe patterns", unsafe_patterns, 1600),
            ("re-entering expressions", re_entering, 400),
        ] {
            assert!(
                count > total / 50 && count < total - total / 50,
                "the generator produces both answers for {name} ({count} of {total})"
            );
        }
    }

    /// A stateful builtin under a hundred thousand negations, an `EXISTS` under as many,
    /// and a relation call under a hundred thousand filters are each classified on a
    /// 128 KiB stack — and their harmless neighbours are classified safe on it too.
    #[test]
    fn a_hundred_thousand_level_shape_is_classified_on_a_128_kib_thread() {
        const DEPTH: usize = 100_000;
        fn negated(mut expr: Expression) -> Expression {
            for _ in 0..DEPTH {
                expr = Expression::Not(Child::new(expr));
            }
            expr
        }
        fn filtered(mut pattern: GraphPattern) -> GraphPattern {
            for _ in 0..DEPTH {
                pattern = GraphPattern::Filter {
                    expr: Expression::Variable(Variable::new("v")),
                    inner: Child::new(pattern),
                };
            }
            pattern
        }
        let answers = purrdf_stack::on_stack(128 * 1024, || {
            let functions = functions();
            let relations = relations();
            let registries = configured(&functions, &relations);
            let minting = negated(call(Function::Rand, Vec::new()));
            let pure = negated(call(
                Function::Str,
                vec![Expression::Variable(Variable::new("v"))],
            ));
            let probing = negated(Expression::Exists(Child::new(bgp())));
            let unknown_relation = filtered(relation_call(RELATION_UNKNOWN));
            let stable_relation = filtered(relation_call(RELATION_STABLE));
            [
                expr_reaches_unsafe_builtin(&minting, registries, &|_| None),
                expr_reaches_unsafe_builtin(&pure, registries, &|_| None),
                expression_re_enters_evaluation(&probing),
                expression_re_enters_evaluation(&pure),
                pattern_reaches_unsafe_builtin(&unknown_relation, registries, &|_| None),
                pattern_reaches_unsafe_builtin(&stable_relation, registries, &|_| None),
                expr_reaches_unsafe_builtin(&probing, registries, &deciding_verdict),
            ]
        })
        .expect("spawn");
        assert_eq!(answers, [true, false, true, false, true, false, false]);
    }
}

fn reaches_unsafe_builtin_admitted(
    root: Reach<'_>,
    registries: SafetyRegistries<'_>,
    verdict: ExistsVerdict<'_>,
    workspace: &crate::WorkspaceCapability,
) -> Result<bool, EvalError> {
    let mut frame = crate::workspace::LexicalFrame::new(workspace);
    let mut memory = purrdf_lex::allocation::Memory::new(&mut frame);
    let mut pending = purrdf_lex::walk::WorkList::<Reach<'_>, 16>::new();
    pending.try_push_admitted(root, &mut memory).map_err(|e| {
        memory
            .admission_mut()
            .storage_error(e, "correlated fork-safety worklist")
    })?;
    while let Some(item) = pending.pop() {
        match item {
            Reach::Expression(expr) => {
                let first = pending.len();
                let mut failure = None;
                visit_expression_parts(expr, &mut |part| {
                    if let Err(error) = pending.try_push_admitted(
                        match part {
                            ExpressionPart::Sub(sub) => Reach::Expression(sub),
                            ExpressionPart::Call(f) => Reach::Call(f),
                            ExpressionPart::Exists(body) => Reach::Exists(body),
                        },
                        &mut memory,
                    ) {
                        failure = Some(
                            memory
                                .admission_mut()
                                .storage_error(error, "correlated fork-safety worklist"),
                        );
                        return true;
                    }
                    // `false` keeps the visit going; every part is collected.
                    false
                });
                if let Some(error) = failure {
                    return Err(error);
                }
                pending.reverse_top(pending.len() - first);
            }
            Reach::Pattern(GraphPattern::PropertyFunction(call)) => {
                if property_function_is_unsafe(&call.iri, registries.relations) {
                    return Ok(true);
                }
            }
            // Each SERVICE response receives fresh local blank identities, even
            // when its endpoint body is pure. The response therefore advances
            // the same mint state as BNODE and cannot run from a forked counter.
            Reach::Pattern(GraphPattern::Service { .. }) => return Ok(true),
            // A substituted copy's placeholder for a `LATERAL` right operand stands for an
            // operand the walk cannot see: `verdict` answers for it, and one it cannot
            // answer for is judged unsafe rather than safe by omission.
            Reach::Pattern(pattern) if crate::deferred_exists::is_lateral_placeholder(pattern) => {
                if verdict(pattern).unwrap_or(true) {
                    return Ok(true);
                }
            }
            Reach::Pattern(pattern) => {
                let first = pending.len();
                let mut failure = None;
                visit_pattern_parts(pattern, &mut |part| {
                    if let Err(error) = pending.try_push_admitted(
                        match part {
                            PatternPart::Child(child, _edge) => Reach::Pattern(child),
                            PatternPart::Expression(expr) => Reach::Expression(expr),
                        },
                        &mut memory,
                    ) {
                        failure = Some(
                            memory
                                .admission_mut()
                                .storage_error(error, "correlated fork-safety worklist"),
                        );
                        return true;
                    }
                    false
                });
                if let Some(error) = failure {
                    return Err(error);
                }
                pending.reverse_top(pending.len() - first);
            }
            Reach::Call(f) => {
                if function_is_unsafe(f, registries.functions) {
                    return Ok(true);
                }
            }
            Reach::Exists(body) => match verdict(body) {
                Some(true) => return Ok(true),
                Some(false) => {}
                None => pending
                    .try_push_admitted(Reach::Pattern(body), &mut memory)
                    .map_err(|e| {
                        memory
                            .admission_mut()
                            .storage_error(e, "correlated fork-safety worklist")
                    })?,
            },
        }
    }
    Ok(false)
}

/// [`is_parallel_safe_with`], with its work list held by `workspace`: whether `expr` is
/// safe, or the workspace's refusal.
pub(crate) fn is_parallel_safe_with_admitted(
    expr: &Expression,
    registries: SafetyRegistries<'_>,
    verdict: ExistsVerdict<'_>,
    workspace: &crate::WorkspaceCapability,
) -> Result<bool, EvalError> {
    reaches_unsafe_builtin_admitted(Reach::Expression(expr), registries, verdict, workspace)
        .map(|unsafe_part| !unsafe_part)
}

pub(crate) fn is_parallel_safe_pattern_with_admitted(
    pattern: &GraphPattern,
    registries: SafetyRegistries<'_>,
    verdict: ExistsVerdict<'_>,
    workspace: &crate::WorkspaceCapability,
) -> Result<bool, EvalError> {
    reaches_unsafe_builtin_admitted(Reach::Pattern(pattern), registries, verdict, workspace)
        .map(|unsafe_| !unsafe_)
}

/// Original ordered worker law with a fallible initial owner.
fn par_chunk_try_map_owned<T, S, R, H, O: WorkerRows<R>>(
    sequential: bool,
    items: &[T],
    init: impl Fn() -> Result<S, EvalError> + Sync,
    push: impl Fn(&mut S, &mut Vec<R>, &T) -> Result<(), EvalError> + Sync,
    harvest: impl Fn(&mut S) -> H + Sync,
) -> Result<(O, purrdf_core::SmallVec<[H; 1]>), EvalError>
where
    T: Sync,
    R: Send,
    H: Send,
{
    chunk_workers(
        sequential,
        items,
        &init,
        &|state, out, slice| slice.iter().try_for_each(|item| push(state, out, item)),
        &harvest,
    )
}

/// Run one slice per worker using the same chunk geometry and ordered merge.
pub(crate) fn par_chunk_try_map_slice<T, S, R, H, O: WorkerRows<R>>(
    sequential: bool,
    items: &[T],
    init: impl Fn() -> Result<S, EvalError> + Sync,
    push: impl Fn(&mut S, &mut Vec<R>, &[T]) -> Result<(), EvalError> + Sync,
    harvest: impl Fn(&mut S) -> H + Sync,
) -> Result<(O, purrdf_core::SmallVec<[H; 1]>), EvalError>
where
    T: Sync,
    R: Send,
    H: Send,
{
    chunk_workers(sequential, items, &init, &push, &harvest)
}

/// Appends the rows one chunk of input yields to the worker's output.
type ChunkPush<'f, T, S, R> =
    dyn Fn(&mut S, &mut Vec<R>, &[T]) -> Result<(), EvalError> + Sync + 'f;

/// The one body of the ordered chunk workers.
///
/// The callbacks arrive as trait objects so the closures below name only the
/// row, state and harvest types, never the caller's closure types. A caller's closure
/// names the dataset view it evaluates, and a view that nests many layers deep makes
/// every closure type wrapped around it another full copy of that nesting in the
/// requirement chain of the parallel call; stacking the adapters in `par_chunk_try_map_*`
/// over it overflows the trait solver's recursion limit in the caller's crate.
/// Three dynamic calls per chunk (`init`, `push`, `harvest`) are the whole cost.
fn chunk_workers<T, S, R, H, O: WorkerRows<R>>(
    sequential: bool,
    items: &[T],
    init: &(dyn Fn() -> Result<S, EvalError> + Sync),
    push: &ChunkPush<'_, T, S, R>,
    harvest: &(dyn Fn(&mut S) -> H + Sync),
) -> Result<(O, purrdf_core::SmallVec<[H; 1]>), EvalError>
where
    T: Sync,
    R: Send,
    H: Send,
{
    let run_sequentially = || {
        let mut state = init()?;
        let mut out = Vec::new();
        push(&mut state, &mut out, items)?;
        let harvested = harvest(&mut state);
        Ok((O::single(out), purrdf_core::smallvec![harvested]))
    };
    if !should_parallelize(sequential, items.len()) {
        return run_sequentially();
    }

    let size = chunk_size_for(items.len());
    let per_chunk: Vec<Result<(Vec<R>, H), EvalError>> =
        purrdf_par::map_chunks(items, size, |_, chunk| {
            let mut state = init()?;
            let mut acc = Vec::new();
            push(&mut state, &mut acc, chunk)?;
            let harvested = harvest(&mut state);
            Ok((acc, harvested))
        });

    O::from_chunks(per_chunk)
}

/// Flat output adapter over the original ordered chunk workers.
pub(crate) fn par_chunk_try_map_init_fallible<T, S, R, H>(
    sequential: bool,
    items: &[T],
    init: impl Fn() -> Result<S, EvalError> + Sync,
    push: impl Fn(&mut S, &mut Vec<R>, &T) -> Result<(), EvalError> + Sync,
    harvest: impl Fn(&mut S) -> H + Sync,
) -> Result<(Vec<R>, purrdf_core::SmallVec<[H; 1]>), EvalError>
where
    T: Sync,
    R: Send,
    H: Send,
{
    par_chunk_try_map_owned(sequential, items, init, push, harvest)
}

/// Original ordered worker law with a fallible initial owner.
pub(crate) fn par_loop_try_map_init_fallible<T, S, R, H>(
    bounded: bool,
    sequential: bool,
    items: &[T],
    init: impl Fn() -> Result<S, EvalError> + Sync,
    push: impl Fn(&mut S, &mut Vec<R>, &T) -> Result<(), EvalError> + Sync,
    harvest: impl Fn(&mut S) -> H + Sync,
) -> Result<(Vec<R>, purrdf_core::SmallVec<[H; 1]>), EvalError>
where
    T: Sync,
    R: Send,
    H: Send,
{
    par_loop_try_map_owned(bounded, sequential, items, init, push, harvest)
}

/// Shared scheduler for flat output or original buffers awaiting ordered conversion.
pub(crate) fn par_loop_try_map_owned<T, S, R, H, O: WorkerRows<R>>(
    bounded: bool,
    sequential: bool,
    items: &[T],
    init: impl Fn() -> Result<S, EvalError> + Sync,
    push: impl Fn(&mut S, &mut Vec<R>, &T) -> Result<(), EvalError> + Sync,
    harvest: impl Fn(&mut S) -> H + Sync,
) -> Result<(O, purrdf_core::SmallVec<[H; 1]>), EvalError>
where
    T: Sync,
    R: Send,
    H: Send,
{
    if bounded {
        par_blocks_try_map_owned(sequential, items, init, push, harvest)
    } else {
        par_chunk_try_map_owned(sequential, items, init, push, harvest)
    }
}

/// Original ordered worker law with a fallible initial owner.
fn par_blocks_try_map_owned<T, S, R, H, O: WorkerRows<R>>(
    sequential: bool,
    items: &[T],
    init: impl Fn() -> Result<S, EvalError> + Sync,
    push: impl Fn(&mut S, &mut Vec<R>, &T) -> Result<(), EvalError> + Sync,
    harvest: impl Fn(&mut S) -> H + Sync,
) -> Result<(O, purrdf_core::SmallVec<[H; 1]>), EvalError>
where
    T: Sync,
    R: Send,
    H: Send,
{
    if !should_parallelize(sequential, items.len()) {
        return par_chunk_try_map_owned(true, items, init, push, harvest);
    }
    let threads = purrdf_par::current_num_threads().max(1);
    let block = (items.len() / (threads * ORDERED_BLOCKS_PER_THREAD)).max(ORDERED_MIN_BLOCK_LEN);
    let blocks: Vec<&[T]> = items.chunks(block).collect();
    let slots: Vec<BlockSlot<R, H>> = blocks.iter().map(|_| std::sync::Mutex::new(None)).collect();
    let next = std::sync::atomic::AtomicUsize::new(0);
    purrdf_par::for_each_index(threads.min(blocks.len()), |_| {
        loop {
            let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let Some(block) = blocks.get(index) else {
                return;
            };
            // Fresh per block, as a chunk's is: a block's state (a worker's arena,
            // the ids its program cached) is its own, and goes with its harvest.
            let outcome = (|| {
                let mut state = init()?;
                let mut acc = Vec::new();
                block
                    .iter()
                    .try_for_each(|item| push(&mut state, &mut acc, item))
                    .map(|()| (acc, harvest(&mut state)))
            })();
            let failed = outcome.is_err();
            *slots[index]
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(outcome);
            if failed {
                return;
            }
        }
    });
    // A block no worker reached lies after a block that failed. Retain indexed order
    // while selecting the first operational error before allocating the joined bag.
    let outcomes = slots
        .into_iter()
        .filter_map(|slot| {
            slot.into_inner()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        })
        .collect();
    O::from_chunks(outcomes)
}
