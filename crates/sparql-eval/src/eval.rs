// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The graph-pattern evaluation recursion and its [`EvalCtx`].
//!
//! [`eval`] maps a [`GraphPattern`] to a [`SolutionSeq`] over the dataset in
//! [`EvalCtx`]. Every algebra variant is evaluated here, the host-injected
//! property-function call included: a
//! [`GraphPattern::PropertyFunction`]
//! is dispatched per driving row against the registry
//! [`EvalCtx::with_property_functions`] injected (`crate::property_fn_eval`), and a
//! call the host's table cannot answer is a typed error rather than a short row
//! stream. Anything a variant cannot evaluate hard-errors
//! ([`EvalError::Unsupported`], or [`EvalError::Function`] for a call into host code)
//! rather than returning a partial bag (the `no-optionality` doctrine).
//!
//! Evaluation pins the **concrete** [`RdfDataset`] rather than a generic
//! `DatasetView`: the value→id bridge [`RdfDataset::term_id_by_value`],
//! which BGP constant-resolution needs, is an inherent method on the frozen dataset
//! and is not part of the `DatasetView` trait. The dataset still exposes its
//! indexed read surface through `DatasetView` (the inherent `quads_for_pattern`
//! override, P4b).

mod columns;
mod cursor_answer;
mod cursor_buffering;
pub use cursor_buffering::{CursorBufferReason, CursorBufferingReport};
mod cursor_query;
mod cursor_status;
pub use cursor_status::{CursorAnswerStatus, CursorPrefix, SelectCompletion, SelectSettlement};
mod positive_cursor;

pub(crate) use columns::{syntactic_schema, syntactic_schema_admitted};
pub(crate) use cursor_query::CursorQuery;

use std::sync::Arc;

use purrdf_core::{
    DatasetView, GraphMatch, RdfDataset, TermId, TermValue, TrippedGovernor, ViewTermId,
};
use purrdf_sparql_algebra::{GraphPattern, Query, SparqlVersion, Update, Variable};

use crate::DetHashMap;
use crate::dataset_spec::ActiveDataset;
use crate::error::EvalError;
use crate::governor::GovernorState;
use crate::governor::ledger::ChargeLedger;
use crate::governor::lift::{CompletionForm, Evaluated, ExpressionBarrier, Truncation};
use crate::governor::soundness::CapPushdown;
use crate::join_plan::DistinctPlanning;
use crate::scratch::{ScratchInterner, SolutionTerm};
use crate::solution::{SolutionSeq, VarSchema};
use crate::vm::RowContinuation as _;
use crate::witness::RelationWitness;
use crate::xpath_regex::Selection;

/// The arena checkpoint observed at the instant numeric scratch is requested.
/// Retained scans supply a checkpoint refreshed before each read; ordinary
/// evaluation reads its arena directly through the same admission path.
pub(crate) trait NumericScratchCheckpoint {
    fn computed_count(&self) -> usize;
    fn claim_growth(&self) -> u64;
}

impl NumericScratchCheckpoint for ScratchInterner {
    fn computed_count(&self) -> usize {
        self.computed_count()
    }

    fn claim_growth(&self) -> u64 {
        self.claim_uncharged_growth()
    }
}

/// Admit an exact operation with scratch but no arithmetic work. In particular,
/// annotation pruning must admit at the comparison, rather than when its lazy
/// iterator opens or when a read that does no numeric work begins.
pub(crate) fn admit_numeric_scratch(
    governors: Option<&GovernorState>,
    deferral: Option<&crate::row_checkpoint::WorkerDeferral>,
    scratch: &impl NumericScratchCheckpoint,
    bytes: u64,
) -> Result<(), TrippedGovernor> {
    if bytes == 0 {
        return Ok(());
    }
    let point = crate::governor::ChargePoint::RowExpressionEvaluation;
    #[cfg(test)]
    if deferral.is_none() {
        crate::vm::charge_trace::record(|| format!("charge {point:?} x0"));
    }
    if let Some(deferral) = deferral {
        if let Some(state) = governors
            && let Some(cause) = state.poll_stop_after(0)
        {
            return Err(state
                .tripped()
                .unwrap_or(TrippedGovernor::Stopped { cause }));
        }
        if deferral.owns_arena() {
            return deferral.charge_numeric(point, 0, scratch.computed_count(), bytes);
        }
        deferral.charge_fuel(Some(point), 0, None)?;
        if !deferral.scratch_engaged() {
            return Ok(());
        }
        let growth = scratch.claim_growth();
        if growth != 0 {
            deferral.charge_scratch(growth, None)?;
        }
        return deferral.admit_transient(bytes);
    }
    let Some(state) = governors else {
        return Ok(());
    };
    let dimension = purrdf_core::ResourceDimension::ScratchBytes;
    if !state.is_engaged_in(dimension) {
        return Ok(());
    }
    let growth = scratch.claim_growth();
    if growth != 0 {
        state.charge(dimension, growth)?;
    }
    state.admit_transient(dimension, bytes)
}

/// Tunable evaluation behavior. Every flag defaults to the production-optimal
/// value; the benches and differential tests flip individual flags to
/// measure their effect (the flags are a measurement seam, never a degraded
/// production mode).
// Deliberate flag set: each bool is an independent opt-in measurement toggle, not a
// state machine (see this type's own doc).
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Copy)]
pub struct EvalOptions {
    /// A pure cache-toggle for `crate::expr::exists`'s two per-evaluation memos —
    /// `EvalCtx::exists_inner_cache` (the memoized probe path) and
    /// `EvalCtx::exists_definition_memo` (the per-row definition path's
    /// μ-restriction memo). Neither memo changes an ANSWER, only how much work
    /// produces it: `false` forces every `EXISTS`/`NOT EXISTS` evaluation fresh
    /// (probe-path: re-evaluate and re-index the inner every row instead of once
    /// per site; definition-path: re-evaluate the substituted inner every row
    /// instead of once per distinct correlated-variable restriction), which is
    /// slower but — by the one-definition theorem (`crate::enf`'s module doc) —
    /// never a different result. A measurement/differential-testing seam; always
    /// `true` in production. Does NOT gate `EvalCtx::exists_prepared_cache` (the
    /// ENF normal form and the fourth structural analysis): that cache holds a pure
    /// function of the static query algebra, not a per-row answer, so there is no
    /// correctness-relevant "off" state for it to toggle.
    pub exists_memo: bool,
    /// Evaluate BGPs in the retired structural (most-constrained-first) order
    /// instead of the cost-based order. Used only by the differential planner-
    /// correctness corpus test to prove that reordering does not change the
    /// result multiset. Always `false` in production.
    pub force_structural_bgp_order: bool,
    /// Keep evaluator fork sites on their sequential implementation.
    ///
    /// This is a measurement seam for bench comparisons against the ordered
    /// parallel fold, and for differential tests. Production leaves it `false`.
    pub force_sequential: bool,
    /// Disable only physical shape selection, retaining the same logical query.
    pub disable_shapes: bool,
}

impl Default for EvalOptions {
    fn default() -> Self {
        Self {
            exists_memo: true,
            force_structural_bgp_order: false,
            force_sequential: false,
            disable_shapes: false,
        }
    }
}

/// How `=` answers a language-tagged string against a literal whose value the
/// engine does not know (see
/// [`QueryOptions::disjoint_language_strings`](crate::QueryOptions::disjoint_language_strings)).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LanguageStringEquality {
    /// SPARQL 1.2 `sameValue` as written: a type error.
    Core,
    /// The operator extension: unequal.
    Disjoint,
}

/// The caller-supplied **standpoint predicate table** read by the `heldIn`
/// extension function and by loss-aware `CONSTRUCT`.
///
/// `heldIn(reifier, standpoint)` interprets *domain* predicates that live in the
/// caller's ontology and data — the annotation predicate binding a reifier to its
/// vantage standpoint (`according_to`) and the materialized poset edge
/// (`sharpens`). Those are NOT part of the engine: there is **no built-in
/// default**, and evaluating `heldIn` without a configured table is a hard
/// [`crate::EvalError`] (never a silently-wrong answer against fabricated IRIs).
///
/// Callers supply their own vocabulary, e.g. a deployment namespace such as
/// `http://example.org/ns/gmeow/accordingTo` / `…/sharpens`, via
/// [`crate::NativeSparqlEngine::with_standpoint_predicates`] (engine-level) or
/// [`EvalCtx::with_standpoint_predicates`] (a directly-built context).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandpointPredicates {
    /// The annotation predicate whose objects are a reifier's vantage
    /// standpoint(s) (e.g. `…/accordingTo`).
    pub according_to: String,
    /// The direct (already-materialized) "is more specific than" poset edge
    /// between standpoints (e.g. `…/sharpens`).
    pub sharpens: String,
}

impl StandpointPredicates {
    /// A table from the caller's two predicate IRIs.
    pub fn new(according_to: impl Into<String>, sharpens: impl Into<String>) -> Self {
        Self {
            according_to: according_to.into(),
            sharpens: sharpens.into(),
        }
    }
}

/// The caller-supplied **loss-declaration vocabulary** used by loss-aware
/// `CONSTRUCT`.
///
/// When a `CONSTRUCT` template drops an RDF-1.2 reifier that was bound in the
/// `WHERE`, the engine emits in-band loss declarations. The IRIs for the loss
/// node type (`projection_loss`), the code predicate (`loss_code`), and the
/// dropped-reifier pointer (`lost_reifies`) are caller-supplied configuration:
/// PurRDF mints no vocabulary IRIs. If no vocabulary is configured, loss
/// declarations stay inactive and the query behaves like a plain `CONSTRUCT`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LossVocabulary {
    /// `rdf:type` of an in-band loss node (e.g. `…/ProjectionLoss`).
    pub projection_loss: String,
    /// Predicate carrying the machine loss code (e.g. `…/lossCode`).
    pub loss_code: String,
    /// Predicate pointing from the loss node to the dropped triple term
    /// (e.g. `…/lostReifies`).
    pub lost_reifies: String,
}

impl LossVocabulary {
    /// A vocabulary from the caller's three predicate IRIs.
    pub fn new(
        projection_loss: impl Into<String>,
        loss_code: impl Into<String>,
        lost_reifies: impl Into<String>,
    ) -> Self {
        Self {
            projection_loss: projection_loss.into(),
            loss_code: loss_code.into(),
            lost_reifies: lost_reifies.into(),
        }
    }
}

/// One dataset-local identity and the admitted immutable value that keys it.
struct TermLookupEntry<I: ViewTermId> {
    value: crate::WorkspaceTerm,
    id: Option<I>,
}

type TermLookupEntries<I> = crate::AdmittedMap<u64, crate::AdmittedVec<TermLookupEntry<I>>>;
type SharedTermLookup<I> =
    crate::workspace::SharedWorkspace<std::sync::Mutex<TermLookupEntries<I>>>;

/// A query-local reverse-lookup memo for this context's immutable read view.
/// The control is born lazily under the actual query grant; worker and function
/// contexts retain the same owner. Exact RDF equality disambiguates hash collisions.
struct TermLookup<I: ViewTermId> {
    shared: std::sync::Mutex<Option<SharedTermLookup<I>>>,
}

impl<I: ViewTermId> Default for TermLookup<I> {
    fn default() -> Self {
        Self {
            shared: std::sync::Mutex::new(None),
        }
    }
}

impl<I: ViewTermId> TermLookup<I> {
    fn shared(
        &self,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<SharedTermLookup<I>, EvalError> {
        let mut shared = self
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if shared.is_none() {
            *shared = Some(crate::workspace::SharedWorkspace::new_admitted(
                std::sync::Mutex::new(crate::AdmittedMap::default()),
                workspace,
            )?);
        }
        Ok(shared
            .as_ref()
            .expect("native lookup control was published above")
            .clone())
    }

    fn fork_admitted(&self, workspace: &crate::WorkspaceCapability) -> Result<Self, EvalError> {
        Ok(Self {
            shared: std::sync::Mutex::new(Some(self.shared(workspace)?)),
        })
    }

    fn lookup(
        &self,
        value: &TermValue,
        workspace: &crate::WorkspaceCapability,
        read: impl FnOnce(&TermValue) -> Result<Option<I>, EvalError>,
    ) -> Result<Option<I>, EvalError> {
        let hash = workspace.term_hash(value)?;
        let shared = self.shared(workspace)?;
        let mut entries = shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(bucket) = entries.get(&hash) {
            for entry in bucket {
                if workspace.terms_equal(&entry.value, value)? {
                    return Ok(entry.id);
                }
            }
        }
        // A failed source read remains its original typed failure, never a cached
        // absence. Every surviving key, table and bucket is admitted before birth.
        let id = read(value)?;
        let entry = TermLookupEntry {
            value: workspace.clone_term(value)?,
            id,
        };
        if let Some(bucket) = entries.get_mut(&hash) {
            bucket.push(entry)?;
        } else {
            let mut bucket = crate::AdmittedVec::new(workspace);
            bucket.push(entry)?;
            entries.insert_admitted(hash, bucket, workspace)?;
        }
        drop(entries);
        Ok(id)
    }
}

/// A hashable key for an `EXISTS` inner-cache entry: the inner pattern's address
/// (stable for the immutable AST during a query), a compact encoding of the active
/// graph, and a fingerprint of the **outer schema**. The schema fingerprint is part
/// of the key because the cached probe index ([`ExistsInner`]) — its `shared` column
/// pairing and the keyed/wild split derived from it — depends on the outer schema, not
/// just the inner pattern and graph. Keying on it makes a cached index correct *by
/// construction* even if the same `EXISTS` AST node is reached under two outer schemas.
pub(crate) type ExistsCacheKey<I> = (usize, (u8, Option<I>), u64);

/// A hashable key for the definition path's μ-restriction memo
/// ([`EvalCtx::exists_definition_memo`]): the `EXISTS` AST node's address, a compact
/// encoding of the active graph, a fingerprint of the outer schema, and the outer row's
/// bindings restricted to the inner's own free-variable set, preserving unbound cells —
/// `crate::expr::definition_restriction_key`. Two outer rows with the SAME restriction
/// (every OTHER outer column may differ freely) share one evaluation.
pub(crate) type ExistsDefinitionMemoKey<I> =
    (usize, (u8, Option<I>), u64, crate::solution::RetainedRow<I>);

/// A memoized `EXISTS`/`NOT EXISTS` inner pattern together with the probe index built
/// over it. The inner pattern is evaluated unconstrained **once** per [`ExistsCacheKey`];
/// the `(shared, keyed, wild)` index is built once and reused to existence-probe every
/// outer row (see [`crate::binop::probe_has_match`]). This is what turns a `FILTER (NOT)
/// EXISTS` anti-join from N per-row index rebuilds into N O(1)/scan probes.
pub(crate) struct ExistsInner<I: ViewTermId = TermId> {
    /// The inner pattern's unconstrained result (outer-row-independent).
    pub inner: crate::workspace::SharedWorkspace<SolutionSeq<I>>,
    /// Shared columns between the outer schema and `inner.schema`, as
    /// `(outer_ordinal, inner_ordinal)` pairs (the probe's join key).
    pub shared: crate::AdmittedVec<(usize, usize)>,
    /// Inner rows fully bound on the shared columns, grouped by their key.
    pub keyed: crate::binop::JoinIndex<I>,
    /// Inner rows with an unbound shared column (compatible with any probe value).
    pub wild: crate::AdmittedVec<usize>,
}

/// One `EXISTS`/`NOT EXISTS` AST node's prepare-time analysis (Parts A–C of the `EXISTS`
/// decorrelation redesign): its Existential Normal Form, the first-witness-wrapped form
/// the definition path evaluates, and the fourth structural analysis table
/// (`crate::governor::soundness::analyze_pattern`) over it.
///
/// Computed lazily, once per distinct `EXISTS` AST node per evaluation, and cached on
/// [`EvalCtx::exists_prepared_cache`] — see that field's doc and `crate::enf`'s module doc
/// ("Prepare-seam choice") for why this is the chosen seam rather than
/// [`crate::engine::PlanCache`] construction.
pub(crate) enum PreparedExists {
    /// ENF law 4b folded the whole `EXISTS` to constant `false` — see `crate::enf::Enf`.
    FoldedFalse,
    /// A non-folded inner, normalized to Existential Normal Form.
    Pattern {
        /// The admitted body: ENF-normalized for ordinary emptiness queries,
        /// original algebra for evidence queries. Both strategies evaluate this
        /// same owner; evidence queries do not use the first-witness wrapper.
        normalized: crate::expr::PreparedPattern,
        /// `normalized` wrapped in `Slice { start: 0, length: Some(1) }` — the ENF
        /// law 4a proof sketch read in reverse (`crate::enf`'s module doc,
        /// "truncated-at-one-witness is complete for emptiness"): emptiness-preserving,
        /// so the definition path's per-row substituted evaluation may stop at the
        /// first witness without changing the boolean answer. Precomputed once here
        /// (not per outer row) so the per-row substitution walk never allocates the
        /// wrapper itself.
        witness_wrapped: crate::expr::PreparedPattern,
        /// The fourth structural analysis over `normalized` (Part B/C): free
        /// variables, certainly-bound variables, stateful-builtin presence, and what
        /// [`crate::governor::soundness::probe_admissible`] needs, per node.
        analysis: crate::workspace::SharedWorkspace<crate::governor::soundness::NodeAnalysisTable>,
        /// `normalized`'s own root free-variable set — `analysis`'s entry for
        /// `normalized` itself, copied out so the per-row correlation test
        /// (`crate::expr::exists`) need not re-look-up the table on every row.
        free_vars: VarSchema,
        /// `normalized`'s own root [`crate::governor::soundness::NodeAnalysis::has_stateful_builtin`]
        /// — copied out for the same reason as [`Self::Pattern::free_vars`]: a
        /// stateful builtin reachable anywhere in `normalized` (directly or through
        /// a nested `EXISTS`) means the μ-restriction memo
        /// ([`EvalCtx::exists_definition_memo`]) must be skipped on BOTH read and
        /// write for this site — two outer rows sharing a restriction key can still
        /// draw DIFFERENT stateful-builtin values (a fresh `RAND()`/`UUID()`/`BNODE()`
        /// per evaluation, `crate::parallel::function_is_builtin_stateful`'s doc), so
        /// caching one row's answer under the other would be observably wrong.
        stateful: bool,
        /// Every node address inside [`Self::normalized`] AND [`Self::witness_wrapped`],
        /// mapped ONE HOP straight to the corresponding node address in the ORIGINAL,
        /// un-normalized `pattern` the ledger already indexed — see
        /// [`crate::enf::ledger_source_map`]. [`crate::binop::eval_correlated`]'s `EXISTS`
        /// caller pushes this onto [`EvalCtx::correlated_node_maps`] for the span of the
        /// per-row evaluation, which is what makes the inner's charges land on real ledger
        /// ordinals instead of the enclosing `FILTER`/`BIND`; a nested `EXISTS` site read
        /// from this preparation carries it one hop further, to the plan
        /// ([`crate::deferred_exists::ExistsSite::plan_map`]). Empty whenever
        /// `ledger_source_map` declined to track this site's top-level shape (see its doc)
        /// — tracking then simply does not engage, exactly the behavior before this field
        /// existed.
        ledger_source: crate::workspace::SharedWorkspace<crate::expr::SubstitutionSourceMap>,
        /// The sites of the `EXISTS` bodies nested in [`Self::Pattern::witness_wrapped`],
        /// prepared by its first per-row substitution and kept here, with the tree they
        /// are read from, for every later one (see [`crate::deferred_exists`]).
        witness_sites: std::sync::OnceLock<
            crate::workspace::SharedWorkspace<crate::deferred_exists::NestedSites>,
        >,
        /// The same for [`Self::Pattern::normalized`], which is substituted when the
        /// first-witness wrap is suppressed or the probe is forced (both test-only seams).
        normalized_sites: std::sync::OnceLock<
            crate::workspace::SharedWorkspace<crate::deferred_exists::NestedSites>,
        >,
        /// What holds for [`Self::Pattern::normalized`] whatever row or outer schema
        /// reaches it, learned on the site's second visit, with the route history of
        /// the site's in-place requests (see [`crate::expr::SiteFacts`]).
        facts: crate::expr::SiteFacts,
    },
}

#[cfg(test)]
thread_local! {
    /// Test-only counter of [`PreparedExists::build`] calls: the deterministic observable
    /// `nested_exists_prepare_is_cached_across_rows` reads to prove a nested `EXISTS` site
    /// is prepared once per evaluation rather than once per outer row. THREAD-local rather
    /// than a process-global counter, so it is immune to two
    /// independent sources of cross-test interference `cargo test`'s default parallelism
    /// would otherwise introduce: another test's unrelated `EXISTS` evaluations running
    /// concurrently on a different thread, and this crate's OWN row-chunk worker fork
    /// (`EvalCtx::may_fork_row_loop`) — a test reading this counter runs its query with
    /// [`EvalOptions::force_sequential`] set so every reach of [`PreparedExists::build`]
    /// happens on the SAME thread the test itself is running on, and the thread-local keeps
    /// that thread's count from ever being touched by another test's thread.
    pub(crate) static PREPARED_EXISTS_BUILD_COUNT: std::cell::Cell<u64> =
        const { std::cell::Cell::new(0) };

    /// Test-only counter of strategy decisions an `EXISTS` site makes
    /// (`exists_prepared_decide` entries), thread-local for the same reason as
    /// [`PREPARED_EXISTS_BUILD_COUNT`]. It pins how often a row loop decides a site
    /// before it answers.
    pub(crate) static EXISTS_DECISION_COUNT: std::cell::Cell<u64> =
        const { std::cell::Cell::new(0) };

    /// Test-only witnesses that each resident fast path engages on the shape it claims:
    /// an `EXISTS` row resumed in place, a site read through its learned facts, an
    /// interned boolean read as its own effective boolean value, and an aggregate
    /// argument read straight from the row. Thread-local like the counters above; a test
    /// reads them under `force_sequential`.
    pub(crate) static IN_PLACE_ANSWER_COUNT: std::cell::Cell<u64> =
        const { std::cell::Cell::new(0) };
    pub(crate) static SITE_FACTS_READ_COUNT: std::cell::Cell<u64> =
        const { std::cell::Cell::new(0) };
    pub(crate) static BOOLEAN_SHORTCUT_COUNT: std::cell::Cell<u64> =
        const { std::cell::Cell::new(0) };
    pub(crate) static LONE_VARIABLE_READ_COUNT: std::cell::Cell<u64> =
        const { std::cell::Cell::new(0) };

    /// Test-only counter of fork-joins started ([`EvalCtx::lend_arena`]) by a context that
    /// holds `EXISTS` answers its workers do not inherit.
    pub(crate) static FORK_OVER_EXISTS_ANSWERS_COUNT: std::cell::Cell<u64> =
        const { std::cell::Cell::new(0) };
}

/// For the fork-safety walks: `Some(unsafe)` when `body` is a placeholder of `deferred`,
/// judged by the body or `LATERAL` operand it stands for; `None` for a body to be walked
/// as written.
fn placeholder_unsafe(
    deferred: &crate::deferred_exists::DeferredMap,
    body: &GraphPattern,
) -> Option<bool> {
    deferred
        .get(&(std::ptr::from_ref(body) as usize))
        .map(crate::deferred_exists::Deferred::parallel_unsafe)
}

impl PreparedExists {
    /// Build a [`PreparedExists`] for `pattern` — the walk `crate::expr::exists` calls
    /// through [`EvalCtx::prepared_exists`], never directly (that method owns the
    /// per-evaluation cache and the substituted-temporary ABA guard). Preparing a site
    /// walks its whole inner pattern — normalization, the source map, the structural
    /// analysis and the copies — over work lists, so a site reached deep in the
    /// evaluation, over a body of any depth, is prepared on the stack it has.
    #[cfg(test)]
    pub(crate) fn build(pattern: &GraphPattern) -> Self {
        Self::build_admitted(pattern, &crate::WorkspaceCapability::resident())
            .expect("resident EXISTS preparation failed")
    }
}

/// A cheap FNV-1a fingerprint of an outer schema's variables (names in column order),
/// for [`ExistsCacheKey`]. Two schemas with the same ordered variable list hash equal,
/// so the cached probe index is only reused against a matching outer-row layout.
pub(crate) fn schema_fingerprint(schema: &VarSchema) -> u64 {
    schema
        .vars()
        .iter()
        .fold(purrdf_hash::fnv::BASIS, |state, v| {
            // A 0xFF separator after each name (never a UTF-8 byte), so ["ab","c"] and
            // ["a","bc"] do not collide.
            purrdf_hash::fnv::fold(
                purrdf_hash::fnv::fold(state, v.as_str().as_bytes()),
                &[0xFF],
            )
        })
}

/// Spell one blank-node candidate as `{prefix}{stem}{n}`, omitting `prefix` when
/// [`EvalCtx::bnode_mint_prefix`] is `None`.
///
/// The shared mint seam uses this formatting rule for CONSTRUCT template blanks
/// (`stem = "c"`, [`crate::template::fresh_blank`]), `BNODE()` (`stem = "bnode"`,
/// [`crate::expr`]), PurRDF list constructors (`stem = "lc"`,
/// [`crate::list_fn::materialize_list`]), and SERVICE response blank identities
/// (`stem = "service"`, [`crate::remote`]). Formatting does not establish freshness:
/// [`EvalCtx::try_mint_blank_label`] checks the complete default-scope identity
/// and advances the counter past occupied candidates before returning a label.
pub(crate) fn minted_label(prefix: Option<&str>, stem: &str, n: u64) -> String {
    minted_text(prefix, stem, n, &crate::WorkspaceCapability::resident())
        .expect("resident blank label storage")
        .as_str()
        .to_owned()
}
pub(crate) fn minted_text(
    prefix: Option<&str>,
    stem: &str,
    n: u64,
    workspace: &crate::WorkspaceCapability,
) -> Result<purrdf_lex::allocation::SharedText, EvalError> {
    workspace.authored_text(&format_args!("{}{stem}{n}", prefix.unwrap_or("")))
}

/// The shared, dataset-aware BGP join-order cache: maps `(dataset stats fingerprint,
/// BGP shape key)` to a cached evaluation order. It lives on the engine and is threaded
/// into evaluation by reference, so it persists across queries — the static query
/// corpus re-plans each BGP once per dataset. In-memory engine state only; never
/// materialised as triples (Principle 12). A stale or colliding key is at worst a
/// suboptimal order (the reorder is a permutation of a commutative join), never an
/// incorrect result, so the fingerprint can be cheap.
pub type BgpOrderCache = std::sync::RwLock<DetHashMap<(u64, u64), Arc<[usize]>>>;

#[derive(Debug)]
pub(crate) struct EffectiveBase {
    pub(crate) value: String,
    _admission: crate::WorkspaceAllocation,
}

impl EffectiveBase {
    pub(crate) fn copy(
        value: &str,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<purrdf_core::small::Shared<Self>, EvalError> {
        let layout = purrdf_core::small::Shared::<Self>::allocation_layout();
        let bytes = layout
            .size()
            .checked_add(value.len())
            .ok_or(EvalError::WorkspaceBoundOverflow)?;
        let admission = workspace
            .charge(u64::try_from(bytes).map_err(|_| EvalError::WorkspaceBoundOverflow)?)?;
        let value = crate::workspace::string(value, "effective query base")?;
        purrdf_core::small::Shared::try_new(Self {
            value,
            _admission: admission,
        })
        .map_err(|_| EvalError::AllocationFailed {
            construct: "effective query base",
        })
    }
}

/// Whether the engine retains an operational workspace reservation for this drain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WorkspaceAdmission {
    Unpriced,
    Admitted,
}

/// Delivery ownership and the original finite-governor rollback boundary.
#[derive(Clone, Copy)]
enum CursorDelivery {
    Retained,
    Live,
    /// As `Live`, with each block as long as all the ones before it, so that a long search
    /// does not pay for every row as a block.
    Growing,
    CommitUnits,
}

impl CursorDelivery {
    fn consumes(self) -> bool {
        !matches!(self, Self::Retained)
    }

    fn requires_commit_units(self) -> bool {
        matches!(self, Self::CommitUnits)
    }

    /// Whether the rows of a block stay part of the answer when a governor ends the
    /// evaluation that filled it.
    fn keeps_found_rows(self) -> bool {
        matches!(self, Self::Growing | Self::CommitUnits)
    }

    /// How rows leave an evaluation as they are found: in committed units where a stop
    /// signal or a caller's ceiling can end it, and one block at a time otherwise.
    fn for_rows<D: DatasetView + Sync>(ctx: &EvalCtx<'_, D>) -> Self {
        if ctx.stop_signal().is_some() || Self::has_ceiling(ctx) {
            Self::CommitUnits
        } else {
            Self::Live
        }
    }

    /// Whether a caller's ceiling can end the evaluation.
    fn has_ceiling<D: DatasetView + Sync>(ctx: &EvalCtx<'_, D>) -> bool {
        ctx.governor_state().is_some_and(|state| {
            state.is_engaged_in(purrdf_core::ResourceDimension::LiveBytes)
                || crate::governor::CALLER_SETTABLE_DIMENSIONS
                    .into_iter()
                    .any(|dimension| {
                        !(dimension == purrdf_core::ResourceDimension::UdfDepth
                            && ctx.user_functions.is_empty())
                            && state.caller_ceiling(dimension).is_some()
                    })
        })
    }
}

/// The mutable evaluation context threaded through [`eval`].
///
/// Generic over the read view `D` (the storage-backend seam): the evaluator drives
/// the dataset entirely through the [`DatasetView`] trait, so any backend whose id
/// type is the production [`TermId`] (`D::Id = TermId`) plugs in unchanged. The
/// binding/solution id space is still concrete `TermId` in this layer; a backend with
/// its own id space bridges to `TermId` before this boundary. `D` defaults to
/// [`RdfDataset`], so the bare spelling `EvalCtx<'d>` names the production
/// instantiation everywhere it did before.
pub struct EvalCtx<'d, D: DatasetView + Sync = RdfDataset> {
    /// One original hard-membership owner lent to actual producer invocations.
    pub(crate) candidate_scope: Option<&'d dyn crate::CandidateScope>,
    /// The frozen read view being queried, driven through the [`DatasetView`] trait.
    pub dataset: &'d D,
    /// The engine retains a certified workspace reservation through its drain.
    pub(crate) bounded_workspace: WorkspaceAdmission,
    /// Shared live-capacity account; nested execution retains the same owner.
    pub(crate) workspace: crate::workspace::QueryWorkspace<D::ReadError>,
    /// Erased grant shared with native producers and differently typed child views.
    pub(crate) growth: crate::WorkspaceCapability,
    /// Original per-claim declarations and the lazily materialized query table.
    pub(crate) evidence_input: Option<crate::evidence_exec::EvidenceInput<'d, D::Id>>,
    /// Native-only records lazily share the same admission home as source records.
    native_evidence: std::sync::Mutex<Option<crate::evidence_exec::EvidenceOwner>>,
    /// Original final WHERE rows for non-SELECT evidence publication. Child
    /// contexts start without a receipt; their scratch ids never enter a parent.
    pub(crate) evidence_answer: Option<SolutionSeq<D::Id>>,
    /// Actual invocation-local search scopes, published on their original bag.
    pub(crate) evidence_search: Option<crate::AdmittedVec<crate::evidence_exec::RowEvidence>>,
    /// Exact top-level verdict request, consumed at its actual answer pattern.
    pub(crate) evidence_verdict: Option<purrdf_core::evidence::AnswerRequest>,
    /// The exact verdict which stopped the original answer producer, if any.
    pub(crate) evidence_stop: Option<purrdf_core::evidence::WitnessVerdict>,
    pub(crate) annotation_range: Option<crate::expr::AnnotationRanges>,
    pub(crate) bgp_cursor_sources: Option<crate::bgp::BgpSourceFactory<D>>,
    cursor_delivery: CursorDelivery,
    cursor_buffering: Option<cursor_buffering::BufferingTrace>,
    /// Original query-owned reverse identities, shared only over this same view.
    term_lookup: TermLookup<D::Id>,
    /// The per-query interner for terms computed during evaluation (BIND, VALUES,
    /// aggregate output, arithmetic/string-function results).
    pub scratch: ScratchInterner,
    /// Dynamic computed owners survive with the arena values they admitted.
    computed_admission: Vec<crate::WorkspaceAllocation>,
    computed_admission_storage: Option<crate::WorkspaceAllocation>,
    /// The graph currently in scope (set by `GRAPH`; the default graph at the root).
    /// At the root this is `GraphMatch::Default`, which `active_dataset` resolves to
    /// either the store default graph or a `FROM`/`USING`-merged default graph.
    pub active_graph: GraphMatch<D::Id>,
    /// The SPARQL active dataset (§13): how `active_graph == Default` is sourced and
    /// which named graphs `GRAPH` may address. Set from a query's `FROM` clause (the
    /// query path) or an UPDATE op's `USING` / `WITH` (the update path).
    pub(crate) active_dataset: ActiveDataset<D::Id>,
    /// A shared monotonic candidate counter for `BNODE()`, CONSTRUCT template
    /// blanks, PurRDF list constructors and SERVICE response blank identities.
    /// Occupied candidates consume counter values without producing fresh blanks.
    pub bnode_counter: u64,
    /// An optional caller-supplied deterministic prefix for every blank-node label
    /// this evaluation mints. Candidates are `{prefix}{stem}{n}` for the fixed
    /// stems `c`, `bnode`, `lc` and `service`; `None` omits the prefix.
    /// Vacancy checks use the complete default-scope identity, so changing a
    /// prefix can change which counter values are skipped. Prefix selection uses
    /// no time, RNG or iteration-order input. The SHACL rules engine supplies its
    /// encoded per-focus-node identity tags (see [`Self::with_bnode_mint_prefix`]).
    pub bnode_mint_prefix: Option<purrdf_lex::allocation::SharedText>,
    /// The row ordinal of the solution currently being extended, set by
    /// [`crate::expr::begin_extend_child_with_owner`] right before it evaluates that row's
    /// expression. `BNODE(strExpr)` (SPARQL 1.1 §17.4.2.9) uses this to
    /// memoize per-solution: the row/argument pair identifies "the same query
    /// solution" across the chain of `Extend` nodes one `SELECT`'s
    /// `(expr AS ?v)` list (or a `WHERE`-clause `BIND`) lowers to, since each
    /// `Extend` maps the SAME ordered row sequence 1:1 with no row dropped,
    /// added, or reordered between them.
    pub(crate) current_row: u64,
    /// Per-solution memo for `BNODE(strExpr)`, keyed by `(current_row, argument
    /// string)`: two calls with an equal argument at the same row ordinal reuse
    /// the same minted blank (SPARQL 1.1 §17.4.2.9); the zero-argument `BNODE()`
    /// form bypasses this entirely and always mints fresh. Query-scoped like the
    /// other caches on this context — never cleared mid-query, since a later row
    /// never revisits an earlier row's ordinal within the same `Extend` chain.
    pub(crate) bnode_memo:
        crate::AdmittedMap<(u64, purrdf_lex::allocation::SharedText), SolutionTerm<D::Id>>,
    /// The evaluation-time value of NOW() — an xsd:dateTime, selected once at
    /// context construction from the caller's input or the host wall clock so
    /// all calls in a query return the same instant (SPARQL 1.1 §17.4.5.1).
    pub now: purrdf_xsd::XsdValue,
    /// `SplitMix64` PRNG state for RAND()/UUID()/STRUUID(), seeded once at context
    /// construction from the caller's input or real OS/platform entropy.
    pub rng_state: u64,
    /// Tunable evaluation behavior (see [`EvalOptions`]). Production default.
    pub options: EvalOptions,
    /// Whether `=` answers `false`, rather than a type error, for a language-tagged
    /// string against a literal of an unrecognized datatype or an ill-typed one (see
    /// [`QueryOptions::disjoint_language_strings`](crate::QueryOptions::disjoint_language_strings)).
    /// [`LanguageStringEquality::Core`] (the default) is the core SPARQL 1.2
    /// `sameValue` answer.
    pub(crate) language_strings: LanguageStringEquality,
    /// The caller-supplied standpoint predicate table (see
    /// [`StandpointPredicates`]) read by `heldIn` and loss-aware
    /// `CONSTRUCT`. `None` (the default) means no table is configured:
    /// `heldIn` then hard-errors and `CONSTRUCT` cannot attribute a dropped
    /// annotation to a standpoint scope — deliberately, since these are domain
    /// predicates from the caller's ontology, never engine defaults.
    pub standpoint_predicates: Option<Arc<StandpointPredicates>>,
    /// The caller-supplied loss-declaration vocabulary (see [`LossVocabulary`])
    /// used by loss-aware `CONSTRUCT`. `None` (the default) means loss
    /// declarations are inactive: a dropped reifier is projected silently, like
    /// a plain `CONSTRUCT`.
    pub loss_vocabulary: Option<Arc<LossVocabulary>>,
    /// Memoized `EXISTS`/`NOT EXISTS` inner patterns **and their probe index**
    /// ([`ExistsInner`]), keyed by [`ExistsCacheKey`]. The inner eval and the index
    /// over it are outer-row-independent, so this turns `expr::exists`'s per-row
    /// re-evaluation *and* per-row index rebuild into a single build per site.
    /// Naturally per-query: a fresh [`EvalCtx`] is built for each `query()` call.
    pub(crate) exists_inner_cache: crate::AdmittedMap<
        ExistsCacheKey<D::Id>,
        crate::workspace::SharedWorkspace<ExistsInner<D::Id>>,
    >,
    /// Per-query cache of [`PreparedExists`] (ENF normal form, the first-witness-wrapped
    /// form, and the fourth structural analysis table) for the `EXISTS`/`NOT EXISTS`
    /// bodies that are NOT nodes of the evaluation's tree ([`Self::plan`]) — a body inside
    /// a prepared, normalized `EXISTS` tree — and for the bodies of the tree whose values
    /// are rewritten between evaluations, keyed by the body's immutable address. Any other
    /// body of the tree keeps its preparation on its [`crate::plan::ExistsSite`] instead.
    /// An entry is never removed, so a node inside a preparation has an address no other
    /// node takes while this context lives; [`Self::exists_inner_cache`] and
    /// [`Self::exists_definition_memo`] are keyed by such addresses.
    /// Populated lazily, once per distinct site — see [`Self::prepared_exists`], the sole
    /// accessor, for the substituted-temporary ABA guard this cache observes: like
    /// [`Self::exists_inner_cache`], it is neither read nor written inside a substituted
    /// window. A nested `EXISTS` inside a per-row copy does not need it: the copy holds a
    /// placeholder whose body was prepared once, from the written body, and kept by the
    /// preparation (or plan node) the body was read from (see [`crate::deferred_exists`]).
    pub(crate) exists_prepared_cache:
        crate::AdmittedMap<usize, crate::workspace::SharedWorkspace<PreparedExists>>,
    /// The `EXISTS` definition path's μ-restriction memo: `key = μ` restricted to the
    /// inner's own correlated-variable set (from [`PreparedExists::free_vars`]), `value =
    /// the boolean answer`. So `k` distinct restrictions across `N` outer rows evaluate the
    /// (substituted, first-witness-wrapped) inner exactly `k` times, never `N` — see
    /// `crate::expr::exists`'s doc for the full complexity contract. Per-evaluation, like
    /// [`Self::exists_inner_cache`]'s lifecycle: never cleared mid-query, and bypassed
    /// (read and write both) while [`Self::in_substituted_exists`] is set, for the same ABA
    /// reason.
    pub(crate) exists_definition_memo: crate::AdmittedMap<ExistsDefinitionMemoKey<D::Id>, bool>,
    /// Sparse non-default records for the same original restriction memo.
    /// No entry or storage is born on the ordinary boolean path.
    pub(crate) exists_evidence_memo:
        crate::AdmittedMap<ExistsDefinitionMemoKey<D::Id>, crate::evidence_exec::RowEvidence>,
    /// Explicit native law and current finite bounds; absent means compatibility.
    pub(crate) xpath_regex: Option<Selection>,
    /// Successful native programs only, with bounded retained payload and entries.
    pub(crate) xpath_regex_cache: crate::xpath_regex::Cache,
    /// Lazily-resolved solution terms for the `xsd:boolean` literals `"false"` /
    /// `"true"` (indexed by `usize::from(bool)`), so per-row boolean expression
    /// results skip the value-hash intern probe. Interning is deterministic per
    /// `(dataset, scratch)` — the dataset is pinned for the context's lifetime and
    /// the scratch interner dedups by value — so the cached term is bit-identical
    /// to what a fresh intern would return.
    pub(crate) cached_bool_terms: [Option<SolutionTerm<D::Id>>; 2],
    /// Per-query memo of the parsed XSD value of a dataset literal, keyed by its
    /// `TermId`. `FILTER`/comparison hot paths (`compare`/`equal`/`ebv_term`) parse
    /// the same `Existing(TermId)` literal's lexical form via `parse_by_iri` on
    /// every row; a 30k-row `?age > 40` re-parses ~60 distinct ages 30k times. The
    /// lexical form and datatype are immutable for a fixed id, so the parse is a
    /// pure function of the id — memoizing it (including the `None` "not an XSD
    /// value" outcome) collapses per-row re-parsing to one parse per distinct id.
    /// Naturally per-query. Only dataset (`Existing`) ids are cached; computed
    /// scratch values are ephemeral and stay on the borrowed-view path.
    pub(crate) xsd_parse_cache:
        crate::parsed_value::ParsedCache<crate::parsed_value::ParseKey<D::Id>>,
    /// Parses of the constant operands a program interned into the scratch table
    /// (unbounded evaluation only), so a constant is parsed once per query rather
    /// than once per row. Fresh in every fork, like `xsd_parse_cache`.
    pub(crate) constant_parses: crate::parsed_value::ConstantParses,
    /// The `SERVICE` federation source, if one is injected. `None` in
    /// the default engine path: a non-silent `SERVICE` then hard-fails. Tests and
    /// the conformance harness inject an in-memory source via [`EvalCtx::with_remote`].
    pub(crate) remote: Option<&'d (dyn crate::remote::ServiceResolver + Sync)>,
    /// The shared, dataset-aware BGP join-order cache, if one is injected. `None` for
    /// a directly-built context (e.g. a unit test): planning then runs every BGP, which
    /// is semantically identical — just not memoised. The engine injects its own cache
    /// via [`EvalCtx::with_order_cache`] so the static query corpus re-plans once per
    /// dataset. The order itself is computed, never materialised as triples
    /// (Principle 12).
    pub(crate) bgp_order_cache: Option<crate::plan_cache::OrderCacheRef<'d>>,
    /// Quads invented during evaluation by value-constructing builtins
    /// (`listSlice`/`listConcat` mint fresh `rdf:List` cells). A SPARQL
    /// expression returns one term, so the new cells are buffered here and surface at
    /// the result boundary — but only the cells **reachable from the surviving result
    /// rows** ([`Self::reachable_constructed`]): a list minted on a row later pruned by
    /// `FILTER`/`DISTINCT`/`LIMIT`/etc. must not leak orphaned cells.
    /// [`crate::construct::eval_construct`] folds the reachable set into the CONSTRUCT
    /// output, and the native `query` egress into `SparqlResult::Solutions::aux`. Empty
    /// whenever no constructing builtin ran.
    pub(crate) constructed: crate::workspace::ConstructedCells,
    /// `true` while evaluating a per-outer-row correlated-`EXISTS` substituted
    /// temporary pattern (see `expr::exists`'s correlated branch). That
    /// temporary's `Expression`/`GraphPattern` nodes are heap-allocated fresh for
    /// the current outer row and dropped at the end of it — they do NOT outlive
    /// this context's `query()` call — so a per-row copy's OWN address is never a sound
    /// cache key: a later row's allocation can reuse a dropped node's address (the ABA
    /// hazard), and a hit keyed by it would return an earlier row's answer.
    ///
    /// This crate keeps exactly THREE address-keyed, per-query caches subject to that
    /// hazard — [`Self::exists_prepared_cache`], [`Self::exists_inner_cache`],
    /// [`Self::exists_definition_memo`] — none of them deleted, disabled, or replaced by
    /// this flag; each one stays exactly as lazy, address-keyed, and per-evaluation as its
    /// own doc describes. What this flag changes is narrower than "bypass the cache
    /// class": none of the three can tell a per-row temporary's address from a real one,
    /// so all three skip both the read and
    /// the write, unconditionally, whenever this flag is set — a fresh, unshared answer
    /// every reach, same as before this field existed. The nested `EXISTS` sites a copy
    /// defers are kept elsewhere: on the preparation whose tree holds them, or on
    /// [`Self::plan_exists_sites`] for a plan node — never under a copy's address.
    pub(crate) in_substituted_exists: bool,
    /// The stable owner of the innermost copied substitution window. A VM link
    /// inside that window records a checked path into this tree instead of
    /// retaining a borrow into a movable continuation frame.
    pub(crate) active_copied_pattern: Option<crate::expr::PreparedPattern>,
    /// Stack of correlated-substitution ledger maps, innermost (most recently entered)
    /// last — see [`crate::expr::SubstitutionSourceMap`].
    ///
    /// Pushed by [`Self::enter_substituted_exists`] when [`crate::binop::eval_correlated`]
    /// substitutes a `LATERAL` right operand whose source node IS a plan node (a
    /// correlated `EXISTS` inner pushes nothing — it has no plan identity to preserve). Two
    /// readers: [`Self::resolve_ledger_ordinal`] walks this stack innermost-first at
    /// evaluation time so a `LATERAL` nested inside another `LATERAL`'s per-row substituted
    /// copy chains through BOTH maps back to a real ordinal, rather than one window's map
    /// silently shadowing the other's; [`crate::binop::eval_correlated`] reads only its
    /// TOP (via `.last()`), BEFORE pushing the map it is about to build, as the `enclosing`
    /// window [`crate::expr::substitute_pattern_tracked`]'s walk resolves synthetic nodes
    /// against at construction time — see [`crate::expr::SubstitutionSource`]'s doc for why
    /// that second reader is what actually keeps a nested `LATERAL` from over-counting rows,
    /// with this stack's runtime chase now mostly a same-answer fallback. A stack, not a
    /// single slot merged in place, because both the outer and the inner window's map are
    /// simultaneously live for the whole time the inner one is being evaluated.
    pub(crate) correlated_node_maps: crate::expr::CorrelatedMaps,
    /// The placeholders of the per-row substituted copy being evaluated — each a nested
    /// `EXISTS` body the substitution walk left for its own evaluation to substitute (see
    /// [`crate::deferred_exists`]) — keyed by the placeholder's address. `None` outside a
    /// substituted window, and inside one whose copy holds no `EXISTS`. Set and restored
    /// by [`Self::enter_substituted_exists`], so it always names the innermost window: a
    /// copy's placeholders are reachable only while that copy is the one being evaluated.
    pub(crate) deferred_exists:
        Option<crate::workspace::SharedWorkspace<crate::deferred_exists::DeferredMap>>,
    /// The sites of the nested `EXISTS` bodies of every plan node a `LATERAL` substitutes
    /// (a preparation keeps its own), so each is prepared once per evaluation however many
    /// left rows substitute the node. SHARED with every forked worker (see
    /// [`crate::deferred_exists::PlanSites`]). Created by the first `LATERAL` that needs it,
    /// so an evaluation without one allocates nothing for it.
    pub(crate) plan_exists_sites:
        Option<crate::workspace::SharedWorkspace<crate::deferred_exists::PlanSites>>,
    /// The endpoints enclosing group joins, `OPTIONAL`s and `MINUS`es list for the
    /// variable-endpoint `SERVICE` clauses in their right operands, innermost last — see
    /// [`crate::service_endpoints`]. Empty outside such an operand, which is always, for
    /// a query without a variable endpoint.
    pub(crate) endpoint_frames: crate::service_endpoints::EndpointFrames<D::Id>,
    /// The numbered tree of the pattern being evaluated: its shape (the variable-endpoint
    /// `SERVICE` analysis, the `EXISTS` sites) and the key its node ids are read against.
    /// Installed with the tree by every evaluation entry ([`prepare_query_context`],
    /// [`eval`], an UPDATE's `WHERE`); `None` on a context no entry prepared, which then
    /// has no variable-endpoint analysis and no tree-resident `EXISTS` preparations.
    pub(crate) plan: Option<crate::plan::PlanHandle>,
    /// Eligibility-only numbering of a temporary evaluated Join subtree. Its
    /// owner keeps the AST alive until the scoped evaluation returns; this is
    /// restored before that owner drops. Source ordinals, expression sites,
    /// SERVICE analysis and cap licences continue to read [`Self::plan`].
    positive_shape: Option<crate::plan::PlanHandle>,
    /// Deterministic test observation of temporary classification, without runtime storage.
    #[cfg(test)]
    temporary_positive_numberings: usize,
    /// The query's effective base IRI (see [`purrdf_sparql_algebra::Query::base_iri`]),
    /// set once per `evaluate_query` call. `IRI()`/`URI()` resolves a relative-reference
    /// string argument against this (SPARQL 1.1 §17.4.2.6); `None` means no base was
    /// ever supplied (an explicit `BASE` decl nor a caller document base), so a
    /// relative argument cannot be resolved and the call is a type error.
    pub(crate) base_iri: Option<purrdf_core::small::Shared<EffectiveBase>>,
    /// The caller-injected SHACL-AF function table (`sh:SPARQLFunction`).
    /// [`crate::user_fn::UserFunctionRegistry::EMPTY`] (the default) means no user
    /// functions are declared: a call-position IRI unknown to the closed `PurrdfFn`
    /// set then falls through to the XSD-cast / unsupported path exactly as before.
    /// Borrowed for the dataset lifetime (like
    /// [`Self::remote`]/[`Self::bgp_order_cache`]), so carrying it is a `Copy`
    /// pointer, never a clone.
    pub(crate) user_functions: &'d crate::user_fn::BoundFunctionRegistry,
    /// Immutable geographic reference, operation and numerical policy selection.
    pub(crate) geo: &'d purrdf_geo_kernel::GeoProfile,
    /// The request's explicit invocation law, borrowed without allocating on
    /// healthy paths and inherited by function children and parallel workers.
    pub(crate) user_function_admission: Option<Arc<dyn crate::user_fn::UserFunctionAdmission>>,
    /// The caller-injected property-function table.
    /// [`crate::property_fn::PropertyFunctionRegistry::EMPTY`] (the default) means
    /// no relation is registered: a predicate IRI only reaches this table when the
    /// parser already lowered it to a
    /// [`purrdf_sparql_algebra::GraphPattern::PropertyFunction`]
    /// under a caller-configured namespace, and an unresolved call is the same
    /// failure regardless of whether the empty table was ever explicitly attached.
    /// Borrowed for the dataset lifetime like [`Self::user_functions`], so carrying
    /// it is a `Copy` pointer, never a clone.
    pub(crate) property_functions: &'d crate::property_fn::PropertyFunctionRegistry<'d>,
    pub(crate) shapes: &'d crate::shapes::ShapeRegistry,
    pub(crate) shape_state: crate::shapes::runtime::ShapeState<D::Id>,
    pub(crate) bucketed_group: Option<usize>,
    pub(crate) window_bgp: Option<(usize, crate::shapes::window::WindowSpec)>,
    pub(crate) ordinal_barriers: crate::shapes::barrier::BarrierState<D::Id>,
    /// Original complete bags for a currently executing certified dictionary
    /// region. Scoped workers share this immutable owner; nothing outlives AST use.
    pub(crate) expanded_dictionary: Option<
        crate::workspace::SharedWorkspace<crate::shapes::dictionary::Materialization<D::Id>>,
    >,
    /// The caller-injected custom-aggregate table.
    /// [`crate::agg_fn::AggregateRegistry::EMPTY`] (the default) means no aggregate
    /// is registered: an `AggregateFunction::Custom(iri)` call only reaches this
    /// table at evaluation time after `crate::property_fn_plan::plan_query`'s
    /// prepare-time walk has already admitted it against the SAME registry (see
    /// `crate::engine::check_plan_matches_relations`'s aggregate-identity check),
    /// so an unresolved call here is a defense-in-depth repeat of that refusal,
    /// never the normal path. Borrowed for the dataset lifetime like
    /// [`Self::property_functions`], so carrying it is a `Copy` pointer, never a
    /// clone.
    pub(crate) aggregates: &'d crate::agg_fn::AggregateRegistry,
    /// The current logical UDF depth, inherited by child calls and host reentry.
    pub(crate) udf_depth: u32,
    /// The caller's inclusive logical ceiling; `None` permits any represented depth.
    pub(crate) max_udf_depth: Option<u64>,
    /// The precision an `xsd:integer`/`xsd:decimal` quotient is formed at
    /// ([`purrdf_xsd::exact::DivisionPolicy`]), supplied per query through
    /// [`QueryOptions::division`](crate::QueryOptions::division) and shared by `/`
    /// and `AVG` alike, so `SUM(?x) / COUNT(?x)` and `AVG(?x)` are one quotient.
    pub(crate) division: purrdf_xsd::exact::DivisionPolicy,
    /// Set on a worker of a forked row loop: where this worker's arbitrary-precision
    /// charges go instead of the shared governor state, so the loop's commit charges
    /// them in source order (see [`crate::row_checkpoint::ExactDeferral`]). `None` on
    /// every other context, which charges directly.
    pub(crate) exact_deferral: Option<crate::row_checkpoint::WorkerDeferral>,
    /// The frozen graph a dataset-aware (expression-bodied) user function's body is
    /// evaluated against — the `focusGraph` of SHACL 1.2 SPARQL Extensions §7.3,
    /// supplied per query through
    /// [`QueryOptions::focus_graph`](crate::QueryOptions::focus_graph).
    ///
    /// `None` — the default, and every ordinary query — means no such function can be
    /// called: `user_fn::eval_expr_function` refuses the call rather than
    /// answering it from a graph it never read. It is deliberately NOT derived from
    /// [`Self::dataset`]: `D: DatasetView` carries an associated `Id` type, so a
    /// generic view cannot be erased behind a trait object, and a backend that has no
    /// frozen `RdfDataset` behind it has no focus graph to give.
    ///
    /// Held as a borrow for the dataset lifetime (like [`Self::user_functions`]), so
    /// carrying it is a `Copy` pointer and a forked worker or a function-body child
    /// context inherits the SAME graph its parent is querying — never a snapshot taken
    /// at some earlier time.
    pub(crate) focus_graph: Option<&'d Arc<RdfDataset>>,
    /// The caller-supplied execution governors in force, if any. `None` — the default —
    /// is an **ungoverned** execution: no ceiling can be exceeded and no stop signal can
    /// fire, so [`Self::stop_check`] short-circuits on one null test and evaluation does
    /// exactly the work it did before governors existed.
    ///
    /// Held behind an immutable shared owner rather than by value so a forked worker shares the ONE
    /// live accounting state instead of a copy: a per-worker copy would multiply the
    /// budget by the thread count, invisibly.
    pub(crate) governors: Option<crate::workspace::SharedWorkspace<GovernorState>>,
    /// The one-shot cell through which a governor trip inside an expression-embedded
    /// `EXISTS` reaches the operator that owns the expression (see
    /// [`ExpressionBarrier`]). Shared with every forked worker context, so a
    /// worker's observation is not lost when the worker's context is dropped.
    pub(crate) expression_barrier: ExpressionBarrier,
    /// The answer-cap / `LIMIT` pushdown for the plan being evaluated: the row ceiling
    /// past which each node's work cannot affect the query's answer.
    ///
    /// `None` — the default — is "no ceiling anywhere", which is every query with neither
    /// a `LIMIT` on the active subtree nor a caller answer cap. A root answer cap installs
    /// one plan for the execution; semantic slices install theirs lazily and remove it
    /// when their subtree returns. Either form is shared by [`Arc`] with every forked
    /// worker, because a worker evaluating part of a node's rows is under the same ceiling
    /// the node is.
    pub(crate) cap_pushdown: Option<crate::workspace::SharedWorkspace<CapPushdown>>,
    /// The algebra node currently being evaluated, as the installed
    /// [`Self::cap_pushdown`] numbers it — `None` when no pushdown is installed or it
    /// numbers no such node. Set by [`Self::enter_node`] and restored on the way out.
    ///
    /// A plain `Copy` value so that a fork copies it: a worker reads the ceiling of the
    /// node its parent was evaluating.
    pub(crate) cap_at: Option<(crate::plan::TreeKey, crate::plan::NodeId)>,
    /// The per-node charge ledger, when one is installed. `None` on every ordinary query;
    /// the EXPLAIN path installs one.
    pub(crate) ledger: Option<crate::workspace::SharedWorkspace<ChargeLedger>>,
    /// The ledger ordinal of the nearest enclosing **plan** node.
    ///
    /// A plain `Copy` value so that a fork copies it: a worker charges the node its parent
    /// was charging, which is what makes the ledger's per-node totals independent of how
    /// the work was split. Distinct from [`Self::cap_at`] because not every pattern the evaluator
    /// enters is in the plan: a correlated `EXISTS` builds a substituted temporary tree
    /// per outer row, and a SHACL-AF function body is a separate query entirely. Those
    /// have no ordinal, so this cursor does not move for them and their charges accrue to
    /// the operator that owns the expression — which is what makes the ledger's fuel
    /// column sum to the evidence's fuel total exactly.
    pub(crate) ledger_node: crate::plan::NodeId,
    /// What holds at the current node besides its ids, in one byte, because this context sits
    /// in the frame of each nested evaluation.
    node_facts: NodeFacts,
    /// What the relations this execution invoked attested about the indexes behind them
    /// — see [`crate::witness`] for the record and why it is a set-and-count ledger.
    ///
    /// OWNED, not shared behind a lock. A fork gives its child an EMPTY witness and the
    /// child's is merged back after the join, which is sound because
    /// [`RelationWitness::merge`] is commutative and associative; putting a `Mutex` here
    /// instead would mean taking a lock once per driving row, inside the parallel row
    /// loop, to protect data that needs no ordering — exactly the contention
    /// [`Self::fork_for_worker`] exists to avoid.
    pub(crate) witness: RelationWitness,
    /// Whether this execution's entry point has somewhere to PUT [`Self::witness`].
    ///
    /// Not a caller preference and not a verbosity setting: it is a fact about the
    /// return type the execution will be materialized into. The governed query lane
    /// returns a [`RelationIdentity`](crate::RelationIdentity), which carries the
    /// witness, so it sets this. The ungoverned query lane returns a bare
    /// `SparqlResult`, and the UPDATE lanes return an outcome with no relation evidence
    /// on it at all, so they leave it `false`.
    ///
    /// What it arms is the refusal in `crate::property_fn_eval`: a relation that
    /// declares its index was NOT whole can be *reported* when there is a receipt to
    /// report it on, and must be *refused* when there is not — see
    /// [`EvalError::RelationIncomplete`](crate::EvalError::RelationIncomplete) for why
    /// handing back an unlabelled short bag is the one option that is never available.
    ///
    /// It also gates the WORK of witnessing, not only its effect. While this is `false`
    /// the property-function seam neither asks a cursor for its
    /// [`generation`](crate::PfCursor::generation) nor folds anything into
    /// [`Self::witness`], because both would be paid once per driving row for a ledger
    /// that dies with this context unread. The service-level read is deliberately NOT
    /// gated: the refusal above depends on it, so it happens on every lane.
    pub(crate) witnessing: bool,
}

/// The ordinary inclusive logical UDF ceiling. Callers can replace or remove it.
pub(crate) const DEFAULT_UDF_DEPTH: u64 = 32;

/// Compile-time proof that [`EvalCtx`] is `Send + Sync`, so a future parallel
/// worker can hold `&EvalCtx`/build its own from a shared `&'d RdfDataset`
/// across threads. Every field must stay `Send + Sync` for this to hold — the
/// `Rc`/`RefCell` fields that used to block it were switched to `Arc`/`RwLock`
/// and `remote`'s trait object was given an explicit `+ Sync` bound precisely
/// so this assertion compiles.
const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<EvalCtx<'static>>();
};

impl<D: DatasetView + Sync> core::fmt::Debug for EvalCtx<'_, D> {
    /// Summarized: the injected `SERVICE` source (`remote`) is a plain `dyn`
    /// trait object and the per-query caches are noise, so only the scalar
    /// evaluation state is shown.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("EvalCtx")
            .field("active_graph", &self.active_graph)
            .field("bnode_counter", &self.bnode_counter)
            .field("bnode_mint_prefix", &self.bnode_mint_prefix)
            .field("now", &self.now)
            .field("rng_state", &self.rng_state)
            .field("options", &self.options)
            .field("standpoint_predicates", &self.standpoint_predicates)
            .field("loss_vocabulary", &self.loss_vocabulary)
            .finish_non_exhaustive()
    }
}

/// What holds at the node being evaluated besides its ids: one byte of independent facts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NodeFacts(u8);

impl NodeFacts {
    /// Whether the current node's own committed-output rows/cells ARE
    /// [`EvalCtx::ledger_node`]'s true output for this evaluation, and should therefore be
    /// added to its ledger `rows`/`cells` columns.
    ///
    /// `true` for every ordinary (non-substituted) plan node — a real node's own output
    /// always is its own true output — and moves together with [`EvalCtx::ledger_node`] in
    /// [`EvalCtx::enter_node`]/[`EvalCtx::leave_node`], staying put whenever the cursor does.
    /// Inside a `LATERAL` right operand's per-row substituted copy it can be `false`: a
    /// Values-Insertion wrapper's own children (the leaf's unconstrained re-scan, the
    /// one-row `VALUES` table) still charge [`EvalCtx::ledger_node`]'s FUEL — that work
    /// really happened and has nowhere else to go — but only the node
    /// [`crate::expr::SubstitutionSource::counts_rows`] marks as `true` (the wrapper
    /// itself, or a plain unwrapped copy) may add to its row/cell columns. Without this
    /// split, `LATERAL`'s RHS `rows` becomes a composite of three different nodes'
    /// outputs printed beside an estimate that predicts only one of them — see
    /// [`crate::expr::SubstitutionSource`]'s doc.
    const COUNTS_ROWS: u8 = 1;
    /// Whether an operator above the node being evaluated, or that node for its operand,
    /// selects rows by position
    /// ([`crate::governor::soundness::ChildEdge::selects_by_position`]). Rows that are not
    /// the first ones prove nothing there.
    ///
    /// Each node adds its own edge in [`EvalCtx::enter_node`], so a substituted copy and a
    /// slice of a subquery count like any other node, at a constant cost for each. A fork
    /// copies it. A function body starts without it: it is another query, and like an
    /// `EXISTS` body it passes on no rows once it is cut short.
    const SELECTED: u8 = 2;
    /// An ordinary plan node with no selection above it.
    const ORDINARY: Self = Self(Self::COUNTS_ROWS);

    const fn has(self, fact: u8) -> bool {
        self.0 & fact != 0
    }

    const fn set(&mut self, fact: u8, holds: bool) {
        self.0 = if holds { self.0 | fact } else { self.0 & !fact };
    }
}

/// The cursors [`EvalCtx::enter_node`] saves and [`EvalCtx::leave_node`] restores: the
/// node the installed pushdown reads its ceiling at, the ledger node, and the facts of the
/// current node.
pub(crate) type NodeCursors = (
    Option<(crate::plan::TreeKey, crate::plan::NodeId)>,
    crate::plan::NodeId,
    NodeFacts,
);

/// RAII guard returned by [`EvalCtx::enter_substituted_exists`] and the temporary
/// positive-eligibility scope; see there for
/// why the flag it manages exists and what composes correctly because this is
/// a guard rather than the two hand-rolled save/restore pairs it replaces
/// (formerly one in `binop::eval_lateral`, one in `expr::exists`'s correlated
/// branch — both now the single seam [`crate::binop::eval_correlated`]).
///
/// Derefs to the wrapped [`EvalCtx`] so the guarded evaluation call reads as
/// ordinary `&mut EvalCtx` use; [`Drop::drop`] restores the PRIOR
/// [`EvalCtx::in_substituted_exists`] value unconditionally, including when
/// the guard is dropped during an early `?` return — and, when this window pushed a
/// [`EvalCtx::correlated_node_maps`] entry, pops exactly that one entry, same as the flag.
pub(crate) struct EvalScopeGuard<'ctx, 'd, D: DatasetView + Sync> {
    ctx: &'ctx mut EvalCtx<'d, D>,
    restore: Option<ScopeRestore>,
}

/// Exactly the state changed by one context scope. Both scopes restore during
/// unwinding, before the borrowed temporary tree can drop.
#[must_use = "restore the scope before releasing its temporary pattern owner"]
pub(crate) enum ScopeRestore {
    Substitution {
        prev: bool,
        pushed_map: bool,
        deferred: Option<crate::workspace::SharedWorkspace<crate::deferred_exists::DeferredMap>>,
    },
    PositiveShape(Option<crate::plan::PlanHandle>),
    CorrelatedMap,
    CapPushdown {
        previous: Option<crate::workspace::SharedWorkspace<CapPushdown>>,
        cursor: Option<(crate::plan::TreeKey, crate::plan::NodeId)>,
    },
}

impl ScopeRestore {
    /// Restore one completed scope. The recursive guard and an explicit
    /// continuation must consume the same token in nested LIFO order.
    pub(crate) fn restore<D: DatasetView + Sync>(self, ctx: &mut EvalCtx<'_, D>) {
        match self {
            Self::Substitution {
                prev,
                pushed_map,
                deferred,
            } => {
                ctx.in_substituted_exists = prev;
                ctx.deferred_exists = deferred;
                if pushed_map {
                    ctx.correlated_node_maps.pop();
                }
            }
            Self::PositiveShape(previous) => {
                ctx.positive_shape = previous;
            }
            Self::CorrelatedMap => {
                ctx.correlated_node_maps.pop();
            }
            Self::CapPushdown { previous, cursor } => {
                ctx.cap_pushdown = previous;
                ctx.cap_at = cursor;
            }
        }
    }
}

impl<'d, D: DatasetView + Sync> core::ops::Deref for EvalScopeGuard<'_, 'd, D> {
    type Target = EvalCtx<'d, D>;
    fn deref(&self) -> &Self::Target {
        self.ctx
    }
}

impl<D: DatasetView + Sync> core::ops::DerefMut for EvalScopeGuard<'_, '_, D> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.ctx
    }
}

impl<D: DatasetView + Sync> EvalScopeGuard<'_, '_, D> {
    /// Hand an installed scope to a driver frame after all fallible child
    /// preparation. Until this call the guard restores it on error or unwind.
    pub(crate) fn into_restore(mut self) -> Option<ScopeRestore> {
        self.restore.take()
    }
}

impl<D: DatasetView + Sync> Drop for EvalScopeGuard<'_, '_, D> {
    fn drop(&mut self) {
        if let Some(restore) = self.restore.take() {
            restore.restore(self.ctx);
        }
    }
}

impl<'d, D: DatasetView + Sync> EvalCtx<'d, D> {
    /// Admit constructed values before their producer allocates. Arena values
    /// remain live for the context, so their owners do too.
    pub(crate) fn admit_computed(
        &mut self,
        bytes: u64,
    ) -> Result<crate::WorkspaceAllocation, EvalError> {
        self.reserve_computed_owner()?;
        self.growth.charge(bytes)
    }

    fn reserve_computed_owner(&mut self) -> Result<(), EvalError> {
        if !self.growth.is_bounded() {
            return Ok(());
        }
        let grow = self.computed_admission.len() == self.computed_admission.capacity();
        let capacity = if grow {
            self.computed_admission
                .capacity()
                .checked_mul(2)
                .ok_or(EvalError::WorkspaceBoundOverflow)?
                .max(1)
        } else {
            self.computed_admission.capacity()
        };
        let storage = if grow {
            capacity
                .checked_mul(size_of::<crate::WorkspaceAllocation>())
                .ok_or(EvalError::WorkspaceBoundOverflow)?
        } else {
            0
        };
        if grow {
            let admission = self
                .growth
                .charge(u64::try_from(storage).map_err(|_| EvalError::WorkspaceBoundOverflow)?)?;
            self.computed_admission
                .try_reserve_exact(capacity - self.computed_admission.len())
                .map_err(|_| EvalError::AllocationFailed {
                    construct: "computed allocation owners",
                })?;
            self.computed_admission_storage = Some(admission);
        }
        Ok(())
    }

    /// Transfer a newly interned value's owner into the arena lifetime. Producers
    /// drop their temporary grant when interning deduplicates or rejects a value.
    pub(crate) fn keep_computed(&mut self, admission: crate::WorkspaceAllocation) {
        if self.growth.is_bounded() {
            self.computed_admission.push(admission);
        }
    }

    /// Resolve an exact value once within the same immutable source view. Keys
    /// and native ids retain their original account across correlated copies.
    pub(crate) fn term_id_by_value(&self, value: &TermValue) -> Result<Option<D::Id>, EvalError> {
        if !self.growth.is_bounded() {
            return self
                .dataset
                .term_id_by_value(value)
                .map_err(|error| self.workspace.source_error(error));
        }
        self.term_lookup.lookup(value, &self.growth, |value| {
            self.dataset
                .term_id_by_value(value)
                .map_err(|error| self.workspace.source_error(error))
        })
    }

    /// A forward resolution already proves this dataset-local identity. Retain
    /// that proof before Values Insertion turns it into a lexical constant again.
    pub(crate) fn remember_existing_term(
        &self,
        value: &TermValue,
        id: D::Id,
    ) -> Result<(), EvalError> {
        if self.growth.is_bounded() {
            self.term_lookup
                .lookup(value, &self.growth, |_| Ok(Some(id)))?;
        }
        Ok(())
    }

    /// Transfer an admitted producer value only when interning adds its payload.
    pub(crate) fn intern_workspace_term(
        &mut self,
        value: crate::WorkspaceTerm,
    ) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
        self.reserve_computed_owner()?;
        let before = self.scratch.owned_value_count();
        let (value, admission) = value.into_parts();
        let workspace = &self.workspace;
        let lookup = &self.term_lookup;
        let dataset = self.dataset;
        let growth = &self.growth;
        let term =
            self.scratch
                .try_intern_checked_with_admission(dataset, value, growth, |value| {
                    let read = |value: &TermValue| {
                        dataset
                            .term_id_by_value(value)
                            .map_err(|error| workspace.source_error(error))
                    };
                    if growth.is_bounded() {
                        lookup.lookup(value, growth, read)
                    } else {
                        read(value)
                    }
                })?;
        if self.scratch.owned_value_count() > before {
            self.keep_computed(admission);
        }
        Ok(term)
    }
    /// Register concrete source inputs only when evaluation can allocate a fresh
    /// blank, including registry-defined stateful functions. Shared by query,
    /// raw-pattern and UPDATE entry points before they evaluate either sibling.
    pub(crate) fn reserve_concrete_blank_inputs(
        &mut self,
        pattern: &GraphPattern,
    ) -> Result<(), EvalError> {
        if self.expression_barrier.observed().is_none() && !self.pattern_is_parallel_safe(pattern) {
            register_concrete_blank_inputs(pattern, self)?;
        }
        Ok(())
    }

    /// Allocate one deterministic default-scope identity, skipping existing
    /// dataset and concrete-input identities. No dataset census is needed;
    /// reverse-lookup failures remain ordinary source-read failures. `None`
    /// records a scratch-budget trip on the existing expression barrier, never
    /// on the disjoint hard-error channel.
    #[cfg(test)]
    pub(crate) fn try_mint_blank_label(&mut self, stem: &str) -> Result<Option<String>, EvalError> {
        self.try_mint_blank_text(stem)?
            .map(|label| {
                if self.growth.is_bounded() {
                    return Err(EvalError::WorkspaceBoundOverflow);
                }
                crate::workspace::string(label.as_str(), "blank label")
            })
            .transpose()
    }

    /// Mint through the same collision law while keeping the original lexical owner.
    pub(crate) fn try_mint_blank_text(
        &mut self,
        stem: &str,
    ) -> Result<Option<purrdf_lex::allocation::SharedText>, EvalError> {
        if self.expression_barrier.observed().is_some() {
            return Ok(None);
        }
        let lifting = self
            .governor_state()
            .is_some_and(|state| state.tripped().is_some());
        loop {
            self.bnode_counter = self
                .bnode_counter
                .checked_add(1)
                .ok_or(EvalError::WorkspaceBoundOverflow)?;
            let label = minted_text(
                self.bnode_mint_prefix.as_deref(),
                stem,
                self.bnode_counter,
                &self.growth,
            )?;
            if self
                .scratch
                .blank_label_is_reserved_admitted(label.as_str(), &self.growth)?
            {
                continue;
            }
            let allocation = self.growth.charge(
                u64::try_from(label.len()).map_err(|_| EvalError::WorkspaceBoundOverflow)?,
            )?;
            let candidate = crate::WorkspaceTerm::new(
                TermValue::Blank {
                    label: crate::workspace::string(label.as_str(), "blank label")?,
                    scope: purrdf_core::BlankScope::DEFAULT,
                },
                allocation,
            );
            if self
                .dataset
                .term_id_by_value(&candidate)
                .map_err(|error| self.workspace.source_error(error))?
                .is_some()
            {
                continue;
            }
            self.scratch.reserve_blank_identity_admitted(
                label.as_str(),
                purrdf_core::BlankScope::DEFAULT,
                &self.growth,
            )?;
            if !lifting && let Err(tripped) = self.charge_scratch_growth() {
                self.record_barrier(tripped);
                return Ok(None);
            }
            return Ok(Some(label));
        }
    }

    /// A fresh context over `dataset`, scoped to the default graph.
    ///
    /// # Panics
    ///
    /// On a build with no operating system (`wasm32-unknown-unknown`) and no installed
    /// [`crate::host_source`]: the context's time and seed have nowhere to come from,
    /// and this signature has no error to return. [`Self::try_new`] returns that
    /// refusal as a value.
    pub fn new(dataset: &'d D) -> Self {
        Self::try_new(dataset).unwrap_or_else(|missing| panic!("{missing}"))
    }

    /// A fresh context over `dataset`, scoped to the default graph, or the refusal
    /// when this build has no host clock or entropy to sample.
    ///
    /// # Errors
    ///
    /// [`EvalError::HostSourceMissing`] on a build with no operating system and no
    /// installed [`crate::host_source`].
    pub fn try_new(dataset: &'d D) -> Result<Self, EvalError> {
        Ok(Self::at(
            dataset,
            purrdf_xsd::XsdValue::DateTime(crate::clock::wall_clock_now()?),
            crate::clock::entropy_seed()?,
        ))
    }

    /// A fresh context over `dataset` whose `NOW()` is `now` and whose
    /// `RAND()`/`UUID()` stream starts at `rng_seed`, for an evaluation that must
    /// answer as one already under way answers: the per-row `FILTER` of an on-demand
    /// call read ([`crate::CallCursor`]) evaluates in a context built per pull, and
    /// every one of them reads the instant the read opened, as the single context of
    /// the materialised lane does. [`Self::new`] is this with the wall clock and a
    /// fresh seed.
    pub(crate) fn at(dataset: &'d D, now_val: purrdf_xsd::XsdValue, rng_seed: u64) -> Self {
        Self::at_with_barrier(dataset, now_val, rng_seed, ExpressionBarrier::default())
    }

    /// Preserve the read's pinned clock and original workspace in its filter context.
    pub(crate) fn at_admitted(
        dataset: &'d D,
        now_val: purrdf_xsd::XsdValue,
        rng_seed: u64,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Self, EvalError> {
        let barrier = ExpressionBarrier::admitted(workspace)?;
        let mut ctx = Self::at_with_barrier(dataset, now_val, rng_seed, barrier);
        ctx.growth = workspace.clone();
        Ok(ctx)
    }

    /// Bounded constructors admit their one-shot expression control before
    /// constructing any context. The ordinary constructor uses the same body.
    pub(crate) fn new_admitted(
        dataset: &'d D,
        workspace: &crate::WorkspaceCapability,
        inputs: impl FnOnce() -> Result<(purrdf_xsd::XsdValue, u64), EvalError>,
    ) -> Result<Self, EvalError> {
        let barrier = ExpressionBarrier::admitted(workspace)?;
        let (now, seed) = inputs()?;
        Ok(Self::at_with_barrier(dataset, now, seed, barrier))
    }

    fn at_with_barrier(
        dataset: &'d D,
        now_val: purrdf_xsd::XsdValue,
        rng_seed: u64,
        expression_barrier: ExpressionBarrier,
    ) -> Self {
        // `static`, not a bare `&Registry::EMPTY` temporary: the returned `Self` must
        // outlive this function body, and a `HashMap`-backed registry's drop glue
        // blocks Rust's rvalue static promotion for a reference that has to live that
        // long (see `crate::agg_fn::AggregateRegistry::EMPTY`'s docs for why sharing
        // this one instance is the correct, not merely convenient, choice).
        static EMPTY_FUNCTIONS: crate::user_fn::BoundFunctionRegistry =
            crate::user_fn::BoundFunctionRegistry::EMPTY;
        static EMPTY_RELATIONS: crate::property_fn::PropertyFunctionRegistry<'static> =
            crate::property_fn::PropertyFunctionRegistry::EMPTY;
        static EMPTY_SHAPES: crate::shapes::ShapeRegistry = crate::shapes::ShapeRegistry::EMPTY;
        static EMPTY_AGGREGATES: crate::agg_fn::AggregateRegistry =
            crate::agg_fn::AggregateRegistry::EMPTY;

        Self {
            dataset,
            bounded_workspace: WorkspaceAdmission::Unpriced,
            workspace: crate::workspace::QueryWorkspace::resident(),
            growth: crate::WorkspaceCapability::default(),
            evidence_input: None,
            native_evidence: std::sync::Mutex::new(None),
            candidate_scope: None,
            evidence_answer: None,
            evidence_search: None,
            evidence_verdict: None,
            evidence_stop: None,
            annotation_range: None,
            bgp_cursor_sources: None,
            cursor_delivery: CursorDelivery::Retained,
            cursor_buffering: None,
            term_lookup: TermLookup::default(),
            scratch: ScratchInterner::default(),
            computed_admission: Vec::new(),
            computed_admission_storage: None,
            active_graph: GraphMatch::Default,
            active_dataset: ActiveDataset::store_default(),
            bnode_counter: 0,
            bnode_mint_prefix: None,
            current_row: 0,
            bnode_memo: crate::AdmittedMap::default(),
            now: now_val,
            rng_state: rng_seed,
            options: EvalOptions::default(),
            language_strings: LanguageStringEquality::Core,
            standpoint_predicates: None,
            loss_vocabulary: None,
            exists_inner_cache: crate::AdmittedMap::default(),
            exists_prepared_cache: crate::AdmittedMap::default(),
            exists_definition_memo: crate::AdmittedMap::default(),
            exists_evidence_memo: crate::AdmittedMap::default(),
            xpath_regex: None,
            xpath_regex_cache: crate::xpath_regex::Cache::default(),
            cached_bool_terms: [None, None],
            xsd_parse_cache: crate::parsed_value::ParsedCache::default(),
            constant_parses: crate::parsed_value::ConstantParses::default(),
            remote: None,
            bgp_order_cache: None,
            constructed: crate::workspace::ConstructedCells::default(),
            in_substituted_exists: false,
            active_copied_pattern: None,
            correlated_node_maps: crate::expr::CorrelatedMaps::default(),
            deferred_exists: None,
            plan_exists_sites: None,
            endpoint_frames: crate::service_endpoints::EndpointFrames::default(),
            // The tree is installed when a pattern is prepared for evaluation
            // (`prepare_query_context`, `eval`, an UPDATE's `WHERE`).
            plan: None,
            positive_shape: None,
            #[cfg(test)]
            temporary_positive_numberings: 0,
            base_iri: None,
            user_functions: &EMPTY_FUNCTIONS,
            geo: &purrdf_geo_kernel::binding::STANDARD_PROFILE,
            user_function_admission: None,
            property_functions: &EMPTY_RELATIONS,
            shapes: &EMPTY_SHAPES,
            shape_state: crate::shapes::runtime::ShapeState::default(),
            bucketed_group: None,
            window_bgp: None,
            ordinal_barriers: crate::shapes::barrier::BarrierState::default(),
            expanded_dictionary: None,
            aggregates: &EMPTY_AGGREGATES,
            udf_depth: 0,
            max_udf_depth: Some(DEFAULT_UDF_DEPTH),
            division: purrdf_xsd::exact::DivisionPolicy::xsd_default(),
            exact_deferral: None,
            focus_graph: None,
            governors: None,
            expression_barrier,
            cap_pushdown: None,
            cap_at: None,
            ledger: None,
            ledger_node: crate::plan::NodeId::ROOT,
            node_facts: NodeFacts::ORDINARY,
            witness: RelationWitness::default(),
            // A directly-built context is not a governed entry: it has no outcome type
            // carrying a witness, so it refuses an incomplete relation rather than
            // returning rows nothing can label. Every governed entry sets this itself.
            witnessing: false,
        }
    }

    /// Enter a per-row substituted-pattern evaluation window (a `LATERAL` right
    /// operand or an expression-correlated `EXISTS` inner — see
    /// [`crate::binop::eval_correlated`], the seam this guard exists for),
    /// returning an RAII guard that sets [`Self::in_substituted_exists`] and
    /// restores the PRIOR value on drop — including on an early `?` return from
    /// the guarded evaluation — so a doubly-nested correlated evaluation (a
    /// `LATERAL` inside a correlated `EXISTS`'s substituted inner, or the
    /// reverse) composes correctly instead of the inner scope's `Drop`
    /// clobbering the outer scope's flag back to `false`.
    ///
    /// `ledger_map` is the [`crate::expr::SubstitutionSourceMap`]
    /// [`crate::binop::eval_correlated`] built for this window, when the node it
    /// substituted resolved to a real plan ordinal (a `LATERAL` right operand) — `None`
    /// for a correlated `EXISTS` inner, which has no plan identity to preserve. When
    /// `Some`, it is pushed onto [`Self::correlated_node_maps`] for the guard's lifetime
    /// and popped on drop, same RAII discipline as the flag — see that field's doc for why
    /// a nested correlated evaluation needs BOTH this window's map and every enclosing
    /// one's still live at once.
    ///
    /// `deferred` is the copy's own placeholders ([`Self::deferred_exists`]), installed for
    /// the guard's lifetime in place of the enclosing window's and restored on drop.
    pub(crate) fn enter_substituted_exists(
        &mut self,
        ledger_map: Option<crate::expr::SubstitutionSourceMap>,
        deferred: Option<crate::workspace::SharedWorkspace<crate::deferred_exists::DeferredMap>>,
    ) -> Result<EvalScopeGuard<'_, 'd, D>, EvalError> {
        let restore = self.begin_substituted_exists(ledger_map, deferred)?;
        Ok(EvalScopeGuard {
            ctx: self,
            restore: Some(restore),
        })
    }

    /// Install the same scope without retaining an exclusive context borrow.
    /// The owner must restore this token before dropping the substituted tree.
    pub(crate) fn begin_substituted_exists(
        &mut self,
        ledger_map: Option<crate::expr::SubstitutionSourceMap>,
        deferred: Option<crate::workspace::SharedWorkspace<crate::deferred_exists::DeferredMap>>,
    ) -> Result<ScopeRestore, EvalError> {
        // All fallible growth precedes installation of this substitution window.
        let pushed_map = ledger_map.is_some();
        if let Some(map) = ledger_map {
            let map = crate::workspace::SharedWorkspace::new_admitted(map, &self.growth)?;
            self.correlated_node_maps.push(map, &self.growth)?;
        }
        let prev = self.in_substituted_exists;
        self.in_substituted_exists = true;
        let previous = std::mem::replace(&mut self.deferred_exists, deferred);
        Ok(ScopeRestore::Substitution {
            prev,
            pushed_map,
            deferred: previous,
        })
    }

    /// Install one prepared EXISTS ledger-source layer before its child runs.
    /// The returned token can be held by a suspended parent and restored after
    /// the child completes, or by the recursive guard on the current path.
    pub(crate) fn begin_correlated_map_scope(
        &mut self,
        source: &crate::workspace::SharedWorkspace<crate::expr::SubstitutionSourceMap>,
    ) -> Result<Option<ScopeRestore>, EvalError> {
        if self.ledger.is_none() || source.is_empty() {
            return Ok(None);
        }
        self.correlated_node_maps
            .push(source.clone(), &self.growth)?;
        Ok(Some(ScopeRestore::CorrelatedMap))
    }

    pub(crate) fn enter_correlated_map_scope(
        &mut self,
        source: &crate::workspace::SharedWorkspace<crate::expr::SubstitutionSourceMap>,
    ) -> Result<EvalScopeGuard<'_, 'd, D>, EvalError> {
        let restore = self.begin_correlated_map_scope(source)?;
        Ok(EvalScopeGuard { ctx: self, restore })
    }

    /// Scope eligibility numbering without changing source numbering or any
    /// substitution state. The caller keeps the numbered AST alive until drop.
    #[cfg(test)]
    fn enter_positive_shape(
        &mut self,
        shape: crate::plan::PlanHandle,
    ) -> EvalScopeGuard<'_, 'd, D> {
        let restore = self.begin_positive_shape(shape);
        EvalScopeGuard {
            ctx: self,
            restore: Some(restore),
        }
    }

    fn begin_positive_shape(&mut self, shape: crate::plan::PlanHandle) -> ScopeRestore {
        ScopeRestore::PositiveShape(self.positive_shape.replace(shape))
    }

    /// Set the evaluation-time value of NOW(). Test-only: production callers get a
    /// correct wall-clock value for free from [`Self::new`].
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_now(mut self, now: purrdf_xsd::XsdValue) -> Self {
        self.now = now;
        self
    }

    /// Set the `SplitMix64` seed used by RAND()/UUID()/STRUUID(). Test-only:
    /// production callers get a correct entropy seed for free from [`Self::new`].
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_rng_seed(mut self, seed: u64) -> Self {
        self.rng_state = seed;
        self
    }

    /// Supply a deterministic blank-mint prefix (see [`Self::bnode_mint_prefix`]).
    /// Every candidate is spelled `{prefix}{stem}{n}`. The shared mint seam checks
    /// the complete default-scope identity against the dataset and identities
    /// reserved by this evaluation, advancing the counter past occupied candidates.
    /// Prefixed and unprefixed evaluations can therefore select different counter
    /// values. The prefix must be caller-supplied, deterministic data; the SHACL
    /// rules engine passes its encoded per-focus-node identity tags.
    ///
    /// # Prefix validity contract
    ///
    /// `prefix` must satisfy
    /// [`purrdf_core::blank_label::is_valid_blank_node_label_prefix`]: every
    /// label this evaluation mints is `{prefix}{stem}{n}` for one of the fixed
    /// mint stems (`c`, `bnode`, `lc`, `service`) followed by a decimal counter.
    /// That helper checks that every such concatenation stays a legal
    /// `BLANK_NODE_LABEL`. Per the fail-fast doctrine this is enforced HERE, at
    /// the setter, rather than left to surface later as a silently rewritten
    /// label at serialization egress — an out-of-alphabet prefix would
    /// otherwise mint fine and only visibly diverge from the caller's intent
    /// once [`purrdf_core::blank_label::escape_label`] rewrites it on the way
    /// out.
    ///
    /// # Errors
    ///
    /// Returns a configuration diagnostic if `prefix` is not a legal
    /// `BLANK_NODE_LABEL` prefix.
    pub fn with_bnode_mint_prefix(mut self, prefix: &str) -> Result<Self, EvalError> {
        if !purrdf_core::blank_label::is_valid_blank_node_label_prefix(prefix) {
            return Err(crate::error::NativeDiagnostic::error(
                crate::error::NativeDiagnosticKind::Config,
                format_args!(
                    "blank-node mint prefix {prefix:?} is not a legal BLANK_NODE_LABEL prefix"
                ),
                &self.growth,
            ));
        }
        self.bnode_mint_prefix = Some(self.growth.authored_text(&format_args!("{prefix}"))?);
        Ok(self)
    }

    /// Supply the caller's standpoint predicate table (see
    /// [`StandpointPredicates`]) for `heldIn` and loss-aware `CONSTRUCT`.
    /// Without it, `heldIn` is a hard evaluation error.
    #[must_use]
    pub fn with_standpoint_predicates(self, predicates: StandpointPredicates) -> Self {
        self.with_shared_standpoint_predicates(Arc::new(predicates))
    }

    /// Share the caller's immutable registration without new execution storage.
    pub(crate) fn with_shared_standpoint_predicates(
        mut self,
        predicates: Arc<StandpointPredicates>,
    ) -> Self {
        self.standpoint_predicates = Some(predicates);
        self
    }

    /// Supply the caller's loss-declaration vocabulary (see [`LossVocabulary`])
    /// so loss-aware `CONSTRUCT` can emit in-band `ProjectionLoss` declarations
    /// when a reifier is dropped by the template. Without it, loss declarations
    /// stay inactive.
    #[must_use]
    pub fn with_loss_vocabulary(self, vocab: LossVocabulary) -> Self {
        self.with_shared_loss_vocabulary(Arc::new(vocab))
    }

    /// Share the existing vocabulary registration through worker/context copies.
    pub(crate) fn with_shared_loss_vocabulary(mut self, vocab: Arc<LossVocabulary>) -> Self {
        self.loss_vocabulary = Some(vocab);
        self
    }

    /// Freeze the invented quads reachable from the surviving result `rows` (see
    /// [`Self::reachable_constructed`]) into a standalone dataset — the auxiliary graph
    /// surfaced alongside a SELECT/ASK result. The common empty-buffer case yields an
    /// empty (but valid) dataset.
    pub(crate) fn constructed_dataset(
        &self,
        rows: &[Vec<Option<TermValue>>],
    ) -> Result<purrdf_core::DatasetHandle, EvalError> {
        let selected = self.reachable_constructed(rows)?;
        freeze_constructed(&self.constructed, &selected, &self.growth)
    }

    /// Build the same auxiliary graph directly from the retained interned bag.
    pub(crate) fn constructed_dataset_of(
        &self,
        seq: &SolutionSeq<D::Id>,
    ) -> Result<purrdf_core::DatasetHandle, EvalError> {
        if self.constructed.is_empty() {
            return freeze_constructed(&self.constructed, &[], &self.growth);
        }
        let mut seeds = crate::workspace::AdmittedVec::new(&self.growth);
        for row in &seq.rows {
            for term in row.iter().copied().flatten() {
                seeds.push(self.scratch.try_owned_value_of(
                    self.dataset,
                    term,
                    &self.growth,
                    |error| self.workspace.source_error(error),
                )?)?;
            }
        }
        let selected = self.reachable_from(seeds.iter().map(|value| &**value))?;
        freeze_constructed(&self.constructed, &selected, &self.growth)
    }

    /// Select original constructed cells reachable from surviving bindings.
    /// Work and visited queues borrow payloads; no term copy precedes admission.
    pub(crate) fn reachable_constructed(
        &self,
        rows: &[Vec<Option<TermValue>>],
    ) -> Result<crate::workspace::AdmittedVec<usize>, EvalError> {
        self.reachable_from(rows.iter().flatten().filter_map(Option::as_ref))
    }

    pub(crate) fn reachable_from<'a>(
        &'a self,
        seed: impl Iterator<Item = &'a TermValue>,
    ) -> Result<crate::workspace::AdmittedVec<usize>, EvalError> {
        let mut worklist = crate::workspace::AdmittedVec::new(&self.growth);
        let mut visited: crate::workspace::AdmittedVec<&TermValue> =
            crate::workspace::AdmittedVec::new(&self.growth);
        let mut out = crate::workspace::AdmittedVec::new(&self.growth);
        if self.constructed.is_empty() {
            return Ok(out);
        }
        for value in seed {
            worklist.push(value)?;
        }
        while let Some(node) = worklist.pop() {
            let mut already_seen = false;
            for previous in &visited {
                if self.growth.terms_equal(previous, node)? {
                    already_seen = true;
                    break;
                }
            }
            if already_seen {
                continue;
            }
            visited.push(node)?;
            for (index, (subject, _, object)) in self.constructed.iter().enumerate() {
                if self.growth.terms_equal(subject, node)? {
                    out.push(index)?;
                    worklist.push(object)?;
                }
            }
        }
        Ok(out)
    }

    /// Attach a `SERVICE` federation source for this evaluation. The borrow shares
    /// the dataset lifetime `'d`; the engine's default path leaves it `None`.
    #[must_use]
    pub fn with_remote(mut self, source: &'d (dyn crate::remote::ServiceResolver + Sync)) -> Self {
        self.remote = Some(source);
        self
    }

    /// Attach evidence declarations for this original frozen dataset view.
    /// Ordinary query execution keeps no evidence control or table.
    ///
    /// # Errors
    /// Returns original native admission/control refusal.
    pub fn with_evidence_source(
        mut self,
        source: &'d dyn crate::evidence_exec::EvidenceSource<D::Id>,
    ) -> Result<Self, EvalError> {
        self.evidence_input = Some(crate::evidence_exec::EvidenceInput::new(
            source,
            &self.growth,
            self.candidate_scope
                .and_then(crate::CandidateScope::evidence_owner)
                .cloned(),
        )?);
        Ok(self)
    }

    /// Attach the engine's shared BGP join-order cache for this evaluation. The borrow
    /// shares the dataset lifetime `'d`; a directly-built context leaves it `None` and
    /// re-plans each BGP (identical result, just not memoised).
    #[must_use]
    pub fn with_order_cache(mut self, cache: &'d BgpOrderCache) -> Self {
        self.bgp_order_cache = Some(crate::plan_cache::OrderCacheRef::Legacy(cache));
        self
    }

    pub(crate) fn with_bounded_order_cache(
        mut self,
        cache: &'d crate::plan_cache::BoundedOrderCache,
    ) -> Self {
        self.bgp_order_cache = Some(crate::plan_cache::OrderCacheRef::Bounded(cache));
        self
    }

    /// Attach caller-supplied execution governors to this evaluation.
    ///
    /// Build the state fresh for every execution: consumption is cumulative, so a state
    /// reused across queries would drain one query's budget into the next.
    ///
    /// # Which entry point this context may then be evaluated through
    ///
    /// A context built by hand is evaluated through [`eval`]/[`evaluate_query`], which
    /// return a complete result or a failure and have no third channel to report a trip
    /// on. So the configuration that belongs here is the **measuring** one —
    /// [`QueryGovernors::METERED`](crate::governor::QueryGovernors::METERED) engages every
    /// counter at a ceiling nothing can reach, and the cost is read off
    /// [`GovernorState::evidence`] afterwards. A configuration that can actually trip goes
    /// through
    /// [`NativeSparqlEngine::query_governed`](crate::NativeSparqlEngine::query_governed),
    /// which is where a trip is an outcome carrying the certified partial answers rather
    /// than a refusal.
    #[must_use]
    pub fn with_governors(self, governors: Arc<GovernorState>) -> Self {
        self.with_governor_owner(governors.into())
    }

    pub(crate) fn with_governor_owner(
        mut self,
        governors: crate::workspace::SharedWorkspace<GovernorState>,
    ) -> Self {
        self.max_udf_depth = governors.max_udf_depth();
        if self
            .governors
            .as_ref()
            .is_none_or(|previous| !std::ptr::eq(&raw const **previous, &raw const *governors))
        {
            self.scratch.reset_charged_growth();
        }
        self.governors = Some(governors);
        self
    }

    /// Install the per-node charge ledger for this evaluation, and start its cursor at the
    /// plan root.
    #[must_use]
    pub(crate) fn with_charge_ledger(
        mut self,
        ledger: impl Into<crate::workspace::SharedWorkspace<ChargeLedger>>,
    ) -> Self {
        self.ledger = Some(ledger.into());
        self.ledger_node = crate::plan::NodeId::ROOT;
        self.node_facts.set(NodeFacts::COUNTS_ROWS, true);
        self
    }

    /// The number of output rows past which the node currently being evaluated cannot
    /// affect the query's answer, if the plan licensed one there.
    ///
    /// A leaf that can stop producing rows consults this; every other operator ignores it.
    /// Saturated into `usize` because it is compared against a materialized row count: on
    /// a 32-bit or `wasm32` target a ceiling above `usize::MAX` is one no execution can
    /// reach, so clamping it is exactly "no cut".
    pub(crate) fn row_ceiling(&self) -> Option<usize> {
        let ceiling = self.cap_pushdown.as_ref()?.ceiling_at(self.cap_at?)?;
        Some(usize::try_from(ceiling).unwrap_or(usize::MAX))
    }

    /// The largest number of `columns`-wide rows one materialized operator bag may hold
    /// under the intermediate-cell ceiling.
    ///
    /// `None` is the zero-cost lane: the dimension is not engaged, the schema is empty
    /// (zero cells however many unit rows it carries), or the ceiling cannot be reached by
    /// a representable outer `Vec<Solution<D::Id>>` allocation on this target. Callers
    /// branch on this once before
    /// entering their row loop, so ungoverned execution has no per-row cell-bound
    /// checks and keeps the normal parallel geometry.
    ///
    /// This only computes the inclusive bound; it does not record a trip. A producer must
    /// continue until it encounters the first qualifying row past this count, call
    /// [`Self::observe_cells`] for that attempted size, and decline to store the row. That
    /// distinction is what tells an exactly-full (complete) bag from an overflowing one
    /// without ever allocating row `limit + 1`.
    pub(crate) fn cell_row_ceiling(&self, columns: usize) -> Option<usize> {
        if columns == 0 {
            return None;
        }
        let state = self.governors.as_ref()?;
        let dimension = purrdf_core::ResourceDimension::IntermediateCells;
        if !state.is_engaged_in(dimension) {
            return None;
        }
        let columns = u64::try_from(columns).unwrap_or(u64::MAX);
        let rows = state.limits().get(dimension) / columns;
        let rows = usize::try_from(rows).ok()?;
        // Every consumer materializes an outer solution vector. A row bound whose
        // allocation layout is impossible cannot be reached by a valid bag. This only
        // removes the allocation cut: engaged observations and forecast admission still
        // compare against the actual cell limit, including bookkeeping ceilings.
        std::alloc::Layout::array::<crate::solution::Solution<D::Id>>(rows)
            .is_ok()
            .then_some(rows)
    }

    /// Enter `pattern` as the node being evaluated, returning the cursors to restore.
    ///
    /// The ledger cursor and its `counts_rows` flag move together, and only when `pattern`
    /// resolves to a node of the plan the ledger was built for — see
    /// [`Self::resolve_ledger_ordinal`].
    pub(crate) fn enter_node(&mut self, pattern: &GraphPattern) -> NodeCursors {
        let restore = (self.cap_at, self.ledger_node, self.node_facts);
        if matches!(pattern, GraphPattern::Slice { .. })
            && crate::governor::soundness::child_edge(pattern, 0).selects_by_position
        {
            self.set_under_positional_selection(true);
        }
        self.cap_at = self
            .cap_pushdown
            .as_ref()
            .and_then(|pushdown| pushdown.locate(pattern, self.plan.as_ref()));
        if let Some((ordinal, counts_rows)) =
            self.resolve_ledger_ordinal(std::ptr::from_ref(pattern) as usize)
        {
            self.ledger_node = ordinal;
            self.node_facts.set(NodeFacts::COUNTS_ROWS, counts_rows);
        }
        restore
    }

    /// Resolve `address` to a plan node's ledger ordinal and whether `address`'s OWN
    /// committed rows count as that node's true output
    /// ([`crate::expr::SubstitutionSource::counts_rows`]), chasing through any live
    /// correlated-substitution maps ([`Self::correlated_node_maps`]) when `address` is not
    /// itself a plan address.
    ///
    /// An ordinary (non-substituted) evaluation always hits the fast path — `address` IS a
    /// plan address, found on the first probe, no map ever consulted, and `counts_rows` is
    /// unconditionally `true`: a real plan node's own output is always its own true output.
    /// Inside a `LATERAL` right operand's per-row substituted copy, `address` is instead a
    /// heap-temporary address; [`Self::correlated_node_maps`]'s TOP (innermost, most
    /// recently entered) map translates it one substitution-window's worth closer to a real
    /// plan address, and the loop retries — first against the ledger directly, then, on a
    /// further miss, against the next map out.
    ///
    /// That outward chain exists for a `LATERAL` nested inside another `LATERAL`'s
    /// substituted RHS, but by the time it runs the nesting has ALREADY been resolved once,
    /// at construction:
    /// [`crate::expr::substitute_pattern_tracked`]'s walk resolves each synthetic node's
    /// source past its own enclosing window at MINT time
    /// (`crate::expr::boxed_and_mapped_as`), so every map entry already names a real,
    /// ledger-resolvable address rather than another window's synthetic one — the loop
    /// below almost always resolves on its first map probe as a consequence, and the
    /// further-map fallback is what is left for the rare case a translation is not yet
    /// resolvable that way. `counts_rows` is read from the FIRST map entry that actually
    /// matches `address` — the one describing `address` itself — and carried through any
    /// further translation unchanged: it answers a question about THIS node, not about
    /// whatever address it is chased through on the way to an ordinal, and it is already
    /// the fully-arbitrated answer (at most one synthetic node per real ordinal per window
    /// keeps `true` — see [`crate::expr::SubstitutionSource`]'s doc), not a locally-decided
    /// one that a caller would still need to reconcile against an enclosing window's own
    /// claim.
    ///
    /// A miss at one step — `address` absent from the map being consulted — does NOT stop
    /// the search: it tries the SAME `address` against the next map out instead. A nested
    /// `EXISTS`'s own `ledger_source` (built by [`crate::enf::ledger_source_map`] against
    /// whatever tree the nested site's `PreparedExists` was built from) only ever resolves
    /// one hop, straight to `PreparedExists::build`'s own `pattern` argument — and when
    /// that nested site was itself reached while evaluating an ENCLOSING correlated
    /// `EXISTS`'s per-row substituted copy, `pattern`'s address is not a real plan address
    /// either, only a further substitution-window's synthetic one, resolvable only by the
    /// ENCLOSING window's own map (a different map than the one that just matched, and not
    /// necessarily the very next one on the stack — depth alone cannot predict which map
    /// holds the composing entry). Trying the same address further out is exactly the
    /// "outward chain" the paragraph above already documents for nested `LATERAL`; nested
    /// `EXISTS` needs the identical generalization because its own per-window maps are not
    /// pre-resolved past their immediate enclosing window the way `boxed_and_mapped_as`
    /// pre-resolves a `LATERAL` window's. A miss against every remaining map (the address
    /// stops matching anywhere) still stops the search and returns `None`: an address that
    /// resolves nowhere really is synthetic bookkeeping with no source of its own, and its
    /// charges are meant to fall to whatever node is already the ledger cursor — the
    /// nearest enclosing node that DID resolve.
    pub(crate) fn resolve_ledger_ordinal(
        &self,
        address: usize,
    ) -> Option<(crate::plan::NodeId, bool)> {
        let ledger = self.ledger.as_ref()?;
        if let Some(ordinal) = ledger.ordinal_of(address) {
            return Some((ordinal, true));
        }
        let mut address = address;
        let mut counts_rows = true;
        let mut counts_rows_set = false;
        for map in self.correlated_node_maps.iter() {
            let Some(entry) = map.get(&address) else {
                // This map does not carry `address` — it may belong to a DIFFERENT
                // substitution window than the one that produced `address`, or (for the
                // window that DID produce it) `address` may be scaffolding that window
                // never mapped. Either way, try the same address against the next map
                // out rather than giving up: see this function's doc.
                continue;
            };
            if !counts_rows_set {
                counts_rows = entry.counts_rows;
                counts_rows_set = true;
            }
            address = entry.source;
            if let Some(ordinal) = ledger.ordinal_of(address) {
                return Some((ordinal, counts_rows));
            }
        }
        None
    }

    /// Restore the cursors [`Self::enter_node`] returned.
    pub(crate) const fn leave_node(&mut self, restore: NodeCursors) {
        self.cap_at = restore.0;
        self.ledger_node = restore.1;
        self.node_facts = restore.2;
    }

    /// Whether rows that are not the first ones prove nothing above the current node
    /// ([`NodeFacts::SELECTED`]).
    pub(crate) const fn under_positional_selection(&self) -> bool {
        self.node_facts.has(NodeFacts::SELECTED)
    }

    const fn set_under_positional_selection(&mut self, selected: bool) {
        self.node_facts.set(NodeFacts::SELECTED, selected);
    }

    /// Install `tree` as the tree this context evaluates: its node ids, its `EXISTS`
    /// sites and its variable-endpoint analysis are read from here on.
    pub(crate) fn install_plan(&mut self, tree: &crate::plan::Tree<'_>) {
        self.plan = Some(tree.handle());
    }

    /// Install the tree `plan` is the handle of, as [`Self::install_plan`] does.
    pub(crate) fn install_plan_handle(&mut self, plan: crate::plan::PlanHandle) {
        self.plan = Some(plan);
    }

    /// The id of `pattern` in the installed tree, when it is one of its nodes.
    pub(crate) fn plan_node(&self, pattern: &GraphPattern) -> Option<crate::plan::NodeId> {
        self.plan.as_ref()?.node_of(pattern)
    }

    /// Whether `pattern` may hold a property path. The installed tree knows its own
    /// nodes; any other pattern may.
    pub(crate) fn may_hold_path(&self, pattern: &GraphPattern) -> bool {
        self.plan.as_ref().is_none_or(|plan| {
            plan.node_of(pattern)
                .is_none_or(|node| plan.shape().holds_path(node))
        })
    }

    /// Read positive eligibility from the source tree or this evaluation's
    /// temporary tree. No address survives the temporary subtree's scope.
    pub(crate) fn note_cursor_buffer(&self, reason: CursorBufferReason) {
        if let Some(trace) = &self.cursor_buffering {
            trace.note(reason);
        }
    }

    pub(crate) fn positive_region(&self, pattern: &GraphPattern) -> Option<bool> {
        [self.plan.as_ref(), self.positive_shape.as_ref()]
            .into_iter()
            .flatten()
            .find_map(|plan| {
                plan.node_of(pattern)
                    .map(|id| plan.shape().positive_region(id))
            })
    }

    /// The installed tree's variable-endpoint `SERVICE` analysis; absent when no tree is.
    pub(crate) fn endpoint_scan(&self) -> &crate::service_endpoints::EndpointScan {
        static ABSENT: crate::service_endpoints::EndpointScan =
            crate::service_endpoints::EndpointScan::Absent;
        self.plan
            .as_ref()
            .map_or(&ABSENT, |plan| plan.shape().endpoints())
    }

    /// The per-node charge ledger this execution records into, if one is installed.
    ///
    /// Handed to seams that charge below the operator boundary and therefore cannot use
    /// [`Self::note_fuel`] — the property-path traversal is the one that exists today.
    pub(crate) const fn charge_ledger(
        &self,
    ) -> Option<&crate::workspace::SharedWorkspace<ChargeLedger>> {
        self.ledger.as_ref()
    }

    /// Record `units` of fuel spent at `point` against the current node, when a ledger is
    /// installed.
    ///
    /// Separate from the charge itself because the two answer different questions: the
    /// charge decides whether the work is allowed, and this decides where the cost is
    /// reported. Only work that was actually charged is recorded, so the ledger's fuel
    /// column always sums to the evidence's fuel total.
    #[inline]
    pub(crate) fn note_fuel(&self, point: crate::governor::ChargePoint, units: u64) {
        if let Some(ledger) = self.ledger.as_ref() {
            ledger.record_fuel(self.ledger_node, point, units);
        }
    }

    /// The governor that has already stopped this execution, if one has.
    ///
    /// **This is not a charge point.** It spends no budget and cannot itself exhaust one:
    /// it reads the latched trip and polls the host's stop signal, both of which are pure
    /// observations. That is what makes it safe to call at every operator boundary, which
    /// in turn is what gives a deadline and a cancellation the row/operator granularity
    /// they are useless without — a signal that could only be observed at a charge point
    /// would go unnoticed for as long as the evaluator happened not to charge.
    pub(crate) fn stop_check(&self) -> Option<TrippedGovernor> {
        let state = self.governors.as_ref()?;
        if let Some(tripped) = state.tripped() {
            return Some(tripped);
        }
        state
            .poll_stop()
            .map(|cause| TrippedGovernor::Stopped { cause })
    }

    /// The stop signal this execution runs under, if the caller supplied one.
    ///
    /// Handed to the `SERVICE` federation seam so a deadline or a cancellation can
    /// **prevent** a request rather than only be noticed once one has returned. A signal
    /// only the evaluator can poll cannot fire while the evaluator is blocked inside a
    /// host call, which is the one place an unbounded wait is most likely.
    pub(crate) fn stop_signal(&self) -> Option<&Arc<dyn crate::governor::StopSignal>> {
        self.governors.as_ref()?.stop_signal()
    }

    /// Latch a governor trip that a seam outside the evaluator observed, so the evidence
    /// reports the same trip the result does.
    ///
    /// Falls back to the candidate itself on an ungoverned execution, which cannot happen
    /// through the federation seam — a source only reports a governor trip when it was
    /// handed a signal, and only a governed execution has one — but is the honest answer
    /// if it ever did.
    pub(crate) fn record_trip(&self, candidate: TrippedGovernor) -> TrippedGovernor {
        match self.governors.as_ref() {
            None => candidate,
            Some(state) => state.record_trip(candidate),
        }
    }

    /// Record an invocation a `SILENT` clause absorbed, on the evidence of a governed
    /// execution. An ungoverned execution returns a bare result with nowhere to carry the
    /// record, so there it is not kept.
    pub(crate) fn record_silenced(
        &self,
        invocation: purrdf_core::SilencedInvocation,
    ) -> Result<(), EvalError> {
        if let Some(state) = self.governors.as_ref() {
            state.record_silenced_admitted(invocation, &self.growth)?;
        }
        Ok(())
    }

    /// The caller-injected tables the fork-join safety walk consults — the one place
    /// this context's three registries are paired, so a call site cannot pass one and
    /// forget the others.
    pub(crate) fn safety_registries(&self) -> crate::parallel::SafetyRegistries<'d> {
        crate::parallel::SafetyRegistries {
            functions: self.user_functions.declarations(),
            relations: self.property_functions,
            aggregates: self.aggregates,
        }
    }

    /// Whether a per-row loop evaluating `expr` may be forked across parallel workers.
    ///
    /// Two independent conditions, and both are about what a forked child does **not**
    /// share with its parent:
    ///
    /// 1. [`crate::parallel::is_parallel_safe`] — the expression must not reach a builtin
    ///    that mints from per-query counter/RNG state, which a fork deliberately does not
    ///    share.
    /// 2. [`crate::parallel::expression_re_enters_evaluation`] — under **engaged**
    ///    governors, the expression must not be able to call back into whole-pattern
    ///    evaluation. A fork *does* share the `Arc<GovernorState>`, and this lane has no
    ///    ordered per-item ledger, so a charge raised from inside a worker lands in shared
    ///    atomics whose total depends on the chunk geometry — i.e. on the machine's thread
    ///    count. See that function for the measurement and the full argument.
    ///
    /// Asked here rather than at the four fork sites (`FILTER`, `BIND`, `OPTIONAL`'s
    /// inline condition, and the per-group aggregate compute) so the rule is stated once
    /// and a new fork site cannot inherit half of it.
    ///
    /// Inside a substituted window, a nested `EXISTS` the substitution left as a
    /// placeholder is judged by its site ([`crate::deferred_exists::ExistsSite::parallel_unsafe`]),
    /// the body the placeholder stands for, rather than by the placeholder.
    pub(crate) fn may_fork_row_loop(&self, expr: &purrdf_sparql_algebra::Expression) -> bool {
        // This target has no worker threads. A one-chunk worker would only copy the
        // context and retain a closure frame while an EXISTS recursively evaluates;
        // the direct row loop preserves its order and runs on the same context. Keep
        // the native fork gate below, including its parallel execution, unchanged.
        if cfg!(target_arch = "wasm32") {
            return false;
        }
        if !self.expression_is_parallel_safe(expr) {
            return false;
        }
        !self.governors_are_engaged() || !crate::parallel::expression_re_enters_evaluation(expr)
    }

    /// Whether `expr` draws from no state shared between rows, so that its value for one
    /// row does not depend on which other rows it is evaluated for. A nested `EXISTS` the
    /// substitution left as a placeholder is judged by the body it stands for.
    pub(crate) fn expression_is_parallel_safe(
        &self,
        expr: &purrdf_sparql_algebra::Expression,
    ) -> bool {
        match &self.deferred_exists {
            None => crate::parallel::is_parallel_safe(expr, self.safety_registries()),
            Some(deferred) => {
                crate::parallel::is_parallel_safe_with(expr, self.safety_registries(), &|body| {
                    placeholder_unsafe(deferred, body)
                })
            }
        }
    }

    /// [`Self::expression_is_parallel_safe`], with the scan's work list held by this
    /// execution's workspace.
    pub(crate) fn expression_is_parallel_safe_admitted(
        &self,
        expr: &purrdf_sparql_algebra::Expression,
    ) -> Result<bool, EvalError> {
        crate::parallel::is_parallel_safe_with_admitted(
            expr,
            self.safety_registries(),
            &|body| {
                self.deferred_exists
                    .as_ref()
                    .and_then(|deferred| placeholder_unsafe(deferred, body))
            },
            &self.growth,
        )
    }

    /// Whether `pattern` may be evaluated from a forked worker: the pattern-level twin of
    /// [`Self::may_fork_row_loop`]'s first condition, with the same reading of a
    /// placeholder.
    pub(crate) fn pattern_is_parallel_safe(&self, pattern: &GraphPattern) -> bool {
        match &self.deferred_exists {
            None => crate::parallel::is_parallel_safe_pattern(pattern, self.safety_registries()),
            Some(deferred) => crate::parallel::is_parallel_safe_pattern_with(
                pattern,
                self.safety_registries(),
                &|body| placeholder_unsafe(deferred, body),
            ),
        }
    }

    /// Whether one `GROUP BY` group's aggregate compute may be forked across
    /// parallel workers (`modifier::eval_group`'s per-group fork gate).
    ///
    /// Two conditions, both about a forked worker computing this ONE aggregate for
    /// this ONE group in isolation from every other group:
    ///
    /// 1. Every argument expression must pass [`Self::may_fork_row_loop`], exactly
    ///    as before this aggregate seam existed.
    /// 2. If `agg` is [`purrdf_sparql_algebra::AggregateFunction::Custom`], the
    ///    IRI must resolve against [`Self::aggregates`] to an aggregate declaring
    ///    [`crate::user_fn::Volatility::Stable`] — see
    ///    [`crate::parallel::aggregate_is_unsafe`] for why an UNRESOLVED custom
    ///    aggregate is conservatively UNSAFE here (the property-function
    ///    treatment, not the scalar-function one: an unresolved relation's
    ///    volatility is unknown, where an unresolved scalar function IRI has a
    ///    defined deterministic meaning).
    ///
    /// This governs WHICH GROUP runs on which worker, gating [`crate::modifier::begin_group_child_with_owner`]'s
    /// across-groups fork. It does NOT gate whether the fold WITHIN one group
    /// chunks: `eval_aggregate`/`eval_custom_aggregate` decide that separately —
    /// a built-in's within-group chunked fold never touches `EvalCtx` (see
    /// `crate::parallel::par_chunk_reduce_init`'s docs) so it needs no
    /// volatility check at all, and a custom aggregate's within-group chunking
    /// re-reads [`crate::agg_fn::CustomAggregate::volatility`] itself at that
    /// finer grain rather than reusing this method's answer, because a query
    /// with SEVERAL aggregates in one `GROUP BY` list — one `Custom` and
    /// `Volatile`, one built-in — must let the built-in chunk within its own
    /// group even on a query where [`Self::may_fork_aggregate`] returns `false`
    /// for the `Volatile` one (which only blocks that aggregate's own
    /// ACROSS-groups fork, not the built-in's within-group one).
    pub(crate) fn may_fork_aggregate(
        &self,
        agg: &purrdf_sparql_algebra::AggregateExpression,
    ) -> bool {
        if !agg.args().iter().all(|e| self.may_fork_row_loop(e)) {
            return false;
        }
        // A `FOLD`'s own `ORDER BY` sort keys are evaluated per row in exactly the
        // same loop its arguments are, so an unsafe builtin reachable through one
        // (`RAND`, `BNODE`, an `EXISTS` re-entry) makes the group just as unsafe to
        // fork. Empty for every other aggregate, so this costs nothing elsewhere.
        if !agg
            .order_by()
            .iter()
            .all(|order| self.may_fork_row_loop(order.expression()))
        {
            return false;
        }
        if let purrdf_sparql_algebra::AggregateFunction::Custom(iri) = agg.function() {
            return !crate::parallel::aggregate_is_unsafe(
                iri.as_str(),
                self.safety_registries().aggregates,
            );
        }
        true
    }

    /// The statement estimates this execution plans from.
    pub(crate) fn estimates(&self) -> crate::bgp::Estimates {
        crate::bgp::Estimates::for_state(self.governors.as_deref())
    }

    /// Whether this execution carries a governor that actually enforces something.
    ///
    /// `false` for every ungoverned query and for one governed by
    /// [`QueryGovernors::UNBOUNDED`](crate::QueryGovernors::UNBOUNDED), which declines
    /// both the ceilings and the accounting. It is the gate on every decision that must
    /// not fork work capable of charging.
    pub(crate) fn governors_are_engaged(&self) -> bool {
        self.governors
            .as_ref()
            .is_some_and(|state| state.is_engaged())
    }

    /// Whether two **sibling patterns** may be evaluated concurrently.
    ///
    /// `UNION` is the one operator that starts both of its arms at once
    /// (`purrdf_par::join`), and it is therefore the one place where two whole-pattern
    /// evaluations charge the same `Arc<GovernorState>` from two threads. Unlike a forked
    /// row loop, there is no expression to inspect: a sub-pattern always charges, so a
    /// governed `UNION` always races.
    ///
    /// It raced in fact, not in theory. `{ ?s ex:p ?o } UNION { ?s ex:q ?o }` under nine
    /// fuel produced **seven distinct outcomes** across sixty runs of one process — the
    /// certified answer was either five rows or none, and the reported consumption was
    /// 10, 12, 13 or 14 — because whichever arm the pool happened to schedule first drained
    /// the shared counter. That is the exact opposite of what a governor is for, and no
    /// certificate can repair it: the two arms disagree about how much budget there was.
    ///
    /// So a governed `UNION` evaluates its arms in source order on one thread, which is
    /// also the order the certificate's branch rule already assumes. An ungoverned
    /// `UNION` — which has no counter to race — keeps the fork untouched.
    pub(crate) fn may_fork_sibling_patterns(&self) -> bool {
        !self.growth.is_bounded() && !self.governors_are_engaged()
    }

    /// Whether every fork site of this evaluation runs its sequential implementation:
    /// the evaluation was opened sequential ([`EvalOptions::force_sequential`] — set by
    /// the fallible lazy-view entries, whose page request order and exact budget boundary
    /// are observable evidence no fork may race, and by the measurement seams).
    ///
    /// The decision is a field of this context, copied into every worker fork, so one
    /// evaluation's answer never reaches another evaluation interleaved on the same
    /// thread. A test build lets [`crate::parallel::force_parallel_for_test`] drive it:
    /// `Some(false)` there holds the whole evaluation — the `UNION` fork included — on
    /// one thread.
    pub(crate) fn sequential_operation_required(&self) -> bool {
        #[cfg(test)]
        if crate::parallel::forced_parallel_for_test() == Some(false) {
            return true;
        }
        self.growth.is_bounded() || self.options.force_sequential
    }

    /// The live governor accounting state, if this execution is governed at all.
    ///
    /// `None` is the ungoverned execution every non-governor entry point takes: every
    /// charge helper below short-circuits on this one null test, so an ungoverned query
    /// performs no atomic operation, no allocation, and no counter update anywhere on
    /// the hot path.
    pub(crate) const fn governor_state(
        &self,
    ) -> Option<&crate::workspace::SharedWorkspace<GovernorState>> {
        self.governors.as_ref()
    }

    /// Charge one occurrence of `point` against this execution's fuel.
    ///
    /// Two short-circuits, in this order: the ungoverned null test above, then the
    /// per-dimension engagement predicate
    /// ([`GovernorState::is_engaged_in`]) — so a caller who set only a deadline, or only
    /// an answer cap, never pays for a fuel counter it did not ask for.
    ///
    /// # Errors
    ///
    /// The governor that stopped this execution, once one has.
    ///
    /// # What the ledger sees
    ///
    /// The charge's atomic increment is recorded against the current node, including
    /// the charge that crosses a ceiling. A later sticky refusal adds nothing. Recording
    /// at the increment avoids attributing another worker's concurrent consumption.
    #[inline]
    pub(crate) fn charge(
        &self,
        point: crate::governor::ChargePoint,
    ) -> Result<(), TrippedGovernor> {
        #[cfg(test)]
        crate::vm::charge_trace::record(|| format!("charge {point:?}"));
        if let Some(deferral) = &self.exact_deferral {
            return self.charge_deferred(deferral, Some(point), point.cost());
        }
        match self.governors.as_ref() {
            None => Ok(()),
            Some(state) => {
                // A stop signal is independent of fuel engagement. Every logical charge
                // point is also a bounded work checkpoint even when the caller selected
                // only a deadline or cancellation and deliberately left fuel unbounded.
                if !state.is_engaged_in(purrdf_core::ResourceDimension::Fuel)
                    && let Some(tripped) = self.stop_check()
                {
                    return Err(tripped);
                }
                if self.ledger.is_some() {
                    state.charge_fuel_observed(point.cost(), false, |units| {
                        self.note_fuel(point, units);
                    })
                } else {
                    state.charge_point_if_engaged(point)
                }
            }
        }
    }

    /// Charge `occurrences` occurrences of `point` in one call — the scaled twin of
    /// [`Self::charge`], for a site that learns after the fact how many times a countable
    /// event happened rather than observing each one as it happens.
    ///
    /// `occurrences` is a *count of events*, not an amount of fuel: it is multiplied by the
    /// point's own schedule cost exactly as a loop of single charges would be, so the two
    /// spellings price identically and the ledger records the same decomposition. Charging
    /// in one call rather than in a loop matters for the same reason
    /// `crate::update`'s mutation charge does it: a relation that reports a million units
    /// of work should cost one atomic add, not a million of them, and the trip decision is
    /// the same either way because the fuel ceiling is a running sum.
    ///
    /// Zero occurrences short-circuits to `Ok` without touching the governor at all — a
    /// relation that did no work must not be able to trip a zero-fuel ceiling that a
    /// relation which was never asked would not have tripped.
    ///
    /// # Errors
    ///
    /// The governor that stopped this execution, once one has.
    #[inline]
    pub(crate) fn charge_occurrences(
        &self,
        point: crate::governor::ChargePoint,
        occurrences: u64,
    ) -> Result<(), TrippedGovernor> {
        #[cfg(test)]
        crate::vm::charge_trace::record(|| format!("charge {point:?} x{occurrences}"));
        if occurrences == 0 {
            return Ok(());
        }
        let units = occurrences.saturating_mul(point.cost());
        if let Some(deferral) = &self.exact_deferral {
            return self.charge_deferred(deferral, Some(point), units);
        }
        match self.governors.as_ref() {
            None => Ok(()),
            Some(state) => {
                // The same stop-signal independence `charge` documents: a caller who
                // selected only a deadline still gets a checkpoint here.
                if !state.is_engaged_in(purrdf_core::ResourceDimension::Fuel)
                    && let Some(tripped) = self.stop_check()
                {
                    return Err(tripped);
                }
                if self.ledger.is_some() {
                    state.charge_fuel_observed(units, false, |charged| {
                        self.note_fuel(point, charged);
                    })
                } else {
                    state.charge_if_engaged(purrdf_core::ResourceDimension::Fuel, units)
                }
            }
        }
    }

    /// Charge `amount` against `dimension`. See [`Self::charge`] for the short-circuits.
    ///
    /// # Errors
    ///
    /// The governor that stopped this execution, once one has.
    #[inline]
    pub(crate) fn charge_amount(
        &self,
        dimension: purrdf_core::ResourceDimension,
        amount: u64,
    ) -> Result<(), TrippedGovernor> {
        #[cfg(test)]
        crate::vm::charge_trace::record(|| format!("charge {dimension:?} {amount}"));
        if let Some(deferral) = &self.exact_deferral {
            let engaged = self
                .governors
                .as_ref()
                .is_some_and(|state| state.is_engaged_in(dimension));
            return match dimension {
                purrdf_core::ResourceDimension::Fuel => {
                    self.charge_deferred(deferral, None, amount)
                }
                purrdf_core::ResourceDimension::ScratchBytes if engaged => {
                    deferral.charge_scratch(amount, self.deferral_mark(deferral))
                }
                _ => match self.governors.as_ref() {
                    None => Ok(()),
                    Some(state) => state.charge_if_engaged(dimension, amount),
                },
            };
        }
        match self.governors.as_ref() {
            None => Ok(()),
            Some(state) => state.charge_if_engaged(dimension, amount),
        }
    }

    /// A fuel charge on a worker of a forked loop: deferred to the loop's ordered commit
    /// (see [`crate::row_checkpoint::ExactDeferral`]), with the work still reported to
    /// the stop signal as it is done, so a deadline or a cancellation is observed inside
    /// the worker as it is on the evaluation's own context.
    fn charge_deferred(
        &self,
        deferral: &crate::row_checkpoint::WorkerDeferral,
        point: Option<crate::governor::ChargePoint>,
        units: u64,
    ) -> Result<(), TrippedGovernor> {
        self.poll_deferred_work(units)?;
        deferral.charge_fuel(point, units, self.deferral_mark(deferral))
    }

    /// Report deferred work to the stop signal before admitting its fuel.
    fn poll_deferred_work(&self, units: u64) -> Result<(), TrippedGovernor> {
        if let Some(state) = self.governors.as_ref()
            && let Some(cause) = state.poll_stop_after(units)
        {
            return Err(state
                .tripped()
                .unwrap_or(TrippedGovernor::Stopped { cause }));
        }
        Ok(())
    }

    /// The size of the worker's own arena now, recorded with a deferred charge so that a
    /// commit refusing it counts the worker's mints up to that point, as the in-order
    /// loop's arena holds them when the same charge is refused there; `None` for a
    /// function body's arena, whose growth is deferred as bytes.
    fn deferral_mark(&self, deferral: &crate::row_checkpoint::WorkerDeferral) -> Option<usize> {
        deferral.owns_arena().then(|| self.scratch.computed_count())
    }

    /// Bring the arena's charge up to date on a worker of a forked loop: the worker's own
    /// arena is replayed by the loop's commit up to its size now; any other arena's growth
    /// (a function body's) is deferred as the bytes it is.
    fn defer_growth(
        &self,
        deferral: &crate::row_checkpoint::WorkerDeferral,
    ) -> Result<(), TrippedGovernor> {
        if !deferral.scratch_engaged() {
            return Ok(());
        }
        if deferral.owns_arena() {
            deferral.note_growth(self.scratch.computed_count());
            return Ok(());
        }
        match self.scratch.claim_uncharged_growth() {
            0 => Ok(()),
            bytes => deferral.charge_scratch(bytes, None),
        }
    }

    /// Record `tripped` on the shared expression barrier, so the operator owning the
    /// expression reports the truncation — except on a worker of a forked loop under a
    /// fuel deferral, whose refusals are its loop's ordered commit to decide: recorded
    /// from a worker, the first trip would be whichever worker the schedule ran first.
    pub(crate) fn record_barrier(&self, tripped: TrippedGovernor) {
        if self.exact_deferral.is_none() {
            self.expression_barrier.record(tripped);
        }
    }

    /// Whether the loop needs ordered small blocks and shared speculative-spend limits.
    /// Bookkeeping ceilings still record ordered charges, but do not require workers to
    /// advance together towards a caller's fuel or scratch bound.
    pub(crate) fn needs_bounded_loop_blocks(&self) -> bool {
        self.governors.as_ref().is_some_and(|state| {
            state
                .caller_ceiling(purrdf_core::ResourceDimension::Fuel)
                .is_some()
                || state
                    .caller_ceiling(purrdf_core::ResourceDimension::ScratchBytes)
                    .is_some()
        })
    }

    /// Whether a governed loop whose items charge from inside their own evaluation may
    /// fork: unless the caller set a loop-wide ceiling other than fuel and scratch
    /// bytes. Logical UDF depth remains enforced at call entry; the fork sites'
    /// separate registry checks exclude SPARQL and expression-bodied calls. The
    /// loop's ordered commit ([`crate::row_checkpoint::commit_items`]) charges what its
    /// items charged — their fuel, their scratch, the terms it re-interns for them — in
    /// item order, and a dimension only metered
    /// ([`QueryGovernors::METERED`](crate::QueryGovernors::METERED)'s bookkeeping
    /// ceiling) never trips, so its total is the same in any order. An answer cap, a
    /// cell ceiling and a remote-request ceiling are charged where no ordered commit
    /// sees them, so under one of those the loop runs in order.
    pub(crate) fn may_fork_governed_loop(&self) -> bool {
        // A test can hold these loops on their in-order loop.
        #[cfg(test)]
        if crate::parallel::direct_row_loops_forced_for_test() {
            return false;
        }
        // Inside a forked loop's worker (a function body's loop), the worker's deferral
        // already orders every charge: a loop forked here would commit around it.
        if self.exact_deferral.is_some() {
            return false;
        }
        let Some(state) = self.governors.as_ref() else {
            return true;
        };
        crate::governor::CALLER_SETTABLE_DIMENSIONS
            .into_iter()
            .filter(|dimension| {
                !matches!(
                    dimension,
                    purrdf_core::ResourceDimension::Fuel
                        | purrdf_core::ResourceDimension::ScratchBytes
                        | purrdf_core::ResourceDimension::UdfDepth
                )
            })
            .all(|dimension| state.caller_ceiling(dimension).is_none())
    }

    /// Record one operator instance's materialized bag as an observation of the
    /// intermediate-cell ceiling, **cell-denominated**: `rows * columns`.
    ///
    /// Cells, not rows: a solution row is a `SmallVec` that spills past four columns, so
    /// a two-column and a forty-column bag of the same row count are a twentyfold
    /// different allocation and a row-denominated ceiling would treat them alike.
    ///
    /// Compared inclusively against the **maximum** of any single operator instance —
    /// never a sum and never a running total. Summing would make a long, cheap query
    /// indistinguishable from one catastrophic cross product, which is the only failure
    /// this ceiling exists to stop.
    ///
    /// # Errors
    ///
    /// The governor that stopped this execution, once one has.
    #[inline]
    pub(crate) fn observe_cells(&self, rows: usize, columns: usize) -> Result<(), TrippedGovernor> {
        let cells = (rows as u64).saturating_mul(columns as u64);
        self.observe_cell_count(cells)
    }

    /// Record an already cell-denominated intermediate observation. Federation uses this
    /// when a bounded source reports the exact first response size it refused without
    /// materializing; ordinary in-engine producers use [`Self::observe_cells`].
    #[inline]
    pub(crate) fn observe_cell_count(&self, cells: u64) -> Result<(), TrippedGovernor> {
        let Some(state) = self.governors.as_ref() else {
            return Ok(());
        };
        if !state.is_engaged_in(purrdf_core::ResourceDimension::IntermediateCells) {
            return Ok(());
        }
        // The LEDGER'S per-node cell column only takes an observation from the node
        // whose own output is the wrapped node's true output — see
        // [`NodeFacts::COUNTS_ROWS`] — but the GOVERNOR'S real ceiling still sees every
        // observation regardless: a Values-Insertion scaffolding node genuinely
        // materializes the bag it reports, and the ceiling that bounds peak memory must
        // not blind itself to a real allocation just because the ledger declines to
        // print it against this node.
        if self.node_facts.has(NodeFacts::COUNTS_ROWS)
            && let Some(ledger) = self.ledger.as_ref()
        {
            ledger.record_cells(self.ledger_node, cells);
        }
        state.observe_peak(purrdf_core::ResourceDimension::IntermediateCells, cells)
    }

    /// Charge the scratch arena's growth since it was last charged.
    ///
    /// Each arena keeps its own charged watermark: other contexts sharing this
    /// execution's governor cannot hide its growth, and a copied arena charges
    /// the retention it owns independently. Repeated checkpoints cannot
    /// double-charge. That is what lets it run at every operator boundary — which is
    /// what makes the ceiling act *promptly*, rather than after the query has already
    /// minted its way out of memory.
    ///
    /// This dimension exists because arena growth is independent of every other meter: a
    /// `CONCAT`/`GROUP_CONCAT`/`REPLACE`/list-constructor query can exhaust memory with a
    /// perfectly satisfied row count and cell count.
    ///
    /// # Errors
    ///
    /// The governor that stopped this execution, once one has.
    #[inline]
    pub(crate) fn charge_scratch_growth(&self) -> Result<(), TrippedGovernor> {
        // A forked loop's worker mints into its own arena; the loop's ordered commit
        // counts the worker's mints into the evaluation's arena up to this point and
        // charges that growth, in item order, on the evaluation's own context.
        if let Some(deferral) = &self.exact_deferral {
            return self.defer_growth(deferral);
        }
        let Some(state) = self.governors.as_ref() else {
            return Ok(());
        };
        if !state.is_engaged_in(purrdf_core::ResourceDimension::ScratchBytes) {
            return Ok(());
        }
        let growth = self.scratch.claim_uncharged_growth();
        if growth == 0 {
            return Ok(());
        }
        state.charge(purrdf_core::ResourceDimension::ScratchBytes, growth)
    }

    /// Charge `count` rows against fuel **without discarding any of them**, reporting the
    /// governor that stopped the charge if one did.
    ///
    /// # Why this one does not cut, when a row loop's admission does
    ///
    /// A row loop's admission ([`crate::row_checkpoint::RowCheckpoint::pass`]) is charged
    /// *before* per-row work that has not happened yet —
    /// a `FILTER` predicate, a `BIND` expression — so refusing a row there refuses the
    /// work, and the cut is the bound. This one is charged *after* an operator has
    /// finished: `commit_node_output` runs on a materialized bag, so truncating it saves
    /// no work at all. It would only throw away rows the evaluator has already computed
    /// and already paid for further down.
    ///
    /// That distinction is not a nicety, it is what makes a budget **monotone**. The lift
    /// is exempt from charging, so a node under a truncation passes its whole bag upward
    /// for free — while a node whose child *completed* charged for that same bag row by
    /// row and cut it. The two disagreed at exactly the budget where a child stops being
    /// truncated and starts being complete, and the disagreement ran the wrong way:
    /// `SELECT * WHERE { ?s ex:p ?o }` over three edges returned two certified rows at 7
    /// fuel and **zero** at 8, because at 7 the scan truncated and the projection lifted
    /// its rows free, while at 8 the scan completed and the projection was charged for
    /// them with nothing left. A caller paging by raising the ceiling would have watched
    /// answers disappear, which is precisely what
    /// [`PartialSparqlResult::is_positional_prefix`](crate::PartialSparqlResult::is_positional_prefix)
    /// promises cannot happen.
    ///
    /// Charging without cutting makes the two paths agree: a node reports every row it
    /// computed, whether the trip landed below it or on its own output, and the answer
    /// grows with the budget. Fuel keeps its meaning — it meters *work*, and every charge
    /// point that bounds work still cuts — while the two dimensions that bound an answer's
    /// *size*, [`ResourceDimension::AnswerRows`](purrdf_core::ResourceDimension::AnswerRows)
    /// and
    /// [`ResourceDimension::IntermediateCells`](purrdf_core::ResourceDimension::IntermediateCells),
    /// are unaffected: the cap still cuts the final answer and the cell ceiling is
    /// observed on this same bag one step earlier.
    ///
    /// Neither the schedule nor the trip point moves, so this is not a
    /// [`GOVERNOR_PROFILE_VERSION`](crate::GOVERNOR_PROFILE_VERSION) change: the charge
    /// sequence and its costs are identical, the first trip latches at the identical
    /// point, and consumption up to that point is identical. Only the rows a stopped
    /// execution is allowed to report change, and they only ever grow.
    pub(crate) fn charge_committed_rows(&self, count: usize) -> Option<TrippedGovernor> {
        let state = self.governors.as_ref()?;
        if !state.is_engaged_in(purrdf_core::ResourceDimension::Fuel) {
            self.note_rows(count);
            return None;
        }
        let point = crate::governor::ChargePoint::CommittedOutputRow;
        for charged in 0..count {
            let result = if self.ledger.is_some() {
                state.charge_fuel_observed(point.cost(), false, |units| {
                    self.note_fuel(point, units);
                })
            } else {
                state.charge_point_if_engaged(point)
            };
            if let Err(tripped) = result {
                // Stop at the first refusal rather than charging the remaining rows into
                // a ceiling that is already crossed: the trip is latched and write-once,
                // so further charges could only inflate the reported consumption past the
                // point the execution actually stopped.
                self.note_rows(charged);
                return Some(tripped);
            }
        }
        self.note_rows(count);
        None
    }

    /// Record `count` committed output rows against the current node's ledger line only when
    /// [`NodeFacts::COUNTS_ROWS`] says this node's own output is the ledger node's true
    /// output.
    ///
    /// The split matters for a `LATERAL` right operand's Values-Insertion scaffolding: the
    /// leaf's unconstrained re-scan and the one-row `VALUES` table both did real work that
    /// must still be charged in fuel (nothing else could pay for it, and fuel's
    /// sum-to-total invariant depends on every unit landing somewhere), but neither is the
    /// wrapped node's true committed output — only the narrowing `Join`'s is. Counting all
    /// three into `rows` would make the printed `rows`/`actual-rows` a composite of three
    /// different nodes' outputs beside an estimate that predicts only one of them — see
    /// [`crate::expr::SubstitutionSource`]'s doc.
    #[inline]
    fn note_rows(&self, count: usize) {
        if self.node_facts.has(NodeFacts::COUNTS_ROWS)
            && let Some(ledger) = self.ledger.as_ref()
        {
            ledger.record_rows(self.ledger_node, count as u64);
        }
    }

    /// Fold every forked child's relation witness back into this context's own.
    ///
    /// The MERGE half of the fork/merge pair [`Self::witness`] documents: a fork hands
    /// its child an EMPTY witness, and the join site that collected the child's rows
    /// hands the child's attestations back here. Every join site owes this call —
    /// attestations a worker collected and nobody folded back are evidence that
    /// silently depends on whether the row happened to land on a worker, which is the
    /// one thing this record must never be a function of.
    ///
    /// Takes the harvests as a `Vec` rather than one at a time because that is the shape
    /// `crate::parallel::par_chunk_try_map_init` hands back, and because the
    /// fold is commutative and associative ([`RelationWitness::merge`]) — so the order
    /// this walks them in cannot change the result, and no site has to think about it.
    pub(crate) fn absorb_worker_witnesses(
        &mut self,
        witnesses: impl IntoIterator<Item = RelationWitness>,
    ) -> Result<(), EvalError> {
        for witness in witnesses {
            self.witness.try_merge(&witness, &self.growth)?;
        }
        Ok(())
    }

    /// Replace the evaluation options for this context. Used by the engine to thread
    /// its configured options into each per-query context, and by tests that need to
    /// flip a measurement seam.
    #[must_use]
    pub fn with_eval_options(mut self, options: EvalOptions) -> Self {
        self.options = options;
        self
    }

    /// Select a dated native XPath law for `REGEX` and `REPLACE` in this context.
    /// Syntax, flag and replacement errors remain expression errors; resource
    /// and allocation refusals propagate as [`EvalError::XPathRegex`].
    #[must_use]
    pub const fn with_xpath_regex(
        mut self,
        profile: purrdf_core::xsd_regex::xpath::Profile,
        limits: purrdf_core::xsd_regex::xpath::Limits,
    ) -> Self {
        self.xpath_regex = Some(Selection::new(profile, limits));
        self
    }

    /// The explicitly selected native law and bounds, or compatibility routing.
    #[must_use]
    pub const fn xpath_regex(
        &self,
    ) -> Option<(
        purrdf_core::xsd_regex::xpath::Profile,
        purrdf_core::xsd_regex::xpath::Limits,
    )> {
        Selection::parts(self.xpath_regex)
    }

    /// Answer `=` with `false`, rather than a type error, for a language-tagged
    /// string against a literal of an unrecognized datatype or an ill-typed one (see
    /// [`QueryOptions::disjoint_language_strings`](crate::QueryOptions::disjoint_language_strings)).
    #[must_use]
    pub const fn with_disjoint_language_strings(mut self, enabled: bool) -> Self {
        self.language_strings = if enabled {
            LanguageStringEquality::Disjoint
        } else {
            LanguageStringEquality::Core
        };
        self
    }

    /// Fork a `Send` child context for a parallel worker, sharing this context's
    /// immutable/read-only state and starting its mutable evaluation state fresh.
    ///
    /// The split is what makes fork-join deterministic under [`crate::parallel`]:
    ///
    /// - **Shared** (`dataset`/`remote`/`bgp_order_cache`/`options`, and the cheap
    ///   `Clone`s `active_graph`/`active_dataset`/`now`/`standpoint_predicates`):
    ///   read-only for the duration of evaluation, so sharing them across workers
    ///   cannot introduce a data race or a cross-worker ordering dependency.
    /// - **Empty** (`exists_inner_cache`/`exists_prepared_cache`/
    ///   `exists_definition_memo`/`exists_evidence_memo`): no worker answers an
    ///   `EXISTS`. Each row loop's fork gate asks
    ///   [`crate::parallel::expression_re_enters_evaluation`], a forked `UNION`'s arms
    ///   hold only basic graph patterns, joins and unions, and a forked seeded
    ///   `OPTIONAL`'s right operand is one basic graph pattern. A worker that did answer
    ///   one would derive the same value again.
    /// - **Lent base, fresh appends** (`scratch`): input rows carry
    ///   [`crate::scratch::SolutionTerm::Computed`] ids that index into THIS
    ///   context's scratch value table, so a child given a fresh, empty scratch
    ///   could not resolve them (wrong value, or an out-of-bounds panic). The
    ///   child extends the parent's [`crate::scratch::ScratchInterner`] (value table
    ///   AND its value→id dedup index), lent frozen for the fork-join
    ///   ([`Self::lend_arena`]): the child resolves every
    ///   existing `Computed` id identically to the parent, and any NEW value it
    ///   mints is deduped against the lent index and its own exactly as the
    ///   parent would dedup it. A child's fresh mints are ephemeral — discarded
    ///   for a read-only FILTER predicate (the surviving rows are the original
    ///   rows, nothing new escapes) or, for a minting worker, captured by
    ///   [`crate::parallel::portable_row`] as a `Vec` of
    ///   [`crate::parallel::PortableTerm`] while the child's scratch is still
    ///   alive and re-interned against the parent by
    ///   [`crate::parallel::reintern_minted_row`] so each freshly-minted cell's
    ///   id is valid in the parent's space (a raw child `ScratchId` is never
    ///   reused in the parent — only the id space, not individual ids, is
    ///   shared).
    /// - **Fresh** (`xpath_regex_cache`, `cached_bool_terms`, `xsd_parse_cache`,
    ///   `constructed`): per-worker mutable state that must
    ///   NOT be shared, so each worker mints its own constructed-quad buffer
    ///   without contending on a lock. The caller
    ///   classifies each worker row with [`crate::parallel::minted_row`] into a
    ///   [`crate::parallel::MintedRow`] (`Direct` — no post-fork mint, passed
    ///   through untouched — or `Portable`) and folds it back into the parent
    ///   via [`crate::parallel::reintern_minted_row`], invoked once per row in
    ///   source-index order across all workers, so the result is bit-identical
    ///   to sequential evaluation. A read-only FILTER-predicate worker never
    ///   reaches this path: only the boolean result and the original `Copy` row
    ///   escape, so its child scratch is discarded whole.
    /// - **Copied scalars** (`bnode_counter`, `rng_state`): their only stateful
    ///   builtins (`BNODE`, `RAND`/`UUID`/`STRUUID`, and the PurRDF list
    ///   constructors) are excluded from parallel evaluation by
    ///   [`crate::parallel::is_parallel_safe`], so the copied value is never
    ///   actually observed divergently across workers — copying it here is
    ///   harmless rather than load-bearing.
    ///
    /// `lent` is the arena this context lent for the fork-join.
    pub(crate) fn fork_for_worker(
        &self,
        lent: Option<&Arc<ScratchInterner>>,
    ) -> Result<Self, EvalError> {
        self.fork_with_scratch(lent.map_or_else(
            || ScratchInterner::after_empty(&self.scratch),
            ScratchInterner::over,
        ))
    }

    /// [`Self::fork_for_worker`] over a copy of this context's arena, for a test that
    /// reads its parent and its worker side by side.
    #[cfg(test)]
    pub(crate) fn fork_copy_for_test(&self) -> Result<Self, EvalError> {
        self.fork_with_scratch(self.scratch.clone())
    }

    /// Lend this context's arena to the workers of one fork-join, which extend it
    /// ([`Self::fork_for_worker`]) rather than copy it: starting a worker costs the
    /// same whatever the evaluation has computed so far, whether the pool splits the loop
    /// or one worker runs all of it. `None` for an arena that holds no value: there is
    /// nothing to lend, and the workers start empty.
    ///
    /// Until [`Self::reclaim_arena`] takes the loan back this context holds an empty
    /// arena, so nothing between the two calls may read or intern a computed term through
    /// it; the workers do that through their own contexts.
    pub(crate) fn lend_arena(&mut self) -> Option<Arc<ScratchInterner>> {
        #[cfg(test)]
        if !self.exists_inner_cache.is_empty() || !self.exists_definition_memo.is_empty() {
            FORK_OVER_EXISTS_ANSWERS_COUNT.with(|count| count.set(count.get() + 1));
        }
        (self.scratch.computed_count() > 0).then(|| Arc::new(core::mem::take(&mut self.scratch)))
    }

    /// Take back what [`Self::lend_arena`] lent, exactly as it was, once every worker is
    /// gone. Called before the fork-join's own outcome is propagated, so a loop that
    /// failed leaves the arena in place too.
    ///
    /// # Errors
    ///
    /// An internal error when a worker still holds the loan. The fork-join primitives drop
    /// each worker before they return, so none does.
    pub(crate) fn reclaim_arena(
        &mut self,
        lent: Option<Arc<ScratchInterner>>,
    ) -> Result<(), EvalError> {
        if let Some(arena) = lent {
            self.scratch = Arc::try_unwrap(arena)
                .map_err(|_| EvalError::internal("a worker outlived the arena lent to it"))?;
        }
        Ok(())
    }

    /// A worker of this context whose arena is `scratch`.
    fn fork_with_scratch(&self, scratch: ScratchInterner) -> Result<Self, EvalError> {
        Ok(Self {
            dataset: self.dataset,
            bounded_workspace: self.bounded_workspace,
            workspace: self.workspace.clone(),
            growth: self.growth.clone(),
            evidence_input: self.evidence_input.clone(),
            native_evidence: self.native_evidence_for_child()?,
            candidate_scope: self.candidate_scope,
            evidence_answer: None,
            evidence_search: None,
            evidence_verdict: None,
            evidence_stop: None,
            annotation_range: self.annotation_range.clone(),
            bgp_cursor_sources: self.bgp_cursor_sources,
            cursor_delivery: self.cursor_delivery,
            cursor_buffering: self.cursor_buffering.clone(),
            term_lookup: if self.growth.is_bounded() {
                self.term_lookup.fork_admitted(&self.growth)?
            } else {
                TermLookup::default()
            },
            scratch,
            computed_admission: Vec::new(),
            computed_admission_storage: None,
            active_graph: self.active_graph,
            active_dataset: self.active_dataset.clone(),
            bnode_counter: self.bnode_counter,
            // Carried exactly like `bnode_counter`: the prefix is part of the mint
            // state, so a worker that (hypothetically) minted would spell the same
            // labels the parent would. A shallow clone of the original immutable lexical owner.
            bnode_mint_prefix: self.bnode_mint_prefix.clone(),
            // Per-row `BNODE(strExpr)` memo state. Like `bnode_counter`, only ever
            // observed by `Function::BNode`, which `is_parallel_safe` classifies
            // UNSAFE — so a worker never evaluates it and this state is never read
            // divergently. Each worker gets a fresh empty memo / copied scalar; both
            // are harmless rather than load-bearing (mirrors the `bnode_counter`
            // note above).
            current_row: self.current_row,
            bnode_memo: crate::AdmittedMap::default(),
            now: self.now.clone(),
            rng_state: self.rng_state,
            options: self.options,
            language_strings: self.language_strings,
            standpoint_predicates: self.standpoint_predicates.clone(),
            loss_vocabulary: self.loss_vocabulary.clone(),
            // EMPTY: no worker answers an `EXISTS` (the gates are listed at
            // `fork_for_worker`), and the memos hold an entry per graph and
            // per distinct restriction, so inheriting them would make every loop pay for
            // the answers of the loops before it.
            exists_inner_cache: crate::AdmittedMap::default(),
            exists_prepared_cache: crate::AdmittedMap::default(),
            exists_definition_memo: crate::AdmittedMap::default(),
            exists_evidence_memo: crate::AdmittedMap::default(),
            xpath_regex: self.xpath_regex,
            xpath_regex_cache: crate::xpath_regex::Cache::default(),
            cached_bool_terms: [None, None],
            xsd_parse_cache: crate::parsed_value::ParsedCache::default(),
            constant_parses: crate::parsed_value::ConstantParses::default(),
            remote: self.remote,
            bgp_order_cache: self.bgp_order_cache,
            constructed: crate::workspace::ConstructedCells::default(),
            // COPIED (a `bool`, not a shared/locked structure — copying it needs no
            // more synchronization than resetting it would), and NOT reset to
            // `false`: a `FILTER`/`BIND` worker forked from INSIDE a per-row
            // substituted `EXISTS`/`LATERAL` window (`crate::binop::eval_correlated`
            // via `may_fork_row_loop`, e.g. a doubly-nested correlated `EXISTS`
            // whose OUTER definition-path substitution wraps a `FILTER` the inner
            // materializes many rows for) is STILL evaluating that same window's
            // synthetic, per-row heap temporaries — resetting to `false` here would
            // let the worker treat those addresses as stable plan identities again,
            // reopening exactly the ABA cache-aliasing hazard this flag exists to
            // close (`Self::in_substituted_exists`'s own doc), now merely scoped to
            // the parallel path instead of eliminated. Same reasoning as
            // `correlated_node_maps`, immediately below, which already inherits
            // rather than resets for the identical reason.
            in_substituted_exists: self.in_substituted_exists,
            active_copied_pattern: self.active_copied_pattern.clone(),
            // SHARED (cheap `Arc` clones), not fresh: a worker evaluating part of a
            // correlated substituted tree must resolve the SAME ledger identities its
            // parent would — dropping the stack here would silently reproduce the false-zero
            // attribution this field exists to fix, just scoped to the parallel path.
            correlated_node_maps: self.correlated_node_maps.clone(),
            // SHARED for the same reason as `in_substituted_exists`: a worker evaluating
            // part of the window's copy reaches the same placeholders its parent would. The
            // plan-node site cache is shared outright (one `Arc`), so a site a worker
            // prepares is not dropped with the worker — see
            // `crate::deferred_exists::PlanSites`.
            deferred_exists: self.deferred_exists.clone(),
            plan_exists_sites: self.plan_exists_sites.clone(),
            // Carried, not reset: a worker evaluating part of a join's right operand (a
            // `UNION` arm) must answer a variable-endpoint `SERVICE` over the same
            // endpoints its parent would. The terms are the parent's, and a worker's
            // scratch extends the parent's, so they read back the same.
            endpoint_frames: self.endpoint_frames.clone_admitted(&self.growth)?,
            // SHARED: the worker evaluates part of the same tree.
            plan: self.plan.clone(),
            // Scoped workers finish while the numbered temporary AST is alive.
            positive_shape: self.positive_shape.clone(),
            #[cfg(test)]
            temporary_positive_numberings: self.temporary_positive_numberings,
            // The query's effective base IRI is a read-only per-query constant.
            // `IRI()`/`URI()` (parallel-safe, so reachable in a parallel `Extend`)
            // resolve relative references against it, so every worker must see it.
            base_iri: self.base_iri.clone(),
            // Read-only shared registry (a `Copy` pointer) and the current call
            // depth: a worker that evaluates a `Function::Custom` user-function call
            // must see the same table and depth bound as its parent.
            user_functions: self.user_functions,
            geo: self.geo,
            user_function_admission: self.user_function_admission.clone(),
            // Read-only shared registry (a `Copy` pointer), for the same reason: a
            // worker that evaluates a property-function call must resolve the
            // predicate IRI against the same table its parent would.
            property_functions: self.property_functions,
            shapes: self.shapes,
            shape_state: self.shape_state.fork(),
            bucketed_group: None,
            window_bgp: None,
            ordinal_barriers: self.ordinal_barriers.fork(),
            expanded_dictionary: self.expanded_dictionary.clone(),
            // Read-only shared registry (a `Copy` pointer), for the same reason: a
            // worker computing one group's fold through a registered custom
            // aggregate must resolve its IRI against the same table its parent
            // would.
            aggregates: self.aggregates,
            udf_depth: self.udf_depth,
            max_udf_depth: self.max_udf_depth,
            division: self.division,
            // A worker's deferral is installed by the loop that forks it, for that
            // loop's rows; a function body runs on its caller's row, and defers with it.
            exact_deferral: self
                .exact_deferral
                .as_ref()
                .map(crate::row_checkpoint::WorkerDeferral::inherited),
            // A `Copy` borrow of the SAME graph the parent is querying: a worker must
            // evaluate an expression-bodied function against its parent's focus graph.
            focus_graph: self.focus_graph,
            // SHARED, not fresh: one live accounting state across every worker, so the
            // budget is not multiplied by the thread count.
            governors: self.governors.clone(),
            // SHARED, not fresh: a worker that observes a truncation inside an
            // expression-embedded `EXISTS` must be able to tell the parent, and the
            // worker's own context is dropped the instant its closure returns.
            expression_barrier: self.expression_barrier.clone(),
            // SHARED: the plan, and therefore its row ceilings, is the same one.
            cap_pushdown: self.cap_pushdown.clone(),
            // COPIED: a worker is evaluating part of its parent's node, so it charges the
            // parent's node. Resetting either cursor would scatter one node's charges
            // across the ledger by worker count.
            cap_at: self.cap_at,
            ledger: self.ledger.clone(),
            ledger_node: self.ledger_node,
            node_facts: self.node_facts,
            // EMPTY, then merged back by the join site that collected this child's rows:
            // the fork/merge pair is what keeps the record lock-free (see the field's own
            // doc and [`RelationWitness::merge`]). Cloning the parent's would double-count
            // every invocation the parent had already recorded when the merge folded it
            // back in.
            witness: RelationWitness::default(),
            // COPIED: a worker is evaluating part of its parent's execution, which will be
            // materialized into its parent's return type. A child that decided this for
            // itself would refuse an incomplete relation the parent was entitled to
            // report, purely because the row it was handed landed on a worker.
            witnessing: self.witnessing,
        })
    }

    /// Attach a caller-injected SHACL-AF function registry (`sh:SPARQLFunction`) for
    /// this evaluation. The borrow shares the dataset lifetime `'d`; a context
    /// without one leaves it `None` and a call-position IRI unknown to the closed
    /// `PurrdfFn` set is an XSD cast or an unsupported-function error.
    #[must_use]
    pub fn with_user_functions(
        mut self,
        registry: &'d crate::user_fn::BoundFunctionRegistry,
    ) -> Self {
        self.user_functions = registry;
        self
    }

    /// Attach the invocation law for SPARQL-bodied functions, or clear it with
    /// `None`. Children and workers retain the same shared owner.
    #[must_use]
    pub fn with_user_function_admission(
        mut self,
        admission: Option<&Arc<dyn crate::user_fn::UserFunctionAdmission>>,
    ) -> Self {
        self.user_function_admission = admission.cloned();
        self
    }

    /// Attach the frozen graph a dataset-aware (expression-bodied) user function's
    /// body is evaluated against — the `focusGraph` of SHACL 1.2 SPARQL Extensions
    /// §7.3. The borrow shares the dataset lifetime `'d`.
    ///
    /// A context without one cannot call such a function at all: the call is refused
    /// rather than answered from a graph it never read (see
    /// `user_fn::eval_expr_function`).
    #[must_use]
    pub fn with_focus_graph(mut self, graph: &'d Arc<RdfDataset>) -> Self {
        self.focus_graph = Some(graph);
        self
    }

    /// Seed the user-function call depth this evaluation starts at.
    ///
    /// Zero — the default — is a top-level query. A non-zero seed is what makes a
    /// cycle that LEAVES the evaluator and comes back still terminate: an
    /// expression-bodied function's body may run a query of its own, and if that
    /// query's context restarted the counter at zero the depth bound would never be
    /// reached no matter how deep the cycle went.
    #[must_use]
    pub fn with_call_depth(mut self, depth: u32) -> Self {
        self.udf_depth = depth;
        self
    }

    /// Carry the caller's geographic bindings through this context and its children.
    #[must_use]
    pub const fn with_geo_profile(mut self, profile: &'d purrdf_geo_kernel::GeoProfile) -> Self {
        self.geo = profile;
        self
    }

    /// Set the precision an `xsd:integer`/`xsd:decimal` quotient is formed at — for
    /// `/` and for `AVG` alike. The default,
    /// [`DivisionPolicy::xsd_default`](purrdf_xsd::exact::DivisionPolicy::xsd_default),
    /// keeps terminating quotients exact and rounds repeating ones to eighteen
    /// fractional digits, half to even.
    #[must_use]
    pub const fn with_division_policy(
        mut self,
        division: purrdf_xsd::exact::DivisionPolicy,
    ) -> Self {
        self.division = division;
        self
    }

    /// Count a numeric expression error of `code` that the evaluation absorbs into an
    /// unbound value, for the governed outcome's evidence
    /// ([`purrdf_core::GovernorEvidence::expression_errors`]). Nothing is kept when no
    /// governor state is attached: an ungoverned evaluation reports no evidence.
    pub(crate) fn record_expression_error(&self, code: Option<purrdf_xsd::ErrorCode>) {
        if let (Some(state), Some(code)) = (self.governors.as_ref(), code) {
            state.record_expression_error(code);
        }
    }

    /// Charge one operation on the arbitrary-precision numeric tower before it runs:
    /// its limb work as
    /// [`ChargePoint::RowExpressionEvaluation`](crate::governor::ChargePoint::RowExpressionEvaluation)
    /// occurrences against the fuel ceiling, and its working set against the
    /// scratch-byte ceiling as a transient admission (`GovernorState::admit_transient`),
    /// after bringing the arena's own charge up to date — so the bytes the operation
    /// needs must fit beside everything the query has already minted. A zero cost
    /// (machine-word operands) charges nothing.
    pub(crate) fn charge_exact_numeric(
        &self,
        cost: purrdf_xsd::exact::Cost,
    ) -> Result<(), TrippedGovernor> {
        if cost == purrdf_xsd::exact::Cost::ZERO {
            return Ok(());
        }
        if cost.work() == 0 {
            return admit_numeric_scratch(
                self.governors.as_deref(),
                self.exact_deferral.as_ref(),
                &self.scratch,
                cost.bytes(),
            );
        }
        // A worker of a forked row loop defers the charge to the loop's ordered commit:
        // charged here, it would land in the shared counters in schedule order.
        if let Some(deferral) = &self.exact_deferral {
            if deferral.owns_arena() {
                self.poll_deferred_work(cost.work())?;
                return deferral.charge_numeric(
                    crate::governor::ChargePoint::RowExpressionEvaluation,
                    cost.work(),
                    self.scratch.computed_count(),
                    cost.bytes(),
                );
            }
            self.charge_deferred(
                deferral,
                Some(crate::governor::ChargePoint::RowExpressionEvaluation),
                cost.work(),
            )?;
            if cost.bytes() == 0 || !deferral.scratch_engaged() {
                return Ok(());
            }
            self.defer_growth(deferral)?;
            return deferral.admit_transient(cost.bytes());
        }
        self.charge_occurrences(
            crate::governor::ChargePoint::RowExpressionEvaluation,
            cost.work(),
        )?;
        let Some(state) = self.governors.as_ref() else {
            return Ok(());
        };
        if cost.bytes() == 0 || !state.is_engaged_in(purrdf_core::ResourceDimension::ScratchBytes) {
            return Ok(());
        }
        self.charge_scratch_growth()?;
        state.admit_transient(purrdf_core::ResourceDimension::ScratchBytes, cost.bytes())
    }

    /// Attach a caller-injected property-function registry for this evaluation, so a
    /// predicate IRI the parser lowered to a
    /// [`purrdf_sparql_algebra::GraphPattern::PropertyFunction`]
    /// resolves to a registered relation. The borrow shares the dataset lifetime `'d`.
    ///
    /// Attaching an EMPTY registry is exactly equivalent to attaching none: the
    /// resolution path asks the same question of both and gets the same answer, so no
    /// query's result can distinguish the two configurations.
    #[must_use]
    pub fn with_property_functions(
        mut self,
        registry: &'d crate::property_fn::PropertyFunctionRegistry<'d>,
    ) -> Self {
        self.property_functions = registry;
        self
    }

    /// Carry caller-owned physical knowledge through the existing native context.
    #[must_use]
    pub fn with_shapes(mut self, shapes: &'d crate::shapes::ShapeRegistry) -> Self {
        self.shapes = shapes;
        self
    }

    /// Attach a caller-injected custom-aggregate registry for this evaluation, so
    /// an `AggregateFunction::Custom(iri)` call resolves to a registered
    /// aggregate. The borrow shares the dataset lifetime `'d`.
    ///
    /// Attaching an EMPTY registry is exactly equivalent to attaching none — the
    /// resolution path asks the same question of both and gets the same answer,
    /// the same pin [`Self::with_property_functions`] states for its registry.
    #[must_use]
    pub fn with_aggregates(mut self, registry: &'d crate::agg_fn::AggregateRegistry) -> Self {
        self.aggregates = registry;
        self
    }

    /// Observe the next logical call once. A governed refusal records its typed
    /// expression barrier; an ordinary refusal names the caller's finite limit.
    pub(crate) fn next_udf_depth(&self) -> Result<Option<u32>, EvalError> {
        let next_depth = self
            .udf_depth
            .checked_add(1)
            .ok_or(EvalError::WorkspaceBoundOverflow)?;
        if let Some(state) = self.governors.as_ref()
            && let Err(tripped) = state.observe_peak(
                purrdf_core::ResourceDimension::UdfDepth,
                u64::from(next_depth),
            )
        {
            self.record_barrier(tripped);
            return Ok(None);
        }
        if let Some(limit) = self.max_udf_depth
            && u64::from(next_depth) > limit
        {
            return Err(EvalError::function_operational(format!(
                "SHACL-AF function recursion exceeded the depth bound of {limit}"
            )));
        }
        Ok(Some(next_depth))
    }

    pub(crate) fn child_for_user_fn(&self) -> Result<Option<Self>, EvalError> {
        let Some(next_depth) = self.next_udf_depth()? else {
            return Ok(None);
        };
        Ok(Some(Self {
            dataset: self.dataset,
            bounded_workspace: self.bounded_workspace,
            workspace: self.workspace.clone(),
            growth: self.growth.clone(),
            evidence_input: self.evidence_input.clone(),
            native_evidence: self.native_evidence_for_child()?,
            candidate_scope: self.candidate_scope,
            evidence_answer: None,
            evidence_search: None,
            evidence_verdict: None,
            evidence_stop: None,
            annotation_range: None,
            bgp_cursor_sources: self.bgp_cursor_sources,
            cursor_delivery: self.cursor_delivery,
            cursor_buffering: self.cursor_buffering.clone(),
            term_lookup: if self.growth.is_bounded() {
                self.term_lookup.fork_admitted(&self.growth)?
            } else {
                TermLookup::default()
            },
            // Fresh: the body is an independent query that mints its own computed
            // terms; its parameter inputs ride in as ground substitutions, not
            // scratch ids. The invocation carries parent blank reservations
            // only when the body's effects can reach fresh allocation.
            scratch: ScratchInterner::default(),
            computed_admission: Vec::new(),
            computed_admission_storage: None,
            // The body evaluates as a root query; `evaluate_query` re-installs the
            // body's own FROM/base, so seed the default graph here.
            active_graph: GraphMatch::Default,
            active_dataset: ActiveDataset::store_default(),
            // Inherit the parent counter so body-minted blanks continue the
            // parent's sequence; the advanced value is merged back after the call.
            bnode_counter: self.bnode_counter,
            // Inherited with the counter: a function body minting under the same
            // evaluation must spell labels in the same (possibly prefixed) space.
            bnode_mint_prefix: self.bnode_mint_prefix.clone(),
            current_row: 0,
            bnode_memo: crate::AdmittedMap::default(),
            now: self.now.clone(),
            rng_state: self.rng_state,
            options: self.options,
            language_strings: self.language_strings,
            standpoint_predicates: self.standpoint_predicates.clone(),
            loss_vocabulary: self.loss_vocabulary.clone(),
            exists_inner_cache: crate::AdmittedMap::default(),
            exists_prepared_cache: crate::AdmittedMap::default(),
            exists_definition_memo: crate::AdmittedMap::default(),
            exists_evidence_memo: crate::AdmittedMap::default(),
            xpath_regex: self.xpath_regex,
            xpath_regex_cache: crate::xpath_regex::Cache::default(),
            cached_bool_terms: [None, None],
            xsd_parse_cache: crate::parsed_value::ParsedCache::default(),
            constant_parses: crate::parsed_value::ConstantParses::default(),
            remote: self.remote,
            bgp_order_cache: self.bgp_order_cache,
            constructed: crate::workspace::ConstructedCells::default(),
            in_substituted_exists: false,
            active_copied_pattern: None,
            // SHARED, like `ledger`: the body's own nodes never resolve through it (their
            // addresses are in neither the plan nor any live substitution window, so
            // `resolve_ledger_ordinal` always misses for them and `ledger_node` stays put —
            // see that field's doc), but a body called FROM inside a correlated window must
            // still see the enclosing window's map for any of ITS OWN charges that legitimately
            // resolve through it.
            correlated_node_maps: self.correlated_node_maps.clone(),
            // A function body is its own query: no placeholder of the caller's copy is in
            // it, and its own `EXISTS` bodies are its own.
            deferred_exists: None,
            plan_exists_sites: None,
            // A function body is its own query: no join of the caller's encloses its
            // clauses, so no endpoint list of the caller's applies to them.
            endpoint_frames: crate::service_endpoints::EndpointFrames::default(),
            // The body's own tree is installed when it is prepared for evaluation
            // (`prepare_query_context`); nothing of the caller's applies to it.
            plan: None,
            positive_shape: None,
            #[cfg(test)]
            temporary_positive_numberings: 0,
            base_iri: None,
            user_functions: self.user_functions,
            geo: self.geo,
            user_function_admission: self.user_function_admission.clone(),
            // Inherited with the function table: a function body is SPARQL like any
            // other, so a property-function call inside it resolves against the same
            // relations the calling query sees.
            property_functions: self.property_functions,
            shapes: self.shapes,
            shape_state: self.shape_state.fork(),
            bucketed_group: None,
            window_bgp: None,
            ordinal_barriers: crate::shapes::barrier::BarrierState::default(),
            expanded_dictionary: None,
            // Inherited for the same reason: a function body's own `GROUP BY` (it is
            // SPARQL like any other) resolves a `Custom` aggregate against the same
            // registry the calling query sees.
            aggregates: self.aggregates,
            udf_depth: next_depth,
            max_udf_depth: self.max_udf_depth,
            division: self.division,
            // A worker's deferral is installed by the loop that forks it, for that
            // loop's rows; a function body runs on its caller's row, and defers with it.
            exact_deferral: self
                .exact_deferral
                .as_ref()
                .map(crate::row_checkpoint::WorkerDeferral::inherited),
            // Inherited for the same reason as the registries: a function body is
            // evaluated over the graph the calling query is running over.
            focus_graph: self.focus_graph,
            // SHARED: a function body's evaluation spends the caller's budget, not a
            // fresh one — otherwise a query could evade its ceiling by calling a
            // function.
            governors: self.governors.clone(),
            // SHARED: a function call sits in an expression position, so a truncation
            // inside the body makes the call's value unknowable — exactly the opaque
            // edge an `EXISTS` is, and reported through the same cell so the operator
            // owning the calling expression withholds its rows.
            expression_barrier: self.expression_barrier.clone(),
            // NONE: the body is a different query with its own plan and its own modifiers,
            // so the calling query's row ceilings say nothing about it. A body that wants
            // a ceiling gets one from its own `LIMIT`.
            cap_pushdown: None,
            cap_at: None,
            // SHARED, and the cursor deliberately does NOT move: the body's nodes are not
            // in the calling plan, so its cost is reported against the call site — the one
            // node a reader of the ledger can act on.
            ledger: self.ledger.clone(),
            ledger_node: self.ledger_node,
            node_facts: {
                let mut facts = self.node_facts;
                facts.set(NodeFacts::SELECTED, false);
                facts
            },
            // EMPTY and merged back by `crate::user_fn::eval_user_function` alongside the
            // other child state that must survive the return boundary: a function body is
            // SPARQL like any other and can invoke a relation, so its attestations belong
            // to the calling query's receipt.
            witness: RelationWitness::default(),
            // INHERITED, for `fork_for_worker`'s reason: a body called from inside a
            // governed query is part of that query's execution, and its relations are
            // reported on the same receipt.
            witnessing: self.witnessing,
        }))
    }

    /// A compact hashable encoding of the active graph, for [`ExistsCacheKey`].
    /// The named-graph id rides as `Option<D::Id>` (not a truncated integer) so the
    /// key is collision-free for any id width (e.g. a `u64` `GlobalTermId`).
    pub(crate) fn graph_key(&self) -> (u8, Option<D::Id>) {
        match self.active_graph {
            GraphMatch::Any => (0, None),
            GraphMatch::Default => (1, None),
            GraphMatch::Named(id) => (2, Some(id)),
        }
    }

    /// The [`PreparedExists`] for `pattern` — an `EXISTS`/`NOT EXISTS` inner — computing
    /// it fresh on the first reach and reusing it for every later reach of the SAME AST
    /// node within this evaluation (`crate::enf`'s module doc, "Prepare-seam choice").
    ///
    /// While [`Self::in_substituted_exists`] is set, `pattern`'s address may be a per-row
    /// heap temporary that can alias a dropped-and-reused allocation from an earlier outer
    /// row — the same ABA hazard [`Self::exists_inner_cache`] guards against — so it is
    /// never a cache key there, and the preparation is built fresh and returned uncached. A nested `EXISTS` inside a substituted copy does not come
    /// here at all: the substitution left it as a placeholder whose site was prepared once,
    /// from the written body (see [`crate::deferred_exists`]). What does come here inside a
    /// window is a body the window evaluates as it is written, or one substituted in full
    /// (a `SERVICE` body, or layers that disagree) — the second of which is exactly the
    /// case a cached preparation would answer with an earlier row's substitution.
    pub(crate) fn prepared_exists(
        &mut self,
        pattern: &GraphPattern,
    ) -> Result<crate::workspace::SharedWorkspace<PreparedExists>, EvalError> {
        if self.in_substituted_exists {
            return crate::workspace::SharedWorkspace::new_admitted(
                PreparedExists::build_with_evidence_admitted(
                    pattern,
                    self.may_have_evidence(),
                    &self.growth,
                )?,
                &self.growth,
            );
        }
        // A bounded execution must not mutate a caller-owned plan's persistent
        // cache with its query account. Evidence preparation also stays query
        // local: a cached ordinary ENF body has only an emptiness proof. The
        // per-run memo preserves one preparation per body and dies on failure.
        //
        // A body the plan does not keep, because its values change between runs, is kept
        // by the per-run memo too. Within one evaluation, every preparation reached
        // outside a substituted window therefore lives as long as the answer caches,
        // which their address keys require: they name nodes inside the preparation, and a
        // freed one's address could be handed to the next body's. The engine builds one
        // context for each evaluation; a caller that evaluates twice with one context
        // and two plans does not have this guarantee for the first plan's bodies.
        if !self.may_have_evidence()
            && !self.growth.is_bounded()
            && let Some(plan) = self.plan.as_ref()
            && let Some(site) = plan
                .node_of(pattern)
                .and_then(|body| plan.shape().keeping_site_of(body))
        {
            return plan.shape().prepared_exists(site, &self.growth, || {
                PreparedExists::build_admitted(pattern, &self.growth)
            });
        }
        let key = std::ptr::from_ref(pattern) as usize;
        if let Some(existing) = self.exists_prepared_cache.get(&key) {
            return Ok(existing.clone());
        }
        let built = crate::workspace::SharedWorkspace::new_admitted(
            PreparedExists::build_with_evidence_admitted(
                pattern,
                self.may_have_evidence(),
                &self.growth,
            )?,
            &self.growth,
        )?;
        self.exists_prepared_cache
            .insert_admitted(key, built.clone(), &self.growth)?;
        Ok(built)
    }

    /// How many rows a cursor source puts in its next block after `produced` rows.
    pub(crate) fn cursor_block_rows(&self, produced: usize) -> usize {
        if self.cursor_blocks_grow() {
            produced.max(1)
        } else {
            1
        }
    }

    /// Whether a cursor source can put several rows in a block.
    pub(crate) const fn cursor_blocks_grow(&self) -> bool {
        matches!(self.cursor_delivery, CursorDelivery::Growing)
    }

    /// Sources and reachable native providers can declare original records.
    /// An unused relation registry does not change ordinary query execution.
    /// The existing numbered plan proves whole-query absence, including nested
    /// EXISTS bodies and subqueries. Unknown plans and separately stored UDF
    /// bodies stay conservative, as do shape providers. Row operators still
    /// inspect actual attachments, independently of this preparation proof.
    pub(crate) fn may_have_evidence(&self) -> bool {
        self.evidence_input.is_some()
            || (!self.property_functions.is_empty()
                && (!self.user_functions.is_empty()
                    || self
                        .plan
                        .as_ref()
                        .is_none_or(|plan| plan.shape().has_property_functions())))
            || !self.shapes.providers.is_empty()
    }

    /// The installed copy can discard internal order while finding a witness.
    pub(crate) fn active_bound_filter_witness(&self) -> bool {
        matches!(
            &self.active_copied_pattern,
            Some(crate::expr::PreparedPattern::BoundFilterWitness(_))
        )
    }

    pub(crate) fn evidence_owner(&self) -> Result<crate::evidence_exec::EvidenceOwner, EvalError> {
        if let Some(input) = &self.evidence_input {
            return Ok(input.owner.clone());
        }
        let mut owner = self
            .native_evidence
            .lock()
            .map_err(|_| EvalError::internal("poisoned native evidence owner"))?;
        if owner.is_none() {
            *owner = Some(crate::evidence_exec::EvidenceOwner::new(
                self.candidate_scope
                    .and_then(crate::CandidateScope::evidence_owner)
                    .cloned(),
                &self.growth,
            )?);
        }
        Ok(owner.as_ref().expect("native owner admitted above").clone())
    }

    fn native_evidence_for_child(
        &self,
    ) -> Result<std::sync::Mutex<Option<crate::evidence_exec::EvidenceOwner>>, EvalError> {
        // Admit the shared control before a child can create its first record.
        // An explicit source already shares that control through EvidenceInput.
        let owner = if self.evidence_input.is_some() {
            None
        } else if self.may_have_evidence() {
            Some(self.evidence_owner()?)
        } else {
            self.native_evidence
                .lock()
                .map_err(|_| EvalError::internal("poisoned native evidence owner"))?
                .clone()
        };
        Ok(std::sync::Mutex::new(owner))
    }

    pub(crate) fn bind_native_evidence(
        &self,
        row: &crate::RowEvidence,
    ) -> Result<crate::RowEvidence, EvalError> {
        if row.is_virtual() {
            return Ok(row.clone());
        }
        self.evidence_owner()?
            .bind_native_evidence(row, &self.growth)
    }

    pub(crate) fn negative_evidence(
        &self,
        row: &crate::RowEvidence,
    ) -> Result<crate::RowEvidence, EvalError> {
        match &self.evidence_input {
            Some(input) => input.negative_evidence(row, self.active_graph, &self.growth),
            None => row.native_negative(|| self.evidence_owner()?.query_owner(&self.growth)),
        }
    }

    pub(crate) fn existential_evidence<'r>(
        &self,
        witnesses: impl IntoIterator<Item = &'r crate::RowEvidence>,
        search: &crate::RowEvidence,
    ) -> Result<crate::RowEvidence, EvalError> {
        match &self.evidence_input {
            Some(input) => {
                input.existential_evidence(witnesses, search, self.active_graph, &self.growth)
            }
            None => crate::RowEvidence::native_existential(witnesses, search, || {
                self.evidence_owner()?.query_owner(&self.growth)
            }),
        }
    }
}

/// Evaluate a graph pattern to a multiset of solutions, **trip-aware**.
///
/// The return is [`Evaluated`]: a complete bag, or a partial one carrying the certificate
/// that says what it bounds. A governor trip is therefore neither an error nor a silently
/// short result — it is a third outcome with a proof obligation attached, and every arm
/// below discharges that obligation through [`Lift`], which reads each child's transfer
/// function from the one algebra visitor rather than restating it.
///
/// Every operator receives the algebra node itself alongside its destructured children:
/// the node is what names the barrier when a bound is lost, and what identifies the
/// child edges in [`crate::governor::soundness::child_edges`]. Property paths are
/// evaluated in-engine (the `path` module); an unimplemented builtin is a typed
/// [`EvalError`], never a partial bag.
pub(crate) fn eval_evaluated<D: DatasetView + Sync>(
    pattern: &GraphPattern,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Evaluated<D::Id>, EvalError> {
    eval_ordinary_chain(pattern, ctx)
}

#[derive(Clone, Copy)]
enum OrdinaryBinary {
    Join,
    Minus,
    Optional,
}

#[derive(Clone, Copy, Default)]
enum DeliveryTarget {
    #[default]
    None,
    Discard,
    External,
    Parent(usize),
    ApplicationRight(usize),
}

pub(crate) fn discard_delivery<D: DatasetView + Sync>(ctx: &EvalCtx<'_, D>) -> bool {
    ctx.expression_barrier.observed().is_some() || ctx.stop_check().is_some()
}

enum DeliveryResume<I: ViewTermId> {
    Node(Evaluated<I>),
    Bgp,
    Positive,
    Acknowledge,
    ApplicationContinue(usize),
}

struct DeliveryReturn<I: ViewTermId> {
    target: usize,
    resume: DeliveryResume<I>,
    output: Option<SolutionSeq<I>>,
    graph_restore: Option<GraphMatch<I>>,
    slice_input: Option<(SolutionSeq<I>, usize)>,
    application_right: bool,
}

struct StreamSequence<'a, I: ViewTermId> {
    target: DeliveryTarget,
    lift: Option<crate::governor::lift::DetachedLift>,
    blocks: crate::AdmittedVec<SolutionSeq<I>>,
    consumed: bool,
    output_count: usize,
    kind: StreamKind<'a, I>,
    stopped: bool,
    busy: bool,
}

#[expect(
    clippy::large_enum_variant,
    reason = "inline handoff preserves the driver admitted frame ownership without another allocation"
)]
enum StreamKind<'a, I: ViewTermId> {
    Application(ApplicationStream<I>),
    Slice {
        start: usize,
        length: Option<usize>,
        index: usize,
        kept: usize,
        schema: Option<crate::solution::SharedSchema>,
        rows: crate::solution::RowsBuilder<I>,
    },
    Graph(crate::modifier::GraphSequence<I>),
    Group {
        sequence: Option<crate::modifier::ContextualGroupSequence<'a, I>>,
        bucket_pending: bool,
    },
    Filter {
        annotation: Option<crate::expr::AnnotationRanges>,
    },
    Extend,
    Dedup(crate::modifier::DeliveryDedup<I>),
    Project {
        endpoint_depth: usize,
    },
    Union {
        ordinal: usize,
        cell_limit: Option<(usize, usize)>,
        schema: Option<VarSchema>,
    },
    BinaryRight {
        minus: bool,
    },
    BinaryLeft {
        right: SolutionSeq<I>,
        minus: bool,
    },
}

struct ApplicationStream<I: ViewTermId> {
    drivers: Option<SolutionSeq<I>>,
    ordinal: usize,
    row: Option<crate::binop::ApplicationRow<I>>,
    first_block: usize,
    child_rows: usize,
    emitted: usize,
    ceiling: Option<usize>,
    /// [`EvalCtx::under_positional_selection`] at the application, for its right operand:
    /// the context of a left operand that is still open can have a slice of its own.
    selected: bool,
}

struct ApplicationBody {
    target: usize,
    child: Option<crate::binop::LateralPending>,
    /// What [`EvalCtx::under_positional_selection`] was before this body.
    selected: Option<bool>,
}

impl ApplicationBody {
    fn leave_selection<D: DatasetView + Sync>(&mut self, ctx: &mut EvalCtx<'_, D>) {
        if let Some(selected) = self.selected.take() {
            ctx.set_under_positional_selection(selected);
        }
    }
}

impl<D: DatasetView + Sync> ResidentAbort<D> for Box<ApplicationBody> {
    fn abort(&mut self, ctx: &mut EvalCtx<'_, D>) {
        if let Some(child) = &mut self.child {
            child.abort(ctx);
        }
        self.leave_selection(ctx);
    }
}

enum DeliveryEvent<'a, I: ViewTermId> {
    PositiveNext {
        stopped: bool,
    },
    BgpNext {
        stopped: bool,
    },
    Original {
        position: OrdinaryPosition<'a>,
        evaluated: Evaluated<I>,
        stopped: bool,
    },
    Offer {
        position: OrdinaryPosition<'a>,
        target: DeliveryTarget,
        block: SolutionSeq<I>,
        resume: DeliveryResume<I>,
    },
    Transformed(Result<Evaluated<I>, EvalError>),
    Consumed {
        stopped: bool,
    },
    SliceNext {
        stopped: bool,
    },
    ApplicationNext {
        target: usize,
        advance: bool,
    },
    Acknowledged {
        position: OrdinaryPosition<'a>,
        resume: DeliveryResume<I>,
        stopped: bool,
    },
}

#[expect(
    clippy::large_enum_variant,
    reason = "inline handoff preserves the driver admitted frame ownership without another allocation"
)]
enum DeliveryAdvance<'a, 'd, D: DatasetView + Sync> {
    Complete(OrdinaryPosition<'a>, Result<Evaluated<D::Id>, EvalError>),
    Function(crate::user_fn::UserInvocation<'d, 'd, D>),
    Descend(OrdinaryPosition<'a>),
    Yield {
        rows: SolutionSeq<D::Id>,
        resume: DeliveryEvent<'a, D::Id>,
    },
}

enum StreamStart<'a, I: ViewTermId> {
    Descend(OrdinaryPosition<'a>),
    Complete(Evaluated<I>),
}

impl<I: ViewTermId, D: DatasetView<Id = I> + Sync> ResidentAbort<D> for Box<StreamSequence<'_, I>> {
    fn abort(&mut self, ctx: &mut EvalCtx<'_, D>) {
        match &mut self.kind {
            StreamKind::Filter { annotation } => ctx.annotation_range = annotation.take(),
            StreamKind::Project { endpoint_depth } => ctx.endpoint_frames.truncate(*endpoint_depth),
            StreamKind::Graph(sequence) => ctx.active_graph = sequence.saved_graph(),
            _ => {}
        }
    }
}

/// The ordinary graph-child route keeps each entered node's cursor, search
/// frame and local cap in one admitted worklist while graph children descend.
/// Expression rows and copied EXISTS children use their own suspended states.
enum OrdinaryAfter<'a, I: ViewTermId, P: Copy + Send + Sync> {
    Positive {
        state: Box<positive_cursor::PositiveExecution<'a, I, P>>,
        finish: Option<(usize, crate::governor::lift::DetachedLift)>,
        _allocation: crate::WorkspaceAllocation,
    },
    Bgp {
        state: Box<crate::bgp::BgpCursor<'a, I, P>>,
        _allocation: crate::WorkspaceAllocation,
    },
    ApplicationBody {
        state: Box<ApplicationBody>,
        _allocation: crate::WorkspaceAllocation,
    },
    Stream {
        state: Box<StreamSequence<'a, I>>,
        _allocation: crate::WorkspaceAllocation,
    },
    Delivery {
        state: Box<DeliveryReturn<I>>,
        _allocation: crate::WorkspaceAllocation,
    },
    BinaryFirst {
        kind: OrdinaryBinary,
        first: usize,
        lift: crate::governor::lift::DetachedLift,
    },
    BinarySecond {
        kind: OrdinaryBinary,
        first: usize,
        rows: SolutionSeq<I>,
        lift: crate::governor::lift::DetachedLift,
        endpoint_depth: usize,
    },
    MinusPartition {
        state: Box<crate::binop::MinusPartitions<I>>,
        _allocation: crate::WorkspaceAllocation,
        endpoint_depth: usize,
    },
    Union {
        blocks: crate::AdmittedVec<SolutionSeq<I>>,
        ordinal: usize,
        lift: crate::governor::lift::DetachedLift,
    },
    Dedup {
        lift: crate::governor::lift::DetachedLift,
        adjacent: bool,
    },
    Graph {
        state: Box<crate::modifier::GraphSequence<I>>,
        _allocation: crate::WorkspaceAllocation,
    },
    OptionalLeft,
    Project {
        lift: crate::governor::lift::DetachedLift,
        endpoint_depth: usize,
    },
    Extend {
        lift: crate::governor::lift::DetachedLift,
    },
    Group {
        out_schema: crate::solution::SharedSchema,
        lift: crate::governor::lift::DetachedLift,
    },
    Order {
        selected: bool,
        lift: crate::governor::lift::DetachedLift,
    },
    Unfold {
        lift: crate::governor::lift::DetachedLift,
    },
    Function {
        state: Box<OrdinaryFunction<'a, I>>,
        _allocation: crate::WorkspaceAllocation,
    },
    Filter {
        lift: crate::governor::lift::DetachedLift,
    },
    Slice {
        start: usize,
        length: Option<usize>,
        lift: crate::governor::lift::DetachedLift,
    },
    ApplicationLeft {
        lift: crate::governor::lift::DetachedLift,
    },
    ApplicationSpecialLeft {
        lift: crate::governor::lift::DetachedLift,
    },
    ApplicationSpecialRight {
        lift: crate::governor::lift::DetachedLift,
    },
    LateralLeft {
        lift: crate::governor::lift::DetachedLift,
    },
    CorrelatedRight {
        state: Box<OrdinaryLateral<I>>,
        _allocation: crate::WorkspaceAllocation,
    },
    Exists {
        state: Box<OrdinaryExists<'a, I>>,
        _allocation: crate::WorkspaceAllocation,
    },
}

/// One operator's original row loop; its active VM and row remain with it.
#[expect(
    clippy::large_enum_variant,
    reason = "inline handoff preserves the driver admitted frame ownership without another allocation"
)]
enum OrdinaryExpression<'a, I: ViewTermId> {
    Filter(crate::expr::FilterSequence<'a, I>),
    Extend(crate::expr::ExtendSequence<'a, I>),
    Order(crate::modifier::OrderSequence<'a, I>),
    Group(crate::modifier::GroupSequence<'a, I>),
    GroupRow(crate::modifier::ContextualGroupSequence<'a, I>),
    Unfold(crate::cdt_unfold::UnfoldSequence<'a, I>),
    Optional(crate::binop::OptionalSequence<'a, I>),
    SeededOptional(crate::binop::SeededOptionalSequence<'a, I>),
}

#[expect(
    clippy::large_enum_variant,
    reason = "inline handoff preserves the driver admitted frame ownership without another allocation"
)]
enum ExpressionStep<'a, 'd, I: ViewTermId> {
    OrderedPage(Evaluated<I>),
    Complete(Evaluated<I>),
    Suspend(OrdinaryExpression<'a, I>, crate::vm::Suspend<'d>),
    GroupBlock(crate::modifier::ContextualGroupSequence<'a, I>, bool),
}

fn attached_expression(
    node: &GraphPattern,
) -> Result<&purrdf_sparql_algebra::Expression, EvalError> {
    match node {
        GraphPattern::Filter { expr, .. } => Ok(expr),
        GraphPattern::Extend { expression, .. } | GraphPattern::Unfold { expression, .. } => {
            Ok(expression)
        }
        GraphPattern::LeftJoin {
            expression: Some(expression),
            ..
        } => Ok(expression),
        _ => Err(EvalError::internal(
            "an expression continuation lost its operator",
        )),
    }
}

impl<'a, I: ViewTermId> crate::vm::RowContinuation<'a, I> for OrdinaryExpression<'a, I> {
    fn row_frame<'s>(&'s self) -> &'s crate::vm::RowExpressionFrame<'a, I>
    where
        'a: 's,
    {
        match self {
            Self::Filter(sequence) => sequence.row_frame(),
            Self::Extend(sequence) => sequence.row_frame(),
            Self::Order(sequence) => sequence.row_frame(),
            Self::Group(sequence) => sequence.row_frame(),
            Self::GroupRow(sequence) => sequence.row_frame(),
            Self::Unfold(sequence) => sequence.row_frame(),
            Self::Optional(sequence) => sequence.row_frame(),
            Self::SeededOptional(sequence) => sequence.row_frame(),
        }
    }
    fn row_frame_mut<'s>(&'s mut self) -> &'s mut crate::vm::RowExpressionFrame<'a, I>
    where
        'a: 's,
    {
        match self {
            Self::Filter(sequence) => sequence.row_frame_mut(),
            Self::Extend(sequence) => sequence.row_frame_mut(),
            Self::Order(sequence) => sequence.row_frame_mut(),
            Self::Group(sequence) => sequence.row_frame_mut(),
            Self::GroupRow(sequence) => sequence.row_frame_mut(),
            Self::Unfold(sequence) => sequence.row_frame_mut(),
            Self::Optional(sequence) => sequence.row_frame_mut(),
            Self::SeededOptional(sequence) => sequence.row_frame_mut(),
        }
    }
    fn schema(&self) -> &VarSchema {
        match self {
            Self::Filter(sequence) => sequence.schema(),
            Self::Extend(sequence) => sequence.schema(),
            Self::Order(sequence) => sequence.schema(),
            Self::Group(sequence) => sequence.schema(),
            Self::GroupRow(sequence) => sequence.schema(),
            Self::Unfold(sequence) => sequence.schema(),
            Self::Optional(sequence) => sequence.schema(),
            Self::SeededOptional(sequence) => sequence.schema(),
        }
    }
}

impl<'a, I: ViewTermId> OrdinaryExpression<'a, I> {
    fn prepare_exists<D: DatasetView<Id = I> + Sync>(
        &self,
        site: u32,
        node: &GraphPattern,
        ctx: &mut EvalCtx<'_, D>,
    ) -> Result<
        (
            crate::expr::ExistsDecision<I>,
            Option<crate::evidence_exec::RowEvidence>,
        ),
        EvalError,
    > {
        let expression = if let Self::Order(sequence) = self {
            let GraphPattern::OrderBy { expression, .. } = node else {
                return Err(EvalError::internal("ORDER continuation lost its node"));
            };
            match &expression[sequence.expression_index()] {
                purrdf_sparql_algebra::OrderExpression::Asc(expression)
                | purrdf_sparql_algebra::OrderExpression::Desc(expression) => expression,
            }
        } else if matches!(self, Self::Group(_) | Self::GroupRow(_)) {
            let GraphPattern::Group { aggregates, .. } = node else {
                return Err(EvalError::internal("GROUP expression lost its node"));
            };
            let (aggregate_index, index) = match self {
                Self::Group(sequence) => (sequence.aggregate_index(), sequence.expression_index()),
                Self::GroupRow(sequence) => {
                    (sequence.aggregate_index(), sequence.expression_index())
                }
                _ => unreachable!("the GROUP continuation retains its aggregate"),
            };
            let aggregate = &aggregates[aggregate_index].1;
            if let Some(expression) = aggregate.args().get(index) {
                expression
            } else {
                aggregate.order_by()[index - aggregate.args().len()].expression()
            }
        } else {
            attached_expression(node)?
        };
        crate::vm::RowContinuation::prepare_exists(self, site, expression, ctx)
    }

    fn step<'d, D: DatasetView<Id = I> + Sync>(
        self,
        node: &GraphPattern,
        group_domain: Option<&[Variable]>,
        ctx: &mut EvalCtx<'d, D>,
    ) -> Result<ExpressionStep<'a, 'd, I>, EvalError> {
        if let Self::GroupRow(sequence) = self {
            let GraphPattern::Group { aggregates, .. } = node else {
                return Err(EvalError::internal("contextual GROUP lost its node"));
            };
            return match sequence.step(aggregates, ctx)? {
                crate::modifier::ContextualGroupStep::BlockComplete(sequence, control) => {
                    Ok(ExpressionStep::GroupBlock(sequence, control.is_break()))
                }
                crate::modifier::ContextualGroupStep::Suspend(sequence, request) => {
                    Ok(ExpressionStep::Suspend(Self::GroupRow(sequence), request))
                }
            };
        }
        if let Self::SeededOptional(sequence) = self {
            let GraphPattern::LeftJoin {
                right,
                expression: Some(expression),
                ..
            } = node
            else {
                return Err(EvalError::internal("seeded OPTIONAL lost its condition"));
            };
            return match sequence.step(node, right, expression, ctx)? {
                crate::binop::SeededOptionalStep::Complete(done) => {
                    Ok(ExpressionStep::Complete(done))
                }
                crate::binop::SeededOptionalStep::Suspend(sequence, request) => Ok(
                    ExpressionStep::Suspend(Self::SeededOptional(sequence), request),
                ),
            };
        }
        if let Self::Order(sequence) = self {
            let GraphPattern::OrderBy { expression, .. } = node else {
                return Err(EvalError::internal("ORDER continuation lost its node"));
            };
            return match sequence.step(node, expression, ctx)? {
                crate::modifier::OrderStep::Complete(done) => Ok(ExpressionStep::Complete(done)),
                crate::modifier::OrderStep::Page(done) => Ok(ExpressionStep::OrderedPage(done)),
                crate::modifier::OrderStep::Suspend(sequence, request) => {
                    Ok(ExpressionStep::Suspend(Self::Order(sequence), request))
                }
            };
        }
        if let Self::Group(sequence) = self {
            let GraphPattern::Group { aggregates, .. } = node else {
                return Err(EvalError::internal("GROUP continuation lost its node"));
            };
            return match sequence.step(node, aggregates, group_domain, ctx)? {
                crate::modifier::GroupStep::Complete(done) => Ok(ExpressionStep::Complete(done)),
                crate::modifier::GroupStep::Suspend(sequence, request) => {
                    Ok(ExpressionStep::Suspend(Self::Group(sequence), request))
                }
            };
        }
        if let Self::Unfold(sequence) = self {
            return match sequence.step(node, ctx)? {
                crate::cdt_unfold::UnfoldStep::Complete(done) => Ok(ExpressionStep::Complete(done)),
                crate::cdt_unfold::UnfoldStep::Suspend(sequence, request) => {
                    Ok(ExpressionStep::Suspend(Self::Unfold(sequence), request))
                }
            };
        }
        let expression = attached_expression(node)?;
        match self {
            Self::Filter(sequence) => match sequence.step(node, expression, ctx)? {
                crate::expr::FilterSequenceStep::Complete(done) => {
                    Ok(ExpressionStep::Complete(done))
                }
                crate::expr::FilterSequenceStep::Suspend(sequence, request) => {
                    Ok(ExpressionStep::Suspend(Self::Filter(sequence), request))
                }
            },
            Self::Extend(sequence) => match sequence.step(node, expression, ctx)? {
                crate::expr::ExtendStep::Complete(done) => Ok(ExpressionStep::Complete(done)),
                crate::expr::ExtendStep::Suspend(sequence, request) => {
                    Ok(ExpressionStep::Suspend(Self::Extend(sequence), request))
                }
            },
            Self::Optional(sequence) => match sequence.step(node, expression, ctx)? {
                crate::binop::OptionalStep::Complete(done) => Ok(ExpressionStep::Complete(done)),
                crate::binop::OptionalStep::Suspend(sequence, request) => {
                    Ok(ExpressionStep::Suspend(Self::Optional(sequence), request))
                }
            },
            Self::Group(_) => unreachable!("GROUP handled before scalar expression"),
            Self::GroupRow(_) => unreachable!("contextual GROUP handled before scalar expression"),
            Self::Unfold(_) => unreachable!("UNFOLD handled before scalar expression"),
            Self::Order(_) => unreachable!("ORDER handled before scalar expression"),
            Self::SeededOptional(_) => {
                unreachable!("seeded OPTIONAL handled before scalar expression")
            }
        }
    }
}

struct OrdinaryFunction<'a, I: ViewTermId> {
    sequence: OrdinaryExpression<'a, I>,
    call: u32,
}

/// The copied child and its parent FILTER cursor retain their separate owners.
/// The box is admitted only for a row that actually suspends at EXISTS.
struct OrdinaryExists<'a, I: ViewTermId> {
    sequence: OrdinaryExpression<'a, I>,
    decision: Option<crate::expr::ExistsChild<I>>,
    child: Option<crate::expr::ExistsPending<I>>,
    record: Option<crate::evidence_exec::RowEvidence>,
}

enum OrdinaryCorrelation<I: ViewTermId> {
    Lateral(crate::binop::LateralSequence<I>),
    Application(crate::binop::ApplicationSequence<I>),
}
#[expect(
    clippy::large_enum_variant,
    reason = "inline handoff preserves the driver admitted frame ownership without another allocation"
)]
enum OrdinaryCorrelationStep<I: ViewTermId> {
    Complete(Evaluated<I>),
    Child(OrdinaryCorrelation<I>, crate::binop::LateralPending),
}
impl<I: ViewTermId> OrdinaryCorrelation<I> {
    fn has_row(&self) -> bool {
        match self {
            Self::Lateral(sequence) => sequence.has_row(),
            Self::Application(sequence) => sequence.has_row(),
        }
    }
    fn step<D: DatasetView<Id = I> + Sync>(
        self,
        node: &GraphPattern,
        right: &GraphPattern,
        ctx: &mut EvalCtx<'_, D>,
    ) -> Result<OrdinaryCorrelationStep<I>, EvalError> {
        match self {
            Self::Lateral(sequence) => match sequence.step(node, right, ctx)? {
                crate::binop::LateralStep::Complete(done) => {
                    Ok(OrdinaryCorrelationStep::Complete(done))
                }
                crate::binop::LateralStep::Child(sequence, child) => Ok(
                    OrdinaryCorrelationStep::Child(Self::Lateral(sequence), child),
                ),
            },
            Self::Application(sequence) => match sequence.step(node, ctx)? {
                crate::binop::ApplicationStep::Complete(done) => {
                    Ok(OrdinaryCorrelationStep::Complete(done))
                }
                crate::binop::ApplicationStep::Child(sequence, child) => Ok(
                    OrdinaryCorrelationStep::Child(Self::Application(sequence), child),
                ),
            },
        }
    }
    fn resume<D: DatasetView<Id = I> + Sync>(
        self,
        node: &GraphPattern,
        evaluated: Evaluated<I>,
        ctx: &EvalCtx<'_, D>,
    ) -> Result<Self, EvalError> {
        match self {
            Self::Lateral(sequence) => sequence.resume(node, evaluated, ctx).map(Self::Lateral),
            Self::Application(sequence) => {
                sequence.resume(node, evaluated, ctx).map(Self::Application)
            }
        }
    }
}

struct OrdinaryLateral<I: ViewTermId> {
    sequence: Option<OrdinaryCorrelation<I>>,
    child: Option<crate::binop::LateralPending>,
}

/// Restore one resident copied child before its owner can be dropped on unwind.
/// Each child supplies its own scope order; the guard owns the one panic path.
pub(crate) trait ResidentAbort<D: DatasetView + Sync> {
    fn abort(&mut self, ctx: &mut EvalCtx<'_, D>);
}

pub(crate) struct ResidentPending<'a, 'd, D: DatasetView + Sync, C: ResidentAbort<D>> {
    pub(crate) child: Option<C>,
    pub(crate) ctx: &'a mut EvalCtx<'d, D>,
}

impl<D: DatasetView + Sync, C: ResidentAbort<D>> Drop for ResidentPending<'_, '_, D, C> {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            child.abort(self.ctx);
        }
    }
}

#[derive(Clone)]
enum OrdinaryPosition<'a> {
    Borrowed(&'a GraphPattern),
    Copied(crate::expr::PreparedPatternCursor),
}

impl OrdinaryPosition<'_> {
    fn pattern(&self) -> &GraphPattern {
        match self {
            Self::Borrowed(pattern) => pattern,
            Self::Copied(cursor) => cursor.pattern(),
        }
    }

    fn child(&self, child: &GraphPattern) -> Result<Self, EvalError> {
        match self {
            Self::Borrowed(parent) => crate::expr::immediate_pattern_child(parent, child)
                .map(Self::Borrowed)
                .ok_or_else(|| {
                    EvalError::internal("a borrowed node's child is absent from its owner")
                }),
            Self::Copied(cursor) => cursor.child(child).map(Self::Copied),
        }
    }
}

struct OrdinaryFrame<'a, I: ViewTermId, P: Copy + Send + Sync> {
    position: OrdinaryPosition<'a>,
    boundary: NodeBoundary<I>,
    after: OrdinaryAfter<'a, I, P>,
}

/// One owner for every installed ordinary boundary. A panic cannot skip the
/// node cursor, evidence-search or local-cap restoration when frames move.
struct OrdinaryState<'a, I: ViewTermId, P: Copy + Send + Sync> {
    active: Option<NodeBoundary<I>>,
    first: Option<OrdinaryFrame<'a, I, P>>,
    pending: crate::AdmittedVec<OrdinaryFrame<'a, I, P>>,
    next_delivery: DeliveryTarget,
}

/// Resident adapter; the movable state itself never borrows its query context.
struct OrdinaryRunner<'a, 'ctx, 'd, D: DatasetView + Sync> {
    state: OrdinaryState<'a, D::Id, D::ProbePlan>,
    ctx: &'ctx mut EvalCtx<'d, D>,
}

// Immediate rows remain allocation-free; the child branch uses its existing
// admitted owner when an actual EXISTS suspension occurs.
#[expect(
    clippy::large_enum_variant,
    reason = "do not box an immediate FILTER row"
)]
enum OrdinaryExistsSchedule<'a, I: ViewTermId> {
    Immediate(OrdinaryExpression<'a, I>),
    Descend(OrdinaryPosition<'a>),
}

enum OrdinaryCorrelationSchedule<'a, I: ViewTermId> {
    Complete(Evaluated<I>),
    Descend(OrdinaryPosition<'a>),
}

#[expect(
    clippy::large_enum_variant,
    reason = "inline handoff preserves the driver admitted frame ownership without another allocation"
)]
enum OrdinaryAdvance<'a, 'd, D: DatasetView + Sync> {
    Complete(Evaluated<D::Id>),
    Descend(OrdinaryPosition<'a>),
    Function(crate::user_fn::UserInvocation<'d, 'd, D>),
    Consumed(bool),
}

impl<'a, I: ViewTermId, P: Copy + Send + Sync> OrdinaryState<'a, I, P> {
    fn delivery_is_consumed<D: DatasetView<Id = I> + Sync>(
        &self,
        target: DeliveryTarget,
        ctx: &EvalCtx<'_, D>,
    ) -> Result<bool, EvalError> {
        match target {
            DeliveryTarget::External => Ok(ctx.cursor_delivery.consumes()),
            DeliveryTarget::Parent(parent) | DeliveryTarget::ApplicationRight(parent) => {
                let frame = match parent.checked_sub(1) {
                    Some(index) => self.pending.get(index),
                    None => self.first.as_ref(),
                }
                .ok_or_else(|| EvalError::internal("delivery parent frame is absent"))?;
                let OrdinaryAfter::Stream { state, .. } = &frame.after else {
                    return Err(EvalError::internal(
                        "delivery parent has another continuation",
                    ));
                };
                Ok(state.consumed)
            }
            DeliveryTarget::None | DeliveryTarget::Discard => Ok(false),
        }
    }

    /// Whether a consumed `UNION` above `target` would pass on rows of `truncation` that do
    /// not survive the operators below that `UNION`.
    ///
    /// A `UNION` answers for the rows it passed on, also where its arm ends with no bound.
    /// The rows of a partial order, for example, prove nothing once a `LIMIT` chose among
    /// them, so they must not reach it.
    fn union_takes_unproven_rows(
        &mut self,
        mut target: DeliveryTarget,
        truncation: &Truncation<I>,
    ) -> Result<bool, EvalError> {
        let mut spine = truncation.certificate().spine();
        let mut proven = true;
        while let DeliveryTarget::Parent(parent) | DeliveryTarget::ApplicationRight(parent) = target
        {
            proven &= spine.class() == crate::governor::soundness::SpineClass::Certain;
            let right = matches!(target, DeliveryTarget::ApplicationRight(_));
            let position = self.frame_mut(parent)?.position.clone();
            let stream = self.stream_mut(parent)?;
            let ordinal = match stream.kind {
                StreamKind::Union { ordinal, .. } => {
                    if stream.consumed && !proven {
                        return Ok(true);
                    }
                    ordinal
                }
                _ => usize::from(right),
            };
            target = stream.target;
            spine = spine.ascend(crate::governor::soundness::child_edge(
                position.pattern(),
                ordinal,
            ));
        }
        Ok(false)
    }
    fn frame_mut(&mut self, token: usize) -> Result<&mut OrdinaryFrame<'a, I, P>, EvalError> {
        if token == 0 {
            self.first.as_mut()
        } else {
            self.pending.as_mut_slice().get_mut(token - 1)
        }
        .ok_or_else(|| EvalError::internal("delivery parent frame is absent"))
    }

    fn stream_mut(&mut self, token: usize) -> Result<&mut StreamSequence<'a, I>, EvalError> {
        let OrdinaryAfter::Stream { state, .. } = &mut self.frame_mut(token)?.after else {
            return Err(EvalError::internal(
                "delivery parent has another continuation",
            ));
        };
        Ok(state)
    }

    fn start_positive<'d: 'a, D: DatasetView<Id = I, ProbePlan = P> + Sync>(
        &mut self,
        position: OrdinaryPosition<'a>,
        state: positive_cursor::PositiveExecution<'a, I, P>,
        finish: Option<(usize, crate::governor::lift::DetachedLift)>,
        ctx: &mut EvalCtx<'d, D>,
    ) -> Result<DeliveryAdvance<'a, 'd, D>, EvalError> {
        self.stage_positive(position, state, finish, ctx)?;
        self.advance_delivery(DeliveryEvent::PositiveNext { stopped: false }, ctx)
    }

    /// Retain a positive producer beneath a delivery overlay. A refusal here
    /// belongs to the producer's own node; once staged, every failure of the
    /// delivery it drives belongs to that delivery chain, so the caller drives
    /// it with [`DeliveryEvent::PositiveNext`] outside the producer's result.
    fn stage_positive<D: DatasetView<Id = I> + Sync>(
        &mut self,
        position: OrdinaryPosition<'a>,
        state: positive_cursor::PositiveExecution<'a, I, P>,
        finish: Option<(usize, crate::governor::lift::DetachedLift)>,
        ctx: &EvalCtx<'_, D>,
    ) -> Result<(), EvalError> {
        if self.first.is_some() {
            self.pending.reserve_next()?;
        }
        let (state, allocation) =
            crate::workspace::box_native(state, &ctx.growth, "retained SELECT source")?;
        self.push_parent(
            position,
            OrdinaryAfter::Positive {
                state,
                finish,
                _allocation: allocation,
            },
        );
        self.active = Some(NodeBoundary::delivery_overlay(None));
        Ok(())
    }

    fn advance_delivery<'d: 'a, D: DatasetView<Id = I, ProbePlan = P> + Sync>(
        &mut self,
        mut event: DeliveryEvent<'a, I>,
        ctx: &mut EvalCtx<'d, D>,
    ) -> Result<DeliveryAdvance<'a, 'd, D>, EvalError> {
        loop {
            event = match event {
                DeliveryEvent::PositiveNext { stopped } => {
                    if let Some(active) = &mut self.active {
                        active.abort(ctx);
                    }
                    let OrdinaryFrame {
                        position,
                        boundary,
                        after,
                    } = self.pop().ok_or_else(|| {
                        EvalError::internal("retained positive relation has no source continuation")
                    })?;
                    self.active = Some(boundary);
                    let OrdinaryAfter::Positive {
                        mut state,
                        finish,
                        _allocation: allocation,
                    } = after
                    else {
                        return Err(EvalError::internal(
                            "retained positive relation reached another continuation",
                        ));
                    };
                    let polled = match state.poll(stopped, ctx) {
                        Ok(polled) => polled,
                        Err(error @ EvalError::WorkspaceStopped)
                            if ctx.growth.live_denial().is_some() =>
                        {
                            let node = position.pattern();
                            let result =
                                finish_ordinary_active(&mut self.active, ctx, node, Err(error));
                            return Ok(DeliveryAdvance::Complete(position, result));
                        }
                        Err(error) => return Err(error),
                    };
                    match polled {
                        positive_cursor::PositivePoll::Rows(block) => {
                            let boundary =
                                self.active.as_mut().expect("original positive boundary");
                            let target = boundary.delivery;
                            boundary.delivery_ordinal = boundary
                                .delivery_ordinal
                                .checked_add(block.rows.len())
                                .ok_or(EvalError::WorkspaceBoundOverflow)?;
                            self.push_parent(
                                position.clone(),
                                OrdinaryAfter::Positive {
                                    state,
                                    finish,
                                    _allocation: allocation,
                                },
                            );
                            self.active = Some(NodeBoundary::delivery_overlay(None));
                            DeliveryEvent::Offer {
                                position,
                                target,
                                block,
                                resume: DeliveryResume::Positive,
                            }
                        }
                        positive_cursor::PositivePoll::Complete {
                            evaluated,
                            produced,
                        } => {
                            let evaluated = match finish {
                                None => evaluated,
                                Some((ordinal, lift)) => {
                                    let mut lift = lift.attach(position.pattern());
                                    match lift.absorb(ordinal, evaluated) {
                                        Some(rows) => lift.finish(rows),
                                        None => lift.withheld(),
                                    }
                                }
                            };
                            let boundary =
                                self.active.as_mut().expect("original positive boundary");
                            boundary.delivery = DeliveryTarget::None;
                            boundary.streamed_output = Some(produced);
                            let finished = finish_ordinary_active(
                                &mut self.active,
                                ctx,
                                position.pattern(),
                                Ok(evaluated),
                            );
                            return Ok(DeliveryAdvance::Complete(position, finished));
                        }
                    }
                }
                DeliveryEvent::BgpNext { stopped } => {
                    if let Some(active) = &mut self.active {
                        active.abort(ctx);
                    }
                    let OrdinaryFrame {
                        position,
                        boundary,
                        after,
                    } = self.pop().ok_or_else(|| {
                        EvalError::internal("retained BGP has no source continuation")
                    })?;
                    self.active = Some(boundary);
                    let OrdinaryAfter::Bgp {
                        mut state,
                        _allocation: allocation,
                    } = after
                    else {
                        return Err(EvalError::internal(
                            "retained BGP reached another continuation",
                        ));
                    };
                    let factory = ctx.bgp_cursor_sources.ok_or_else(|| {
                        EvalError::internal("retained BGP lost its transferable source capability")
                    })?;
                    let polled = (|| {
                        if stopped {
                            state.stop(ctx)?;
                        }
                        state.next(ctx, factory)
                    })();
                    let polled = match polled {
                        Ok(polled) => polled,
                        Err(error @ EvalError::WorkspaceStopped)
                            if ctx.growth.live_denial().is_some() =>
                        {
                            let result = finish_ordinary_active(
                                &mut self.active,
                                ctx,
                                position.pattern(),
                                Err(error),
                            );
                            return Ok(DeliveryAdvance::Complete(position, result));
                        }
                        Err(error) => return Err(error),
                    };
                    match polled {
                        crate::bgp::BgpCursorPoll::Row(block) => {
                            let boundary = self.active.as_mut().expect("original BGP boundary");
                            let target = boundary.delivery;
                            boundary.delivery_ordinal = boundary
                                .delivery_ordinal
                                .checked_add(block.rows.len())
                                .ok_or(EvalError::WorkspaceBoundOverflow)?;
                            self.push_parent(
                                position.clone(),
                                OrdinaryAfter::Bgp {
                                    state,
                                    _allocation: allocation,
                                },
                            );
                            self.active = Some(NodeBoundary::delivery_overlay(None));
                            DeliveryEvent::Offer {
                                position,
                                target,
                                block,
                                resume: DeliveryResume::Bgp,
                            }
                        }
                        crate::bgp::BgpCursorPoll::Complete { header, produced } => {
                            let boundary = self.active.as_mut().expect("original BGP boundary");
                            boundary.delivery = DeliveryTarget::None;
                            boundary.streamed_output = Some(produced);
                            let finished = finish_ordinary_active(
                                &mut self.active,
                                ctx,
                                position.pattern(),
                                Ok(Evaluated::Complete(header)),
                            );
                            return Ok(DeliveryAdvance::Complete(position, finished));
                        }
                    }
                }
                DeliveryEvent::Original {
                    position,
                    evaluated,
                    stopped,
                } => {
                    let target = self
                        .active
                        .as_ref()
                        .expect("materialized producer boundary")
                        .delivery;
                    let unproven = match &evaluated {
                        Evaluated::Truncated(truncation) => {
                            self.union_takes_unproven_rows(target, truncation)?
                        }
                        Evaluated::Complete(_) => false,
                    };
                    let boundary = self
                        .active
                        .as_mut()
                        .expect("materialized producer boundary");
                    let ordinal = boundary.delivery_ordinal;
                    let seq = evaluated.rows();
                    if stopped
                        || unproven
                        || matches!(boundary.delivery, DeliveryTarget::None)
                        || (ordinal != 0 && (boundary.delivery_whole || ordinal >= seq.rows.len()))
                    {
                        boundary.delivery = DeliveryTarget::None;
                        let finished = finish_ordinary_active(
                            &mut self.active,
                            ctx,
                            position.pattern(),
                            Ok(evaluated),
                        );
                        return Ok(DeliveryAdvance::Complete(position, finished));
                    }
                    let block = if boundary.delivery_whole || seq.rows.is_empty() {
                        seq.clone()
                    } else {
                        let mut rows = crate::solution::RowsBuilder::new(&ctx.growth);
                        let admitted = seq.rows[ordinal]
                            .clone_admitted(&ctx.growth)
                            .and_then(|row| rows.push_row(row));
                        if let Err(error) = admitted {
                            if !matches!(error, EvalError::WorkspaceStopped)
                                || ctx.growth.live_denial().is_none()
                            {
                                return Err(error);
                            }
                            let result = finish_ordinary_active(
                                &mut self.active,
                                ctx,
                                position.pattern(),
                                Err(error),
                            );
                            return Ok(DeliveryAdvance::Complete(position, result));
                        }

                        SolutionSeq {
                            schema: seq.schema.clone(),
                            rows: rows.finish()?,
                        }
                    };
                    boundary.delivery_ordinal = ordinal
                        .checked_add(1)
                        .ok_or(EvalError::WorkspaceBoundOverflow)?;
                    DeliveryEvent::Offer {
                        position,
                        target: boundary.delivery,
                        block,
                        resume: DeliveryResume::Node(evaluated),
                    }
                }
                DeliveryEvent::Offer {
                    position,
                    target,
                    block,
                    resume,
                } => {
                    let application_right = matches!(target, DeliveryTarget::ApplicationRight(_));
                    match target {
                        DeliveryTarget::None => DeliveryEvent::Acknowledged {
                            position,
                            resume,
                            stopped: false,
                        },
                        DeliveryTarget::Discard => DeliveryEvent::Acknowledged {
                            position,
                            resume,
                            stopped: discard_delivery(ctx),
                        },
                        DeliveryTarget::External => {
                            return Ok(DeliveryAdvance::Yield {
                                rows: block,
                                resume: DeliveryEvent::Acknowledged {
                                    position,
                                    resume,
                                    stopped: false,
                                },
                            });
                        }
                        DeliveryTarget::Parent(target)
                        | DeliveryTarget::ApplicationRight(target) => {
                            let consumer = self.stream_mut(target)?;
                            let committed_delivery = ctx.cursor_delivery.keeps_found_rows()
                                && consumer.consumed
                                && !application_right
                                && matches!(
                                    consumer.kind,
                                    StreamKind::Project { .. }
                                        | StreamKind::Slice { .. }
                                        | StreamKind::Union { .. }
                                        | StreamKind::Graph(_)
                                        | StreamKind::Filter { .. }
                                        | StreamKind::Extend
                                        | StreamKind::Dedup(_)
                                        | StreamKind::BinaryLeft { .. }
                                );
                            // An operator that maps the first rows of its source to its own
                            // first rows takes an already licensed unit, including the
                            // rows that the source found before a trip. Its row loop makes
                            // its own charges. Polling here would add a stop coordinate
                            // absent from its native body.
                            if !committed_delivery
                                && (ctx.expression_barrier.observed().is_some()
                                    || ctx.stop_check().is_some())
                            {
                                event = DeliveryEvent::Acknowledged {
                                    position,
                                    resume,
                                    stopped: true,
                                };
                                continue;
                            }
                            let consumer = self.frame_mut(target)?.position.clone();
                            if !application_right && self.stream_mut(target)?.busy {
                                return Err(EvalError::internal(
                                    "delivery parent received an overlapping block",
                                ));
                            }
                            let retained =
                                matches!(resume, DeliveryResume::Bgp | DeliveryResume::Positive);
                            let continuation = (|| {
                                if self.first.is_some() {
                                    self.pending.reserve_next()?;
                                }
                                crate::workspace::box_native(
                                    DeliveryReturn {
                                        target,
                                        resume,
                                        output: None,
                                        graph_restore: None,
                                        slice_input: None,
                                        application_right,
                                    },
                                    &ctx.growth,
                                    "producer delivery continuation",
                                )
                            })();
                            let (state, allocation) = match continuation {
                                Ok(continuation) => continuation,
                                Err(EvalError::WorkspaceStopped)
                                    if ctx.growth.live_denial().is_some() =>
                                {
                                    let result = self.finish_producer(
                                        retained,
                                        position.pattern(),
                                        Err(EvalError::WorkspaceStopped),
                                        ctx,
                                    )?;
                                    return Ok(DeliveryAdvance::Complete(position, result));
                                }
                                Err(error) => return Err(error),
                            };
                            self.push_parent(
                                position,
                                OrdinaryAfter::Delivery {
                                    state,
                                    _allocation: allocation,
                                },
                            );
                            if !application_right {
                                self.stream_mut(target)?.busy = true;
                            }
                            let node = consumer.pattern();
                            let needs_overlay = !matches!(
                                self.stream_mut(target)?.kind,
                                StreamKind::Union { .. }
                                    | StreamKind::Group { .. }
                                    | StreamKind::Graph(_)
                                    | StreamKind::Slice { .. }
                                    | StreamKind::Application(_)
                            );
                            self.active = Some(NodeBoundary::delivery_overlay(
                                needs_overlay.then(|| ctx.enter_node(node)),
                            ));
                            // The consumer's temporary overlay owns each transform.
                            // A denial is delivered through the same continuation as its rows.
                            macro_rules! checked_transform {
                                ($operation:expr) => {
                                    match $operation {
                                        Ok(value) => value,
                                        Err(EvalError::WorkspaceStopped)
                                            if ctx.growth.live_denial().is_some() =>
                                        {
                                            event =
                                                DeliveryEvent::Transformed(finish_ordinary_active(
                                                    &mut self.active,
                                                    ctx,
                                                    node,
                                                    Err(EvalError::WorkspaceStopped),
                                                ));
                                            continue;
                                        }
                                        Err(error) => return Err(error),
                                    }
                                };
                            }
                            let lift = || {
                                crate::governor::lift::Lift::at_admitted(node, &ctx.growth)
                                    .map(crate::governor::lift::Lift::detach)
                            };
                            let owner = || match &consumer {
                                OrdinaryPosition::Borrowed(parent) => attached_expression(parent)
                                    .map(crate::expr::FilterLink::Borrowed),
                                OrdinaryPosition::Copied(cursor) => {
                                    Ok(crate::expr::FilterLink::Copied(cursor.owner()))
                                }
                            };
                            if application_right {
                                let StreamKind::Application(application) =
                                    &mut self.stream_mut(target)?.kind
                                else {
                                    return Err(EvalError::internal(
                                        "application right delivery lost its owner",
                                    ));
                                };
                                application.child_rows = application
                                    .child_rows
                                    .checked_add(block.rows.len())
                                    .ok_or(EvalError::WorkspaceBoundOverflow)?;
                            }
                            let stream = self.stream_mut(target)?;
                            let computation: Result<Option<OrdinaryExpression<'a, I>>, EvalError> =
                                match &stream.kind {
                                    StreamKind::Application(application) if application_right => {
                                        let drivers = application.drivers.as_ref().ok_or_else(|| EvalError::internal("application right block has no original driver"))?;
                                        let driver = drivers.rows.get(application.ordinal).ok_or_else(|| EvalError::internal("application right block lost its driver ordinal"))?;
                                        let rows = checked_transform!(
                                            crate::binop::merge_application_block(
                                                driver,
                                                &drivers.schema,
                                                &block,
                                                ctx,
                                            )
                                        );
                                        event = DeliveryEvent::Transformed(finish_ordinary_active(
                                            &mut self.active,
                                            ctx,
                                            node,
                                            Ok(Evaluated::Complete(rows)),
                                        ));
                                        continue;
                                    }
                                    StreamKind::Application(_) => {
                                        let GraphPattern::Apply { right, .. } = node else {
                                            return Err(EvalError::internal(
                                                "streamed application lost its right operand",
                                            ));
                                        };
                                        crate::service_endpoints::admit_lateral_endpoints(
                                            &block, right, ctx,
                                        )?;
                                        let StreamKind::Application(application) =
                                            &mut self.stream_mut(target)?.kind
                                        else {
                                            unreachable!("application retains its driver owner");
                                        };
                                        application.drivers = Some(block);
                                        application.ordinal = 0;
                                        application.row = None;
                                        event = DeliveryEvent::ApplicationNext {
                                            target,
                                            advance: false,
                                        };
                                        continue;
                                    }
                                    StreamKind::Slice { .. } => {
                                        let frame = self
                                            .pending
                                            .last_mut()
                                            .or(self.first.as_mut())
                                            .expect("published slice delivery");
                                        let OrdinaryAfter::Delivery { state, .. } =
                                            &mut frame.after
                                        else {
                                            unreachable!("slice retains its delivery owner");
                                        };
                                        state.slice_input = Some((block, 0));
                                        event = DeliveryEvent::SliceNext { stopped: false };
                                        continue;
                                    }
                                    StreamKind::Group { .. } => {
                                        let StreamKind::Group { sequence, .. } =
                                            &mut self.stream_mut(target)?.kind
                                        else {
                                            unreachable!("contextual group retains its owner");
                                        };
                                        let mut sequence = sequence.take().ok_or_else(|| {
                                            EvalError::internal(
                                                "contextual GROUP already owns an offered block",
                                            )
                                        })?;
                                        // offer_block owns its entry cursor until it hands it to this active overlay.
                                        self.active
                                            .as_mut()
                                            .expect("contextual overlay")
                                            .abort(ctx);
                                        match sequence.offer_block(node, &block, ctx)? {
                                            crate::modifier::ContextualOffer::Stopped => {
                                                let StreamKind::Group { sequence: slot, .. } =
                                                    &mut self.stream_mut(target)?.kind
                                                else {
                                                    unreachable!("retained contextual group");
                                                };
                                                *slot = Some(sequence);
                                                event = DeliveryEvent::Consumed { stopped: true };
                                                continue;
                                            }
                                            crate::modifier::ContextualOffer::Entered(restore) => {
                                                self.active = Some(NodeBoundary::delivery_overlay(
                                                    Some(restore),
                                                ));
                                                Ok(Some(OrdinaryExpression::GroupRow(sequence)))
                                            }
                                        }
                                    }
                                    StreamKind::Filter { .. } => {
                                        match crate::expr::begin_filter_child_with_owner(
                                            node,
                                            attached_expression(node)?,
                                            owner()?,
                                            lift()?,
                                            Evaluated::Complete(block),
                                            ctx,
                                        )? {
                                            crate::expr::FilterStart::Complete(done) => {
                                                let done = finish_ordinary_active(
                                                    &mut self.active,
                                                    ctx,
                                                    node,
                                                    Ok(done),
                                                );
                                                event = DeliveryEvent::Transformed(done);
                                                continue;
                                            }
                                            crate::expr::FilterStart::Sequence(sequence) => {
                                                Ok(Some(OrdinaryExpression::Filter(sequence)))
                                            }
                                        }
                                    }
                                    StreamKind::Extend => {
                                        match crate::expr::begin_extend_child_with_owner(
                                            node,
                                            attached_expression(node)?,
                                            owner()?,
                                            lift()?,
                                            Evaluated::Complete(block),
                                            ctx,
                                        )? {
                                            crate::expr::ExtendStart::Complete(done) => {
                                                let done = finish_ordinary_active(
                                                    &mut self.active,
                                                    ctx,
                                                    node,
                                                    Ok(done),
                                                );
                                                event = DeliveryEvent::Transformed(done);
                                                continue;
                                            }
                                            crate::expr::ExtendStart::Sequence(sequence) => {
                                                Ok(Some(OrdinaryExpression::Extend(sequence)))
                                            }
                                        }
                                    }
                                    StreamKind::Project { .. } => {
                                        let variables = match node {
                                            GraphPattern::Project { variables, .. } => {
                                                purrdf_sparql_algebra::ProjectionNames::Explicit(
                                                    variables,
                                                )
                                            }
                                            GraphPattern::ProjectStar { variables, .. } => {
                                                purrdf_sparql_algebra::ProjectionNames::Star(
                                                    variables,
                                                )
                                            }
                                            _ => {
                                                return Err(EvalError::internal(
                                                    "projected delivery lost its node",
                                                ));
                                            }
                                        };
                                        let done = crate::modifier::finish_project(
                                            node,
                                            variables,
                                            lift()?,
                                            Evaluated::Complete(block),
                                            ctx,
                                        );
                                        event = DeliveryEvent::Transformed(finish_ordinary_active(
                                            &mut self.active,
                                            ctx,
                                            node,
                                            done,
                                        ));
                                        continue;
                                    }
                                    StreamKind::Union {
                                        cell_limit, schema, ..
                                    } => {
                                        let mut block = block;
                                        if let Some((ceiling, width)) = *cell_limit {
                                            let remaining =
                                                ceiling.saturating_sub(stream.output_count);
                                            if block.rows.len() > remaining {
                                                let restore = ctx.enter_node(node);
                                                let _ = ctx.observe_cells(
                                                    ceiling.saturating_add(1),
                                                    width,
                                                );
                                                ctx.leave_node(restore);
                                                block.rows.truncate(remaining);
                                                stream.stopped = true;
                                            }
                                        }
                                        // Stateful consumers compare cells across blocks. Give
                                        // every arm the same positions before any comparison.
                                        if let Some(schema) = schema {
                                            block = checked_transform!(
                                                block.reorder_like_admitted(schema, &ctx.growth)
                                            );
                                        }
                                        event = DeliveryEvent::Transformed(finish_ordinary_active(
                                            &mut self.active,
                                            ctx,
                                            node,
                                            Ok(Evaluated::Complete(block)),
                                        ));
                                        continue;
                                    }
                                    StreamKind::BinaryLeft { right, minus } => {
                                        let rows = if *minus {
                                            let shared = block.schema.shared_columns_admitted(
                                                &right.schema,
                                                &ctx.growth,
                                            )?;
                                            crate::binop::minus_rows(block, right, &shared, ctx)?
                                        } else {
                                            crate::binop::hash_join(&block, right, ctx)?
                                        };
                                        event = DeliveryEvent::Transformed(finish_ordinary_active(
                                            &mut self.active,
                                            ctx,
                                            node,
                                            Ok(Evaluated::Complete(rows)),
                                        ));
                                        continue;
                                    }
                                    StreamKind::Dedup(_) => {
                                        let StreamKind::Dedup(state) =
                                            &mut self.stream_mut(target)?.kind
                                        else {
                                            unreachable!("dedup stream retains its state");
                                        };
                                        let rows =
                                            checked_transform!(state.apply(block, &ctx.growth));
                                        event = DeliveryEvent::Transformed(finish_ordinary_active(
                                            &mut self.active,
                                            ctx,
                                            node,
                                            Ok(Evaluated::Complete(rows)),
                                        ));
                                        continue;
                                    }
                                    StreamKind::Graph(sequence) => {
                                        let (rows, producer) =
                                            checked_transform!(sequence.delivery_block(block, ctx));
                                        let frame = self
                                            .pending
                                            .last_mut()
                                            .or(self.first.as_mut())
                                            .expect("published graph delivery");
                                        let OrdinaryAfter::Delivery { state, .. } =
                                            &mut frame.after
                                        else {
                                            unreachable!(
                                                "graph block retains its delivery continuation"
                                            );
                                        };
                                        state.graph_restore = Some(producer);
                                        event = DeliveryEvent::Transformed(finish_ordinary_active(
                                            &mut self.active,
                                            ctx,
                                            node,
                                            Ok(Evaluated::Complete(rows)),
                                        ));
                                        continue;
                                    }
                                    StreamKind::BinaryRight { .. } => Err(EvalError::internal(
                                        "binary right operand received streamed delivery",
                                    )),
                                };
                            let sequence = checked_transform!(computation)
                                .expect("an expression delivery retains its VM");
                            match checked_transform!(self.advance_expression(
                                consumer.clone(),
                                node,
                                sequence,
                                ctx
                            )) {
                                OrdinaryAdvance::Complete(done) => DeliveryEvent::Transformed(
                                    finish_ordinary_active(&mut self.active, ctx, node, Ok(done)),
                                ),
                                OrdinaryAdvance::Function(invocation) => {
                                    return Ok(DeliveryAdvance::Function(invocation));
                                }
                                OrdinaryAdvance::Descend(next) => {
                                    return Ok(DeliveryAdvance::Descend(next));
                                }
                                OrdinaryAdvance::Consumed(stopped) => {
                                    DeliveryEvent::Consumed { stopped }
                                }
                            }
                        }
                    }
                }
                DeliveryEvent::Transformed(evaluated) => {
                    let OrdinaryFrame {
                        position,
                        boundary,
                        after,
                    } = self.pop().ok_or_else(|| {
                        EvalError::internal("delivery completion has no producer")
                    })?;
                    self.active = Some(boundary);
                    let OrdinaryAfter::Delivery {
                        mut state,
                        _allocation: allocation,
                    } = after
                    else {
                        return Err(EvalError::internal(
                            "delivery completion reached another continuation",
                        ));
                    };
                    let node = self.frame_mut(state.target)?.position.clone();
                    let consumer = self.stream_mut(state.target)?;
                    let rows = match evaluated {
                        Err(error) => {
                            if let Some(graph) = state.graph_restore.take() {
                                ctx.active_graph = graph;
                            }
                            self.active.as_mut().expect("restored producer").delivery =
                                DeliveryTarget::None;
                            let error = finish_ordinary_active(
                                &mut self.active,
                                ctx,
                                position.pattern(),
                                Err(error),
                            );
                            return Ok(DeliveryAdvance::Complete(position, error));
                        }
                        Ok(Evaluated::Complete(rows))
                            if matches!(
                                consumer.kind,
                                StreamKind::Union { .. }
                                    | StreamKind::Graph(_)
                                    | StreamKind::Application(_)
                            ) =>
                        {
                            Some(rows)
                        }
                        Ok(evaluated) => match consumer.lift.take() {
                            Some(lift) => {
                                let mut lift = lift.attach(node.pattern());
                                let rows = lift.absorb(0, evaluated);
                                consumer.lift = Some(lift.detach());
                                rows
                            }
                            // A `GRAPH` and a contextual `GROUP` keep their lift in their own
                            // sequence. A consumer above refused this block, so none of its
                            // rows were passed on. The producer stops, and the sequence
                            // absorbs the certificate that the producer ends with.
                            None => None,
                        },
                    };
                    if let Some(rows) = rows {
                        let target = consumer.target;
                        state.output = Some(rows.clone());
                        self.push_parent(
                            position.clone(),
                            OrdinaryAfter::Delivery {
                                state,
                                _allocation: allocation,
                            },
                        );
                        self.active = Some(NodeBoundary::delivery_overlay(None));
                        DeliveryEvent::Offer {
                            position,
                            target,
                            block: rows,
                            resume: DeliveryResume::Acknowledge,
                        }
                    } else {
                        consumer.busy = false;
                        consumer.stopped = true;
                        if let Some(graph) = state.graph_restore.take() {
                            ctx.active_graph = graph;
                        }
                        DeliveryEvent::Acknowledged {
                            position,
                            resume: state.resume,
                            stopped: true,
                        }
                    }
                }
                DeliveryEvent::Acknowledged {
                    position,
                    resume,
                    stopped,
                } => match resume {
                    DeliveryResume::Bgp => DeliveryEvent::BgpNext { stopped },
                    DeliveryResume::Positive => DeliveryEvent::PositiveNext { stopped },
                    DeliveryResume::ApplicationContinue(target) => DeliveryEvent::ApplicationNext {
                        target,
                        advance: true,
                    },
                    DeliveryResume::Node(evaluated) => DeliveryEvent::Original {
                        position,
                        evaluated,
                        stopped,
                    },
                    DeliveryResume::Acknowledge => {
                        if let Some(active) = &mut self.active {
                            active.abort(ctx);
                        }
                        let OrdinaryFrame {
                            position,
                            boundary,
                            after,
                        } = self.pop().ok_or_else(|| {
                            EvalError::internal("delivery acknowledgement has no producer")
                        })?;
                        self.active = Some(boundary);
                        let OrdinaryAfter::Delivery {
                            mut state,
                            _allocation: allocation,
                        } = after
                        else {
                            return Err(EvalError::internal(
                                "delivery acknowledgement reached another continuation",
                            ));
                        };
                        if let Some(graph) = state.graph_restore.take() {
                            ctx.active_graph = graph;
                        }
                        let consumer = self.stream_mut(state.target)?;
                        let output = state.output.take().ok_or_else(|| {
                            EvalError::internal("forwarded delivery block is absent")
                        })?;
                        consumer.output_count = consumer
                            .output_count
                            .checked_add(output.rows.len())
                            .ok_or(EvalError::WorkspaceBoundOverflow)?;
                        let consumed = consumer.consumed;
                        if let StreamKind::Slice {
                            index,
                            kept,
                            schema,
                            rows,
                            length,
                            ..
                        } = &mut consumer.kind
                        {
                            *schema = Some(output.schema);
                            if !consumed {
                                for row in output.rows {
                                    rows.push_row(row)?;
                                }
                            }
                            *kept = kept.saturating_add(1);
                            *index = index.saturating_add(1);
                            let stopped = stopped || length.is_some_and(|limit| *kept >= limit);
                            consumer.stopped |= stopped;
                            self.push_parent(
                                position,
                                OrdinaryAfter::Delivery {
                                    state,
                                    _allocation: allocation,
                                },
                            );
                            self.active = Some(NodeBoundary::delivery_overlay(None));
                            event = DeliveryEvent::SliceNext { stopped };
                            continue;
                        }
                        let count = output.rows.len();
                        let stopped = stopped
                            || (matches!(consumer.kind, StreamKind::Union { .. })
                                && consumer.stopped);
                        if !consumed
                            && !matches!(
                                consumer.kind,
                                StreamKind::Union { .. } | StreamKind::Graph(_)
                            )
                        {
                            consumer.blocks.push(output)?;
                        }
                        let stopped =
                            if let StreamKind::Application(application) = &mut consumer.kind {
                                application.emitted = application.emitted.saturating_add(count);
                                stopped
                                    || application
                                        .ceiling
                                        .is_some_and(|limit| application.emitted >= limit)
                            } else {
                                stopped
                            };
                        if !state.application_right {
                            consumer.busy = false;
                        }
                        consumer.stopped |= stopped;
                        DeliveryEvent::Acknowledged {
                            position,
                            resume: state.resume,
                            stopped,
                        }
                    }
                },
                DeliveryEvent::Consumed { stopped } => {
                    if let Some(active) = &mut self.active {
                        active.abort(ctx);
                    }
                    let OrdinaryFrame {
                        position,
                        boundary,
                        after,
                    } = self
                        .pop()
                        .ok_or_else(|| EvalError::internal("consumed delivery has no producer"))?;
                    self.active = Some(boundary);
                    let OrdinaryAfter::Delivery { state, .. } = after else {
                        return Err(EvalError::internal(
                            "consumed delivery reached another continuation",
                        ));
                    };
                    let consumer = self.stream_mut(state.target)?;
                    consumer.busy = false;
                    consumer.stopped |= stopped;
                    DeliveryEvent::Acknowledged {
                        position,
                        resume: state.resume,
                        stopped,
                    }
                }
                DeliveryEvent::SliceNext { stopped } => {
                    if let Some(active) = &mut self.active {
                        active.abort(ctx);
                    }
                    let OrdinaryFrame {
                        position,
                        boundary,
                        after,
                    } = self
                        .pop()
                        .ok_or_else(|| EvalError::internal("slice delivery has no producer"))?;
                    self.active = Some(boundary);
                    let OrdinaryAfter::Delivery {
                        mut state,
                        _allocation: allocation,
                    } = after
                    else {
                        return Err(EvalError::internal(
                            "slice delivery reached another continuation",
                        ));
                    };
                    let consumer = self.stream_mut(state.target)?;
                    let StreamKind::Slice { start, index, .. } = &mut consumer.kind else {
                        return Err(EvalError::internal("slice delivery target changed"));
                    };
                    let (input, cursor) = state
                        .slice_input
                        .as_mut()
                        .ok_or_else(|| EvalError::internal("slice delivery input is absent"))?;
                    while !stopped && *cursor < input.rows.len() && *index < *start {
                        *index = index.saturating_add(1);
                        *cursor += 1;
                    }
                    if stopped || *cursor == input.rows.len() {
                        consumer.busy = false;
                        consumer.stopped |= stopped;
                        DeliveryEvent::Acknowledged {
                            position,
                            resume: state.resume,
                            stopped,
                        }
                    } else {
                        let mut rows = crate::solution::RowsBuilder::new(&ctx.growth);
                        rows.push_row(input.rows[*cursor].clone_admitted(&ctx.growth)?)?;
                        let output = SolutionSeq {
                            schema: input.schema.clone(),
                            rows: rows.finish()?,
                        };
                        *cursor += 1;
                        state.output = Some(output.clone());
                        let target = consumer.target;
                        self.push_parent(
                            position.clone(),
                            OrdinaryAfter::Delivery {
                                state,
                                _allocation: allocation,
                            },
                        );
                        self.active = Some(NodeBoundary::delivery_overlay(None));
                        DeliveryEvent::Offer {
                            position,
                            target,
                            block: output,
                            resume: DeliveryResume::Acknowledge,
                        }
                    }
                }
                DeliveryEvent::ApplicationNext { target, advance } => {
                    let consumer_position = self.frame_mut(target)?.position.clone();
                    let node = consumer_position.pattern();
                    let GraphPattern::Apply { right, policy, .. } = node else {
                        return Err(EvalError::internal(
                            "declared application delivery lost its node",
                        ));
                    };
                    let consumer = self.stream_mut(target)?;
                    let StreamKind::Application(application) = &mut consumer.kind else {
                        return Err(EvalError::internal(
                            "declared application delivery target changed",
                        ));
                    };
                    if advance {
                        application.ordinal += 1;
                        application.row = None;
                    }
                    let drivers = application.drivers.as_ref().ok_or_else(|| {
                        EvalError::internal("declared application has no offered drivers")
                    })?;
                    let retry = application
                        .row
                        .as_ref()
                        .is_some_and(|row| !row.delivers_child());
                    if (consumer.stopped && !retry) || application.ordinal >= drivers.rows.len() {
                        application.drivers = None;
                        event = DeliveryEvent::Consumed {
                            stopped: consumer.stopped,
                        };
                        continue;
                    }
                    if application.row.is_none() {
                        application.first_block = consumer.blocks.len();
                        application.child_rows = 0;
                    }
                    if self.first.is_some() {
                        self.pending.reserve_next()?;
                    }
                    let (body, allocation) = crate::workspace::box_native(
                        ApplicationBody {
                            target,
                            child: None,
                            selected: None,
                        },
                        &ctx.growth,
                        "streamed application body",
                    )?;
                    let mut pending = ResidentPending {
                        child: Some(body),
                        ctx,
                    };
                    let consumer = self.stream_mut(target)?;
                    let StreamKind::Application(application) = &mut consumer.kind else {
                        unreachable!("validated application target");
                    };
                    let above = pending.ctx.under_positional_selection();
                    pending
                        .child
                        .as_mut()
                        .expect("armed application body")
                        .selected = Some(above);
                    pending
                        .ctx
                        .set_under_positional_selection(application.selected);
                    let drivers = application
                        .drivers
                        .as_ref()
                        .expect("retained offered drivers");
                    let (row, child) = crate::binop::ApplicationRow::prepare(
                        application.row.take(),
                        right,
                        &drivers.rows[application.ordinal],
                        &drivers.schema,
                        policy,
                        pending.ctx,
                    )?;
                    pending
                        .child
                        .as_mut()
                        .expect("armed application body")
                        .child = Some(child);
                    let delivers = row.delivers_child();
                    let consumer = self.stream_mut(target)?;
                    let StreamKind::Application(application) = &mut consumer.kind else {
                        unreachable!("validated application target");
                    };
                    application.row = Some(row);
                    let next = OrdinaryPosition::Copied(
                        pending
                            .child
                            .as_ref()
                            .expect("prepared application body")
                            .child
                            .as_ref()
                            .expect("installed substitution owner")
                            .owner()
                            .into_cursor(),
                    );
                    let state = pending.child.take().expect("published application body");
                    self.push_parent(
                        consumer_position,
                        OrdinaryAfter::ApplicationBody {
                            state,
                            _allocation: allocation,
                        },
                    );
                    self.next_delivery = if delivers {
                        DeliveryTarget::ApplicationRight(target)
                    } else {
                        DeliveryTarget::None
                    };
                    return Ok(DeliveryAdvance::Descend(next));
                }
            };
        }
    }

    fn begin_stream<D: DatasetView<Id = I> + Sync>(
        &mut self,
        position: &OrdinaryPosition<'a>,
        ctx: &mut EvalCtx<'_, D>,
    ) -> Result<Option<StreamStart<'a, I>>, EvalError> {
        let target = self
            .active
            .as_ref()
            .expect("entered delivery producer")
            .delivery;
        if self
            .active
            .as_ref()
            .expect("entered delivery producer")
            .physical
            .is_some()
        {
            return Ok(None);
        }
        let node = position.pattern();
        // A projection or another UNION already aligns its inputs by
        // name. Avoid padding a row that will be projected immediately.
        let parent_aligns = matches!(node, GraphPattern::Union { .. })
            && matches!(target, DeliveryTarget::Parent(parent)
                if matches!(self.stream_mut(parent)?.kind, StreamKind::Project { .. } | StreamKind::Union { .. }));
        let contextual = self
            .special_application_policy(node)
            .and_then(|policy| policy.group_domain.as_deref());
        let contextual_group = matches!(node, GraphPattern::Group { aggregates, .. } if contextual.is_some() && !aggregates.iter().any(|(_, aggregate)| matches!(aggregate.function(), purrdf_sparql_algebra::AggregateFunction::Fold)));
        if matches!(target, DeliveryTarget::None) && !contextual_group {
            return Ok(None);
        }
        let consumed = self.delivery_is_consumed(target, ctx)?;
        let mut union_cell_limit = None;
        let mut union_schema = None;
        let streaming_union = if let GraphPattern::Union { arms } = node {
            let bounded = consumed
                && ctx.governor_state().is_some_and(|state| {
                    state
                        .caller_ceiling(purrdf_core::ResourceDimension::IntermediateCells)
                        .is_some()
                });
            if parent_aligns && !bounded {
                true
            } else if let Some(schema) = columns::union_columns(arms, bounded, &ctx.growth)? {
                if bounded {
                    let width = schema.vars().len();
                    union_cell_limit = ctx.cell_row_ceiling(width).map(|limit| (limit, width));
                }
                if !parent_aligns {
                    union_schema = Some(schema.finish()?);
                }
                true
            } else {
                false
            }
        } else {
            false
        };
        if consumed
            && ctx.cursor_delivery.requires_commit_units()
            && !streaming_union
            && !matches!(
                node,
                GraphPattern::Project { .. }
                    | GraphPattern::ProjectStar { .. }
                    | GraphPattern::Slice { .. }
            )
        {
            // Charged/stateful children finish in original operator-major order.
            // A final join still streams its product after its factors settle.
            // A UNION with variable arm layouts needs the concatenated schema
            // before applying a cell ceiling.
            if !matches!(
                node,
                GraphPattern::Bgp { .. }
                    | GraphPattern::Values { .. }
                    | GraphPattern::Path { .. }
                    | GraphPattern::Join { .. }
            ) {
                ctx.note_cursor_buffer(CursorBufferReason::GovernorSettlement);
            }
            return Ok(None);
        }
        if consumed
            && matches!(
                node,
                GraphPattern::Filter { .. } | GraphPattern::Extend { .. }
            )
            && !crate::parallel::is_parallel_safe(
                attached_expression(node)?,
                ctx.safety_registries(),
            )
        {
            ctx.note_cursor_buffer(CursorBufferReason::StatefulExpression);
            // Keep stateful expressions in their original operator-major order.
            // Their row identity and shared random/mint sequence cannot be
            // interleaved with an ancestor's next expression stage.
            return Ok(None);
        }
        let mut graph = None;
        let (kind, child, streamed) = match node {
            GraphPattern::Apply { left, policy, .. }
                if !policy.dataset_required
                    && !policy.reduced_adjacent
                    && policy.group_domain.is_none() =>
            {
                (
                    StreamKind::Application(ApplicationStream {
                        drivers: None,
                        ordinal: 0,
                        row: None,
                        first_block: 0,
                        child_rows: 0,
                        emitted: 0,
                        ceiling: ctx.row_ceiling(),
                        selected: ctx.under_positional_selection(),
                    }),
                    left.as_ref(),
                    true,
                )
            }
            GraphPattern::Slice { .. } if ctx.candidate_scope.is_some() => {
                self.active
                    .as_mut()
                    .expect("candidate slice boundary")
                    .delivery_whole = true;
                return Ok(None);
            }
            GraphPattern::Slice {
                inner,
                start,
                length,
            } => {
                if *length == Some(0) {
                    // An `ASK` or a closing `LIMIT` raises the errors of a pattern that gives
                    // no row, as the whole evaluation does.
                    if ctx.cursor_blocks_grow() {
                        self.active
                            .as_mut()
                            .expect("empty slice boundary")
                            .delivery_whole = true;
                        return Ok(None);
                    }
                    let lift = crate::governor::lift::Lift::at_admitted(node, &ctx.growth)?;
                    let empty = SolutionSeq::empty(syntactic_schema_admitted(inner, &ctx.growth)?);
                    self.active.as_mut().expect("empty slice boundary").delivery =
                        DeliveryTarget::None;
                    return Ok(Some(StreamStart::Complete(lift.finish(empty))));
                }
                (
                    StreamKind::Slice {
                        start: *start,
                        length: *length,
                        index: 0,
                        kept: 0,
                        schema: None,
                        rows: crate::solution::RowsBuilder::new(&ctx.growth),
                    },
                    inner.as_ref(),
                    true,
                )
            }
            GraphPattern::Graph { name, inner } => {
                match crate::modifier::begin_graph_child(node, name, inner, ctx)? {
                    crate::modifier::GraphStart::Complete(done) => {
                        self.active
                            .as_mut()
                            .expect("empty delivered GRAPH")
                            .delivery = DeliveryTarget::None;
                        return Ok(Some(StreamStart::Complete(done)));
                    }
                    crate::modifier::GraphStart::Sequence(mut sequence) => {
                        let Some(next_graph) = sequence.next_delivered_graph(ctx) else {
                            self.active
                                .as_mut()
                                .expect("unreached delivered GRAPH")
                                .delivery = DeliveryTarget::None;
                            return sequence
                                .finish(node, inner, ctx)
                                .map(StreamStart::Complete)
                                .map(Some);
                        };
                        graph = Some(next_graph);
                        (StreamKind::Graph(sequence), inner.as_ref(), true)
                    }
                }
            }
            GraphPattern::Group {
                inner,
                variables,
                aggregates,
            } if contextual_group => {
                let owner = match position {
                    OrdinaryPosition::Borrowed(parent) => {
                        let GraphPattern::Group { aggregates, .. } = parent else {
                            unreachable!("borrowed GROUP retains its node");
                        };
                        crate::modifier::GroupLink::Borrowed(aggregates)
                    }
                    OrdinaryPosition::Copied(cursor) => {
                        crate::modifier::GroupLink::Copied(cursor.owner())
                    }
                };
                let schema = crate::modifier::group_output_schema(variables, aggregates, ctx)?;
                let sequence = crate::modifier::ContextualGroupSequence::begin(
                    node,
                    variables,
                    aggregates,
                    &owner,
                    schema,
                    contextual.expect("contextual GROUP domain"),
                    ctx,
                )?;
                let bucket_pending = ctx.bucketed_group == Some(std::ptr::from_ref(node) as usize);
                (
                    StreamKind::Group {
                        sequence: Some(sequence),
                        bucket_pending,
                    },
                    inner.as_ref(),
                    !bucket_pending,
                )
            }
            GraphPattern::Filter { inner, .. } => (
                StreamKind::Filter { annotation: None },
                inner.as_ref(),
                true,
            ),
            GraphPattern::Extend { inner, .. } => (StreamKind::Extend, inner.as_ref(), true),
            GraphPattern::Distinct { inner } | GraphPattern::Reduced { inner }
                if crate::modifier::dedup_streaming_safe(inner, ctx) =>
            {
                ctx.note_cursor_buffer(CursorBufferReason::DistinctKeys);
                (
                    StreamKind::Dedup(crate::modifier::DeliveryDedup::new(
                        self.special_application_policy(node)
                            .is_some_and(|policy| policy.reduced_adjacent),
                        &ctx.growth,
                    )),
                    inner.as_ref(),
                    true,
                )
            }
            GraphPattern::Project { inner, .. } | GraphPattern::ProjectStar { inner, .. } => (
                StreamKind::Project {
                    endpoint_depth: ctx.endpoint_frames.len(),
                },
                inner.as_ref(),
                true,
            ),
            GraphPattern::Union { arms } if !arms.is_empty() => (
                StreamKind::Union {
                    ordinal: 0,
                    cell_limit: union_cell_limit,
                    schema: union_schema,
                },
                &arms[0],
                true,
            ),
            GraphPattern::Union { .. } => {
                let lift = crate::governor::lift::Lift::at_admitted(node, &ctx.growth)?;
                let rows = SolutionSeq::empty(VarSchema::empty_shared());
                self.active
                    .as_mut()
                    .expect("empty delivered UNION")
                    .delivery = DeliveryTarget::None;
                return Ok(Some(StreamStart::Complete(lift.finish(rows))));
            }
            GraphPattern::Join { right, .. } if !consumed => (
                StreamKind::BinaryRight { minus: false },
                right.as_ref(),
                false,
            ),
            GraphPattern::Join { .. } => return Ok(None),
            GraphPattern::Minus { right, .. } => (
                StreamKind::BinaryRight { minus: true },
                right.as_ref(),
                false,
            ),
            _ => return Ok(None),
        };
        let next = self.reserve_child(position, child)?;
        let lift = if matches!(
            kind,
            StreamKind::Group {
                bucket_pending: false,
                ..
            } | StreamKind::Graph(_)
        ) {
            None
        } else {
            Some(crate::governor::lift::Lift::at_admitted(node, &ctx.growth)?.detach())
        };
        let (mut state, allocation) = crate::workspace::box_native(
            StreamSequence {
                target,
                lift,
                blocks: crate::AdmittedVec::new(&ctx.growth),
                consumed,
                output_count: 0,
                kind,
                stopped: false,
                busy: false,
            },
            &ctx.growth,
            "streamed graph continuation",
        )?;
        let range = if let GraphPattern::Filter { expr, inner } = node {
            if matches!(inner.as_ref(), GraphPattern::Bgp { .. }) {
                crate::expr::annotation_range_constraint(expr, &ctx.growth)?
            } else {
                None
            }
        } else {
            None
        };
        match &mut state.kind {
            StreamKind::Filter { annotation } => {
                *annotation = std::mem::replace(&mut ctx.annotation_range, range);
            }
            StreamKind::Project { .. } => {
                let variables = match node {
                    GraphPattern::Project { variables, .. } => {
                        purrdf_sparql_algebra::ProjectionNames::Explicit(variables)
                    }
                    GraphPattern::ProjectStar { variables, .. } => {
                        purrdf_sparql_algebra::ProjectionNames::Star(variables)
                    }
                    _ => unreachable!("projected stream retains its node"),
                };
                crate::service_endpoints::enter_projected(variables, ctx)?;
            }
            _ => {}
        }
        self.active.as_mut().expect("entered stream").delivery = DeliveryTarget::None;
        if let Some(graph) = graph {
            ctx.active_graph = graph;
        }
        let token = if self.first.is_some() {
            self.pending.len() + 1
        } else {
            0
        };
        self.push_parent(
            position.clone(),
            OrdinaryAfter::Stream {
                state,
                _allocation: allocation,
            },
        );
        self.next_delivery = if streamed {
            DeliveryTarget::Parent(token)
        } else {
            DeliveryTarget::None
        };
        Ok(Some(StreamStart::Descend(next)))
    }

    fn special_application_policy(
        &self,
        node: &GraphPattern,
    ) -> Option<&purrdf_sparql_algebra::algebra::ApplicationPolicy> {
        self.pending
            .iter()
            .rev()
            .chain(self.first.iter())
            .find_map(|frame| {
                if !matches!(frame.after, OrdinaryAfter::ApplicationSpecialRight { .. }) {
                    return None;
                }
                let GraphPattern::Apply { right, policy, .. } = frame.position.pattern() else {
                    return None;
                };
                std::ptr::eq(right.as_ref(), node).then_some(policy.as_ref())
            })
    }

    /// Only a nearest finite Slice, through plain projections, can hide the
    /// rows outside the ordered page. Inspect the actual continuations, including
    /// delivered SELECT frames, without rewriting or skipping any operator.
    fn order_window(&self, node: &GraphPattern) -> Option<(usize, usize)> {
        let mut child = node;
        for frame in self.pending.iter().rev().chain(self.first.iter()) {
            let parent = frame.position.pattern();
            match (&frame.after, parent) {
                (OrdinaryAfter::Order { .. }, GraphPattern::OrderBy { inner, .. })
                    if matches!(
                        child,
                        GraphPattern::Bgp { .. } | GraphPattern::Values { .. }
                    ) && std::ptr::eq(inner.as_ref(), child) =>
                {
                    child = parent;
                }
                (
                    OrdinaryAfter::Project { .. },
                    GraphPattern::Project { inner, .. } | GraphPattern::ProjectStar { inner, .. },
                ) if std::ptr::eq(inner.as_ref(), child) => child = parent,
                (
                    OrdinaryAfter::Stream { state, .. },
                    GraphPattern::Project { inner, .. } | GraphPattern::ProjectStar { inner, .. },
                ) if !state.stopped
                    && matches!(state.kind, StreamKind::Project { .. })
                    && std::ptr::eq(inner.as_ref(), child) =>
                {
                    child = parent;
                }
                (
                    OrdinaryAfter::Slice {
                        start,
                        length: Some(length),
                        ..
                    },
                    GraphPattern::Slice { inner, .. },
                ) if *length != 0 && std::ptr::eq(inner.as_ref(), child) => {
                    return Some((*start, *length));
                }
                (OrdinaryAfter::Stream { state, .. }, GraphPattern::Slice { inner, .. })
                    if !state.stopped && std::ptr::eq(inner.as_ref(), child) =>
                {
                    return match state.kind {
                        StreamKind::Slice {
                            start,
                            length: Some(length),
                            index: 0,
                            kept: 0,
                            ..
                        } if length != 0 => Some((start, length)),
                        _ => None,
                    };
                }
                _ => return None,
            }
        }
        None
    }
    /// Only a direct ORDER child can replace its complete bag by a page.
    fn try_order_leaf<D: DatasetView<Id = I> + Sync>(
        &mut self,
        leaf: &GraphPattern,
        ctx: &mut EvalCtx<'_, D>,
    ) -> Result<Option<Evaluated<I>>, EvalError> {
        let Some(window) = self.order_window(leaf) else {
            return Ok(None);
        };
        let Some(parent) = self
            .pending
            .as_mut_slice()
            .last_mut()
            .or(self.first.as_mut())
        else {
            return Ok(None);
        };
        let (OrdinaryAfter::Order { selected, .. }, GraphPattern::OrderBy { expression, .. }) =
            (&mut parent.after, parent.position.pattern())
        else {
            return Ok(None);
        };
        let Some(seq) = crate::modifier::top_k::select_leaf(leaf, expression, window, ctx)? else {
            return Ok(None);
        };
        *selected = true;
        Ok(Some(Evaluated::Complete(seq)))
    }

    /// The dense page already excludes the offset. Leave the certified
    /// slice in place for its output limit and delivery bookkeeping.
    fn consume_order_offset(&mut self) -> Result<(), EvalError> {
        for frame in self
            .pending
            .as_mut_slice()
            .iter_mut()
            .rev()
            .chain(self.first.iter_mut())
        {
            match &mut frame.after {
                OrdinaryAfter::Project { .. } => {}
                OrdinaryAfter::Slice { start, .. } => {
                    *start = 0;
                    return Ok(());
                }
                OrdinaryAfter::Stream { state, .. } => match &mut state.kind {
                    StreamKind::Project { .. } => {}
                    StreamKind::Slice {
                        start,
                        index: 0,
                        kept: 0,
                        ..
                    } => {
                        *start = 0;
                        return Ok(());
                    }
                    _ => break,
                },
                _ => break,
            }
        }
        Err(EvalError::internal("ordered page lost its enclosing slice"))
    }

    fn reserve_child(
        &mut self,
        position: &OrdinaryPosition<'a>,
        child: &GraphPattern,
    ) -> Result<OrdinaryPosition<'a>, EvalError> {
        let next = position.child(child)?;
        if self.first.is_some() {
            self.pending.reserve_next()?;
        }
        Ok(next)
    }
    fn push_parent(&mut self, position: OrdinaryPosition<'a>, after: OrdinaryAfter<'a, I, P>) {
        let frame = OrdinaryFrame {
            position,
            boundary: self.active.take().expect("entered parent node"),
            after,
        };
        if self.first.is_none() {
            self.first = Some(frame);
        } else {
            self.pending.push_reserved(frame);
        }
    }

    fn pop(&mut self) -> Option<OrdinaryFrame<'a, I, P>> {
        pop_inline_frame(&mut self.pending, &mut self.first)
    }

    /// End a producer whose offered block its consumer cannot accept.
    /// A streamed BGP or positive relation (`retained`) keeps its source frame
    /// and original boundary beneath the delivery overlay. That boundary, not
    /// the overlay, settles the result, so no producer frame outlives it.
    fn finish_producer<D: DatasetView<Id = I> + Sync>(
        &mut self,
        retained: bool,
        pattern: &GraphPattern,
        result: Result<Evaluated<I>, EvalError>,
        ctx: &mut EvalCtx<'_, D>,
    ) -> Result<Result<Evaluated<I>, EvalError>, EvalError> {
        if retained {
            if let Some(active) = &mut self.active {
                active.abort(ctx);
            }
            let mut frame = self.pop().ok_or_else(|| {
                EvalError::internal("streamed producer has no source continuation")
            })?;
            match &mut frame.after {
                OrdinaryAfter::Bgp { .. } => {}
                // A positive relation can hold an active child boundary; unwind
                // it as `abort` does before the frame's own boundary settles.
                OrdinaryAfter::Positive { state, .. } => state.abort(ctx),
                _ => {
                    return Err(EvalError::internal(
                        "streamed producer reached another continuation",
                    ));
                }
            }
            self.active = Some(frame.boundary);
        }
        self.active
            .as_mut()
            .ok_or_else(|| EvalError::internal("delivery producer lost its boundary"))?
            .delivery = DeliveryTarget::None;
        Ok(finish_ordinary_active(
            &mut self.active,
            ctx,
            pattern,
            result,
        ))
    }

    fn schedule_exists<D: DatasetView<Id = I> + Sync>(
        &mut self,
        position: OrdinaryPosition<'a>,
        sequence: OrdinaryExpression<'a, I>,
        decision: crate::expr::ExistsChild<I>,
        record: Option<crate::evidence_exec::RowEvidence>,
        ctx: &mut EvalCtx<'_, D>,
    ) -> Result<OrdinaryExistsSchedule<'a, I>, EvalError> {
        if self.first.is_some() {
            self.pending.reserve_next()?;
        }
        // All fallible frame storage precedes installation of a copied scope.
        let (mut state, allocation) = crate::workspace::box_native(
            OrdinaryExists {
                sequence,
                decision: Some(decision),
                child: None,
                record,
            },
            &ctx.growth,
            "suspended EXISTS row",
        )?;
        let entered = state
            .decision
            .take()
            .expect("one prepared EXISTS decision")
            .enter(
                state.sequence.suspended_row(),
                state.sequence.schema(),
                state.record.as_mut(),
                ctx,
            )?;
        match entered {
            crate::expr::ExistsEntered::Complete(answer) => {
                state.sequence.resume(
                    Some(crate::expr::intern_boolean(ctx, answer)?),
                    state.record.take(),
                    ctx,
                )?;
                let OrdinaryExists { sequence, .. } = *state;
                Ok(OrdinaryExistsSchedule::Immediate(sequence))
            }
            crate::expr::ExistsEntered::Child(child) => {
                let next = OrdinaryPosition::Copied(child.owner().into_cursor());
                state.child = Some(child);
                let frame = OrdinaryFrame {
                    position,
                    boundary: self.active.take().expect("entered FILTER parent"),
                    after: OrdinaryAfter::Exists {
                        state,
                        _allocation: allocation,
                    },
                };
                if self.first.is_none() {
                    self.first = Some(frame);
                } else {
                    self.pending.push_reserved(frame);
                }
                Ok(OrdinaryExistsSchedule::Descend(next))
            }
        }
    }

    fn schedule_correlated<D: DatasetView<Id = I> + Sync>(
        &mut self,
        position: OrdinaryPosition<'a>,
        node: &GraphPattern,
        right: &GraphPattern,
        sequence: OrdinaryCorrelation<I>,
        ctx: &mut EvalCtx<'_, D>,
    ) -> Result<OrdinaryCorrelationSchedule<'a, I>, EvalError> {
        if !sequence.has_row() {
            let OrdinaryCorrelationStep::Complete(done) = sequence.step(node, right, ctx)? else {
                return Err(EvalError::internal("completed LATERAL entered another row"));
            };
            return Ok(OrdinaryCorrelationSchedule::Complete(done));
        }
        if self.first.is_some() {
            self.pending.reserve_next()?;
        }
        // Admit the moving frame before entering the correlated child scope.
        let (mut state, allocation) = crate::workspace::box_native(
            OrdinaryLateral {
                sequence: Some(sequence),
                child: None,
            },
            &ctx.growth,
            "suspended LATERAL row",
        )?;
        match state
            .sequence
            .take()
            .expect("one LATERAL sequence")
            .step(node, right, ctx)?
        {
            OrdinaryCorrelationStep::Complete(done) => {
                Ok(OrdinaryCorrelationSchedule::Complete(done))
            }
            OrdinaryCorrelationStep::Child(sequence, child) => {
                self.next_delivery = if matches!(&sequence, OrdinaryCorrelation::Application(application) if application.delivers_child())
                {
                    DeliveryTarget::Discard
                } else {
                    DeliveryTarget::None
                };
                let next = OrdinaryPosition::Copied(child.owner().into_cursor());
                state.sequence = Some(sequence);
                state.child = Some(child);
                let frame = OrdinaryFrame {
                    position,
                    boundary: self.active.take().expect("entered LATERAL parent"),
                    after: OrdinaryAfter::CorrelatedRight {
                        state,
                        _allocation: allocation,
                    },
                };
                if self.first.is_none() {
                    self.first = Some(frame);
                } else {
                    self.pending.push_reserved(frame);
                }
                Ok(OrdinaryCorrelationSchedule::Descend(next))
            }
        }
    }

    fn advance_expression<'d, D: DatasetView<Id = I> + Sync>(
        &mut self,
        position: OrdinaryPosition<'a>,
        node: &GraphPattern,
        mut sequence: OrdinaryExpression<'a, I>,
        ctx: &mut EvalCtx<'d, D>,
    ) -> Result<OrdinaryAdvance<'a, 'd, D>, EvalError> {
        loop {
            let domain = self
                .special_application_policy(node)
                .and_then(|policy| policy.group_domain.as_deref());
            match sequence.step(node, domain, ctx)? {
                ExpressionStep::GroupBlock(sequence, stopped) => {
                    let frame = self.pending.last().or(self.first.as_ref()).ok_or_else(|| {
                        EvalError::internal("contextual GROUP delivery parent missing")
                    })?;
                    let OrdinaryAfter::Delivery { state, .. } = &frame.after else {
                        return Err(EvalError::internal(
                            "contextual GROUP block completed outside delivery",
                        ));
                    };
                    let target = state.target;
                    let StreamKind::Group { sequence: slot, .. } =
                        &mut self.stream_mut(target)?.kind
                    else {
                        return Err(EvalError::internal(
                            "contextual GROUP delivery target changed",
                        ));
                    };
                    *slot = Some(sequence);
                    if let Some(active) = &mut self.active {
                        active.abort(ctx);
                    }
                    self.active = None;
                    return Ok(OrdinaryAdvance::Consumed(stopped));
                }
                ExpressionStep::Complete(done) => return Ok(OrdinaryAdvance::Complete(done)),
                ExpressionStep::OrderedPage(done) => {
                    self.consume_order_offset()?;
                    return Ok(OrdinaryAdvance::Complete(done));
                }
                ExpressionStep::Suspend(mut pending, crate::vm::Suspend::Exists(site)) => {
                    let (decision, record) = pending.prepare_exists(site, node, ctx)?;
                    match decision {
                        crate::expr::ExistsDecision::Complete(answer) => {
                            pending.resume(
                                Some(crate::expr::intern_boolean(ctx, answer)?),
                                record,
                                ctx,
                            )?;
                            sequence = pending;
                        }
                        crate::expr::ExistsDecision::Child(decision) => {
                            match self.schedule_exists(
                                position.clone(),
                                pending,
                                decision,
                                record,
                                ctx,
                            )? {
                                OrdinaryExistsSchedule::Immediate(resumed) => sequence = resumed,
                                OrdinaryExistsSchedule::Descend(next) => {
                                    return Ok(OrdinaryAdvance::Descend(next));
                                }
                            }
                        }
                    }
                }
                ExpressionStep::Suspend(
                    mut pending,
                    crate::vm::Suspend::SparqlUdf {
                        func,
                        body,
                        call,
                        vals,
                    },
                ) => {
                    let invocation = crate::user_fn::prepare_user_function(
                        func,
                        body,
                        pending.custom_iri(call)?,
                        &vals,
                        ctx,
                    )?;
                    let Some(invocation) = invocation else {
                        pending.resume(None, None, ctx)?;
                        sequence = pending;
                        continue;
                    };
                    if self.first.is_some() {
                        self.pending.reserve_next()?;
                    }
                    let (state, allocation) = crate::workspace::box_native(
                        OrdinaryFunction {
                            sequence: pending,
                            call,
                        },
                        &ctx.growth,
                        "suspended function row",
                    )?;
                    let frame = OrdinaryFrame {
                        position,
                        boundary: self.active.take().expect("entered function parent"),
                        after: OrdinaryAfter::Function {
                            state,
                            _allocation: allocation,
                        },
                    };
                    if self.first.is_none() {
                        self.first = Some(frame);
                    } else {
                        self.pending.push_reserved(frame);
                    }
                    return Ok(OrdinaryAdvance::Function(invocation));
                }
            }
        }
    }
}

fn settle_node_live<D: DatasetView + Sync>(
    pattern: &GraphPattern,
    ctx: &EvalCtx<'_, D>,
    result: Result<Evaluated<D::Id>, EvalError>,
) -> Result<Evaluated<D::Id>, EvalError> {
    if matches!(result, Err(EvalError::WorkspaceStopped))
        && let Some(state) = ctx.governor_state()
        && let Some(tripped) = state.record_live_denial()
    {
        let schema = syntactic_schema_admitted(pattern, &ctx.growth)?;
        return Ok(Evaluated::Truncated(Truncation::barred_at(
            pattern, tripped, schema,
        )));
    }
    result
}

fn finish_ordinary_active<D: DatasetView + Sync>(
    active: &mut Option<NodeBoundary<D::Id>>,
    ctx: &mut EvalCtx<'_, D>,
    pattern: &GraphPattern,
    evaluated: Result<Evaluated<D::Id>, EvalError>,
) -> Result<Evaluated<D::Id>, EvalError> {
    let result = active
        .as_mut()
        .expect("one entered ordinary node")
        .finish(pattern, ctx, evaluated);
    if !active.as_ref().is_some_and(NodeBoundary::awaiting_delivery) {
        *active = None;
    }
    result
}

impl<I: ViewTermId, P: Copy + Send + Sync> OrdinaryState<'_, I, P> {
    fn new(workspace: &crate::WorkspaceCapability) -> Self {
        Self {
            active: None,
            first: None,
            pending: crate::AdmittedVec::new(workspace),
            next_delivery: DeliveryTarget::None,
        }
    }
    fn abort<D: DatasetView<Id = I> + Sync>(&mut self, ctx: &mut EvalCtx<'_, D>) {
        if let Some(active) = &mut self.active {
            active.abort(ctx);
        }
        while let Some(mut frame) = self.pending.pop().or_else(|| self.first.take()) {
            if let OrdinaryAfter::Exists { state, .. } = &mut frame.after
                && let Some(child) = &mut state.child
            {
                child.abort(ctx);
            }
            if let OrdinaryAfter::CorrelatedRight { state, .. } = &mut frame.after
                && let Some(child) = &mut state.child
            {
                child.abort(ctx);
            }
            if let OrdinaryAfter::Project { endpoint_depth, .. }
            | OrdinaryAfter::BinarySecond { endpoint_depth, .. }
            | OrdinaryAfter::MinusPartition { endpoint_depth, .. } = &frame.after
            {
                ctx.endpoint_frames.truncate(*endpoint_depth);
            }
            if let OrdinaryAfter::Graph { state, .. } = &frame.after {
                ctx.active_graph = state.saved_graph();
            }
            if let OrdinaryAfter::Stream { state, .. } = &mut frame.after {
                state.abort(ctx);
            }
            if let OrdinaryAfter::Delivery { state, .. } = &mut frame.after
                && let Some(graph) = state.graph_restore.take()
            {
                ctx.active_graph = graph;
            }
            if let OrdinaryAfter::ApplicationBody { state, .. } = &mut frame.after {
                state.abort(ctx);
            }
            if let OrdinaryAfter::Positive { state, .. } = &mut frame.after {
                state.abort(ctx);
            }
            frame.boundary.abort(ctx);
        }
    }
}
impl<D: DatasetView + Sync> Drop for OrdinaryRunner<'_, '_, '_, D> {
    fn drop(&mut self) {
        self.state.abort(self.ctx);
    }
}

type FunctionValue = (Option<TermValue>, Option<crate::evidence_exec::RowEvidence>);

enum OrdinaryEntry<'a, I: ViewTermId> {
    Pattern(OrdinaryPosition<'a>),
    Literal(OrdinaryPosition<'a>),
    Function(FunctionValue),
    Delivery(DeliveryEvent<'a, I>),
}

#[expect(
    clippy::large_enum_variant,
    reason = "inline handoff preserves the driver admitted frame ownership without another allocation"
)]
enum OrdinaryPoll<'a, 'd, D: DatasetView + Sync> {
    Complete(Evaluated<D::Id>),
    Function(
        OrdinaryState<'a, D::Id, D::ProbePlan>,
        crate::user_fn::UserInvocation<'d, 'd, D>,
    ),
    Yield {
        state: OrdinaryState<'a, D::Id, D::ProbePlan>,
        rows: SolutionSeq<D::Id>,
        resume: DeliveryEvent<'a, D::Id>,
    },
}

impl<'a, 'd, D: DatasetView + Sync> OrdinaryRunner<'a, '_, 'd, D> {
    fn suspend(
        &mut self,
        invocation: crate::user_fn::UserInvocation<'d, 'd, D>,
    ) -> OrdinaryPoll<'a, 'd, D> {
        let state = std::mem::replace(&mut self.state, OrdinaryState::new(&self.ctx.growth));
        OrdinaryPoll::Function(state, invocation)
    }

    fn yield_rows(
        &mut self,
        rows: SolutionSeq<D::Id>,
        resume: DeliveryEvent<'a, D::Id>,
    ) -> OrdinaryPoll<'a, 'd, D> {
        let state = std::mem::replace(&mut self.state, OrdinaryState::new(&self.ctx.growth));
        OrdinaryPoll::Yield {
            state,
            rows,
            resume,
        }
    }
}

/// Flat child frames own their contexts and immutable bodies, never their parents.
struct QueryFrame<'a, 'd, D: DatasetView + Sync> {
    state: Option<OrdinaryState<'a, D::Id, D::ProbePlan>>,
    invocation: crate::user_fn::UserInvocation<'d, 'd, D>,
}

struct QueryState<'a, 'd, D: DatasetView + Sync> {
    frames: crate::AdmittedVec<QueryFrame<'a, 'd, D>>,
    root_state: Option<OrdinaryState<'a, D::Id, D::ProbePlan>>,
    root_iri: Option<&'a str>,
}

/// A temporary execution borrow; retained state never points into its context.
struct QueryDriver<'a, 'ctx, 'd, D: DatasetView + Sync> {
    state: &'ctx mut QueryState<'a, 'd, D>,
    root: &'ctx mut EvalCtx<'d, D>,
    abort_on_drop: bool,
}

#[expect(
    clippy::large_enum_variant,
    reason = "inline row delivery avoids a new allocation on every continuation resume"
)]
enum DriverResult<'a, I: ViewTermId> {
    Graph(Evaluated<I>),
    Function(FunctionValue),
    Yield {
        rows: SolutionSeq<I>,
        resume: DeliveryEvent<'a, I>,
    },
}

enum QueryPoll<I: ViewTermId> {
    Rows(SolutionSeq<I>),
    Complete(Evaluated<I>),
}

/// A movable query continuation; the dataset and immutable algebra are external
/// owners, and the execution context is borrowed only while advancing it.
struct QueryExecution<'a, 'd, D: DatasetView + Sync> {
    state: QueryState<'a, 'd, D>,
    entry: Option<OrdinaryEntry<'a, D::Id>>,
}

/// An ordinary SELECT continuation over external immutable algebra and a view.
/// The execution owns its context; a returned row borrows that context until the
/// caller has finished reading its cells and evidence.
pub struct SelectCursor<'q, 'd: 'q, D: DatasetView + Sync> {
    query: CursorQuery<'q>,
    schema: crate::solution::SharedSchema,
    execution: crate::WorkspaceBox<dyn QueryContinuation<'d, D> + 'q>,
    context: EvalCtx<'d, D>,
    block: Option<SolutionSeq<D::Id>>,
    ordinal: usize,
    outcome: Option<EvaluatedOutcome<D::Id>>,
    failed: bool,
    streaming: bool,
    delivered: usize,
    final_produced: usize,
    undecided: usize,
    settlement: Option<SelectSettlement>,
    answer: Option<cursor_answer::CursorAnswer>,
}

/// Erase the already admitted implementation state at the public boundary.
/// The library proves the concrete continuation is Send; downstream callers
/// need not recursively inspect its internal algebra and function frames.
trait QueryContinuation<'d, D: DatasetView + Sync>: Send {
    fn poll(&mut self, ctx: &mut EvalCtx<'d, D>) -> Result<QueryPoll<D::Id>, EvalError>;
    fn abort(&mut self, ctx: &mut EvalCtx<'d, D>);
    fn stop_after_block(&mut self) -> Result<(), EvalError>;
}

impl<'q, 'd: 'q, D: DatasetView + Sync> QueryContinuation<'d, D> for QueryExecution<'q, 'd, D> {
    fn poll(&mut self, ctx: &mut EvalCtx<'d, D>) -> Result<QueryPoll<D::Id>, EvalError> {
        QueryExecution::poll(self, ctx)
    }

    fn abort(&mut self, ctx: &mut EvalCtx<'d, D>) {
        ResidentAbort::abort(self, ctx);
    }

    fn stop_after_block(&mut self) -> Result<(), EvalError> {
        self.stop_after_row(true)
    }
}

/// One original SELECT row, valid while its query continuation is borrowed.
pub struct SelectRow<'row, 'd, D: DatasetView + Sync> {
    sequence: &'row SolutionSeq<D::Id>,
    ordinal: usize,
    context: &'row EvalCtx<'d, D>,
}

purrdf_hash::debug_non_exhaustive!(['q, 'd: 'q, D: DatasetView + Sync]
    SelectCursor<'q, 'd, D> { ordinal, failed });
purrdf_hash::debug_non_exhaustive!(['row, 'd, D: DatasetView + Sync]
    SelectRow<'row, 'd, D> { ordinal });

impl<'d, D: DatasetView + Sync> SelectRow<'_, 'd, D> {
    /// Projected names in the original prepared SELECT's column order.
    #[must_use]
    pub fn schema(&self) -> &VarSchema {
        &self.sequence.schema
    }

    /// Original interned cells. Computed ids belong to this row's context.
    #[must_use]
    pub fn cells(&self) -> &[Option<SolutionTerm<D::Id>>] {
        &self.sequence.rows[self.ordinal]
    }

    /// Original admitted evidence handle for this solution.
    #[must_use]
    pub fn evidence(&self) -> crate::RowEvidence {
        self.sequence.rows[self.ordinal].evidence().clone()
    }

    /// The owner used to resolve existing and computed cells without copying them.
    #[must_use]
    pub fn context(&self) -> &EvalCtx<'d, D> {
        self.context
    }
}

impl<'q, 'd: 'q, D: purrdf_core::CursorDatasetView> SelectCursor<'q, 'd, D> {
    /// Open a prepared SELECT using the supplied original evaluation context.
    ///
    /// # Errors
    /// Returns the original admission, preparation or source failure. A different
    /// query form is an invalid cursor request.
    pub fn from_context(query: &'q Query, context: EvalCtx<'d, D>) -> Result<Self, EvalError> {
        Self::from_admitted_query(CursorQuery::Borrowed(query), None, context)
    }

    pub(crate) fn from_admitted_query(
        query: CursorQuery<'q>,
        kept: Option<&crate::plan::PlanCache>,
        mut context: EvalCtx<'d, D>,
    ) -> Result<Self, EvalError> {
        if !matches!(query.query(), Query::Select { .. }) {
            return Err(EvalError::config(
                "an ordinary row cursor requires a SELECT query",
            ));
        }
        begin_query_evaluated(query.query(), kept, &mut context)?;
        context.cursor_buffering = Some(cursor_buffering::BufferingTrace::new(&context.growth)?);
        let answer = context
            .evidence_verdict
            .take()
            .map(|request| {
                let request = context
                    .evidence_input
                    .as_ref()
                    .ok_or_else(|| {
                        EvalError::internal("cursor answer status lost its evidence source")
                    })?
                    .answer_request(request)?;
                cursor_answer::CursorAnswer::new(request, &context.growth)
            })
            .transpose()?;
        if answer
            .as_ref()
            .is_some_and(|answer| answer.is_verdict() && answer.witness_stop().is_none())
        {
            context.note_cursor_buffer(CursorBufferReason::VerdictCommitUnit);
        }
        let streaming = !answer
            .as_ref()
            .is_some_and(cursor_answer::CursorAnswer::is_verdict);
        context.cursor_delivery = if streaming {
            CursorDelivery::for_rows(&context)
        } else {
            CursorDelivery::Retained
        };
        context.bgp_cursor_sources = streaming.then(crate::bgp::BgpSourceFactory::for_view);
        let delivered = streaming
            || answer
                .as_ref()
                .is_some_and(cursor_answer::CursorAnswer::is_verdict);
        let execution = QueryExecution::from_position(query.position(), false, delivered, &context);
        let execution = crate::WorkspaceBox::new_admitted(execution, &context.growth)?
            .coerce(|execution| -> Box<dyn QueryContinuation<'d, D> + 'q> { execution });
        let schema = crate::blank_scope::without_joined_blanks_admitted(
            SolutionSeq::<D::Id>::empty(syntactic_schema_admitted(
                query_pattern(query.query()),
                &context.growth,
            )?),
            &context.growth,
        )?
        .schema;
        let outcome = match answer
            .as_ref()
            .and_then(cursor_answer::CursorAnswer::witness_stop)
        {
            None => None,
            Some(verdict) => {
                context.evidence_stop = Some(verdict);
                let rows = SolutionSeq::empty(syntactic_schema_admitted(
                    query_pattern(query.query()),
                    &context.growth,
                )?);
                let done = finish_solution_query(
                    query.query(),
                    Evaluated::Complete(rows),
                    streaming.then_some(0),
                    &mut context,
                )?;
                Some(cursor_settlement(done, &schema)?.0)
            }
        };
        Ok(Self {
            query,
            schema,
            execution,
            context,
            block: None,
            ordinal: 0,
            outcome,
            failed: false,
            streaming,
            delivered: 0,
            final_produced: 0,
            undecided: 0,
            settlement: None,
            answer,
        })
    }
}

impl<'q, 'd: 'q, D: DatasetView + Sync> SelectCursor<'q, 'd, D> {
    pub(crate) fn set_prepared_layout(
        &mut self,
        prepared: &crate::engine::PreparedQuery,
    ) -> Result<(), EvalError> {
        self.schema = crate::blank_scope::without_joined_blanks_admitted(
            prepared.restore_solution_layout(
                SolutionSeq::<D::Id>::empty(self.schema.clone()),
                &self.context.growth,
            )?,
            &self.context.growth,
        )?
        .schema;
        Ok(())
    }

    /// The original SELECT's projected columns, available even for an empty answer.
    /// Reading this header does not advance or open a source iterator.
    #[must_use]
    pub fn schema(&self) -> &VarSchema {
        &self.schema
    }

    /// Advance the original continuation by one solution.
    ///
    /// # Errors
    /// A midstream failure ends this execution and returns its original failure;
    /// it never creates a successful settlement for the delivered prefix.
    pub fn next_row(&mut self) -> Result<Option<SelectRow<'_, 'd, D>>, EvalError> {
        Ok(self
            .prepare_next_row()?
            .map(|ordinal| self.prepared_row(ordinal)))
    }

    pub(crate) fn prepare_next_row(&mut self) -> Result<Option<usize>, EvalError> {
        if self.settlement.is_some() {
            return Ok(None);
        }
        let ready = match self.advance_row() {
            Ok(ready) => ready,
            Err(error) => return self.end_on_row_error(error),
        };
        if !ready {
            return Ok(None);
        }
        let ordinal = self.ordinal;
        let (Some(next), Some(delivered)) =
            (self.ordinal.checked_add(1), self.delivered.checked_add(1))
        else {
            return Err(self.fail(EvalError::WorkspaceBoundOverflow));
        };
        if let Some(answer) = &mut self.answer
            && (self.streaming || !answer.is_verdict())
        {
            if let Err(error) =
                answer.observe_row(&self.block.as_ref().expect("one delivered block").rows[ordinal])
            {
                return self.end_on_row_error(error);
            }
            self.context.evidence_stop = answer.witness_stop();
        }
        if self.block.as_ref().expect("one delivered block").rows[ordinal]
            .evidence()
            .is_undecided()
        {
            self.undecided = self
                .undecided
                .checked_add(1)
                .ok_or_else(|| self.fail(EvalError::WorkspaceBoundOverflow))?;
        }
        self.ordinal = next;
        self.delivered = delivered;
        self.final_produced = self
            .final_produced
            .checked_add(1)
            .ok_or_else(|| self.fail(EvalError::WorkspaceBoundOverflow))?;
        Ok(Some(ordinal))
    }

    pub(crate) fn prepared_row(&self, ordinal: usize) -> SelectRow<'_, 'd, D> {
        SelectRow {
            sequence: self.block.as_ref().expect("one delivered block"),
            ordinal,
            context: &self.context,
        }
    }

    pub(crate) fn is_settled(&self) -> bool {
        !self.failed && self.settlement.is_some()
    }

    pub(crate) fn take_relation_witness(&mut self) -> RelationWitness {
        std::mem::take(&mut self.context.witness)
    }

    pub(crate) fn abort_read(&mut self) {
        self.failed = true;
        self.execution.abort(&mut self.context);
        self.block = None;
    }

    fn fail(&mut self, error: EvalError) -> EvalError {
        self.abort_read();
        error
    }

    fn end_on_row_error(&mut self, error: EvalError) -> Result<Option<usize>, EvalError> {
        if matches!(error, EvalError::WorkspaceStopped)
            && let Some(state) = self.context.governor_state()
            && let Some(tripped) = state.record_live_denial()
        {
            self.execution.abort(&mut self.context);
            self.block = None;
            let rows = SolutionSeq::empty(self.schema.clone());
            let certificate = Truncation::barred_at(
                query_pattern(self.query.query()),
                tripped,
                self.schema.clone(),
            );
            self.outcome = Some(EvaluatedOutcome::Truncated {
                outcome: Outcome::Solutions(rows),
                certificate,
            });
            return Ok(None);
        }
        Err(self.fail(error))
    }

    fn advance_row(&mut self) -> Result<bool, EvalError> {
        loop {
            if self
                .block
                .as_ref()
                .is_some_and(|block| self.ordinal < block.rows.len())
            {
                let at_cap = self.streaming
                    && self
                        .context
                        .governor_state()
                        .and_then(|state| {
                            state.caller_ceiling(purrdf_core::ResourceDimension::AnswerRows)
                        })
                        .is_some_and(|cap| {
                            usize::try_from(cap).is_ok_and(|cap| self.delivered >= cap)
                        });
                if at_cap {
                    let block = self.block.as_ref().expect("one final output block");
                    self.final_produced = self
                        .final_produced
                        .checked_add(block.rows.len() - self.ordinal)
                        .ok_or(EvalError::WorkspaceBoundOverflow)?;
                    self.ordinal = block.rows.len();
                    // Count actual final rows without publishing or observing
                    // overflow rows. Final cap settlement retains precedence.
                    continue;
                }
                return Ok(true);
            }
            if self.block.is_some()
                && self.outcome.is_none()
                && self.streaming
                && self
                    .answer
                    .as_ref()
                    .and_then(cursor_answer::CursorAnswer::witness_stop)
                    .is_some()
            {
                self.execution.stop_after_block()?;
            }
            self.block = None;
            self.ordinal = 0;
            if self.failed {
                return Err(EvalError::config("a failed SELECT cursor cannot resume"));
            }
            if self.outcome.is_some() {
                return Ok(false);
            }
            match self.execution.poll(&mut self.context)? {
                QueryPoll::Rows(rows) => {
                    if let Some(answer) = &mut self.answer {
                        let search = self
                            .context
                            .evidence_search
                            .as_ref()
                            .and_then(|frames| frames.last());
                        if !self.streaming {
                            answer.observe_block(&rows, search)?;
                            self.context.evidence_stop = answer.witness_stop();
                            if self.context.evidence_stop.is_some() {
                                self.execution.stop_after_block()?;
                            }
                            continue;
                        }
                        answer.begin_block(search)?;
                        self.context.evidence_stop = answer.witness_stop();
                    }
                    // The header already restores the prepared layout and omits
                    // shared blanks. A buffered UNION may have fewer columns
                    // when a correlated right operand never runs.
                    self.block = Some(rows.align_to_admitted(&self.schema, &self.context.growth)?);
                }
                QueryPoll::Complete(done) => {
                    let done = finish_solution_query(
                        self.query.query(),
                        done,
                        self.streaming.then_some(self.final_produced),
                        &mut self.context,
                    )?;
                    let (outcome, rows) = cursor_settlement(done, &self.schema)?;
                    self.outcome = Some(outcome);
                    if !self.streaming {
                        self.block =
                            Some(rows.align_to_admitted(&self.schema, &self.context.growth)?);
                    }
                }
            }
        }
    }

    /// Buffering strategies selected so far by the original operator paths.
    /// The report is bounded independently of the answer size and reads no source.
    #[must_use]
    pub fn buffering_report(&self) -> CursorBufferingReport {
        self.context.cursor_buffering.as_ref().map_or_else(
            CursorBufferingReport::default,
            cursor_buffering::BufferingTrace::report,
        )
    }

    /// Whether every row was delivered and evaluation settled successfully.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        !self.failed
            && match &self.settlement {
                Some(settlement) => matches!(settlement.completion, SelectCompletion::Complete),
                // Settlement can still refuse a requested answer status.
                None => {
                    self.answer.is_none()
                        && self.exhausted()
                        && matches!(self.outcome, Some(EvaluatedOutcome::Complete(_)))
                }
            }
    }

    fn exhausted(&self) -> bool {
        self.outcome.is_some()
            && self
                .block
                .as_ref()
                .is_none_or(|block| self.ordinal >= block.rows.len())
    }

    /// Settle this consumer's actual prefix and stop any unread continuation.
    /// Repeated settlement returns the original receipt without another source read.
    ///
    /// # Errors
    /// A failed execution cannot publish a successful read receipt.
    pub fn settle(&mut self) -> Result<SelectSettlement, EvalError> {
        if self.failed {
            return Err(EvalError::config(
                "a failed SELECT cursor cannot settle successfully",
            ));
        }
        if let Some(settlement) = &self.settlement {
            return Ok(settlement.clone());
        }
        let stopped_search = if self.block.is_some() && self.outcome.is_none() {
            let stopped = (|| {
                self.execution.stop_after_block()?;
                match self.execution.poll(&mut self.context)? {
                    QueryPoll::Complete(done) => Ok(done),
                    QueryPoll::Rows(_) => Err(EvalError::internal(
                        "a SELECT producer emitted rows after consumer-stop acknowledgement",
                    )),
                }
            })();
            match stopped {
                // A live denial while the stopped producer unwinds truncates the
                // delivered prefix, as the same denial raised as an error does.
                Ok(Evaluated::Truncated(truncation))
                    if matches!(
                        truncation.tripped(),
                        TrippedGovernor::Budget {
                            dimension: purrdf_core::ResourceDimension::LiveBytes,
                            ..
                        } | TrippedGovernor::Refused {
                            dimension: purrdf_core::ResourceDimension::LiveBytes,
                            ..
                        }
                    ) =>
                {
                    let (rows, proof) = truncation.split();
                    let mut header = SolutionSeq::empty(self.schema.clone());
                    header
                        .rows
                        .retain_search_evidence(rows.rows.search_evidence().clone());
                    self.outcome = Some(EvaluatedOutcome::Truncated {
                        outcome: Outcome::Solutions(header.clone()),
                        certificate: Truncation::new(header, proof),
                    });
                    self.block = None;
                    None
                }
                Ok(done) => Some(done.rows().rows.search_evidence().clone()),
                Err(error) => {
                    let _ = self.end_on_row_error(error)?;
                    None
                }
            }
        } else {
            None
        };
        let mut completion = self.select_completion();
        if self.answer.is_some() {
            let result = stopped_search
                .map_or_else(|| self.settlement_search(), Ok)
                .and_then(|search| {
                    self.answer
                        .as_mut()
                        .expect("requested native status")
                        .finish(
                            &search,
                            matches!(completion, SelectCompletion::Complete)
                                && self.context.evidence_stop.is_none(),
                        )
                });
            if let Err(error) = result {
                let _ = self.end_on_row_error(error)?;
                completion = self.select_completion();
            }
        }
        self.execution.abort(&mut self.context);
        self.block = None;
        let settlement = SelectSettlement {
            completion,
            delivered: self.delivered,
            established: self.delivered - self.undecided,
            undecided: self.undecided,
            governors: self.governor_evidence(),
        };
        self.settlement = Some(settlement.clone());
        Ok(settlement)
    }

    fn select_completion(&self) -> SelectCompletion {
        if !self.exhausted() {
            return SelectCompletion::ConsumerStopped;
        }
        match self.outcome.as_ref().expect("settled query outcome") {
            EvaluatedOutcome::Complete(_) => {
                match self
                    .context
                    .governor_state()
                    .and_then(|state| state.tripped())
                {
                    None => SelectCompletion::Complete,
                    Some(tripped) => SelectCompletion::Truncated {
                        tripped,
                        answers: crate::PartialAnswers::Certain(CursorPrefix {
                            rows: self.delivered,
                            positional: true,
                        }),
                    },
                }
            }
            EvaluatedOutcome::Truncated { certificate, .. } => {
                let prefix = CursorPrefix {
                    rows: self.delivered,
                    positional: certificate.is_positional_prefix(),
                };
                let answers = match certificate.bound() {
                    crate::governor::soundness::SpineClass::Certain => {
                        crate::PartialAnswers::Certain(prefix)
                    }
                    crate::governor::soundness::SpineClass::Possible => {
                        crate::PartialAnswers::AtMost(prefix)
                    }
                    crate::governor::soundness::SpineClass::Unknown => {
                        crate::PartialAnswers::Unknown(
                            certificate
                                .barrier()
                                .expect("a collapsed bound names its original barrier"),
                        )
                    }
                };
                SelectCompletion::Truncated {
                    tripped: certificate.tripped(),
                    answers,
                }
            }
        }
    }

    fn settlement_search(&self) -> Result<crate::RowEvidence, EvalError> {
        match &self.outcome {
            Some(
                EvaluatedOutcome::Complete(Outcome::Solutions(rows))
                | EvaluatedOutcome::Truncated {
                    outcome: Outcome::Solutions(rows),
                    ..
                },
            ) => Ok(rows.rows.search_evidence().clone()),
            Some(_) => Err(EvalError::internal(
                "a SELECT cursor settled another query form",
            )),
            None => {
                let mut search = crate::RowEvidence::default();
                if let Some(frames) = &self.context.evidence_search {
                    for frame in frames {
                        search = search.combine(
                            frame,
                            purrdf_core::evidence::EvidenceCombination::Conjunction,
                        )?;
                    }
                }
                Ok(search)
            }
        }
    }

    /// Borrow the requested native semantic status after settling this consumer.
    /// An unread suffix is explicit and never claims completed enumeration.
    ///
    /// # Errors
    /// Refuses an unsettled or failed read and preserves native count failures.
    pub fn answer_status(&self) -> Result<CursorAnswerStatus<'_>, EvalError> {
        if self.failed || self.settlement.is_none() {
            return Err(EvalError::config(
                "native answer status requires a successful cursor settlement",
            ));
        }
        self.answer.as_ref().map_or(
            Ok(CursorAnswerStatus::Unrequested),
            cursor_answer::CursorAnswer::status,
        )
    }

    /// Committed governor counters and trip at the current read boundary.
    /// An unfinished producer can retain pending charges until acknowledgement;
    /// settlement commits the performed work before publishing its receipt.
    #[must_use]
    pub fn governor_evidence(&self) -> Option<purrdf_core::GovernorEvidence> {
        self.context.governor_state().map(|state| state.evidence())
    }
}

impl<D: DatasetView + Sync> Drop for SelectCursor<'_, '_, D> {
    fn drop(&mut self) {
        self.execution.abort(&mut self.context);
    }
}

/// The cursor has delivered these payloads separately; settlement keeps their
/// original search and bound metadata without retaining another answer owner.
fn cursor_settlement<I: ViewTermId>(
    outcome: EvaluatedOutcome<I>,
    schema: &crate::solution::SharedSchema,
) -> Result<(EvaluatedOutcome<I>, SolutionSeq<I>), EvalError> {
    let header = |rows: &SolutionSeq<I>| {
        let mut header = SolutionSeq::empty(schema.clone());
        header
            .rows
            .retain_search_evidence(rows.rows.search_evidence().clone());
        header
    };
    match outcome {
        EvaluatedOutcome::Complete(Outcome::Solutions(rows)) => Ok((
            EvaluatedOutcome::Complete(Outcome::Solutions(header(&rows))),
            rows,
        )),
        EvaluatedOutcome::Truncated {
            outcome: Outcome::Solutions(rows),
            certificate,
        } => {
            let (_, proof) = certificate.split();
            let empty = header(&rows);
            Ok((
                EvaluatedOutcome::Truncated {
                    outcome: Outcome::Solutions(empty.clone()),
                    certificate: Truncation::new(empty, proof),
                },
                rows,
            ))
        }
        _ => Err(EvalError::internal(
            "a SELECT cursor settled another query form",
        )),
    }
}

impl<'a, 'd: 'a, D: DatasetView + Sync> QueryExecution<'a, 'd, D> {
    fn new(
        pattern: &'a GraphPattern,
        literal: bool,
        delivered: bool,
        ctx: &EvalCtx<'d, D>,
    ) -> Self {
        Self::from_position(OrdinaryPosition::Borrowed(pattern), literal, delivered, ctx)
    }

    fn from_position(
        position: OrdinaryPosition<'a>,
        literal: bool,
        delivered: bool,
        ctx: &EvalCtx<'d, D>,
    ) -> Self {
        let mut root_state = OrdinaryState::new(&ctx.growth);
        if delivered {
            root_state.next_delivery = DeliveryTarget::External;
        }
        Self {
            state: QueryState {
                frames: crate::AdmittedVec::new(&ctx.growth),
                root_state: Some(root_state),
                root_iri: None,
            },
            entry: Some(if literal {
                OrdinaryEntry::Literal(position)
            } else {
                OrdinaryEntry::Pattern(position)
            }),
        }
    }

    fn poll(&mut self, ctx: &mut EvalCtx<'d, D>) -> Result<QueryPoll<D::Id>, EvalError> {
        let entry = self.entry.take().ok_or_else(|| {
            EvalError::internal("a completed query continuation was advanced again")
        })?;
        let mut driver = QueryDriver {
            state: &mut self.state,
            root: ctx,
            abort_on_drop: true,
        };
        match run_query_driver(&mut driver, entry)? {
            DriverResult::Graph(done) => Ok(QueryPoll::Complete(done)),
            DriverResult::Function(_) => Err(EvalError::internal(
                "a graph entry returned as a function value",
            )),
            DriverResult::Yield { rows, resume } => {
                self.entry = Some(OrdinaryEntry::Delivery(resume));
                driver.abort_on_drop = false;
                Ok(QueryPoll::Rows(rows))
            }
        }
    }

    fn stop_after_row(&mut self, stopped: bool) -> Result<(), EvalError> {
        let Some(OrdinaryEntry::Delivery(DeliveryEvent::Acknowledged {
            stopped: pending, ..
        })) = &mut self.entry
        else {
            return Err(EvalError::internal(
                "delivered rows lost their acknowledgement",
            ));
        };
        *pending = stopped;
        Ok(())
    }
}

impl<D: DatasetView + Sync> ResidentAbort<D> for QueryExecution<'_, '_, D> {
    fn abort(&mut self, ctx: &mut EvalCtx<'_, D>) {
        self.state.abort(ctx);
        self.entry = None;
    }
}

impl<D: DatasetView + Sync> QueryState<'_, '_, D> {
    fn abort(&mut self, ctx: &mut EvalCtx<'_, D>) {
        while let Some(mut frame) = self.frames.pop() {
            if let Some(state) = &mut frame.state {
                state.abort(&mut frame.invocation.child);
            }
        }
        if let Some(state) = &mut self.root_state {
            state.abort(ctx);
        }
    }
}

impl<D: DatasetView + Sync> Drop for QueryDriver<'_, '_, '_, D> {
    fn drop(&mut self) {
        if self.abort_on_drop {
            self.state.abort(self.root);
        }
    }
}

fn function_identity<'a, I: ViewTermId, P: Copy + Send + Sync>(
    state: &'a OrdinaryState<'_, I, P>,
) -> Result<&'a str, EvalError> {
    let frame = state
        .pending
        .last()
        .or(state.first.as_ref())
        .ok_or_else(|| EvalError::internal("function caller frame is absent"))?;
    let OrdinaryAfter::Function { state, .. } = &frame.after else {
        return Err(EvalError::internal(
            "function caller has another continuation",
        ));
    };
    state.sequence.custom_iri(state.call)
}

fn eval_ordinary_chain<D: DatasetView + Sync>(
    pattern: &GraphPattern,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Evaluated<D::Id>, EvalError> {
    eval_ordinary_chain_with_delivery(pattern, None, false, ctx)
}

fn eval_ordinary_chain_with_delivery<D: DatasetView + Sync>(
    pattern: &GraphPattern,
    mut delivery: Option<&mut RowConsumer<'_, D>>,
    literal: bool,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Evaluated<D::Id>, EvalError> {
    let mut pending = ResidentPending {
        child: Some(QueryExecution::new(
            pattern,
            literal,
            delivery.is_some(),
            ctx,
        )),
        ctx,
    };
    loop {
        let execution = pending
            .child
            .as_mut()
            .expect("one original query continuation");
        match execution.poll(pending.ctx)? {
            QueryPoll::Complete(done) => return Ok(done),
            QueryPoll::Rows(rows) => {
                let terminal = delivery.as_deref_mut().ok_or_else(|| {
                    EvalError::internal("external delivery has no terminal consumer")
                })?;
                terminal.deliver(&rows, pending.ctx)?;
                execution.stop_after_row(terminal.stopped())?;
            }
        }
    }
}

pub(crate) fn evaluate_user_invocation<'d, D: DatasetView + Sync>(
    mut invocation: crate::user_fn::UserInvocation<'d, 'd, D>,
    iri: &str,
    ctx: &mut EvalCtx<'d, D>,
) -> Result<FunctionValue, EvalError> {
    let mut state = QueryState {
        frames: crate::AdmittedVec::new(&ctx.growth),
        root_state: None,
        root_iri: Some(iri),
    };
    let mut driver = QueryDriver {
        state: &mut state,
        root: ctx,
        abort_on_drop: true,
    };
    driver.state.frames.reserve_next()?;
    begin_query_evaluated(&invocation.query.query, None, &mut invocation.child)?;
    let position = crate::expr::PreparedPattern::Query(invocation.query.clone()).into_cursor();
    driver.state.frames.push_reserved(QueryFrame {
        state: Some(OrdinaryState::new(&invocation.child.growth)),
        invocation,
    });
    match run_query_driver(
        &mut driver,
        OrdinaryEntry::Pattern(OrdinaryPosition::Copied(position)),
    )? {
        DriverResult::Function(value) => Ok(value),
        DriverResult::Graph(_) => Err(EvalError::internal(
            "a function entry returned as a graph result",
        )),
        DriverResult::Yield { .. } => Err(EvalError::internal(
            "a direct function entry yielded an external graph row",
        )),
    }
}

fn run_query_driver<'a, 'd: 'a, D: DatasetView + Sync>(
    driver: &mut QueryDriver<'a, '_, 'd, D>,
    mut entry: OrdinaryEntry<'a, D::Id>,
) -> Result<DriverResult<'a, D::Id>, EvalError> {
    loop {
        let polled = if let Some(frame) = driver.state.frames.last_mut() {
            run_ordinary(
                frame.state.take().expect("one active child query"),
                entry,
                &mut frame.invocation.child,
            )?
        } else {
            run_ordinary(
                driver
                    .state
                    .root_state
                    .take()
                    .expect("one active root query"),
                entry,
                driver.root,
            )?
        };
        match polled {
            OrdinaryPoll::Function(state, mut invocation) => {
                if let Some(frame) = driver.state.frames.last_mut() {
                    frame.state = Some(state);
                } else {
                    driver.state.root_state = Some(state);
                }
                // Retained frame backing storage precedes entry into the child body.
                driver.state.frames.reserve_next()?;
                begin_query_evaluated(&invocation.query.query, None, &mut invocation.child)?;
                let position =
                    crate::expr::PreparedPattern::Query(invocation.query.clone()).into_cursor();
                let child_state = OrdinaryState::new(&invocation.child.growth);
                driver.state.frames.push_reserved(QueryFrame {
                    state: Some(child_state),
                    invocation,
                });
                entry = OrdinaryEntry::Pattern(OrdinaryPosition::Copied(position));
            }
            OrdinaryPoll::Complete(done) => {
                let Some(mut frame) = driver.state.frames.pop() else {
                    return Ok(DriverResult::Graph(done));
                };
                let outcome = finish_solution_query(
                    &frame.invocation.query.query,
                    done,
                    None,
                    &mut frame.invocation.child,
                )?;
                if driver.state.frames.is_empty() && driver.state.root_state.is_none() {
                    let iri = driver.state.root_iri.ok_or_else(|| {
                        EvalError::internal("direct function entry lost its call identity")
                    })?;
                    return crate::user_fn::finish_user_function(
                        frame.invocation,
                        outcome,
                        iri,
                        driver.root,
                    )
                    .map(DriverResult::Function);
                }
                let returned = if let Some(parent) = driver.state.frames.last_mut() {
                    let iri =
                        function_identity(parent.state.as_ref().expect("suspended parent query"))?;
                    crate::user_fn::finish_user_function(
                        frame.invocation,
                        outcome,
                        iri,
                        &mut parent.invocation.child,
                    )?
                } else {
                    let iri = function_identity(
                        driver
                            .state
                            .root_state
                            .as_ref()
                            .expect("suspended root query"),
                    )?;
                    crate::user_fn::finish_user_function(
                        frame.invocation,
                        outcome,
                        iri,
                        driver.root,
                    )?
                };
                entry = OrdinaryEntry::Function(returned);
            }
            OrdinaryPoll::Yield {
                state,
                rows,
                resume,
            } => {
                if let Some(frame) = driver.state.frames.last_mut() {
                    frame.state = Some(state);
                } else {
                    driver.state.root_state = Some(state);
                }
                return Ok(DriverResult::Yield { rows, resume });
            }
        }
    }
}

fn run_ordinary<'a, 'd: 'a, D: DatasetView + Sync>(
    state: OrdinaryState<'a, D::Id, D::ProbePlan>,
    entry: OrdinaryEntry<'a, D::Id>,
    ctx: &mut EvalCtx<'d, D>,
) -> Result<OrdinaryPoll<'a, 'd, D>, EvalError> {
    // Release planning temporaries before the ordinary parent loop resumes.
    // Streamed consumers can still evaluate expressions during descent.
    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn descend<'a, 'd: 'a, D: DatasetView + Sync>(
        runner: &mut OrdinaryRunner<'a, '_, 'd, D>,
        mut current: OrdinaryPosition<'a>,
        mut literal_root: bool,
        ready: Option<Result<Evaluated<D::Id>, EvalError>>,
    ) -> Result<DeliveryAdvance<'a, 'd, D>, EvalError> {
        let completed = if let Some(done) = ready {
            done
        } else {
            loop {
                let current_pattern = current.pattern();
                let literal = std::mem::take(&mut literal_root);
                if literal {
                    runner.state.active = Some(NodeBoundary::delivery_overlay(None));
                } else {
                    match NodeBoundary::enter(current_pattern, runner.ctx) {
                        Ok(mut boundary) => {
                            boundary.delivery = std::mem::take(&mut runner.state.next_delivery);
                            runner.state.active = Some(boundary);
                        }
                        Err(error) => {
                            break settle_node_live(current_pattern, runner.ctx, Err(error));
                        }
                    }
                }
                if !literal {
                    match runner
                        .state
                        .active
                        .as_mut()
                        .expect("entered node")
                        .start(current_pattern, runner.ctx)
                    {
                        Ok(Some(early)) => {
                            break finish_ordinary_active(
                                &mut runner.state.active,
                                &mut *runner.ctx,
                                current_pattern,
                                Ok(early),
                            );
                        }
                        Err(error) => {
                            break finish_ordinary_active(
                                &mut runner.state.active,
                                &mut *runner.ctx,
                                current_pattern,
                                Err(error),
                            );
                        }
                        Ok(None) => {}
                    }
                }
                if !literal
                    && matches!(current_pattern, GraphPattern::Join { .. })
                    && runner.ctx.positive_region(current_pattern).is_none()
                    && !runner
                        .state
                        .active
                        .as_ref()
                        .expect("entered node")
                        .awaiting_delivery()
                {
                    #[cfg(test)]
                    {
                        runner.ctx.temporary_positive_numberings += 1;
                    }
                    let tree = match crate::plan::Tree::build_admitted(
                        current_pattern,
                        &runner.ctx.growth,
                    ) {
                        Ok(tree) => tree,
                        Err(error) => {
                            break finish_ordinary_active(
                                &mut runner.state.active,
                                runner.ctx,
                                current_pattern,
                                Err(error),
                            );
                        }
                    };
                    let restore = runner.ctx.begin_positive_shape(tree.handle());
                    runner
                        .state
                        .active
                        .as_mut()
                        .expect("armed numbered Join boundary")
                        .positive = Some(restore);
                }
                let special_operand = runner
                    .state
                    .special_application_policy(current_pattern)
                    .is_some();
                match if literal || special_operand {
                    Ok(crate::shapes::ShapeStart::Declined)
                } else {
                    precomputed_evaluated(current_pattern, runner.ctx)
                } {
                    Ok(crate::shapes::ShapeStart::Complete(evaluated)) => {
                        break finish_ordinary_active(
                            &mut runner.state.active,
                            &mut *runner.ctx,
                            current_pattern,
                            Ok(evaluated),
                        );
                    }
                    Err(error) => {
                        break finish_ordinary_active(
                            &mut runner.state.active,
                            &mut *runner.ctx,
                            current_pattern,
                            Err(error),
                        );
                    }
                    Ok(crate::shapes::ShapeStart::Native(physical)) => {
                        runner
                            .ctx
                            .note_cursor_buffer(CursorBufferReason::PhysicalPlan);
                        let boundary = runner
                            .state
                            .active
                            .as_mut()
                            .expect("armed native shape boundary");
                        boundary.physical = Some(physical);
                        boundary.physical_delivery = std::mem::take(&mut boundary.delivery);
                        boundary
                            .physical
                            .as_mut()
                            .expect("owned native shape scope")
                            .install(runner.ctx);
                    }
                    Ok(crate::shapes::ShapeStart::Declined) => {}
                }
                if !literal
                    && !special_operand
                    && matches!(
                        current_pattern,
                        GraphPattern::Bgp { .. } | GraphPattern::Values { .. }
                    )
                    && runner.state.active.as_ref().is_some_and(|boundary| {
                        !boundary.awaiting_delivery() && boundary.physical.is_none()
                    })
                    && let Some(result) = runner
                        .state
                        .try_order_leaf(current_pattern, runner.ctx)
                        .transpose()
                {
                    break finish_ordinary_active(
                        &mut runner.state.active,
                        runner.ctx,
                        current_pattern,
                        result,
                    );
                }
                if matches!(current_pattern, GraphPattern::Group { .. })
                    && !literal
                    && !special_operand
                    && runner
                        .ctx
                        .plan
                        .as_ref()
                        .is_some_and(|plan| plan.shape().is_root_count_group(current_pattern))
                    && crate::join_plan::DisjointBgp::allows(
                        runner.ctx.property_functions,
                        runner.ctx.shapes,
                        runner.ctx.evidence_input.is_some(),
                    )
                {
                    match evaluate_factorized_count(current_pattern, runner.ctx) {
                        Ok(None) => {}
                        Ok(Some(evaluated)) => {
                            break finish_ordinary_active(
                                &mut runner.state.active,
                                runner.ctx,
                                current_pattern,
                                Ok(evaluated),
                            );
                        }
                        Err(error) => {
                            break finish_ordinary_active(
                                &mut runner.state.active,
                                runner.ctx,
                                current_pattern,
                                Err(error),
                            );
                        }
                    }
                }
                if let GraphPattern::Join { .. } = current_pattern
                    && runner.ctx.positive_region(current_pattern).unwrap_or(false)
                {
                    let plan = match crate::bgp::PositivePlan::build_admitted(
                        runner.ctx.estimates(),
                        runner.ctx.dataset,
                        &runner.ctx.active_dataset,
                        runner.ctx.active_graph,
                        current_pattern,
                        runner.ctx.bgp_order_cache,
                        &runner.ctx.workspace,
                    ) {
                        Ok(plan) => plan,
                        Err(error) => {
                            break finish_ordinary_active(
                                &mut runner.state.active,
                                runner.ctx,
                                current_pattern,
                                Err(error),
                            );
                        }
                    };
                    if let Some(plan) = plan {
                        if runner.ctx.bgp_cursor_sources.is_some()
                            && runner.state.active.as_ref().is_some_and(|boundary| {
                                boundary.awaiting_delivery() && boundary.physical.is_none()
                            })
                            && runner.state.delivery_is_consumed(
                                runner
                                    .state
                                    .active
                                    .as_ref()
                                    .expect("positive boundary")
                                    .delivery,
                                runner.ctx,
                            )?
                        {
                            let state = positive_cursor::PositiveExecution::new(
                                current.clone(),
                                plan,
                                &runner.ctx.growth,
                            )?;
                            return runner.state.start_positive(
                                current.clone(),
                                state,
                                None,
                                runner.ctx,
                            );
                        }
                        let evaluated =
                            eval_positive_body(current_pattern, None, &plan, true, runner.ctx)
                                .and_then(|evaluated| {
                                    Ok(match evaluated {
                                        Evaluated::Complete(rows) => {
                                            Evaluated::Complete(rows.reorder_like_admitted(
                                                plan.root_schema(),
                                                &runner.ctx.growth,
                                            )?)
                                        }
                                        Evaluated::Truncated(truncated) => {
                                            let (rows, certificate) = truncated.split();
                                            Evaluated::Truncated(Truncation::new(
                                                rows.reorder_like_admitted(
                                                    plan.root_schema(),
                                                    &runner.ctx.growth,
                                                )?,
                                                certificate,
                                            ))
                                        }
                                    })
                                });
                        break finish_ordinary_active(
                            &mut runner.state.active,
                            runner.ctx,
                            current_pattern,
                            evaluated,
                        );
                    }
                }
                match runner.state.begin_stream(&current, runner.ctx) {
                    Ok(Some(StreamStart::Descend(next))) => {
                        current = next;
                        continue;
                    }
                    Ok(Some(StreamStart::Complete(done))) => {
                        break finish_ordinary_active(
                            &mut runner.state.active,
                            runner.ctx,
                            current_pattern,
                            Ok(done),
                        );
                    }
                    Ok(None) => {}
                    Err(error) => {
                        break finish_ordinary_active(
                            &mut runner.state.active,
                            runner.ctx,
                            current_pattern,
                            Err(error),
                        );
                    }
                }
                if matches!(
                    current_pattern,
                    GraphPattern::Values { .. } | GraphPattern::Path { .. }
                ) && runner.ctx.bgp_cursor_sources.is_some()
                    && runner.state.active.as_ref().is_some_and(|boundary| {
                        boundary.awaiting_delivery() && boundary.physical.is_none()
                    })
                    && runner.state.delivery_is_consumed(
                        runner
                            .state
                            .active
                            .as_ref()
                            .expect("leaf source boundary")
                            .delivery,
                        runner.ctx,
                    )?
                {
                    let state =
                        positive_cursor::PositiveExecution::leaf(current.clone(), runner.ctx)?;
                    return runner
                        .state
                        .start_positive(current.clone(), state, None, runner.ctx);
                }
                if let GraphPattern::Bgp { patterns } = current_pattern
                    && runner.ctx.bgp_cursor_sources.is_some()
                    && runner.state.active.as_ref().is_some_and(|boundary| {
                        boundary.awaiting_delivery() && boundary.physical.is_none()
                    })
                    && runner.state.delivery_is_consumed(
                        runner.state.active.as_ref().expect("BGP boundary").delivery,
                        runner.ctx,
                    )?
                {
                    match crate::bgp::start_bgp_cursor(patterns, None, None, runner.ctx)? {
                        crate::bgp::BgpStart::Complete(rows) => {
                            break finish_ordinary_active(
                                &mut runner.state.active,
                                runner.ctx,
                                current_pattern,
                                Ok(Evaluated::Complete(rows)),
                            );
                        }
                        crate::bgp::BgpStart::Cursor(state) => {
                            if runner.state.first.is_some() {
                                runner.state.pending.reserve_next()?;
                            }
                            let (state, allocation) = crate::workspace::box_native(
                                state,
                                &runner.ctx.growth,
                                "retained BGP source",
                            )?;
                            runner.state.push_parent(
                                current.clone(),
                                OrdinaryAfter::Bgp {
                                    state,
                                    _allocation: allocation,
                                },
                            );
                            runner.state.active = Some(NodeBoundary::delivery_overlay(None));
                            return runner.state.advance_delivery(
                                DeliveryEvent::BgpNext { stopped: false },
                                runner.ctx,
                            );
                        }
                    }
                }
                if let GraphPattern::Graph { name, inner } = current_pattern {
                    let scheduled: Result<OrdinaryAdvance<'a, 'd, D>, EvalError> =
                        (|| match crate::modifier::begin_graph_child(
                            current_pattern,
                            name,
                            inner,
                            runner.ctx,
                        )? {
                            crate::modifier::GraphStart::Complete(done) => {
                                Ok(OrdinaryAdvance::Complete(done))
                            }
                            crate::modifier::GraphStart::Sequence(mut state) => {
                                if let Some(graph) = state.next_graph(runner.ctx) {
                                    let next = runner.state.reserve_child(&current, inner)?;
                                    let (state, allocation) = crate::workspace::box_native(
                                        state,
                                        &runner.ctx.growth,
                                        "suspended GRAPH loop",
                                    )?;
                                    runner.ctx.active_graph = graph;
                                    runner.state.push_parent(
                                        current.clone(),
                                        OrdinaryAfter::Graph {
                                            state,
                                            _allocation: allocation,
                                        },
                                    );
                                    Ok(OrdinaryAdvance::Descend(next))
                                } else {
                                    state
                                        .finish(current_pattern, inner, runner.ctx)
                                        .map(OrdinaryAdvance::Complete)
                                }
                            }
                        })();
                    match scheduled {
                        Ok(OrdinaryAdvance::Descend(next)) => {
                            current = next;
                            continue;
                        }
                        other => {
                            break finish_ordinary_active(
                                &mut runner.state.active,
                                runner.ctx,
                                current_pattern,
                                other.and_then(|step| match step {
                                    OrdinaryAdvance::Complete(done) => Ok(done),
                                    _ => Err(EvalError::internal(
                                        "GRAPH scheduling returned another continuation",
                                    )),
                                }),
                            );
                        }
                    }
                }
                if let GraphPattern::Filter { expr, inner } = current_pattern
                    && matches!(inner.as_ref(), GraphPattern::Bgp { .. })
                {
                    let ranges = crate::expr::annotation_range_constraint(expr, &runner.ctx.growth);
                    let evaluated = match ranges {
                        Ok(Some(ranges)) => Some(crate::expr::eval_filter_range(
                            current_pattern,
                            expr,
                            inner,
                            Some(ranges),
                            runner.ctx,
                        )),
                        Ok(None) => None,
                        Err(error) => Some(Err(error)),
                    };
                    if let Some(evaluated) = evaluated {
                        break finish_ordinary_active(
                            &mut runner.state.active,
                            &mut *runner.ctx,
                            current_pattern,
                            evaluated,
                        );
                    }
                }
                let after = match current_pattern {
                    GraphPattern::Join { left, right } => {
                        let lift = crate::governor::lift::Lift::at_admitted(
                            current_pattern,
                            &runner.ctx.growth,
                        )?
                        .detach();
                        // Values Insertion wraps a copied BGP in a join with one
                        // fully bound row. Drive the same join from that row rather
                        // than scanning the unrestricted BGP for each outer binding.
                        // Only an admitted filtered EXISTS witness owns this
                        // order-insensitive copy. LATERAL keeps its original order.
                        let inserted_seed = runner.ctx.active_bound_filter_witness()
                            && matches!(left.as_ref(), GraphPattern::Bgp { .. })
                            && matches!(
                                right.as_ref(),
                                GraphPattern::Values { variables, bindings }
                                    if !variables.is_empty()
                                        && matches!(bindings.as_slice(), [row]
                                            if row.len() == variables.len()
                                                && row.iter().all(Option::is_some))
                            );
                        let reverse = if inserted_seed
                            || crate::path::binds_left_path(left, right, runner.ctx)
                            || crate::path::fixed_end_path(left, right, runner.ctx)?.is_some()
                        {
                            Ok(true)
                        } else {
                            crate::service_endpoints::binds_left_endpoints(left, right, runner.ctx)
                        };
                        reverse.map(|reverse| {
                            Some(OrdinaryAfter::BinaryFirst {
                                kind: OrdinaryBinary::Join,
                                first: usize::from(reverse),
                                lift,
                            })
                        })
                    }
                    GraphPattern::Minus { .. } => crate::governor::lift::Lift::at_admitted(
                        current_pattern,
                        &runner.ctx.growth,
                    )
                    .map(|lift| {
                        Some(OrdinaryAfter::BinaryFirst {
                            kind: OrdinaryBinary::Minus,
                            first: 0,
                            lift: lift.detach(),
                        })
                    }),
                    GraphPattern::Union { arms } if !arms.is_empty() => {
                        crate::governor::lift::Lift::at_admitted(
                            current_pattern,
                            &runner.ctx.growth,
                        )
                        .map(|lift| {
                            Some(OrdinaryAfter::Union {
                                blocks: crate::AdmittedVec::new(&runner.ctx.growth),
                                ordinal: 0,
                                lift: lift.detach(),
                            })
                        })
                    }
                    GraphPattern::Distinct { .. } | GraphPattern::Reduced { .. } => {
                        crate::governor::lift::Lift::at_admitted(
                            current_pattern,
                            &runner.ctx.growth,
                        )
                        .map(|lift| {
                            Some(OrdinaryAfter::Dedup {
                                lift: lift.detach(),
                                adjacent: runner
                                    .state
                                    .special_application_policy(current_pattern)
                                    .is_some_and(|policy| policy.reduced_adjacent),
                            })
                        })
                    }
                    GraphPattern::LeftJoin { .. } => Ok(Some(OrdinaryAfter::OptionalLeft)),
                    GraphPattern::Project { .. } | GraphPattern::ProjectStar { .. } => {
                        crate::governor::lift::Lift::at_admitted(
                            current_pattern,
                            &runner.ctx.growth,
                        )
                        .map(|lift| {
                            Some(OrdinaryAfter::Project {
                                lift: lift.detach(),
                                endpoint_depth: runner.ctx.endpoint_frames.len(),
                            })
                        })
                    }
                    GraphPattern::Group {
                        variables,
                        aggregates,
                        ..
                    } => {
                        let out_schema = crate::modifier::group_output_schema(
                            variables, aggregates, runner.ctx,
                        )?;
                        crate::governor::lift::Lift::at_admitted(
                            current_pattern,
                            &runner.ctx.growth,
                        )
                        .map(|lift| {
                            Some(OrdinaryAfter::Group {
                                out_schema,
                                lift: lift.detach(),
                            })
                        })
                    }
                    GraphPattern::OrderBy { .. } => crate::governor::lift::Lift::at_admitted(
                        current_pattern,
                        &runner.ctx.growth,
                    )
                    .map(|lift| {
                        Some(OrdinaryAfter::Order {
                            selected: false,
                            lift: lift.detach(),
                        })
                    }),
                    GraphPattern::Unfold { .. } => crate::governor::lift::Lift::at_admitted(
                        current_pattern,
                        &runner.ctx.growth,
                    )
                    .map(|lift| {
                        Some(OrdinaryAfter::Unfold {
                            lift: lift.detach(),
                        })
                    }),
                    GraphPattern::Extend { .. } => crate::governor::lift::Lift::at_admitted(
                        current_pattern,
                        &runner.ctx.growth,
                    )
                    .map(|lift| {
                        Some(OrdinaryAfter::Extend {
                            lift: lift.detach(),
                        })
                    }),
                    GraphPattern::Filter { .. } => crate::governor::lift::Lift::at_admitted(
                        current_pattern,
                        &runner.ctx.growth,
                    )
                    .map(|lift| {
                        Some(OrdinaryAfter::Filter {
                            lift: lift.detach(),
                        })
                    }),
                    GraphPattern::Slice { start, length, .. } => {
                        crate::governor::lift::Lift::at_admitted(
                            current_pattern,
                            &runner.ctx.growth,
                        )
                        .map(|lift| {
                            Some(OrdinaryAfter::Slice {
                                start: *start,
                                length: *length,
                                lift: lift.detach(),
                            })
                        })
                    }
                    GraphPattern::Apply { right, policy, .. } if !policy.dataset_required => {
                        if policy.reduced_adjacent
                            && !matches!(right.as_ref(), GraphPattern::Reduced { .. })
                        {
                            return Err(EvalError::config(
                                "adjacent reduction requires a Reduced operand",
                            ));
                        }
                        if policy.group_domain.is_some()
                            && !matches!(right.as_ref(), GraphPattern::Group { .. })
                        {
                            return Err(EvalError::config(
                                "group mapping domain requires a Group operand",
                            ));
                        }
                        crate::governor::lift::Lift::at_admitted(
                            current_pattern,
                            &runner.ctx.growth,
                        )
                        .map(|lift| {
                            Some(
                                if policy.reduced_adjacent || policy.group_domain.is_some() {
                                    OrdinaryAfter::ApplicationSpecialLeft {
                                        lift: lift.detach(),
                                    }
                                } else {
                                    OrdinaryAfter::ApplicationLeft {
                                        lift: lift.detach(),
                                    }
                                },
                            )
                        })
                    }
                    GraphPattern::Lateral { .. } => crate::governor::lift::Lift::at_admitted(
                        current_pattern,
                        &runner.ctx.growth,
                    )
                    .map(|lift| {
                        Some(OrdinaryAfter::LateralLeft {
                            lift: lift.detach(),
                        })
                    }),
                    _ => Ok(None),
                };
                let after = match after {
                    Ok(after) => after,
                    Err(error) => {
                        break finish_ordinary_active(
                            &mut runner.state.active,
                            &mut *runner.ctx,
                            current_pattern,
                            Err(error),
                        );
                    }
                };
                if let Some(after) = after {
                    let next = match (current_pattern, &after) {
                        (
                            GraphPattern::Join { left, right }
                            | GraphPattern::Minus { left, right },
                            OrdinaryAfter::BinaryFirst { first, .. },
                        ) => {
                            if *first == 0 {
                                left.as_ref()
                            } else {
                                right.as_ref()
                            }
                        }
                        (GraphPattern::Union { arms }, _) => &arms[0],
                        (
                            GraphPattern::Filter { inner, .. }
                            | GraphPattern::Slice { inner, .. }
                            | GraphPattern::Extend { inner, .. }
                            | GraphPattern::Unfold { inner, .. }
                            | GraphPattern::Group { inner, .. }
                            | GraphPattern::OrderBy { inner, .. }
                            | GraphPattern::Project { inner, .. }
                            | GraphPattern::ProjectStar { inner, .. }
                            | GraphPattern::Distinct { inner }
                            | GraphPattern::Reduced { inner },
                            _,
                        ) => inner.as_ref(),
                        (
                            GraphPattern::Lateral { left, .. }
                            | GraphPattern::LeftJoin { left, .. }
                            | GraphPattern::Apply { left, .. },
                            _,
                        ) => left.as_ref(),
                        _ => unreachable!("only admitted graph-child frames suspend here"),
                    };
                    let next = match current.child(next) {
                        Ok(next) => next,
                        Err(error) => {
                            break finish_ordinary_active(
                                &mut runner.state.active,
                                runner.ctx,
                                current_pattern,
                                Err(error),
                            );
                        }
                    };
                    if runner.state.first.is_some()
                        && let Err(error) = runner.state.pending.reserve_next()
                    {
                        break finish_ordinary_active(
                            &mut runner.state.active,
                            runner.ctx,
                            current_pattern,
                            Err(error),
                        );
                    }
                    // Install scoped endpoint hiding only after every fallible frame/cursor
                    // preparation. No refused allocation can strand an unowned scope.
                    if matches!(after, OrdinaryAfter::Project { .. }) {
                        let variables = match current_pattern {
                            GraphPattern::Project { variables, .. } => {
                                purrdf_sparql_algebra::ProjectionNames::Explicit(variables)
                            }
                            GraphPattern::ProjectStar { variables, .. } => {
                                purrdf_sparql_algebra::ProjectionNames::Star(variables)
                            }
                            _ => unreachable!("projection frame has its original node"),
                        };
                        if let Err(error) =
                            crate::service_endpoints::enter_projected(variables, runner.ctx)
                        {
                            break finish_ordinary_active(
                                &mut runner.state.active,
                                runner.ctx,
                                current_pattern,
                                Err(error),
                            );
                        }
                    }
                    let frame = OrdinaryFrame {
                        position: current.clone(),
                        boundary: runner.state.active.take().expect("entered parent"),
                        after,
                    };
                    if runner.state.first.is_none() {
                        runner.state.first = Some(frame);
                    } else {
                        runner.state.pending.push_reserved(frame);
                    }
                    current = next;
                } else {
                    let evaluated = if !literal
                        && !special_operand
                        && matches!(current_pattern, GraphPattern::Bgp { .. })
                    {
                        let parent = runner
                            .state
                            .pending
                            .last()
                            .or(runner.state.first.as_ref())
                            .filter(|frame| matches!(frame.after, OrdinaryAfter::Group { .. }))
                            .map(|frame| frame.position.pattern());
                        dispatch_ordinary_leaf(current_pattern, parent, runner.ctx)
                    } else {
                        dispatch_node(current_pattern, runner.ctx)
                    };
                    break finish_ordinary_active(
                        &mut runner.state.active,
                        &mut *runner.ctx,
                        current_pattern,
                        evaluated,
                    );
                }
            }
        };
        Ok(DeliveryAdvance::Complete(current, completed))
    }

    let mut runner = OrdinaryRunner { state, ctx };
    let mut ready = None;
    let mut literal_root = false;
    let mut current = match entry {
        OrdinaryEntry::Pattern(position) => position,
        OrdinaryEntry::Literal(position) => {
            literal_root = true;
            position
        }
        OrdinaryEntry::Delivery(event) => {
            match runner.state.advance_delivery(event, runner.ctx)? {
                DeliveryAdvance::Complete(position, evaluated) => {
                    ready = Some(evaluated);
                    position
                }
                DeliveryAdvance::Function(invocation) => return Ok(runner.suspend(invocation)),
                DeliveryAdvance::Descend(next) => next,
                DeliveryAdvance::Yield { rows, resume } => {
                    return Ok(runner.yield_rows(rows, resume));
                }
            }
        }
        OrdinaryEntry::Function((value, record)) => {
            let frame = runner
                .state
                .pop()
                .ok_or_else(|| EvalError::internal("function caller is absent"))?;
            let OrdinaryFrame {
                position,
                boundary,
                after,
            } = frame;
            runner.state.active = Some(boundary);
            let OrdinaryAfter::Function { mut state, .. } = after else {
                return Err(EvalError::internal(
                    "function returned to another continuation",
                ));
            };
            let node = position.pattern();
            let advanced = (|| {
                let value = value
                    .map(|value| crate::expr::intern(runner.ctx, value))
                    .transpose()?
                    .flatten();
                state.sequence.resume(value, record, runner.ctx)?;
                runner
                    .state
                    .advance_expression(position.clone(), node, state.sequence, runner.ctx)
            })();
            match advanced {
                Ok(OrdinaryAdvance::Consumed(stopped)) => {
                    match runner
                        .state
                        .advance_delivery(DeliveryEvent::Consumed { stopped }, runner.ctx)?
                    {
                        DeliveryAdvance::Complete(position, evaluated) => {
                            ready = Some(evaluated);
                            position
                        }
                        DeliveryAdvance::Function(invocation) => {
                            return Ok(runner.suspend(invocation));
                        }
                        DeliveryAdvance::Descend(next) => next,
                        DeliveryAdvance::Yield { rows, resume } => {
                            return Ok(runner.yield_rows(rows, resume));
                        }
                    }
                }
                Ok(OrdinaryAdvance::Descend(next)) => next,
                Ok(OrdinaryAdvance::Function(invocation)) => return Ok(runner.suspend(invocation)),
                other => {
                    ready = Some(finish_ordinary_active(
                        &mut runner.state.active,
                        runner.ctx,
                        node,
                        other.and_then(|done| match done {
                            OrdinaryAdvance::Complete(done) => Ok(done),
                            _ => Err(EvalError::internal(
                                "missing returned expression completion",
                            )),
                        }),
                    ));
                    position
                }
            }
        }
    };
    'drive: loop {
        let mut completed = match descend(
            &mut runner,
            current,
            std::mem::take(&mut literal_root),
            ready.take(),
        )? {
            DeliveryAdvance::Complete(position, evaluated) => {
                current = position;
                evaluated
            }
            DeliveryAdvance::Descend(next) => {
                current = next;
                continue;
            }
            DeliveryAdvance::Function(invocation) => return Ok(runner.suspend(invocation)),
            DeliveryAdvance::Yield { rows, resume } => return Ok(runner.yield_rows(rows, resume)),
        };
        loop {
            macro_rules! delivery_event {
                ($event:expr) => {
                    match runner.state.advance_delivery($event, runner.ctx)? {
                        DeliveryAdvance::Complete(position, evaluated) => {
                            current = position;
                            completed = evaluated;
                            continue;
                        }
                        DeliveryAdvance::Function(invocation) => {
                            return Ok(runner.suspend(invocation))
                        }
                        DeliveryAdvance::Descend(next) => {
                            current = next;
                            continue 'drive;
                        }
                        DeliveryAdvance::Yield { rows, resume } => {
                            return Ok(runner.yield_rows(rows, resume))
                        }
                    }
                };
            }
            if runner
                .state
                .active
                .as_ref()
                .is_some_and(NodeBoundary::awaiting_delivery)
            {
                delivery_event!(DeliveryEvent::Original {
                    position: current.clone(),
                    evaluated: completed?,
                    stopped: false
                });
            }
            if runner
                .state
                .pending
                .last()
                .or(runner.state.first.as_ref())
                .is_some_and(|frame| matches!(frame.after, OrdinaryAfter::Delivery { .. }))
            {
                delivery_event!(DeliveryEvent::Transformed(completed));
            }
            let Some(frame) = runner.state.pop() else {
                break;
            };
            let OrdinaryFrame {
                position,
                boundary,
                after,
            } = frame;
            current = position.clone();
            if let OrdinaryAfter::ApplicationBody { mut state, .. } = after {
                runner.state.active = Some(boundary);
                let node = position.pattern();
                let evaluated = state
                    .child
                    .take()
                    .expect("entered application body")
                    .finish(completed, runner.ctx);
                state.leave_selection(runner.ctx);
                let event = (|| {
                    let GraphPattern::Apply { policy, .. } = node else {
                        return Err(EvalError::internal("application body lost its policy"));
                    };
                    let consumer = runner.state.stream_mut(state.target)?;
                    let StreamKind::Application(application) = &mut consumer.kind else {
                        return Err(EvalError::internal("application body target changed"));
                    };
                    let row = application.row.take().ok_or_else(|| {
                        EvalError::internal("application body lost its current driver")
                    })?;
                    match row.finish(policy, evaluated?, application.child_rows, runner.ctx)? {
                        crate::binop::ApplicationRowResult::Retry(row) => {
                            application.row = Some(row);
                            Ok(DeliveryEvent::ApplicationNext {
                                target: state.target,
                                advance: false,
                            })
                        }
                        crate::binop::ApplicationRowResult::Complete {
                            evaluated: Evaluated::Complete(rows),
                            padding,
                        } => {
                            if padding && !consumer.stopped {
                                Ok(DeliveryEvent::Offer {
                                    position: position.clone(),
                                    target: DeliveryTarget::ApplicationRight(state.target),
                                    block: rows,
                                    resume: DeliveryResume::ApplicationContinue(state.target),
                                })
                            } else {
                                Ok(DeliveryEvent::ApplicationNext {
                                    target: state.target,
                                    advance: true,
                                })
                            }
                        }
                        crate::binop::ApplicationRowResult::Complete {
                            evaluated: truncated @ Evaluated::Truncated(_),
                            ..
                        } => {
                            consumer.blocks.truncate(application.first_block);
                            let mut lift = consumer
                                .lift
                                .take()
                                .expect("application delivery lift")
                                .attach(node);
                            drop(lift.absorb(1, truncated));
                            consumer.lift = Some(lift.detach());
                            consumer.stopped = true;
                            Ok(DeliveryEvent::ApplicationNext {
                                target: state.target,
                                advance: true,
                            })
                        }
                    }
                })();
                if let Some(active) = &mut runner.state.active {
                    active.abort(runner.ctx);
                }
                runner.state.active = Some(NodeBoundary::delivery_overlay(None));
                delivery_event!(match event {
                    Ok(event) => event,
                    Err(error) => DeliveryEvent::Transformed(Err(error)),
                });
            }
            if let OrdinaryAfter::Stream {
                state,
                _allocation: allocation,
            } = after
            {
                runner.state.active = Some(boundary);
                let node = position.pattern();
                if matches!(state.kind, StreamKind::Graph(_)) {
                    let mut pending = ResidentPending {
                        child: Some(state),
                        ctx: runner.ctx,
                    };
                    let result: Result<Option<Evaluated<D::Id>>, EvalError> = (|| {
                        let state = pending.child.as_mut().expect("armed streamed graph");
                        let StreamKind::Graph(sequence) = &mut state.kind else {
                            unreachable!("streamed graph retains its owner");
                        };
                        pending.ctx.active_graph = sequence.saved_graph();
                        let GraphPattern::Graph { inner, .. } = node else {
                            return Err(EvalError::internal("streamed GRAPH lost its node"));
                        };
                        sequence.absorb(node, completed?, pending.ctx)?;
                        if !state.stopped
                            && let Some(graph) = sequence.next_delivered_graph(pending.ctx)
                        {
                            let next = runner.state.reserve_child(&position, inner)?;
                            let token = if runner.state.first.is_some() {
                                runner.state.pending.len() + 1
                            } else {
                                0
                            };
                            let state = pending
                                .child
                                .take()
                                .expect("published streamed GRAPH owner");
                            pending.ctx.active_graph = graph;
                            runner.state.push_parent(
                                position.clone(),
                                OrdinaryAfter::Stream {
                                    state,
                                    _allocation: allocation,
                                },
                            );
                            runner.state.next_delivery = DeliveryTarget::Parent(token);
                            current = next;
                            return Ok(None);
                        }
                        let state = pending
                            .child
                            .take()
                            .expect("completed streamed GRAPH owner");
                        if state.consumed {
                            runner
                                .state
                                .active
                                .as_mut()
                                .expect("streamed GRAPH boundary")
                                .streamed_output = Some(state.output_count);
                        }
                        let StreamKind::Graph(sequence) = state.kind else {
                            unreachable!("completed graph retains its owner");
                        };
                        sequence.finish(node, inner, pending.ctx).map(Some)
                    })(
                    );
                    drop(pending);
                    if matches!(result, Ok(None)) {
                        continue 'drive;
                    }
                    completed = finish_ordinary_active(
                        &mut runner.state.active,
                        runner.ctx,
                        node,
                        result.and_then(|value| {
                            value.ok_or_else(|| {
                                EvalError::internal("missing streamed GRAPH completion")
                            })
                        }),
                    );
                    continue;
                }
                if let StreamKind::Group { .. } = state.kind {
                    let mut state = state;
                    let GraphPattern::Group { aggregates, .. } = node else {
                        return Err(EvalError::internal(
                            "contextual GROUP continuation lost its node",
                        ));
                    };
                    let StreamKind::Group {
                        sequence,
                        bucket_pending,
                    } = &mut state.kind
                    else {
                        unreachable!("retained contextual GROUP");
                    };
                    if *bucket_pending {
                        let mut lift = state
                            .lift
                            .take()
                            .expect("bucketed contextual GROUP child lift")
                            .attach(node);
                        let Some(input) = lift.absorb(0, completed?) else {
                            let schema = sequence
                                .as_ref()
                                .expect("refused contextual GROUP owner")
                                .output_schema();
                            completed = finish_ordinary_active(
                                &mut runner.state.active,
                                runner.ctx,
                                node,
                                Ok(lift.finish(SolutionSeq::empty(schema))),
                            );
                            continue;
                        };
                        let domain = runner
                            .state
                            .special_application_policy(node)
                            .and_then(|policy| policy.group_domain.as_deref())
                            .ok_or_else(|| {
                                EvalError::internal("bucketed contextual GROUP lost its domain")
                            })?;
                        let input = sequence
                            .as_mut()
                            .expect("contextual GROUP owner")
                            .prepare_bucket(input, lift, domain, runner.ctx)?;
                        *bucket_pending = false;
                        let token = if runner.state.first.is_some() {
                            runner.state.pending.len() + 1
                        } else {
                            0
                        };
                        if runner.state.first.is_some() {
                            runner.state.pending.reserve_next()?;
                        }
                        runner.state.push_parent(
                            position.clone(),
                            OrdinaryAfter::Stream {
                                state,
                                _allocation: allocation,
                            },
                        );
                        runner.state.active = Some(NodeBoundary::delivery_overlay(None));
                        delivery_event!(DeliveryEvent::Offer {
                            position: position.clone(),
                            target: DeliveryTarget::Parent(token),
                            block: input.clone(),
                            resume: DeliveryResume::Node(Evaluated::Complete(input))
                        });
                    }
                    runner
                        .state
                        .active
                        .as_mut()
                        .expect("contextual GROUP boundary")
                        .delivery = state.target;
                    let done = match sequence.take() {
                        Some(sequence) => sequence.finish(node, aggregates, completed?, runner.ctx),
                        // A refusal in the row loop released the partial groups with the
                        // sequence. They bound nothing, so the group gives no rows.
                        None => match runner.ctx.stop_check() {
                            Some(tripped) => {
                                drop(completed?);
                                syntactic_schema_admitted(node, &runner.ctx.growth).map(|schema| {
                                    Evaluated::Truncated(Truncation::barred_at(
                                        node, tripped, schema,
                                    ))
                                })
                            }
                            None => Err(EvalError::internal(
                                "contextual GROUP lost its sequence without a trip",
                            )),
                        },
                    };
                    completed =
                        finish_ordinary_active(&mut runner.state.active, runner.ctx, node, done);
                    continue;
                }
                let mut pending = ResidentPending {
                    child: Some(state),
                    ctx: runner.ctx,
                };
                let result: Result<Option<Evaluated<D::Id>>, EvalError> = (|| {
                    let state = pending.child.as_mut().expect("armed streamed parent");
                    // Failed delivery aborts without acknowledging a block. Keep
                    // its original refusal before checking successful completion.
                    let mut child = completed?;
                    if state.busy {
                        return Err(EvalError::internal(
                            "stream producer ended before acknowledgement",
                        ));
                    }
                    let mut lift = state.lift.take().expect("stream lift").attach(node);
                    let ordinal = match state.kind {
                        StreamKind::Union { ordinal, .. } => ordinal,
                        StreamKind::BinaryRight { .. } => 1,
                        _ => 0,
                    };
                    if state.consumed
                        && matches!(state.kind, StreamKind::Union { .. })
                        && let Evaluated::Truncated(truncation) = &child
                        && truncation.bound() == crate::governor::soundness::SpineClass::Possible
                    {
                        // Upper-only rows cannot be offered to a consumer as committed
                        // answers. They also cannot certify an upper bound after delivery
                        // has withheld them.
                        child = Evaluated::Truncated(Truncation::barred_at(
                            node,
                            truncation.tripped(),
                            truncation.rows().schema.clone(),
                        ));
                    }
                    // No arm starts after a truncated one, so the rows that the union passed
                    // on are its first rows where those of the truncated arm are.
                    let committed_prefix = state.consumed
                        && matches!(state.kind, StreamKind::Union { .. })
                        && matches!(
                            &child,
                            Evaluated::Truncated(truncation) if truncation.is_positional_prefix()
                        );
                    let Some(rows) = lift.absorb(ordinal, child) else {
                        if matches!(state.kind, StreamKind::Union { .. }) {
                            if state.consumed && state.output_count != 0 {
                                let schema = syntactic_schema_admitted(node, &pending.ctx.growth)?;
                                return Ok(Some(lift.committed_prefix(SolutionSeq::empty(schema))));
                            }
                            if state.blocks.iter().any(|arm| !arm.rows.is_empty()) {
                                let blocks = std::mem::replace(
                                    &mut state.blocks,
                                    crate::AdmittedVec::new(&pending.ctx.growth),
                                );
                                return crate::binop::concat_union(
                                    blocks,
                                    pending.ctx,
                                    lift,
                                    crate::binop::UnionTail::Withheld,
                                )
                                .map(Some);
                            }
                        }
                        return Ok(Some(lift.withheld()));
                    };
                    if state.consumed {
                        runner
                            .state
                            .active
                            .as_mut()
                            .expect("streamed parent boundary")
                            .streamed_output = Some(state.output_count);
                    }
                    match &mut state.kind {
                        StreamKind::Slice { schema, rows, .. } => {
                            let GraphPattern::Slice { inner, .. } = node else {
                                return Err(EvalError::internal("streamed slice lost its node"));
                            };
                            let schema = match schema.take() {
                                Some(schema) => schema,
                                None => syntactic_schema_admitted(inner, &pending.ctx.growth)?,
                            };
                            let rows = std::mem::replace(
                                rows,
                                crate::solution::RowsBuilder::new(&pending.ctx.growth),
                            )
                            .finish()?;
                            return Ok(Some(lift.finish(SolutionSeq { schema, rows })));
                        }
                        StreamKind::BinaryRight { minus } if !lift.is_truncated() => {
                            pending
                                .ctx
                                .note_cursor_buffer(CursorBufferReason::ProbeRelation);
                            let minus = *minus;
                            let (GraphPattern::Join { left, .. }
                            | GraphPattern::Minus { left, .. }) = node
                            else {
                                return Err(EvalError::internal(
                                    "streamed binary parent lost its node",
                                ));
                            };
                            if let GraphPattern::Join { left, right } = node
                                && let Some(path) =
                                    crate::path::fixed_end_path(left, right, pending.ctx)?
                                && crate::path::seeds_patterns(rows.len(), &path, pending.ctx)?
                            {
                                let output = syntactic_schema_admitted(left, &pending.ctx.growth)?
                                    .union_admitted(&rows.schema, &pending.ctx.growth)?;
                                return crate::binop::finish_seeded_join(
                                    lift,
                                    rows,
                                    path.block,
                                    0,
                                    Some(&output),
                                    pending.ctx,
                                )
                                .map(Some);
                            }
                            let next = runner.state.reserve_child(&position, left)?;
                            state.kind = StreamKind::BinaryLeft { right: rows, minus };
                            state.lift = Some(lift.detach());
                            let token = if runner.state.first.is_some() {
                                runner.state.pending.len() + 1
                            } else {
                                0
                            };
                            let state = pending
                                .child
                                .take()
                                .expect("published streamed binary parent");
                            runner.state.push_parent(
                                position.clone(),
                                OrdinaryAfter::Stream {
                                    state,
                                    _allocation: allocation,
                                },
                            );
                            runner.state.next_delivery = DeliveryTarget::Parent(token);
                            current = next;
                            return Ok(None);
                        }
                        StreamKind::BinaryRight { .. } => {
                            return Ok(Some(lift.finish(SolutionSeq::empty(
                                syntactic_schema_admitted(node, &pending.ctx.growth)?,
                            ))));
                        }
                        StreamKind::Union { ordinal, .. } => {
                            if !state.consumed
                                && let Err(error) = state.blocks.push(rows)
                            {
                                let blocks = std::mem::replace(
                                    &mut state.blocks,
                                    crate::AdmittedVec::new(&pending.ctx.growth),
                                );
                                return crate::binop::recover_completed_union(
                                    blocks,
                                    pending.ctx,
                                    error,
                                )
                                .map(Some);
                            }
                            *ordinal += 1;
                            let GraphPattern::Union { arms } = node else {
                                return Err(EvalError::internal(
                                    "streamed union parent lost its node",
                                ));
                            };
                            if !state.stopped && !lift.is_truncated() && *ordinal < arms.len() {
                                let next =
                                    match runner.state.reserve_child(&position, &arms[*ordinal]) {
                                        Ok(next) => next,
                                        Err(error) => {
                                            if state.consumed
                                                && state.output_count != 0
                                                && matches!(error, EvalError::WorkspaceStopped)
                                                && let Some(tripped) = pending
                                                    .ctx
                                                    .governor_state()
                                                    .and_then(|state| state.record_live_denial())
                                            {
                                                let schema = syntactic_schema_admitted(
                                                    node,
                                                    &pending.ctx.growth,
                                                )?;
                                                return Ok(Some(Evaluated::Truncated(
                                                    Truncation::origin(
                                                        SolutionSeq::empty(schema),
                                                        tripped,
                                                    ),
                                                )));
                                            }
                                            let blocks = std::mem::replace(
                                                &mut state.blocks,
                                                crate::AdmittedVec::new(&pending.ctx.growth),
                                            );
                                            return crate::binop::recover_completed_union(
                                                blocks,
                                                pending.ctx,
                                                error,
                                            )
                                            .map(Some);
                                        }
                                    };
                                state.lift = Some(lift.detach());
                                let token = if runner.state.first.is_some() {
                                    runner.state.pending.len() + 1
                                } else {
                                    0
                                };
                                let state = pending
                                    .child
                                    .take()
                                    .expect("published streamed union parent");
                                runner.state.push_parent(
                                    position.clone(),
                                    OrdinaryAfter::Stream {
                                        state,
                                        _allocation: allocation,
                                    },
                                );
                                runner.state.next_delivery = DeliveryTarget::Parent(token);
                                current = next;
                                return Ok(None);
                            }
                        }
                        _ => {}
                    }
                    // A projection and a slice have no expression that a trip can cut. What
                    // their child lost is in its certificate, and the rows that they passed
                    // on stay certified.
                    let no_expression = match state.kind {
                        StreamKind::Union { .. } | StreamKind::Application(_) => true,
                        StreamKind::Project { .. } | StreamKind::Slice { .. } => state.consumed,
                        _ => false,
                    };
                    if !no_expression
                        && let Some(tripped) = pending.ctx.expression_barrier.observed()
                    {
                        return Ok(Some(Evaluated::Truncated(Truncation::barred_at(
                            node,
                            tripped,
                            syntactic_schema_admitted(node, &pending.ctx.growth)?,
                        ))));
                    }
                    let blocks = std::mem::replace(
                        &mut state.blocks,
                        crate::AdmittedVec::new(&pending.ctx.growth),
                    );
                    if state.consumed {
                        let empty = SolutionSeq::empty(syntactic_schema_admitted(
                            node,
                            &pending.ctx.growth,
                        )?);
                        Ok(Some(if committed_prefix {
                            lift.committed_prefix(empty)
                        } else {
                            lift.finish(empty)
                        }))
                    } else {
                        crate::binop::concat_union(
                            blocks,
                            pending.ctx,
                            lift,
                            crate::binop::UnionTail::Absorbed,
                        )
                        .map(Some)
                    }
                })();
                drop(pending);
                // Continued states retain their scopes in their published frame.
                if matches!(result, Ok(None)) {
                    continue 'drive;
                }
                completed = finish_ordinary_active(
                    &mut runner.state.active,
                    runner.ctx,
                    node,
                    result.and_then(|value| {
                        value.ok_or_else(|| EvalError::internal("missing streamed completion"))
                    }),
                );
                continue;
            }
            if let OrdinaryAfter::Exists {
                mut state,
                _allocation,
            } = after
            {
                runner.state.active = Some(boundary);
                // Retain the parent tree through child completion and any unwind.
                let answer = state
                    .child
                    .take()
                    .expect("one entered EXISTS child")
                    .finish(
                        completed,
                        state.sequence.suspended_row(),
                        state.sequence.schema(),
                        state.record.as_mut(),
                        runner.ctx,
                    );
                let pattern = position.pattern();
                let result = (|| {
                    let found = answer?;
                    state.sequence.resume(
                        Some(crate::expr::intern_boolean(runner.ctx, found)?),
                        state.record.take(),
                        runner.ctx,
                    )?;
                    runner.state.advance_expression(
                        position.clone(),
                        pattern,
                        state.sequence,
                        runner.ctx,
                    )
                })();
                match result {
                    Ok(OrdinaryAdvance::Consumed(stopped)) => {
                        delivery_event!(DeliveryEvent::Consumed { stopped });
                    }
                    Ok(OrdinaryAdvance::Function(invocation)) => {
                        return Ok(runner.suspend(invocation));
                    }
                    Ok(OrdinaryAdvance::Descend(next)) => {
                        current = next;
                        continue 'drive;
                    }
                    result => {
                        completed = finish_ordinary_active(
                            &mut runner.state.active,
                            &mut *runner.ctx,
                            pattern,
                            result.and_then(|done| match done {
                                OrdinaryAdvance::Complete(done) => Ok(done),
                                OrdinaryAdvance::Function(_)
                                | OrdinaryAdvance::Descend(_)
                                | OrdinaryAdvance::Consumed(_) => {
                                    Err(EvalError::internal("missing FILTER completion"))
                                }
                            }),
                        );
                        continue;
                    }
                }
            }
            if let OrdinaryAfter::CorrelatedRight {
                mut state,
                _allocation,
            } = after
            {
                runner.state.active = Some(boundary);
                let evaluated = state
                    .child
                    .take()
                    .expect("one entered LATERAL child")
                    .finish(completed, runner.ctx);
                let pattern = position.pattern();
                let result = (|| {
                    let (GraphPattern::Lateral { right, .. } | GraphPattern::Apply { right, .. }) =
                        pattern
                    else {
                        return Err(EvalError::internal("LATERAL parent lost its pattern"));
                    };
                    let sequence = state.sequence.take().expect("one LATERAL sequence");
                    let sequence = sequence.resume(pattern, evaluated?, runner.ctx)?;
                    runner.state.schedule_correlated(
                        position.clone(),
                        pattern,
                        right,
                        sequence,
                        runner.ctx,
                    )
                })();
                match result {
                    Ok(OrdinaryCorrelationSchedule::Descend(next)) => {
                        current = next;
                        continue 'drive;
                    }
                    result => {
                        completed = finish_ordinary_active(
                            &mut runner.state.active,
                            &mut *runner.ctx,
                            pattern,
                            result.and_then(|outcome| match outcome {
                                OrdinaryCorrelationSchedule::Complete(done) => Ok(done),
                                OrdinaryCorrelationSchedule::Descend(_) => {
                                    Err(EvalError::internal("missing LATERAL completion"))
                                }
                            }),
                        );
                        continue;
                    }
                }
            }
            if let OrdinaryAfter::Graph {
                mut state,
                _allocation: allocation,
            } = after
            {
                runner.state.active = Some(boundary);
                runner.ctx.active_graph = state.saved_graph();
                let pattern = position.pattern();
                let scheduled = (|| {
                    let GraphPattern::Graph { inner, .. } = pattern else {
                        return Err(EvalError::internal("GRAPH continuation lost its node"));
                    };
                    state.absorb(pattern, completed?, runner.ctx)?;
                    if let Some(graph) = state.next_graph(runner.ctx) {
                        let next = runner.state.reserve_child(&position, inner)?;
                        runner.ctx.active_graph = graph;
                        runner.state.push_parent(
                            position.clone(),
                            OrdinaryAfter::Graph {
                                state,
                                _allocation: allocation,
                            },
                        );
                        current = next;
                        Ok(None)
                    } else {
                        (*state).finish(pattern, inner, runner.ctx).map(Some)
                    }
                })();
                match scheduled {
                    Ok(None) => continue 'drive,
                    other => {
                        completed = finish_ordinary_active(
                            &mut runner.state.active,
                            runner.ctx,
                            pattern,
                            other.and_then(|done| {
                                done.ok_or_else(|| EvalError::internal("missing GRAPH completion"))
                            }),
                        );
                        continue;
                    }
                }
            }
            if let OrdinaryAfter::MinusPartition {
                mut state,
                _allocation: allocation,
                endpoint_depth,
            } = after
            {
                runner.state.active = Some(boundary);
                runner.ctx.endpoint_frames.truncate(endpoint_depth);
                let pattern = position.pattern();
                let result = (|| {
                    let evaluated = completed?;
                    match state.absorb(pattern, evaluated, runner.ctx)? {
                        crate::binop::MinusPartitionStep::Complete(done) => Ok(Some(done)),
                        crate::binop::MinusPartitionStep::Finish => {
                            (*state).finish(pattern, runner.ctx).map(Some)
                        }
                        crate::binop::MinusPartitionStep::Next => {
                            let GraphPattern::Minus { right, .. } = pattern else {
                                return Err(EvalError::internal("MINUS partition lost its node"));
                            };
                            let next = runner.state.reserve_child(&position, right)?;
                            let partition = state.partition().ok_or_else(|| {
                                EvalError::internal("MINUS next partition absent")
                            })?;
                            let endpoint_depth = crate::service_endpoints::enter_minus_partition(
                                partition, runner.ctx,
                            )?;
                            runner.state.push_parent(
                                position.clone(),
                                OrdinaryAfter::MinusPartition {
                                    state,
                                    _allocation: allocation,
                                    endpoint_depth,
                                },
                            );
                            current = next;
                            Ok(None)
                        }
                    }
                })();
                match result {
                    Ok(None) => continue 'drive,
                    result => {
                        completed = finish_ordinary_active(
                            &mut runner.state.active,
                            runner.ctx,
                            pattern,
                            result.and_then(|done| {
                                done.ok_or_else(|| {
                                    EvalError::internal("missing MINUS partition completion")
                                })
                            }),
                        );
                        continue;
                    }
                }
            }
            runner.state.active = Some(boundary);
            let pattern = position.pattern();
            let mut function = None;
            let mut staged_positive = false;
            let result = match (after, completed) {
                (OrdinaryAfter::BinaryFirst { kind, first, lift }, Ok(child)) => (|| {
                    let mut lift = lift.attach(pattern);
                    let Some(rows) = lift.absorb(first, child) else {
                        return Ok(Some(lift.withheld()));
                    };
                    if lift.is_truncated() {
                        return Ok(Some(lift.finish(SolutionSeq::empty(rows.schema))));
                    }
                    runner
                        .ctx
                        .note_cursor_buffer(CursorBufferReason::DriverRelation);
                    let other = match pattern {
                        GraphPattern::Join { left, right }
                        | GraphPattern::Minus { left, right } => {
                            if first == 0 {
                                right.as_ref()
                            } else {
                                left.as_ref()
                            }
                        }
                        _ => return Err(EvalError::internal("binary continuation lost its node")),
                    };
                    // A completed path with a fixed end drives the patterns before it only
                    // where that reads less than they do on their own.
                    let (driven, drives) = match pattern {
                        GraphPattern::Join { left, right } if first == 1 => {
                            match crate::path::fixed_end_path(left, right, runner.ctx)? {
                                Some(path) => (
                                    path.block,
                                    crate::path::seeds_patterns(rows.len(), &path, runner.ctx)?,
                                ),
                                None => (other, true),
                            }
                        }
                        _ => (other, true),
                    };
                    if matches!(kind, OrdinaryBinary::Join)
                        && drives
                        && (first == 0 || matches!(driven, GraphPattern::Bgp { .. }))
                        && crate::bgp::PositivePlan::seed_eligible_admitted(
                            driven,
                            &rows.schema,
                            &runner.ctx.growth,
                        )?
                    {
                        if first == 1 {
                            // The driver is an inline table or a path with a fixed end: a
                            // reversed SERVICE driver cannot have a BGP operand.
                            // Retain the logical left-first column order of this join.
                            let left = syntactic_schema_admitted(other, &runner.ctx.growth)?;
                            let output = left.union_admitted(&rows.schema, &runner.ctx.growth)?;
                            return crate::binop::finish_seeded_join(
                                lift,
                                rows,
                                driven,
                                0,
                                Some(&output),
                                runner.ctx,
                            )
                            .map(Some);
                        }
                        if runner.ctx.bgp_cursor_sources.is_some()
                            && runner.state.active.as_ref().is_some_and(|boundary| {
                                boundary.awaiting_delivery() && boundary.physical.is_none()
                            })
                            && runner.state.delivery_is_consumed(
                                runner
                                    .state
                                    .active
                                    .as_ref()
                                    .expect("seeded join boundary")
                                    .delivery,
                                runner.ctx,
                            )?
                        {
                            let prepared =
                                crate::binop::prepare_seeded_join(rows, other, None, runner.ctx)?;
                            let state = positive_cursor::PositiveExecution::seeded(
                                position.child(other)?,
                                prepared,
                                &runner.ctx.growth,
                            )?;
                            runner.state.stage_positive(
                                position.clone(),
                                state,
                                Some((1, lift.detach())),
                                runner.ctx,
                            )?;
                            staged_positive = true;
                            return Ok(None);
                        }
                        return crate::binop::finish_seeded_join(
                            lift, rows, other, 1, None, runner.ctx,
                        )
                        .map(Some);
                    }
                    let next = runner.state.reserve_child(&position, other)?;
                    if matches!(kind, OrdinaryBinary::Minus)
                        && let Some(partitions) =
                            crate::service_endpoints::minus_partitions(&rows, other, runner.ctx)?
                    {
                        let state = crate::binop::MinusPartitions::new(
                            rows,
                            partitions,
                            lift.detach(),
                            runner.ctx,
                        )?;
                        if state.partition().is_none() {
                            return state.finish(pattern, runner.ctx).map(Some);
                        }
                        let (state, allocation) = crate::workspace::box_native(
                            state,
                            &runner.ctx.growth,
                            "suspended MINUS partitions",
                        )?;
                        let endpoint_depth = crate::service_endpoints::enter_minus_partition(
                            state.partition().expect("inspected first partition"),
                            runner.ctx,
                        )?;
                        runner.state.push_parent(
                            position.clone(),
                            OrdinaryAfter::MinusPartition {
                                state,
                                _allocation: allocation,
                                endpoint_depth,
                            },
                        );
                    } else {
                        let role = match kind {
                            OrdinaryBinary::Join => crate::service_endpoints::FrameRole::Join,
                            OrdinaryBinary::Minus => crate::service_endpoints::FrameRole::Minus,
                            OrdinaryBinary::Optional => {
                                crate::service_endpoints::FrameRole::Optional
                            }
                        };
                        // A join that runs its right operand first keeps the left's order.
                        let endpoint_depth = crate::service_endpoints::enter_right_operand(
                            &rows,
                            other,
                            role,
                            first != 0,
                            runner.ctx,
                        )?;
                        runner.state.push_parent(
                            position.clone(),
                            OrdinaryAfter::BinarySecond {
                                kind,
                                first,
                                rows,
                                lift: lift.detach(),
                                endpoint_depth,
                            },
                        );
                    }
                    current = next;
                    Ok(None)
                })(
                ),
                (
                    OrdinaryAfter::BinarySecond {
                        kind,
                        first,
                        rows,
                        lift,
                        endpoint_depth,
                    },
                    child,
                ) => {
                    runner.ctx.endpoint_frames.truncate(endpoint_depth);
                    (|| {
                        let mut lift = lift.attach(pattern);
                        let Some(second) = lift.absorb(1 - first, child?) else {
                            return Ok(Some(lift.withheld()));
                        };
                        if matches!(kind, OrdinaryBinary::Optional) {
                            let pad_unmatched = !lift.is_truncated();
                            let GraphPattern::LeftJoin { expression, .. } = pattern else {
                                return Err(EvalError::internal(
                                    "OPTIONAL second child lost its node",
                                ));
                            };
                            let Some(expression) = expression else {
                                let joined = crate::binop::left_outer_join(
                                    &rows,
                                    &second,
                                    runner.ctx,
                                    pad_unmatched,
                                )?;
                                return Ok(Some(lift.finish(joined)));
                            };
                            let owner = match &position {
                                OrdinaryPosition::Borrowed(parent) => {
                                    crate::expr::FilterLink::Borrowed(attached_expression(parent)?)
                                }
                                OrdinaryPosition::Copied(cursor) => {
                                    crate::expr::FilterLink::Copied(cursor.owner())
                                }
                            };
                            let sequence = crate::binop::begin_optional_condition_with_owner(
                                pattern,
                                expression,
                                owner,
                                rows,
                                second,
                                pad_unmatched,
                                lift.detach(),
                                runner.ctx,
                            )?;
                            return match runner.state.advance_expression(
                                position.clone(),
                                pattern,
                                OrdinaryExpression::Optional(sequence),
                                runner.ctx,
                            )? {
                                OrdinaryAdvance::Complete(done) => Ok(Some(done)),
                                OrdinaryAdvance::Consumed(_) => Err(EvalError::internal(
                                    "a scalar operator consumed a delivery block",
                                )),
                                OrdinaryAdvance::Function(invocation) => {
                                    function = Some(invocation);
                                    Ok(None)
                                }
                                OrdinaryAdvance::Descend(next) => {
                                    current = next;
                                    Ok(None)
                                }
                            };
                        }
                        // The rows of a join over a partial operand are not its first rows. They
                        // leave it with their certificate, as a whole bag does.
                        if matches!(kind, OrdinaryBinary::Join)
                            && !lift.is_truncated()
                            && runner.ctx.bgp_cursor_sources.is_some()
                            && runner.state.active.as_ref().is_some_and(|boundary| {
                                boundary.awaiting_delivery() && boundary.physical.is_none()
                            })
                            && runner.state.delivery_is_consumed(
                                runner
                                    .state
                                    .active
                                    .as_ref()
                                    .expect("join source boundary")
                                    .delivery,
                                runner.ctx,
                            )?
                        {
                            let (left, right) = if first == 0 {
                                (rows, second)
                            } else {
                                (second, rows)
                            };
                            let state = positive_cursor::PositiveExecution::joined(
                                position.clone(),
                                left,
                                right,
                                lift.detach(),
                                runner.ctx,
                            )?;
                            runner.state.stage_positive(
                                position.clone(),
                                state,
                                None,
                                runner.ctx,
                            )?;
                            staged_positive = true;
                            return Ok(None);
                        }
                        let joined = match kind {
                            OrdinaryBinary::Join => {
                                if first == 0 {
                                    crate::binop::hash_join(&rows, &second, runner.ctx)?
                                } else {
                                    crate::binop::hash_join(&second, &rows, runner.ctx)?
                                }
                            }
                            OrdinaryBinary::Optional => {
                                unreachable!("OPTIONAL handled before binary kernel")
                            }
                            OrdinaryBinary::Minus => {
                                let shared = rows
                                    .schema
                                    .shared_columns_admitted(&second.schema, &runner.ctx.growth)?;
                                crate::binop::minus_rows(rows, &second, &shared, runner.ctx)?
                            }
                        };
                        Ok(Some(lift.finish(joined)))
                    })()
                }
                (
                    OrdinaryAfter::Union {
                        mut blocks,
                        ordinal,
                        lift,
                    },
                    Ok(child),
                ) => (|| {
                    let mut lift = lift.attach(pattern);
                    let Some(rows) = lift.absorb(ordinal, child) else {
                        if blocks.iter().any(|arm| !arm.rows.is_empty()) {
                            return crate::binop::concat_union(
                                blocks,
                                runner.ctx,
                                lift,
                                crate::binop::UnionTail::Withheld,
                            )
                            .map(Some);
                        }
                        return Ok(Some(lift.withheld()));
                    };
                    if let Err(error) = blocks.push(rows) {
                        return crate::binop::recover_completed_union(blocks, runner.ctx, error)
                            .map(Some);
                    }
                    let GraphPattern::Union { arms } = pattern else {
                        return Err(EvalError::internal("UNION continuation lost its node"));
                    };
                    let ordinal = ordinal + 1;
                    if lift.is_truncated() || ordinal == arms.len() {
                        return crate::binop::concat_union(
                            blocks,
                            runner.ctx,
                            lift,
                            crate::binop::UnionTail::Absorbed,
                        )
                        .map(Some);
                    }
                    let next = match runner.state.reserve_child(&position, &arms[ordinal]) {
                        Ok(next) => next,
                        Err(error) => {
                            return crate::binop::recover_completed_union(
                                blocks, runner.ctx, error,
                            )
                            .map(Some);
                        }
                    };
                    runner.state.push_parent(
                        position.clone(),
                        OrdinaryAfter::Union {
                            blocks,
                            ordinal,
                            lift: lift.detach(),
                        },
                    );
                    current = next;
                    Ok(None)
                })(),
                (OrdinaryAfter::Dedup { lift, adjacent }, Ok(child)) => if adjacent {
                    crate::modifier::finish_dedup::<D, true>(pattern, lift, child, runner.ctx)
                } else {
                    crate::modifier::finish_dedup::<D, false>(pattern, lift, child, runner.ctx)
                }
                .map(Some),
                (OrdinaryAfter::OptionalLeft, Ok(child)) => (|| {
                    let GraphPattern::LeftJoin {
                        right, expression, ..
                    } = pattern
                    else {
                        return Err(EvalError::internal("OPTIONAL frame lost its node"));
                    };
                    let child = if let Evaluated::Complete(rows) = child {
                        let mut left = Some(rows);
                        let owner = if expression.is_some() {
                            Some(match &position {
                                OrdinaryPosition::Borrowed(parent) => {
                                    crate::expr::FilterLink::Borrowed(attached_expression(parent)?)
                                }
                                OrdinaryPosition::Copied(cursor) => {
                                    crate::expr::FilterLink::Copied(cursor.owner())
                                }
                            })
                        } else {
                            None
                        };
                        if let Some(start) = crate::binop::begin_seeded_optional(
                            pattern,
                            right,
                            expression.as_ref(),
                            owner,
                            &mut left,
                            runner.ctx,
                        )? {
                            return match start {
                                crate::binop::SeededOptionalStart::Complete(done) => Ok(Some(done)),
                                crate::binop::SeededOptionalStart::Sequence(sequence) => {
                                    match runner.state.advance_expression(
                                        position.clone(),
                                        pattern,
                                        OrdinaryExpression::SeededOptional(sequence),
                                        runner.ctx,
                                    )? {
                                        OrdinaryAdvance::Complete(done) => Ok(Some(done)),
                                        OrdinaryAdvance::Consumed(_) => Err(EvalError::internal(
                                            "a scalar operator consumed a delivery block",
                                        )),
                                        OrdinaryAdvance::Function(invocation) => {
                                            function = Some(invocation);
                                            Ok(None)
                                        }
                                        OrdinaryAdvance::Descend(next) => {
                                            current = next;
                                            Ok(None)
                                        }
                                    }
                                }
                            };
                        }
                        Evaluated::Complete(
                            left.take().expect("ineligible seed retains its driver"),
                        )
                    } else {
                        child
                    };
                    let mut lift =
                        crate::governor::lift::Lift::at_admitted(pattern, &runner.ctx.growth)?;
                    let Some(rows) = lift.absorb(0, child) else {
                        return Ok(Some(lift.withheld()));
                    };
                    if lift.is_truncated() {
                        return Ok(Some(lift.finish(SolutionSeq::empty(rows.schema))));
                    }
                    let next = runner.state.reserve_child(&position, right)?;
                    let endpoint_depth = crate::service_endpoints::enter_right_operand(
                        &rows,
                        right,
                        crate::service_endpoints::FrameRole::Optional,
                        false,
                        runner.ctx,
                    )?;
                    runner.state.push_parent(
                        position.clone(),
                        OrdinaryAfter::BinarySecond {
                            kind: OrdinaryBinary::Optional,
                            first: 0,
                            rows,
                            lift: lift.detach(),
                            endpoint_depth,
                        },
                    );
                    current = next;
                    Ok(None)
                })(),
                (
                    OrdinaryAfter::Project {
                        lift,
                        endpoint_depth,
                    },
                    child,
                ) => {
                    runner.ctx.endpoint_frames.truncate(endpoint_depth);
                    child.and_then(|child| {
                        let variables = match pattern {
                            GraphPattern::Project { variables, .. } => {
                                purrdf_sparql_algebra::ProjectionNames::Explicit(variables)
                            }
                            GraphPattern::ProjectStar { variables, .. } => {
                                purrdf_sparql_algebra::ProjectionNames::Star(variables)
                            }
                            _ => {
                                return Err(EvalError::internal(
                                    "projection continuation lost its node",
                                ));
                            }
                        };
                        crate::modifier::finish_project(pattern, variables, lift, child, runner.ctx)
                            .map(Some)
                    })
                }
                (OrdinaryAfter::Group { out_schema, lift }, Ok(child)) => (|| {
                    let GraphPattern::Group { aggregates, .. } = pattern else {
                        return Err(EvalError::internal("GROUP continuation lost its node"));
                    };
                    let owner = match &position {
                        OrdinaryPosition::Borrowed(parent) => {
                            let GraphPattern::Group { aggregates, .. } = parent else {
                                return Err(EvalError::internal("borrowed GROUP node changed"));
                            };
                            crate::modifier::GroupLink::Borrowed(aggregates)
                        }
                        OrdinaryPosition::Copied(cursor) => {
                            crate::modifier::GroupLink::Copied(cursor.owner())
                        }
                    };
                    match crate::modifier::begin_group_child_with_owner(
                        pattern, aggregates, &owner, out_schema, lift, child, runner.ctx,
                    )? {
                        crate::modifier::GroupStart::Complete(done) => Ok(Some(done)),
                        crate::modifier::GroupStart::Sequence(sequence) => {
                            match runner.state.advance_expression(
                                position.clone(),
                                pattern,
                                OrdinaryExpression::Group(sequence),
                                runner.ctx,
                            )? {
                                OrdinaryAdvance::Complete(done) => Ok(Some(done)),
                                OrdinaryAdvance::Consumed(_) => Err(EvalError::internal(
                                    "a scalar operator consumed a delivery block",
                                )),
                                OrdinaryAdvance::Function(invocation) => {
                                    function = Some(invocation);
                                    Ok(None)
                                }
                                OrdinaryAdvance::Descend(next) => {
                                    current = next;
                                    Ok(None)
                                }
                            }
                        }
                    }
                })(),
                (OrdinaryAfter::Order { lift, selected }, Ok(child)) => (|| {
                    if selected {
                        runner.state.consume_order_offset()?;
                        runner
                            .ctx
                            .note_cursor_buffer(CursorBufferReason::OrderedInput);
                        return Ok(Some(child));
                    }
                    let GraphPattern::OrderBy { expression, .. } = pattern else {
                        return Err(EvalError::internal("ORDER continuation lost its node"));
                    };
                    let owner = match &position {
                        OrdinaryPosition::Borrowed(parent) => {
                            let GraphPattern::OrderBy { expression, .. } = parent else {
                                return Err(EvalError::internal("borrowed ORDER node changed"));
                            };
                            crate::modifier::OrderLink::Borrowed(expression)
                        }
                        OrdinaryPosition::Copied(cursor) => {
                            crate::modifier::OrderLink::Copied(cursor.owner())
                        }
                    };
                    match crate::modifier::begin_order_child_with_owner(
                        pattern,
                        expression,
                        &owner,
                        lift,
                        child,
                        runner.state.order_window(pattern),
                        runner.ctx,
                    )? {
                        crate::modifier::OrderStart::Complete(done) => Ok(Some(done)),
                        crate::modifier::OrderStart::Page(done) => {
                            runner.state.consume_order_offset()?;
                            Ok(Some(done))
                        }
                        crate::modifier::OrderStart::Sequence(sequence) => {
                            match runner.state.advance_expression(
                                position.clone(),
                                pattern,
                                OrdinaryExpression::Order(sequence),
                                runner.ctx,
                            )? {
                                OrdinaryAdvance::Complete(done) => Ok(Some(done)),
                                OrdinaryAdvance::Consumed(_) => Err(EvalError::internal(
                                    "a scalar operator consumed a delivery block",
                                )),
                                OrdinaryAdvance::Function(invocation) => {
                                    function = Some(invocation);
                                    Ok(None)
                                }
                                OrdinaryAdvance::Descend(next) => {
                                    current = next;
                                    Ok(None)
                                }
                            }
                        }
                    }
                })(),
                (OrdinaryAfter::Unfold { lift }, Ok(child)) => (|| {
                    let expression = attached_expression(pattern)?;
                    let owner = match &position {
                        OrdinaryPosition::Borrowed(parent) => {
                            crate::expr::FilterLink::Borrowed(attached_expression(parent)?)
                        }
                        OrdinaryPosition::Copied(cursor) => {
                            crate::expr::FilterLink::Copied(cursor.owner())
                        }
                    };
                    match crate::cdt_unfold::begin_unfold_child_with_owner(
                        pattern, expression, owner, lift, child, runner.ctx,
                    )? {
                        crate::cdt_unfold::UnfoldStart::Complete(done) => Ok(Some(done)),
                        crate::cdt_unfold::UnfoldStart::Sequence(sequence) => {
                            match runner.state.advance_expression(
                                position.clone(),
                                pattern,
                                OrdinaryExpression::Unfold(sequence),
                                runner.ctx,
                            )? {
                                OrdinaryAdvance::Complete(done) => Ok(Some(done)),
                                OrdinaryAdvance::Consumed(_) => Err(EvalError::internal(
                                    "a scalar operator consumed a delivery block",
                                )),
                                OrdinaryAdvance::Function(invocation) => {
                                    function = Some(invocation);
                                    Ok(None)
                                }
                                OrdinaryAdvance::Descend(next) => {
                                    current = next;
                                    Ok(None)
                                }
                            }
                        }
                    }
                })(),
                (OrdinaryAfter::Extend { lift }, Ok(child)) => (|| {
                    let expression = attached_expression(pattern)?;
                    let owner = match &position {
                        OrdinaryPosition::Borrowed(parent) => {
                            crate::expr::FilterLink::Borrowed(attached_expression(parent)?)
                        }
                        OrdinaryPosition::Copied(cursor) => {
                            crate::expr::FilterLink::Copied(cursor.owner())
                        }
                    };
                    match crate::expr::begin_extend_child_with_owner(
                        pattern, expression, owner, lift, child, runner.ctx,
                    )? {
                        crate::expr::ExtendStart::Complete(done) => Ok(Some(done)),
                        crate::expr::ExtendStart::Sequence(sequence) => {
                            match runner.state.advance_expression(
                                position.clone(),
                                pattern,
                                OrdinaryExpression::Extend(sequence),
                                runner.ctx,
                            )? {
                                OrdinaryAdvance::Complete(done) => Ok(Some(done)),
                                OrdinaryAdvance::Consumed(_) => Err(EvalError::internal(
                                    "a scalar operator consumed a delivery block",
                                )),
                                OrdinaryAdvance::Function(invocation) => {
                                    function = Some(invocation);
                                    Ok(None)
                                }
                                OrdinaryAdvance::Descend(next) => {
                                    current = next;
                                    Ok(None)
                                }
                            }
                        }
                    }
                })(),
                (OrdinaryAfter::Filter { lift }, Ok(child)) => (|| {
                    let GraphPattern::Filter {
                        expr: expression, ..
                    } = pattern
                    else {
                        return Err(EvalError::internal("FILTER frame lost its pattern"));
                    };
                    let owner = match &position {
                        OrdinaryPosition::Borrowed(parent) => {
                            let GraphPattern::Filter { expr, .. } = parent else {
                                return Err(EvalError::internal(
                                    "borrowed FILTER frame lost its expression",
                                ));
                            };
                            crate::expr::FilterLink::Borrowed(expr)
                        }
                        OrdinaryPosition::Copied(cursor) => {
                            crate::expr::FilterLink::Copied(cursor.owner())
                        }
                    };
                    match crate::expr::begin_filter_child_with_owner(
                        pattern, expression, owner, lift, child, runner.ctx,
                    )? {
                        crate::expr::FilterStart::Complete(done) => Ok(Some(done)),
                        crate::expr::FilterStart::Sequence(sequence) => {
                            match runner.state.advance_expression(
                                position.clone(),
                                pattern,
                                OrdinaryExpression::Filter(sequence),
                                runner.ctx,
                            )? {
                                OrdinaryAdvance::Complete(done) => Ok(Some(done)),
                                OrdinaryAdvance::Consumed(_) => Err(EvalError::internal(
                                    "a scalar operator consumed a delivery block",
                                )),
                                OrdinaryAdvance::Function(invocation) => {
                                    function = Some(invocation);
                                    Ok(None)
                                }
                                OrdinaryAdvance::Descend(next) => {
                                    current = next;
                                    Ok(None)
                                }
                            }
                        }
                    }
                })(),
                (
                    OrdinaryAfter::Slice {
                        start,
                        length,
                        lift,
                    },
                    Ok(child),
                ) => crate::modifier::finish_slice(pattern, start, length, lift, child, runner.ctx)
                    .map(Some),
                (OrdinaryAfter::ApplicationSpecialLeft { lift }, Ok(child)) => (|| {
                    let GraphPattern::Apply { right, policy, .. } = pattern else {
                        return Err(EvalError::internal("special application lost its node"));
                    };
                    let mut lift = lift.attach(pattern);
                    if lift.absorb(0, child).is_none() {
                        return Ok(Some(lift.withheld()));
                    }
                    let next = runner.state.reserve_child(&position, right)?;
                    let delivery = if policy.reduced_adjacent {
                        std::mem::take(
                            &mut runner
                                .state
                                .active
                                .as_mut()
                                .expect("entered adjacent application")
                                .delivery,
                        )
                    } else {
                        DeliveryTarget::None
                    };
                    runner.state.push_parent(
                        position.clone(),
                        OrdinaryAfter::ApplicationSpecialRight {
                            lift: lift.detach(),
                        },
                    );
                    runner.state.next_delivery = delivery;
                    current = next;
                    Ok(None)
                })(),
                (OrdinaryAfter::ApplicationSpecialRight { lift }, Ok(child)) => {
                    let mut lift = lift.attach(pattern);
                    Ok(Some(match lift.absorb(1, child) {
                        Some(rows) => lift.finish(rows),
                        None => lift.withheld(),
                    }))
                }
                (OrdinaryAfter::ApplicationLeft { lift }, Ok(child)) => (|| {
                    let GraphPattern::Apply { right, .. } = pattern else {
                        return Err(EvalError::internal("application left lost its node"));
                    };
                    match crate::binop::begin_application_child(
                        pattern, right, lift, child, runner.ctx,
                    )? {
                        crate::binop::ApplicationStart::Complete(done) => Ok(Some(done)),
                        crate::binop::ApplicationStart::Sequence(sequence) => {
                            match runner.state.schedule_correlated(
                                position.clone(),
                                pattern,
                                right,
                                OrdinaryCorrelation::Application(sequence),
                                runner.ctx,
                            )? {
                                OrdinaryCorrelationSchedule::Complete(done) => Ok(Some(done)),
                                OrdinaryCorrelationSchedule::Descend(next) => {
                                    current = next;
                                    Ok(None)
                                }
                            }
                        }
                    }
                })(),
                (OrdinaryAfter::LateralLeft { lift }, Ok(child)) => (|| {
                    let (GraphPattern::Lateral { right, .. } | GraphPattern::Apply { right, .. }) =
                        pattern
                    else {
                        return Err(EvalError::internal("LATERAL frame lost its pattern"));
                    };
                    match crate::binop::begin_lateral(pattern, right, lift, child, runner.ctx)? {
                        crate::binop::LateralStart::Complete(done) => Ok(Some(done)),
                        crate::binop::LateralStart::Sequence(sequence) => {
                            match runner.state.schedule_correlated(
                                position.clone(),
                                pattern,
                                right,
                                OrdinaryCorrelation::Lateral(sequence),
                                runner.ctx,
                            )? {
                                OrdinaryCorrelationSchedule::Complete(done) => Ok(Some(done)),
                                OrdinaryCorrelationSchedule::Descend(next) => {
                                    current = next;
                                    Ok(None)
                                }
                            }
                        }
                    }
                })(),
                (_, Err(error)) => Err(error),
                (OrdinaryAfter::Graph { .. }, _) => unreachable!("GRAPH handled before parent"),
                (OrdinaryAfter::MinusPartition { .. }, _) => {
                    unreachable!("MINUS partition handled before parent")
                }
                (OrdinaryAfter::Function { .. }, _) => {
                    return Err(EvalError::internal(
                        "function continuation resumed as graph",
                    ));
                }
                (OrdinaryAfter::Exists { .. }, _) => unreachable!("EXISTS handled before parent"),
                (OrdinaryAfter::CorrelatedRight { .. }, _) => {
                    unreachable!("LATERAL child handled before parent")
                }
                (
                    OrdinaryAfter::Bgp { .. }
                    | OrdinaryAfter::Positive { .. }
                    | OrdinaryAfter::Stream { .. }
                    | OrdinaryAfter::Delivery { .. },
                    _,
                ) => {
                    unreachable!("delivery continuations handled before ordinary parents")
                }
                (OrdinaryAfter::ApplicationBody { .. }, _) => {
                    unreachable!("application body handled before ordinary parents")
                }
            };
            if staged_positive {
                // The staged producer owns this node's boundary. A failure while
                // it delivers belongs to its consumers' chain and leaves this
                // run like any other delivery failure, never as this node's
                // result: that would unwind past consumers still holding a block.
                delivery_event!(DeliveryEvent::PositiveNext { stopped: false });
            }
            if let Some(invocation) = function {
                return Ok(runner.suspend(invocation));
            }
            match result {
                Ok(None) => {
                    continue 'drive;
                }
                result => {
                    completed = finish_ordinary_active(
                        &mut runner.state.active,
                        &mut *runner.ctx,
                        pattern,
                        result.and_then(|done| {
                            done.ok_or_else(|| EvalError::internal("missing ordinary completion"))
                        }),
                    );
                }
            }
        }
        break 'drive completed.map(OrdinaryPoll::Complete);
    }
}

/// A binding bag delivered to a certified pure positive region. The consumer is
/// restricted to BGP/Join/Union, so carrying an upstream value cannot make a
/// FILTER, BIND or subquery see a binding outside its logical scope.
pub(crate) struct PositiveInput<'a, I: ViewTermId> {
    storage: std::borrow::Cow<'a, SolutionSeq<I>>,
}

impl<I: ViewTermId> PositiveInput<'_, I> {
    pub(crate) fn owned(rows: SolutionSeq<I>) -> PositiveInput<'static, I> {
        PositiveInput {
            storage: std::borrow::Cow::Owned(rows),
        }
    }

    pub(crate) fn from_rows(rows: &SolutionSeq<I>) -> PositiveInput<'_, I> {
        PositiveInput {
            storage: std::borrow::Cow::Borrowed(rows),
        }
    }

    pub(crate) fn rows(&self) -> &SolutionSeq<I> {
        self.storage.as_ref()
    }

    pub(crate) fn borrowed(&self) -> PositiveInput<'_, I> {
        PositiveInput {
            storage: std::borrow::Cow::Borrowed(self.rows()),
        }
    }

    pub(crate) fn into_sequence(self) -> SolutionSeq<I> {
        self.storage.into_owned()
    }

    pub(crate) fn into_rows(self) -> crate::solution::RowBag<I> {
        self.into_sequence().rows
    }
}

pub(crate) fn positive_input<I: ViewTermId>(
    plan: &crate::bgp::PositivePlan,
    producer: &GraphPattern,
    rows: SolutionSeq<I>,
) -> Result<PositiveInput<'static, I>, EvalError> {
    if !plan.contains(producer) {
        return Err(EvalError::internal(
            "a native join seed was not produced by its positive plan",
        ));
    }
    Ok(PositiveInput {
        storage: std::borrow::Cow::Owned(rows),
    })
}

/// Seeded positive execution passes through the same node-entry, stop, charge,
/// allocation and certificate law as ordinary execution. No AST is substituted.
pub(crate) fn eval_positive_evaluated<D: DatasetView + Sync>(
    pattern: &GraphPattern,
    input: Option<PositiveInput<'_, D::Id>>,
    plan: &crate::bgp::PositivePlan,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Evaluated<D::Id>, EvalError> {
    eval_positive_with_forking(pattern, input, plan, true, ctx)
}

/// A parallel arm uses the same heap driver without recursively forking UNIONs.
pub(crate) fn eval_positive_serial<D: DatasetView + Sync>(
    pattern: &GraphPattern,
    input: Option<PositiveInput<'_, D::Id>>,
    plan: &crate::bgp::PositivePlan,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Evaluated<D::Id>, EvalError> {
    eval_positive_with_forking(pattern, input, plan, false, ctx)
}

fn eval_positive_with_forking<D: DatasetView + Sync>(
    pattern: &GraphPattern,
    input: Option<PositiveInput<'_, D::Id>>,
    plan: &crate::bgp::PositivePlan,
    fork: bool,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Evaluated<D::Id>, EvalError> {
    eval_evaluated_with(pattern, ctx, |ctx| {
        eval_positive_body(pattern, input, plan, fork, ctx)
    })
}

#[derive(Clone, Copy)]
struct PositiveSlot {
    index: usize,
    owned: bool,
}

impl PositiveSlot {
    fn borrowed(self) -> Self {
        Self {
            owned: false,
            ..self
        }
    }
}

/// Stable slots let UNION lend a producer without cloning resident row vectors.
enum PositiveEntry<'a, I: ViewTermId> {
    Occupied(PositiveInput<'a, I>),
    Vacant(Option<usize>),
}

struct PositiveSlots<'a, I: ViewTermId> {
    first: PositiveEntry<'a, I>,
    rest: crate::AdmittedVec<PositiveEntry<'a, I>>,
    free: Option<usize>,
}

impl<'a, I: ViewTermId> PositiveSlots<'a, I> {
    fn insert(&mut self, input: PositiveInput<'a, I>) -> Result<PositiveSlot, EvalError> {
        let index = if let Some(index) = self.free {
            let entry = if index == 0 {
                &mut self.first
            } else {
                &mut self.rest.as_mut_slice()[index - 1]
            };
            // Only extraction links vacant entries into the free list.
            let PositiveEntry::Vacant(next) = entry else {
                unreachable!("free positive input slot is vacant")
            };
            self.free = *next;
            *entry = PositiveEntry::Occupied(input);
            index
        } else {
            self.rest.push(PositiveEntry::Occupied(input))?;
            self.rest.len()
        };
        Ok(PositiveSlot { index, owned: true })
    }

    fn value(&mut self, slot: PositiveSlot) -> PositiveInput<'_, I> {
        let value = if slot.index == 0 {
            &mut self.first
        } else {
            &mut self.rest.as_mut_slice()[slot.index - 1]
        };
        if slot.owned {
            // An owned handle is consumed once; borrowed handles never free it.
            let PositiveEntry::Occupied(input) =
                std::mem::replace(value, PositiveEntry::Vacant(self.free))
            else {
                unreachable!("owned positive input slot is occupied")
            };
            self.free = Some(slot.index);
            input
        } else {
            let PositiveEntry::Occupied(input) = value else {
                unreachable!("borrowed positive input slot is occupied")
            };
            input.borrowed()
        }
    }

    fn release(&mut self, slot: Option<PositiveSlot>) {
        if let Some(slot) = slot.filter(|slot| slot.owned) {
            drop(self.value(slot));
        }
    }
}

fn pop_inline_frame<T>(pending: &mut crate::AdmittedVec<T>, first: &mut Option<T>) -> Option<T> {
    pending.pop().or_else(|| first.take())
}

/// The caller owns the root boundary; every descendant boundary lives in an
/// admitted continuation until its exact output is committed or it is aborted.
fn eval_positive_body<D: DatasetView + Sync>(
    pattern: &GraphPattern,
    input: Option<PositiveInput<'_, D::Id>>,
    plan: &crate::bgp::PositivePlan,
    fork: bool,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Evaluated<D::Id>, EvalError> {
    positive_cursor::body(OrdinaryPosition::Borrowed(pattern), input, plan, fork, ctx)
}

/// Repeated occurrences of a BGP OPTIONAL leaf keep its immutable compilation,
/// while each occurrence enters the same fallible node checkpoint and scan.
pub(crate) fn eval_cached_bgp_evaluated<D: DatasetView + Sync>(
    pattern: &GraphPattern,
    input: PositiveInput<'_, D::Id>,
    cache: &mut Option<crate::bgp::CompiledBgp<D::Id>>,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Evaluated<D::Id>, EvalError> {
    let GraphPattern::Bgp { patterns } = pattern else {
        return Err(EvalError::internal("a retained BGP must be a BGP leaf"));
    };
    eval_evaluated_with(pattern, ctx, |ctx| {
        crate::bgp::eval_bgp_seeded_cached(patterns, input, cache, ctx).map(Evaluated::Complete)
    })
}

/// Own the entry and completion bookkeeping for one algebra node without
/// retaining a borrow of the evaluation context across its child evaluation.
#[expect(
    clippy::struct_excessive_bools,
    reason = "local caps, search certificates, cursor overlays and whole-bag delivery are independent obligations"
)]
struct NodeBoundary<I: ViewTermId> {
    local_cap: bool,
    tracking_search: bool,
    restore: Option<NodeCursors>,
    delivery: DeliveryTarget,
    delivery_ordinal: usize,
    streamed_output: Option<usize>,
    overlay: bool,
    delivery_whole: bool,
    physical: Option<crate::shapes::runtime::NativeShapeRun<I>>,
    physical_delivery: DeliveryTarget,
    positive: Option<ScopeRestore>,
}

impl<I: ViewTermId> NodeBoundary<I> {
    fn awaiting_delivery(&self) -> bool {
        !matches!(self.delivery, DeliveryTarget::None)
    }

    fn delivery_overlay(restore: Option<NodeCursors>) -> Self {
        Self {
            local_cap: false,
            tracking_search: false,
            restore,
            delivery: DeliveryTarget::None,
            delivery_ordinal: 0,
            streamed_output: None,
            overlay: true,
            delivery_whole: false,
            physical: None,
            physical_delivery: DeliveryTarget::None,
            positive: None,
        }
    }
    /// Release the node's installed cursors, evidence search frame and local
    /// answer cap in their original order. An explicit worklist also calls
    /// this on unwind, before any copied pattern owner is released.
    fn abort<D: DatasetView<Id = I> + Sync>(
        &mut self,
        ctx: &mut EvalCtx<'_, D>,
    ) -> Option<crate::evidence_exec::RowEvidence> {
        if let Some(physical) = &mut self.physical {
            physical.restore(ctx);
        }
        self.physical = None;
        self.physical_delivery = DeliveryTarget::None;
        if let Some(positive) = self.positive.take() {
            positive.restore(ctx);
        }
        if let Some(restore) = self.restore.take() {
            ctx.leave_node(restore);
        }
        let search = if self.tracking_search {
            ctx.evidence_search
                .as_mut()
                .and_then(crate::AdmittedVec::pop)
        } else {
            None
        };
        self.tracking_search = false;
        if self.local_cap {
            ctx.cap_pushdown = None;
            self.local_cap = false;
        }
        search
    }

    fn enter<D: DatasetView<Id = I> + Sync>(
        pattern: &GraphPattern,
        ctx: &mut EvalCtx<'_, D>,
    ) -> Result<Self, EvalError> {
        if ctx.dataset.storage_live_budget().is_some()
            && ctx.bounded_workspace == WorkspaceAdmission::Unpriced
        {
            return Err(EvalError::WorkspaceUnpriced(
                "raw evaluation without an engine drain reservation",
            ));
        }
        crate::stack::check_with(|| pattern_construct(pattern))?;
        let local_cap = install_local_slice_pushdown(pattern, ctx)?;
        let mut pending = ResidentPending {
            child: Some(Self {
                local_cap,
                tracking_search: false,
                restore: None,
                delivery: DeliveryTarget::None,
                delivery_ordinal: 0,
                streamed_output: None,
                overlay: false,
                delivery_whole: false,
                physical: None,
                physical_delivery: DeliveryTarget::None,
                positive: None,
            }),
            ctx,
        };
        if let Some(error) = pending.ctx.dataset.read_error() {
            return Err(EvalError::source_read(error));
        }
        if pending.ctx.may_have_evidence() {
            let workspace = pending.ctx.growth.clone();
            pending
                .ctx
                .evidence_search
                .get_or_insert_with(|| crate::AdmittedVec::new(&workspace))
                .push(crate::evidence_exec::RowEvidence::default())?;
            pending
                .child
                .as_mut()
                .expect("armed node setup")
                .tracking_search = true;
        }
        Ok(pending.child.take().expect("one admitted node boundary"))
    }

    fn start<D: DatasetView<Id = I> + Sync>(
        &mut self,
        pattern: &GraphPattern,
        ctx: &mut EvalCtx<'_, D>,
    ) -> Result<Option<Evaluated<D::Id>>, EvalError> {
        if !ctx.governors_are_engaged() && ctx.ledger.is_none() && ctx.cap_pushdown.is_none() {
            return Ok(None);
        }
        if let Some(tripped) = ctx.stop_check() {
            return Ok(Some(Evaluated::Truncated(Truncation::origin(
                SolutionSeq::empty(syntactic_schema_admitted(pattern, &ctx.growth)?),
                tripped,
            ))));
        }
        self.restore = Some(ctx.enter_node(pattern));
        if let Err(tripped) = ctx.charge(crate::governor::ChargePoint::AlgebraNodeEntry) {
            ctx.leave_node(self.restore.take().expect("entered node cursor"));
            return Ok(Some(Evaluated::Truncated(Truncation::origin(
                SolutionSeq::empty(syntactic_schema_admitted(pattern, &ctx.growth)?),
                tripped,
            ))));
        }
        Ok(None)
    }

    fn finish<D: DatasetView<Id = I> + Sync>(
        &mut self,
        pattern: &GraphPattern,
        ctx: &mut EvalCtx<'_, D>,
        mut evaluated: Result<Evaluated<D::Id>, EvalError>,
    ) -> Result<Evaluated<D::Id>, EvalError> {
        if let Some(physical) = &mut self.physical {
            if let Err(error) = physical.finish(pattern, &evaluated, ctx) {
                evaluated = Err(error);
            }
            self.physical = None;
            self.delivery = std::mem::take(&mut self.physical_delivery);
        }
        if let Some(positive) = self.positive.take() {
            positive.restore(ctx);
        }
        if self.overlay {
            self.abort(ctx);
            return settle_node_live(pattern, ctx, evaluated);
        }
        if evaluated.is_ok() && self.awaiting_delivery() {
            return evaluated;
        }
        self.delivery = DeliveryTarget::None;
        if self.restore.is_some() {
            let streamed_output = self.streamed_output.take();
            evaluated = evaluated.map(|value| {
                // A child has restored its own cursor; charge this output at its parent.
                ctx.enter_node(pattern);
                let committed = commit_node_output(value, streamed_output, ctx);
                match (committed, ctx.stop_check()) {
                    (Evaluated::Complete(rows), Some(tripped)) => {
                        Evaluated::Truncated(Truncation::origin(rows, tripped))
                    }
                    (value, _) => value,
                }
            });
        }
        let tracking_search = self.tracking_search;
        let search = self.abort(ctx);
        if let Some(error) = ctx.dataset.read_error() {
            return Err(EvalError::source_read(error));
        }
        evaluated = settle_node_live(pattern, ctx, evaluated);
        if tracking_search {
            let search = search
                .ok_or_else(|| EvalError::internal("original evidence search frame disappeared"))?;
            if let Ok(outcome) = &mut evaluated {
                let search = outcome.rows().rows.search_evidence().combine(
                    &search,
                    purrdf_core::evidence::EvidenceCombination::Conjunction,
                )?;
                outcome
                    .rows_mut()
                    .rows
                    .retain_search_evidence(search.clone());
                if let Some(parent) = ctx
                    .evidence_search
                    .as_mut()
                    .and_then(|frames| frames.as_mut_slice().last_mut())
                {
                    *parent = parent.combine(
                        &search,
                        purrdf_core::evidence::EvidenceCombination::Conjunction,
                    )?;
                }
            }
        }
        evaluated
    }
}

pub(crate) fn eval_evaluated_with<D: DatasetView + Sync>(
    pattern: &GraphPattern,
    ctx: &mut EvalCtx<'_, D>,
    evaluate: impl FnOnce(&mut EvalCtx<'_, D>) -> Result<Evaluated<D::Id>, EvalError>,
) -> Result<Evaluated<D::Id>, EvalError> {
    let boundary = match NodeBoundary::enter(pattern, ctx) {
        Ok(boundary) => boundary,
        Err(error) => return settle_node_live(pattern, ctx, Err(error)),
    };
    let mut pending = ResidentPending {
        child: Some(boundary),
        ctx,
    };
    let boundary = pending.child.as_mut().expect("entered node boundary");
    let evaluated = match boundary.start(pattern, pending.ctx) {
        Ok(Some(early)) => Ok(early),
        Ok(None) => evaluate(pending.ctx),
        Err(error) => Err(error),
    };
    let evaluated = boundary.finish(pattern, pending.ctx, evaluated);
    pending.child = None;
    evaluated
}

impl<I: ViewTermId, D: DatasetView<Id = I> + Sync> ResidentAbort<D> for NodeBoundary<I> {
    fn abort(&mut self, ctx: &mut EvalCtx<'_, D>) {
        let _ = Self::abort(self, ctx);
    }
}

/// The name a stack refusal at `pattern` reports: the construct a request writes to get
/// this algebra node.
const fn pattern_construct(pattern: &GraphPattern) -> &'static str {
    match pattern {
        GraphPattern::Bgp { .. } => "basic graph pattern",
        GraphPattern::Path { .. } => "property path",
        GraphPattern::Join { .. } => "group graph pattern",
        GraphPattern::LeftJoin { .. } => "OPTIONAL",
        GraphPattern::Lateral { .. } => "LATERAL",
        GraphPattern::Apply { .. } => "contextual application",
        GraphPattern::Filter { .. } => "FILTER",
        GraphPattern::Union { .. } => "UNION",
        GraphPattern::Graph { .. } => "GRAPH",
        GraphPattern::Extend { .. } => "BIND",
        GraphPattern::Unfold { .. } => "UNFOLD",
        GraphPattern::Minus { .. } => "MINUS",
        GraphPattern::Values { .. } => "VALUES",
        GraphPattern::OrderBy { .. } => "ORDER BY",
        GraphPattern::Project { .. } | GraphPattern::ProjectStar { .. } => "SELECT",
        GraphPattern::Distinct { .. } => "DISTINCT",
        GraphPattern::Reduced { .. } => "REDUCED",
        GraphPattern::Slice { .. } => "LIMIT/OFFSET",
        GraphPattern::Group { .. } => "GROUP BY",
        GraphPattern::Service { .. } => "SERVICE",
        GraphPattern::PropertyFunction(_) => "property function",
    }
}

/// Lazily install the early-producer ceiling for a semantic `Slice` subtree.
///
/// The answer-cap planner starts at the query root because its ceiling is operationally
/// outside every modifier. A SPARQL `LIMIT`/`OFFSET` already has its own algebra node, so
/// it can plan at that node when evaluation reaches it. This is both cheaper for the
/// overwhelmingly common LIMIT-free query (zero discovery walk) and more local: a slice
/// inside a subquery receives its own plan without making unrelated siblings carry it.
///
/// # Why this survives the planner's own slice re-seed
///
/// [`crate::governor::soundness::plan_cap_pushdown`] re-seeds at every restricting `Slice`
/// it descends past with no ceiling, which makes this function's arithmetic a special case
/// of that one — but not this function redundant. The planner runs only when something
/// hands it a root ceiling, and the ONLY root ceiling is the caller's answer cap: a query
/// carrying a bare `LIMIT` and no engaged `AnswerRows` governor never calls it at all.
/// This is what installs a pushdown for that query, and deleting it in favour of the
/// re-seed would mean walking every plan in the workspace — the whole cost the lazy
/// install exists to avoid — to serve the cap-free case.
///
/// Once a pushdown IS installed, the early return below leaves the planner's own re-seed
/// to handle every slice further down, which is why the two never disagree about a node.
fn install_local_slice_pushdown<D: DatasetView + Sync>(
    pattern: &GraphPattern,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<bool, EvalError> {
    if ctx.cap_pushdown.is_some() {
        return Ok(false);
    }
    let GraphPattern::Slice { start, length, .. } = pattern else {
        return Ok(false);
    };
    if *start == 0 && length.is_none() {
        return Ok(false);
    }

    // A slice of the evaluation's own tree is planned in that tree's ids; any other
    // (a substituted temporary, a prepared `EXISTS` body) is numbered on its own.
    let pushdown = match ctx.plan.as_ref() {
        Some(plan) if plan.node_of(pattern).is_some() => {
            CapPushdown::over_plan_admitted(plan, pattern, u64::MAX, &ctx.growth)?
        }
        _ => Some(crate::governor::soundness::plan_cap_pushdown_admitted(
            pattern,
            Some(u64::MAX),
            &ctx.growth,
        )?)
        .filter(|pushdown| !pushdown.is_empty()),
    };
    match pushdown {
        Some(pushdown) => {
            ctx.cap_pushdown = Some(crate::workspace::SharedWorkspace::new_admitted(
                pushdown,
                &ctx.growth,
            )?);
            Ok(true)
        }
        None => Ok(false),
    }
}

/// Charge one node's output and re-certify it: the `committed-output-row` charge point,
/// the intermediate-cell peak observation, and the scratch-arena growth charge, applied
/// uniformly to **every** operator at the one place every operator's result passes
/// through.
///
/// Charging here rather than inside each operator is what makes the schedule honest: a
/// new algebra variant is charged for its output the moment it is dispatched, instead of
/// costing nothing until someone remembers to add a call to it. It is also what makes the
/// charge deterministic under parallel evaluation — by the time a result reaches this
/// function its rows have already been reduced into source order by
/// [`crate::parallel`]'s index-ordered reduce, so the per-row charge below runs on one
/// thread over one fixed sequence regardless of how many workers produced it.
///
/// The order of the three charges is the precedence order of the governors they can
/// trip: the allocation ceiling first (it defends the failure mode from which there is no
/// recovery), then fuel, then the arena. Where two are true at the same point,
/// [`crate::governor::resolve_precedence`] settles it inside the state, so this order is
/// an efficiency, not a second precedence rule.
fn commit_node_output<D: DatasetView + Sync>(
    evaluated: Evaluated<D::Id>,
    streamed_output: Option<usize>,
    ctx: &EvalCtx<'_, D>,
) -> Evaluated<D::Id> {
    // The one null test that makes an ungoverned execution free.
    let Some(state) = ctx.governors.as_ref() else {
        return evaluated;
    };

    let (rows, certificate) = match evaluated {
        Evaluated::Complete(seq) => (seq, None),
        Evaluated::Truncated(truncation) => {
            let (rows, certificate) = truncation.split();
            (rows, Some(certificate))
        }
    };

    // Already stopped, at this node or below it. The rows in hand are the prefix the
    // budget already paid for, so charging them a second time here would refuse rows the
    // certificate has already been written for. A leaf that stopped mid-scan reports its
    // trip only through the latched state, so this is also where a truncated `Bgp`,
    // `Path`, or `Values` acquires its certificate.
    if let Some(tripped) = state.tripped() {
        return Evaluated::Truncated(match certificate {
            None => Truncation::origin(rows, tripped),
            Some(certificate) => Truncation::new(rows, certificate),
        });
    }

    let width = rows.schema.len();
    let count = streamed_output.unwrap_or(rows.rows.len());
    let tripped = ctx
        .observe_cells(count, width)
        .err()
        // Charged, never cut: this bag is already materialized, so refusing rows here
        // would discard computed answers without saving any work — and would make the
        // budget non-monotone against the free lift one row of budget away. See
        // [`EvalCtx::charge_committed_rows`].
        .or_else(|| ctx.charge_committed_rows(count))
        .or_else(|| ctx.charge_scratch_growth().err());

    match (certificate, tripped) {
        // Nothing tripped and nothing had: the ordinary, complete result.
        (None, None) => Evaluated::Complete(rows),
        // The node's own output crossed a ceiling. The rows in hand are this node's whole
        // computed output — a tight positional prefix of itself — which is exactly what
        // `Truncation::origin` certifies, and the query as a whole is still stopped.
        (None, Some(tripped)) => Evaluated::Truncated(Truncation::origin(rows, tripped)),
        // A child had already truncated. The child's certificate is the one that
        // describes these rows — it names the governor that fired first and the path the
        // truncation travelled — so it is preserved whether or not this node's own charge
        // also crossed a ceiling.
        (Some(certificate), _) => Evaluated::Truncated(Truncation::new(rows, certificate)),
    }
}

/// Charge the answer cap against a query's **final** answer sequence, truncating it to
/// the prefix the cap admits.
///
/// The cap is deliberately not `LIMIT`. `LIMIT` is query semantics and has already been
/// applied by the time this runs — the pattern handed here is the fully-modified result —
/// so the cap is tested against what the caller would actually receive, which is what
/// makes it an operational governor rather than a second slice. Inclusive, like every
/// other ceiling: a result whose size equals the cap is complete.
fn commit_answer_rows<D: DatasetView + Sync>(
    evaluated: Evaluated<D::Id>,
    delivered: Option<usize>,
    ctx: &EvalCtx<'_, D>,
) -> Evaluated<D::Id> {
    let Some(state) = ctx.governors.as_ref() else {
        return evaluated;
    };
    if !state.is_engaged_in(purrdf_core::ResourceDimension::AnswerRows) {
        return evaluated;
    }

    let (mut rows, certificate) = match evaluated {
        Evaluated::Complete(seq) => (seq, None),
        Evaluated::Truncated(truncation) => {
            let (rows, certificate) = truncation.split();
            (rows, Some(certificate))
        }
    };

    let mut tripped = state.tripped();
    let mut cap_cut = false;
    for admitted in 0..delivered.unwrap_or(rows.rows.len()) {
        if let Err(cap) = state.charge_final_output(purrdf_core::ResourceDimension::AnswerRows, 1) {
            rows.rows.truncate(admitted);
            tripped.get_or_insert(cap);
            cap_cut = true;
            break;
        }
    }

    match (certificate, tripped, cap_cut) {
        (None, None, _) => Evaluated::Complete(rows),
        (None, Some(tripped), _) => Evaluated::Truncated(Truncation::origin(rows, tripped)),
        (Some(certificate), _, true) => {
            Evaluated::Truncated(Truncation::after_answer_cap(rows, certificate))
        }
        (Some(certificate), _, false) => Evaluated::Truncated(Truncation::new(rows, certificate)),
    }
}

/// A contextual consumer runs while the producer is yielding its input rows.
/// The unit specialization carries no consumer, ABI parameter or runtime test.
type YieldFunction<'a, D> = dyn for<'d> FnMut(
        &SolutionSeq<<D as DatasetView>::Id>,
        &mut EvalCtx<'d, D>,
    ) -> Result<std::ops::ControlFlow<()>, EvalError>
    + 'a;

pub(crate) struct RowConsumer<'a, D: DatasetView + Sync> {
    function: &'a mut YieldFunction<'a, D>,
    stopped: bool,
    /// Whether the consumer takes the rows of a block that a governor ended.
    keeps_found_rows: bool,
}

impl<'a, D: DatasetView + Sync> RowConsumer<'a, D> {
    pub(crate) fn new(function: &'a mut YieldFunction<'a, D>) -> Self {
        Self {
            function,
            stopped: false,
            keeps_found_rows: false,
        }
    }

    /// A consumer whose rows are the answer: it takes those found before a governor ended
    /// the evaluation. The certificate of the evaluation says what they prove.
    fn of_answer(function: &'a mut YieldFunction<'a, D>) -> Self {
        Self {
            keeps_found_rows: true,
            ..Self::new(function)
        }
    }
}

impl<D: DatasetView + Sync> RowConsumer<'_, D> {
    fn stopped(&self) -> bool {
        self.stopped
    }
    fn deliver(
        &mut self,
        rows: &SolutionSeq<D::Id>,
        ctx: &mut EvalCtx<'_, D>,
    ) -> Result<(), EvalError> {
        if self.stopped {
            return Ok(());
        }
        if !self.keeps_found_rows
            && (ctx.expression_barrier.observed().is_some() || ctx.stop_check().is_some())
        {
            self.stopped = true;
            return Ok(());
        }
        self.stopped = (self.function)(rows, ctx)?.is_break();
        Ok(())
    }
}

pub(crate) fn eval_yielding<D: DatasetView + Sync>(
    pattern: &GraphPattern,
    delivery: &mut RowConsumer<'_, D>,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Evaluated<D::Id>, EvalError> {
    eval_ordinary_chain_with_delivery(pattern, Some(delivery), false, ctx)
}

/// The pattern whose rows reach the answer one by one: `pattern` without the projections,
/// expressions and filters over it.
fn row_source(mut pattern: &GraphPattern) -> &GraphPattern {
    while let GraphPattern::Project { inner, .. }
    | GraphPattern::ProjectStar { inner, .. }
    | GraphPattern::Extend { inner, .. }
    | GraphPattern::Filter { inner, .. } = pattern
    {
        pattern = inner;
    }
    pattern
}

/// Whether the rows of `pattern` come from the query alone, so that there is no data to
/// stop reading. Values bound before the evaluation are joined in front of the pattern.
fn reads_no_data(mut pattern: &GraphPattern) -> bool {
    loop {
        match row_source(pattern) {
            GraphPattern::Join { left, right } if matches!(**left, GraphPattern::Values { .. }) => {
                pattern = right;
            }
            GraphPattern::Bgp { patterns } => return patterns.is_empty(),
            GraphPattern::Values { .. } => return true,
            _ => return false,
        }
    }
}

/// Evaluate the pattern of an `ASK`, or of a `SELECT` that ends in a `LIMIT`, reading its
/// sources no further than the answer needs. `None` where that takes the whole pattern.
fn eval_settling_rows<D: DatasetView + Sync>(
    query: &Query,
    pattern: &GraphPattern,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Option<Evaluated<D::Id>>, EvalError> {
    let (source, first_settles) = match (query, pattern) {
        (Query::Ask { .. }, _) if !reads_no_data(pattern) => (row_source(pattern), true),
        (
            Query::Select { .. },
            GraphPattern::Slice {
                inner,
                length: Some(1..),
                ..
            },
        ) => {
            let source = row_source(inner);
            // An order, a grouping and a distinct bag have their own ways to stop at a
            // `LIMIT`.
            if matches!(
                source,
                GraphPattern::OrderBy { .. }
                    | GraphPattern::Group { .. }
                    | GraphPattern::Distinct { .. }
                    | GraphPattern::Reduced { .. }
            ) {
                return Ok(None);
            }
            (source, false)
        }
        _ => return Ok(None),
    };
    // An application has its own order of evaluation, and stops at the first solution by
    // itself. An `OPTIONAL` and a `MINUS` evaluate both sides before their first row.
    if matches!(
        source,
        GraphPattern::Apply { .. } | GraphPattern::LeftJoin { .. } | GraphPattern::Minus { .. }
    ) {
        return Ok(None);
    }
    // Rows that are passed on hold a source and a frame for each operator beside the answer.
    // A live-byte limit that admits the whole pattern would refuse them.
    if ctx.growth.has_live_limit() {
        return Ok(None);
    }
    // An undecided row settles nothing, and its evidence belongs to the whole answer.
    if ctx.evidence_verdict.is_some() || ctx.may_have_evidence() {
        return Ok(None);
    }
    let Some(sources) = crate::bgp::BgpSourceFactory::of_view() else {
        return Ok(None);
    };
    let delivery = std::mem::replace(&mut ctx.cursor_delivery, CursorDelivery::Growing);
    let previous = ctx.bgp_cursor_sources.replace(sources);
    let mut settling = None;
    let mut blocks = crate::AdmittedVec::new(&ctx.growth);
    let mut consume = |rows: &SolutionSeq<D::Id>, _: &mut EvalCtx<'_, D>| {
        if rows.is_empty() {
            return Ok(std::ops::ControlFlow::Continue(()));
        }
        if first_settles {
            settling = Some(rows.clone());
            return Ok(std::ops::ControlFlow::Break(()));
        }
        blocks.push(rows.clone())?;
        Ok(std::ops::ControlFlow::Continue(()))
    };
    let evaluated = eval_yielding(pattern, &mut RowConsumer::of_answer(&mut consume), ctx);
    ctx.cursor_delivery = delivery;
    ctx.bgp_cursor_sources = previous;
    let evaluated = evaluated?;
    let rows = if let Some(rows) = settling {
        rows
    } else if blocks.is_empty() {
        return Ok(Some(evaluated));
    } else {
        let schema = syntactic_schema_admitted(pattern, &ctx.growth)?;
        let mut rows = crate::solution::RowsBuilder::new(&ctx.growth);
        for block in blocks {
            for row in block.align_to_admitted(&schema, &ctx.growth)?.rows {
                rows.push_row(row)?;
            }
        }
        SolutionSeq {
            schema,
            rows: rows.finish()?,
        }
    };
    Ok(Some(match evaluated {
        Evaluated::Complete(_) => Evaluated::Complete(rows),
        Evaluated::Truncated(truncation) => {
            Evaluated::Truncated(Truncation::new(rows, truncation.split().1))
        }
    }))
}

/// Execute the original answer pattern with its exact verdict as the consumer.
/// The final modifier-wrapped pattern, rather than an inner scan, owns the stop.
pub(crate) fn eval_answer_pattern<D: DatasetView + Sync>(
    pattern: &GraphPattern,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Evaluated<D::Id>, EvalError> {
    use crate::evidence_exec::{StatusFailure, observe_answer_rows, with_native_answer};
    let Some(request) = ctx.evidence_verdict.take() else {
        return eval_evaluated(pattern, ctx);
    };
    // A verdict can settle before visiting any algebra node. A host stop
    // still takes precedence over that shortcut and uses the normal trip path.
    if let Some(tripped) = ctx.stop_check() {
        ctx.record_trip(tripped);
        return eval_evaluated(pattern, ctx);
    }
    let request = ctx
        .evidence_input
        .as_ref()
        .ok_or_else(|| EvalError::internal("verdict lost its original evidence source"))?
        .answer_request(request)?;
    // The host supplies the scope declaration. It can signal a stop before
    // the verdict shortcut, which otherwise need not visit an algebra node.
    if ctx.stop_check().is_some() {
        return eval_evaluated(pattern, ctx);
    }
    let workspace = ctx.growth.clone();
    with_native_answer(request, &workspace, |answer| {
        if let Some(verdict) = answer.witness_stop() {
            ctx.evidence_stop = Some(verdict);
            let rows = SolutionSeq::empty(
                syntactic_schema_admitted(pattern, &ctx.growth)
                    .map_err(StatusFailure::Evaluation)?,
            );
            return Ok(Evaluated::Complete(rows));
        }
        let mut stopped = None;
        let mut consume = |rows: &SolutionSeq<D::Id>, ctx: &mut EvalCtx<'_, D>| {
            let observed = (|| {
                if let Some(search) = ctx
                    .evidence_search
                    .as_ref()
                    .and_then(|frames| frames.last())
                {
                    search
                        .with_record(|record| {
                            answer.observe_search(record, search.permits_closed_absence())
                        })
                        .map_err(StatusFailure::Evaluation)?
                        .map_err(StatusFailure::Answer)?;
                }
                observe_answer_rows(answer, rows)
            })();
            observed.map_err(|error| crate::evidence_exec::answer_failure(error, &ctx.growth))?;
            stopped = answer.witness_stop();
            Ok(if stopped.is_some() {
                std::ops::ControlFlow::Break(())
            } else {
                std::ops::ControlFlow::Continue(())
            })
        };
        let evaluated = eval_yielding(pattern, &mut RowConsumer::new(&mut consume), ctx)
            .map_err(StatusFailure::Evaluation)?;
        drop(consume);
        ctx.evidence_stop = stopped;
        Ok(evaluated)
    })
}

/// The single node prelude, shared by direct and suspended ordinary dispatch.
fn precomputed_evaluated<D: DatasetView + Sync>(
    pattern: &GraphPattern,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<crate::shapes::ShapeStart<D::Id>, EvalError> {
    if let Some(seq) = ctx
        .expanded_dictionary
        .as_ref()
        .and_then(|materialized| materialized.get(pattern))
        .cloned()
    {
        return Ok(crate::shapes::ShapeStart::Complete(Evaluated::Complete(
            seq,
        )));
    }
    crate::shapes::begin_shape(pattern, ctx)
}

/// Literal root dispatch for a physical runtime input. Child nodes still use
/// the original numbered native funnel; this root is not charged/selected twice.
pub(crate) fn eval_literal_node<D: DatasetView + Sync>(
    pattern: &GraphPattern,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Evaluated<D::Id>, EvalError> {
    eval_ordinary_chain_with_delivery(pattern, None, true, ctx)
}

/// Evaluate the disjoint BGP factors of a global COUNT without forming its product.
fn evaluate_factorized_count<D: DatasetView + Sync>(
    node: &GraphPattern,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Option<Evaluated<D::Id>>, EvalError> {
    let Some(plan) = crate::join_plan::DisjointBgp::for_count(node, &ctx.growth)? else {
        return Ok(None);
    };
    let GraphPattern::Group {
        variables,
        aggregates,
        ..
    } = node
    else {
        unreachable!("a count plan comes from a GROUP");
    };
    let schema = crate::modifier::group_output_schema(variables, aggregates, ctx)?;
    let mut lift = crate::governor::lift::Lift::at_admitted(node, &ctx.growth)?;
    let mut counts = crate::AdmittedVec::new(&ctx.growth);
    let child = eval_evaluated_with(plan.input, ctx, |ctx| {
        let workspace = ctx.growth.clone();
        plan.visit(&workspace, |patterns, _| {
            let factor = crate::bgp::eval_bgp(patterns, ctx)?;
            if let Some(error) = ctx.dataset.read_error() {
                return Err(EvalError::source_read(error));
            }
            if let Err(tripped) = ctx.observe_cells(factor.rows.len(), factor.schema.len()) {
                ctx.record_barrier(tripped);
            }
            if ctx.stop_check().is_none() {
                counts.push(factor.rows.len() as u64)?;
                Ok(true)
            } else {
                Ok(false)
            }
        })?;
        // The BGP produces cardinalities for this consumer. There are no product
        // rows to commit or report as materialized output at its boundary.
        Ok(Evaluated::Complete(SolutionSeq::empty(
            VarSchema::empty_shared(),
        )))
    })?;
    if lift.absorb(0, child).is_none() {
        return Ok(Some(lift.finish(SolutionSeq::empty(schema))));
    }
    let mut rows = crate::solution::RowsBuilder::new(&ctx.growth);
    if let Some(result) = factorized_count_term(&counts, ctx)? {
        rows.push_cells(1, core::iter::once(Some(result)))?;
    }
    Ok(Some(lift.finish(SolutionSeq {
        schema,
        rows: rows.finish()?,
    })))
}

/// Feed just the selected factor through the original projection and deduplication.
/// No factor output is published until every factor has proved its existence.
fn evaluate_factorized_distinct<D: DatasetView + Sync>(
    node: &GraphPattern,
    plan: &crate::join_plan::FactorizedDistinct<'_>,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Evaluated<D::Id>, EvalError> {
    use crate::governor::lift::Lift;
    use purrdf_sparql_algebra::ProjectionNames;

    eval_evaluated_with(node, ctx, |ctx| {
        let distinct = Lift::at_admitted(node, &ctx.growth)?.detach();
        let projected = eval_evaluated_with(plan.project, ctx, |ctx| {
            let project = Lift::at_admitted(plan.project, &ctx.growth)?.detach();
            let factors = eval_evaluated_with(plan.factors.input, ctx, |ctx| {
                evaluate_selected_factor(&plan.factors, plan.selected, ctx)
            })?;
            crate::modifier::finish_project(
                plan.project,
                ProjectionNames::Explicit(plan.variables),
                project,
                factors,
                ctx,
            )
        })?;
        crate::modifier::finish_dedup::<_, false>(node, distinct, projected, ctx)
    })
}

/// Keep the original leaf boundary and GROUP continuation for distinct operands.
fn dispatch_ordinary_leaf<D: DatasetView + Sync>(
    node: &GraphPattern,
    parent: Option<&GraphPattern>,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Evaluated<D::Id>, EvalError> {
    if let Some(group @ GraphPattern::Group { inner, .. }) = parent
        && std::ptr::eq(inner.as_ref(), node)
        && ctx
            .plan
            .as_ref()
            .is_some_and(|plan| plan.shape().is_root_count_group(group))
        && crate::join_plan::DisjointBgp::allows(
            ctx.property_functions,
            ctx.shapes,
            ctx.evidence_input.is_some(),
        )
        && let Some((factors, selected)) =
            crate::join_plan::DisjointBgp::for_distinct_count::<D>(group, &ctx.growth)?
    {
        return evaluate_selected_factor(&factors, selected, ctx);
    }
    dispatch_node(node, ctx)
}

/// Read the selected factor only if all factors prove the product nonempty.
fn evaluate_selected_factor<D: DatasetView + Sync>(
    factors: &crate::join_plan::DisjointBgp<'_>,
    selected_component: usize,
    ctx: &EvalCtx<'_, D>,
) -> Result<Evaluated<D::Id>, EvalError> {
    let workspace = ctx.growth.clone();
    let empty = || Evaluated::Complete(SolutionSeq::empty(VarSchema::empty_shared()));
    let mut programs = crate::AdmittedVec::new(&workspace);
    let mut impossible = false;
    // Like an ordinary BGP, resolve fixed terms before reading rows, then
    // keep each admitted compilation for the scan.
    factors.visit(&workspace, |triples, members| {
        let program = crate::bgp::CompiledBgp::compile_factor(triples, ctx)?;
        if program.is_impossible() {
            impossible = true;
            return Ok(false);
        }
        programs.push((members[0].0, program))?;
        Ok(true)
    })?;
    if impossible {
        return Ok(empty());
    }
    let mut selected = None;
    for (component, program) in &programs {
        let factor = program.eval_factor(ctx)?;
        if let Some(error) = ctx.dataset.read_error() {
            return Err(EvalError::source_read(error));
        }
        if let Err(tripped) = ctx.observe_cells(factor.rows.len(), factor.schema.len()) {
            ctx.record_barrier(tripped);
        }
        if ctx.stop_check().is_some() || factor.rows.is_empty() {
            return Ok(empty());
        }
        if *component == selected_component {
            selected = Some(factor);
        }
    }
    let rows = selected.ok_or_else(|| EvalError::internal("BGP lost its selected factor"))?;
    Ok(Evaluated::Complete(rows))
}

/// Fold cardinalities, not the individual rows of the Cartesian product.
fn factorized_count_term<D: DatasetView + Sync>(
    counts: &[u64],
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    use crate::governor::ChargePoint;
    use purrdf_xsd::exact::{DivisionPolicy, Integer};
    use purrdf_xsd::numeric::{
        CostOp, NumericBinaryOperator, numeric_binary_admitted, numeric_cost,
    };
    use purrdf_xsd::{XsdDatatype, XsdValue};

    if let Err(tripped) = ctx.charge(ChargePoint::AggregateInvocation) {
        ctx.record_barrier(tripped);
        return Ok(None);
    }
    let integer = |n| XsdValue::Integer {
        value: Integer::from_i128(n),
        datatype: XsdDatatype::Integer,
    };
    let zero = counts.contains(&0);
    let mut total =
        crate::parsed_value::ParsedValue::from_admitted(integer(i128::from(!zero)), None, 0)?;
    let mut checkpoint =
        crate::row_checkpoint::RowCheckpoint::sequential(ctx, ChargePoint::AggregateAccumulation);
    for &count in counts {
        if let Err(tripped) = checkpoint.pass(ctx) {
            ctx.record_barrier(tripped);
            return Ok(None);
        }
        if zero {
            continue;
        }
        let factor = integer(i128::from(count));
        if !crate::expr::numeric_step_admitted(ctx, numeric_cost(&total, &factor, CostOp::Mul)) {
            return Ok(None);
        }
        let mut frame = crate::native_numeric::NumericFrame::new(&ctx.growth);
        let product = numeric_binary_admitted(
            &total,
            &factor,
            NumericBinaryOperator::Multiply,
            DivisionPolicy::Exact,
            &mut |layout| frame.admit(layout),
        );
        total = frame
            .finish_value(product)?
            .map_err(|_| EvalError::internal("exact multiplication of count factors failed"))?;
    }
    crate::expr::governed_xsd_to_term(ctx, &total, purrdf_xsd::datatype::XSD_INTEGER)
}

/// Execute only operators with no ordinary graph continuation.
fn dispatch_node<D: DatasetView + Sync>(
    pattern: &GraphPattern,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Evaluated<D::Id>, EvalError> {
    match pattern {
        GraphPattern::Bgp { patterns } => {
            Ok(Evaluated::Complete(crate::bgp::eval_bgp(patterns, ctx)?))
        }
        GraphPattern::Path {
            subject,
            path,
            object,
        } => crate::path::eval_path(subject, path, object, ctx),
        GraphPattern::Values {
            variables,
            bindings,
        } => Ok(Evaluated::Complete(crate::modifier::eval_values(
            variables, bindings, ctx,
        )?)),
        GraphPattern::Union { arms } if arms.is_empty() => Ok(Evaluated::Complete(
            SolutionSeq::empty(VarSchema::empty_shared()),
        )),
        GraphPattern::Service {
            name,
            inner,
            silent,
        } => crate::remote::eval_service(pattern, name, inner, *silent, ctx),
        GraphPattern::PropertyFunction(call) => {
            crate::property_fn_eval::eval_property_function(call, ctx)
        }
        GraphPattern::Apply { policy, .. } if policy.dataset_required => Err(EvalError::config(
            "GRAPH requires a dataset, but this query is scoped to a single graph",
        )),
        _ => Err(EvalError::internal(
            "a composite graph operator reached the leaf dispatcher without its heap continuation",
        )),
    }
}

/// Evaluate a graph pattern to a multiset of solutions, requiring completion.
///
/// The **completion-only** entry point, and the one every caller that holds no governor
/// certificate uses. This signature has room for a complete bag and for a failure, and for
/// nothing else, so a truncation reaching it cannot be reported as what it is: there is
/// nobody here to certify a partial bag to. It is therefore refused rather than quietly
/// returned as a short answer.
///
/// A context **may** carry governors here, and that is the supported way to *measure* an
/// execution: [`QueryGovernors::METERED`](crate::governor::QueryGovernors::METERED)
/// engages every counter at a ceiling nothing can reach, so nothing trips and the caller
/// reads the cost off [`GovernorState::evidence`]. A configuration that can actually trip
/// — any real ceiling, or a stop signal — belongs on the governed query path
/// ([`NativeSparqlEngine::query_governed`](crate::NativeSparqlEngine::query_governed)),
/// which hands back the certified partial answers instead of refusing them. Reaching a
/// trip through this function is therefore a caller-side mismatch between the ceiling set
/// and the entry point used, and it is reported as one.
///
/// # Errors
///
/// Propagates [`EvalError`] from evaluation.
pub fn eval<D: DatasetView + Sync>(
    pattern: &GraphPattern,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<SolutionSeq<D::Id>, EvalError> {
    require_live_workspace(ctx)?;
    crate::dataset_spec::require_pattern_graph_support(
        pattern,
        ctx.dataset,
        &ctx.growth,
        |error| ctx.workspace.source_error(error),
    )?;
    pattern.validate_hidden_variables()?;
    if ctx.dataset.storage_live_budget().is_some()
        && ctx.bounded_workspace == WorkspaceAdmission::Unpriced
    {
        return Err(EvalError::WorkspaceUnpriced(
            "raw evaluation without an engine drain reservation",
        ));
    }
    crate::governor::soundness::validate_graph_pattern_depth(pattern)?;
    ctx.reserve_concrete_blank_inputs(pattern)?;
    let source_pattern = pattern;
    // Raw algebra has not passed admission, which is where a blank node label shared
    // by two pieces of one basic graph pattern is made the one variable it is — so
    // that is done here, and the renamed column is dropped from the bag handed back.
    // See `crate::blank_scope`.
    let joined = crate::blank_scope::join_shared_blanks(pattern);
    let pattern = joined.as_ref().unwrap_or(pattern);
    let normalized = crate::join_plan::normalize(pattern);
    let pattern = normalized.as_ref().unwrap_or(pattern);
    let source_schema =
        (joined.is_some() || normalized.is_some()).then(|| syntactic_schema(source_pattern));
    let tree = crate::plan::Tree::build_admitted(pattern, &ctx.growth)?;
    let previous_plan = ctx.plan.take();
    ctx.install_plan(&tree);
    let result = (|| {
        let rows = eval_evaluated(pattern, ctx)?
            .into_complete(|truncation| truncation.completion_error(None, &ctx.growth))?;
        let rows = match source_schema.as_ref() {
            Some(schema) => rows.reorder_like_admitted(schema, &ctx.growth)?,
            None => rows,
        };
        crate::blank_scope::without_joined_blanks_admitted(rows, &ctx.growth)
    })();
    ctx.plan = previous_plan;
    result
}

/// The result of evaluating a top-level query form — the internal counterpart of
/// the `SparqlResult` egress model, which the engine materializes it into.
#[derive(Debug)]
pub enum Outcome<I: ViewTermId = TermId> {
    /// `SELECT` solutions (a multiset over the projected schema).
    Solutions(SolutionSeq<I>),
    /// `CONSTRUCT`/`DESCRIBE` graph result.
    Graph(purrdf_core::DatasetHandle),
    /// `ASK` boolean.
    Boolean(bool),
}

impl<I: ViewTermId> Outcome<I> {
    /// The query form this outcome came from, for diagnostics.
    pub(crate) const fn form_label(&self) -> &'static str {
        match self {
            Self::Solutions(_) => "solution",
            Self::Graph(_) => "graph",
            Self::Boolean(_) => "boolean",
        }
    }
}

/// A top-level query form's result, trip-aware.
///
/// The pattern-level [`Evaluated`] channel carries rows; a query form's result may be a
/// boolean or a graph instead, so the certificate is carried beside the outcome rather
/// than inside it. The certificate's rows are the *pattern's* partial rows, which is what
/// a caller needs in order to know what the outcome was computed from.
#[derive(Debug)]
pub(crate) enum EvaluatedOutcome<I: ViewTermId = TermId> {
    /// The query form's full result.
    Complete(Outcome<I>),
    /// A governor tripped while evaluating the query's pattern. The outcome is what the
    /// form computed from the partial rows, and the certificate says what those rows
    /// bound.
    Truncated {
        /// The form's result over the partial rows.
        outcome: Outcome<I>,
        /// What the rows the outcome was computed from bound.
        certificate: Truncation<I>,
    },
}

/// The graph pattern a query form evaluates.
///
/// Wildcard-free, so a new query form is a compile error rather than a plan that silently
/// loses its pushdown and its ledger.
pub(crate) const fn query_pattern(query: &Query) -> &GraphPattern {
    match query {
        Query::Select { pattern, .. }
        | Query::Ask { pattern, .. }
        | Query::Construct { pattern, .. }
        | Query::Describe { pattern, .. } => pattern,
    }
}

/// Compute this query's operational answer-cap pushdown and install it on `ctx`.
///
/// # Where the root ceiling comes from
///
/// A caller's answer cap is an *operational* ceiling on the sequence that survives every
/// modifier, so it enters at the root — below nothing and above everything. A semantic
/// `LIMIT` lives at a `Slice` node and is installed lazily by
/// [`install_local_slice_pushdown`] when no root cap already supplies the composed plan.
///
/// # Why the cap's ceiling is the cap **plus one**
///
/// The cap is inclusive: a result whose size equals it is complete. A leaf stopped at
/// exactly the cap would hand the root a full sequence that the cap then charges without
/// crossing — and the caller would be told a truncated answer is the whole answer. One
/// extra row is precisely enough to tell "exactly full" from "overflowed", and it is the
/// only row the pushdown computes that the answer never uses.
///
/// # `ASK` needs one row
///
/// Its answer is whether the sequence is empty, so its root ceiling is one row, with
/// nothing extra to tell it from an overflow.
///
/// # Graph-producing forms have no row-denominated root cap
///
/// For a graph-producing form the cap denominates output *triples*
/// ([`crate::construct::commit_answer_triples`]), and one solution row can instantiate a
/// whole template — so a row ceiling derived from a triple cap would be an arithmetic
/// non-sequitur. Their semantic slices are still planned locally.
fn install_answer_cap_pushdown<D: DatasetView + Sync>(
    query: &Query,
    plan: &crate::plan::PlanHandle,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<(), EvalError> {
    ctx.cap_pushdown = None;
    let cap = match (query, ctx.governors.as_ref()) {
        (Query::Select { .. }, Some(state))
            if state.is_engaged_in(purrdf_core::ResourceDimension::AnswerRows) =>
        {
            state
                .limits()
                .get(purrdf_core::ResourceDimension::AnswerRows)
                .saturating_add(1)
        }
        // One row settles `ASK`, unless rows can carry evidence: an undecided row does
        // not settle it, so the first decided one can come later.
        // A view without cursor reads takes the whole evaluation, so it gets no cap.
        (Query::Ask { pattern, .. }, _)
            if !ctx.may_have_evidence()
                && !reads_no_data(pattern)
                && crate::bgp::BgpSourceFactory::<D>::of_view().is_some() =>
        {
            1
        }
        // No root cap: semantic slices install their local pushdown only if reached.
        _ => return Ok(()),
    };
    let pushdown = CapPushdown::over_plan_admitted(plan, query_pattern(query), cap, &ctx.growth)?;
    ctx.cap_pushdown = pushdown
        .map(|value| crate::workspace::SharedWorkspace::new_admitted(value, &ctx.growth))
        .transpose()?;
    Ok(())
}

/// What is being admitted at the `VERSION` boundary: a full query or an update
/// request. Both [`Query`] and [`Update`] carry an optional [`SparqlVersion`]
/// declared by their prologue (last-wins across repeated declarations); this is the
/// one type [`admit_version`] reads, so there is one admission function rather than
/// a query-shaped copy and an update-shaped copy of the same check.
///
/// Carrying the parsed request itself — not merely its declared version string — is
/// deliberate: a future SPARQL 1.2 Basic-profile admission check must inspect the
/// *algebra* a `VERSION "1.2-basic"` request declared over (a query pattern or an
/// update's operations), and this seam already hands `admit_version` that algebra
/// for both request shapes, so the profile check can land inside `admit_version`
/// once and apply to queries and updates alike instead of being wired twice.
#[derive(Clone, Copy)]
pub(crate) enum AdmittedRequest<'a> {
    /// A parsed query, admitted before [`evaluate_query_evaluated`] walks it.
    Query(&'a Query),
    /// A parsed update request, admitted before `crate::update::eval_update`
    /// applies it.
    Update(&'a Update),
}

impl AdmittedRequest<'_> {
    /// The request's `VERSION` declaration, if its prologue declared one.
    pub(crate) fn version(&self) -> Option<&SparqlVersion> {
        match self {
            Self::Query(query) => query.version(),
            Self::Update(update) => update.version(),
        }
    }
}

/// Admit a parsed request's `VERSION` declaration (SPARQL 1.2 Query specification
/// §4.4) — the SOLE enforcement site for both the query evaluator
/// ([`evaluate_query_evaluated`]) and the update evaluator
/// (`crate::update::eval_update`), so a request that names an unrecognized version
/// is refused identically regardless of which evaluator would otherwise run it.
///
/// Parsing is syntax-only for `VERSION` (see [`SparqlVersion`]): any string parses.
/// Evaluation is the admission boundary — a version this evaluator does not
/// recognize names a spec it does not know how to honor, so admitting it would
/// silently evaluate (or, for an update, silently *mutate*) under the wrong (or
/// unknown) semantics. [`SparqlVersion::V12`] falls through and evaluates
/// normally on the full engine. [`SparqlVersion::V12Basic`] ALSO falls through
/// here (it is a recognized version), but is then walked by
/// [`crate::basic_profile::admit`], which refuses any construct outside the
/// Basic profile the SPARQL 1.2 Query specification §4.3.1 defines (see that
/// module's docs for the spec citation and the gated construct set) — so a
/// `1.2-basic` request that stays inside the profile evaluates exactly as a
/// `1.2` one would, and one that does not is refused here, before any work is
/// spent.
///
/// # Why a declared `VERSION` does not subtract this engine's extensions
///
/// A declared version selects **semantics**, not a feature whitelist. This
/// engine ships documented first-party extensions that SPARQL 1.2 does not
/// define — most visibly the quad-producing `CONSTRUCT` template
/// (`CONSTRUCT GRAPH VarOrIri …` and `GRAPH … { … }` blocks inside a template;
/// see [`purrdf_sparql_algebra::Query::Construct`]) — and a request that
/// declares `VERSION "1.2"` and then uses one is **admitted**, deliberately.
/// Three reasons, in descending force:
///
/// 1. **Refusing here would invert the specification's own conformance chain.**
///    §4.3.1 states that a query conforming to `"1.2-basic"` also conforms to
///    `"1.2"`, so the language `"1.2"` admits must be a *superset* of the one
///    `"1.2-basic"` admits. [`crate::basic_profile`] gates exactly the
///    triple-term feature area the §4.3.1 table's "Syntax" column names, and
///    nothing else, so a quad template is admitted under `"1.2-basic"`.
///    Refusing it under `"1.2"` would make the narrower profile accept a query
///    the wider one rejects — an incoherence no author could reason about. The
///    only coherent way to refuse would be to gate the extension under
///    `"1.2-basic"` too, which would mean inventing a restriction the profile's
///    quoted spec text does not state.
/// 2. **The declaration would otherwise become a semantic switch.** Every
///    version label this engine recognizes evaluates the same algebra on the
///    same engine; an undeclared-version request already admits the extension.
///    If the *presence* of a `VERSION "1.2"` line subtracted capability, the
///    same query text would mean two different things depending on a line whose
///    specified job is to name semantics — per-request optionality of exactly
///    the kind this project forbids. One engine, one behavior.
/// 3. **The extension is conservative.** A quad template with no graph slot
///    filled is byte-identically the SPARQL 1.1 §16.2 template, so no
///    spec-conformant query's meaning is changed by the extension existing. It
///    adds a spelling; it redefines nothing.
///
/// The fail-fast boundary this function *does* enforce is the one that protects
/// meaning rather than vocabulary: an **unrecognized** label names semantics
/// this engine cannot honor, so it is refused outright rather than evaluated
/// under a guess. That is the hard failure; refusing a first-party spelling
/// whose semantics are known and additive is not.
///
/// This admission is pinned by
/// `tests::declared_version_12_admits_the_quad_construct_extension`, so a later
/// change that starts refusing it fails a test instead of passing silently.
pub(crate) fn admit_version(request: AdmittedRequest<'_>) -> Result<(), EvalError> {
    match request.version() {
        Some(SparqlVersion::Other(raw)) => {
            return Err(EvalError::unsupported(format!(
                "VERSION \"{raw}\" is not a recognized SPARQL version (recognized: \"1.2\", \"1.2-basic\")"
            )));
        }
        Some(SparqlVersion::V12Basic) => crate::basic_profile::admit(request)?,
        // The full profile and the undeclared case are admitted unconditionally,
        // extensions included — a decision, not an oversight; see this
        // function's docs for why refusing here would invert §4.3.1's
        // conformance chain.
        Some(SparqlVersion::V12) | None => {}
    }
    Ok(())
}

/// Shared admission and dataset/base setup for all graph publication forms.
pub(crate) fn prepare_query_context<D: DatasetView + Sync>(
    query: &Query,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<(), EvalError> {
    prepare_query_context_over(query, None, ctx)
}

/// [`prepare_query_context`], numbering `query` through `kept` — the plan cache of the
/// owner holding `query` unchanged across evaluations — when there is one, and afresh
/// when there is not.
pub(crate) fn prepare_query_context_over<D: DatasetView + Sync>(
    query: &Query,
    kept: Option<&crate::plan::PlanCache>,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<(), EvalError> {
    crate::dataset_spec::require_query_graph_support(query, ctx.dataset, &ctx.growth, |error| {
        ctx.workspace.source_error(error)
    })?;
    admit_version(AdmittedRequest::Query(query))?;
    ctx.user_functions
        .declarations()
        .validate_standard(&ctx.growth)?;
    {
        let mut frame = crate::workspace::LexicalFrame::new(&ctx.growth);
        crate::user_fn::validate_standard_algebra_with_memory(
            query_pattern(query),
            &mut purrdf_lex::allocation::Memory::new(&mut frame),
        )?;
        crate::governor::soundness::validate_graph_pattern_depth_with_memory(
            query_pattern(query),
            &mut purrdf_lex::allocation::Memory::new(&mut frame),
        )?;
    }
    // Concrete ground inputs can occur after a stateful expression in written
    // order. Reserve their identities before any allocator can capture them;
    // ordinary pure queries retain their existing scratch allocation path.
    ctx.reserve_concrete_blank_inputs(query_pattern(query))?;
    // Install the query's FROM / FROM NAMED active dataset (§13) before evaluating.
    ctx.active_dataset = ActiveDataset::from_query_dataset_admitted(
        query.dataset(),
        ctx.dataset,
        &ctx.growth,
        |error| ctx.workspace.source_error(error),
    )?;
    // Install the query's effective base IRI so IRI()/URI() can resolve a relative
    // string argument against it (SPARQL 1.1 §17.4.2.6).
    ctx.base_iri = query
        .base_iri()
        .map(|node| EffectiveBase::copy(node.as_str(), &ctx.growth))
        .transpose()?;
    // The tree every node of this evaluation is numbered in, with its variable-endpoint
    // analysis and `EXISTS` sites: the kept one, or one built here.
    let plan = match kept {
        Some(cache) => cache.handle_admitted(query_pattern(query), &ctx.growth)?,
        None => crate::plan::Tree::build_admitted(query_pattern(query), &ctx.growth)?.handle(),
    };
    ctx.install_plan_handle(plan.clone());
    install_answer_cap_pushdown(query, &plan, ctx)?;
    Ok(())
}

fn register_concrete_blank_inputs<D: DatasetView + Sync>(
    pattern: &GraphPattern,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<(), EvalError> {
    use purrdf_sparql_algebra::{Flow, GroundTerm, NodeRef, Visit, walk_pre_post_with_memory};
    let workspace = ctx.growth.clone();
    let mut frame = crate::workspace::LexicalFrame::new(&workspace);
    let mut failure = None;
    let walked = walk_pre_post_with_memory(
        NodeRef::Pattern(pattern),
        |visit, node, memory| {
            if visit == Visit::Enter
                && let NodeRef::Ground(GroundTerm::BlankNode(blank)) = node
            {
                let (label, scope) = purrdf_core::blank_label::decode_blank_label_with_memory(
                    blank.as_str(),
                    purrdf_core::blank_label::LabelAlphabet::Unconstrained,
                    memory,
                )?;
                if scope == purrdf_core::BlankScope::DEFAULT {
                    if let Err(error) = ctx
                        .scratch
                        .reserve_blank_identity_admitted(&label, scope, &workspace)
                    {
                        failure = Some(error);
                    } else if let Err(tripped) = ctx.charge_scratch_growth() {
                        ctx.record_barrier(tripped);
                    }
                }
                if let std::borrow::Cow::Owned(label) = label {
                    memory.release_string(label)?;
                }
                if failure.is_some() || ctx.expression_barrier.observed().is_some() {
                    return Ok(Flow::Stop);
                }
            }
            Ok::<_, purrdf_lex::allocation::StorageError>(Flow::Descend)
        },
        &mut purrdf_lex::allocation::Memory::new(&mut frame),
    );
    if let Some(error) = failure {
        return Err(error);
    }
    walked.map_err(|error| frame.storage_error(error, "concrete blank inputs"))?;
    Ok(())
}

/// Evaluate a top-level [`Query`] form over `ctx`'s dataset, trip-aware.
///
/// `SELECT`/`ASK` walk the modifier-wrapped pattern; `CONSTRUCT` and `DESCRIBE` emit
/// the IR dataset directly (`DESCRIBE` via the canonical Symmetric CBD).
///
/// # `ASK` under a trip settles its value without claiming completion
///
/// `ASK` asks whether *any* solution exists, so a certified **lower** bound settles its
/// semantic value: a single row that is certainly an answer proves `true`, whichever
/// governor stopped the search. The execution still stopped operationally, so the result
/// stays [`EvaluatedOutcome::Truncated`] and carries that boolean as its certified partial.
/// Reporting [`EvaluatedOutcome::Complete`] beside a latched trip would contradict the
/// evidence. An empty lower bound leaves the boolean `false` and the question open.
pub(crate) fn evaluate_query_evaluated<D: DatasetView + Sync>(
    query: &Query,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<EvaluatedOutcome<D::Id>, EvalError> {
    evaluate_query_evaluated_over(query, None, DistinctPlanning::Ordinary, ctx)
}

/// A live-byte governor requires an admitted operation workspace.
fn require_live_workspace<D: DatasetView + Sync>(ctx: &EvalCtx<'_, D>) -> Result<(), EvalError> {
    if ctx
        .governor_state()
        .is_some_and(|state| state.is_engaged_in(purrdf_core::ResourceDimension::LiveBytes))
        && !ctx.growth.has_live_limit()
    {
        return Err(EvalError::config(crate::engine::LIVE_SELECT_REQUIRED));
    }
    Ok(())
}

/// Prepare query evaluation, numbering through the caller's plan cache when supplied.
fn begin_query_evaluated<D: DatasetView + Sync>(
    query: &Query,
    kept: Option<&crate::plan::PlanCache>,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<(), EvalError> {
    require_live_workspace(ctx)?;

    if ctx.dataset.storage_live_budget().is_some()
        && ctx.bounded_workspace == WorkspaceAdmission::Unpriced
    {
        return Err(EvalError::WorkspaceUnpriced(
            "raw evaluation without an engine drain reservation",
        ));
    }
    // Benches and differential tests can hold the operation on the sequential branch
    // (`EvalOptions::force_sequential`, read by every fork gate through
    // `EvalCtx::sequential_operation_required`); production keeps the ordered parallel fold.
    if let Some(error) = ctx.dataset.read_error() {
        return Err(EvalError::source_read(error));
    }
    prepare_query_context_over(query, kept, ctx)?;
    if let Some(error) = ctx.dataset.read_error() {
        return Err(EvalError::source_read(error));
    }
    Ok(())
}

fn has_ask_witness<I: ViewTermId>(rows: &SolutionSeq<I>, tracked: bool) -> bool {
    if tracked {
        rows.rows.iter().any(|row| !row.evidence().is_undecided())
    } else {
        !rows.is_empty()
    }
}

fn finish_solution_query<D: DatasetView + Sync>(
    query: &Query,
    evaluated: Evaluated<D::Id>,
    delivered: Option<usize>,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<EvaluatedOutcome<D::Id>, EvalError> {
    match query {
        Query::Select { .. } => match commit_answer_rows(evaluated, delivered, ctx) {
            Evaluated::Complete(seq) => Ok(EvaluatedOutcome::Complete(Outcome::Solutions(
                crate::blank_scope::without_joined_blanks_admitted(seq, &ctx.growth)?,
            ))),
            Evaluated::Truncated(certificate) => Ok(EvaluatedOutcome::Truncated {
                outcome: Outcome::Solutions(crate::blank_scope::without_joined_blanks_admitted(
                    certificate.rows().clone(),
                    &ctx.growth,
                )?),
                certificate,
            }),
        },
        Query::Ask { .. } => match evaluated {
            Evaluated::Complete(seq) => {
                let tracked = ctx.may_have_evidence()
                    || seq.rows.may_have_evidence_attachment()
                    || !seq.rows.search_evidence().is_virtual();
                let supported = has_ask_witness(&seq, tracked);
                if tracked {
                    ctx.evidence_answer = Some(seq);
                }
                Ok(EvaluatedOutcome::Complete(Outcome::Boolean(supported)))
            }
            Evaluated::Truncated(certificate) => Ok(EvaluatedOutcome::Truncated {
                // A certain ASK witness can settle `true` but never makes a trip
                // complete. Evidence answers use the same witness criterion as
                // their complete branch: an undecided row cannot settle ASK.
                outcome: Outcome::Boolean(
                    certificate
                        .certain_rows()
                        .is_some_and(|rows| has_ask_witness(rows, ctx.evidence_input.is_some())),
                ),
                certificate,
            }),
        },
        _ => Err(EvalError::internal(
            "a solution query continuation has another query form",
        )),
    }
}

pub(crate) fn evaluate_query_evaluated_over<D: DatasetView + Sync>(
    query: &Query,
    kept: Option<&crate::plan::PlanCache>,
    distinct_planning: DistinctPlanning,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<EvaluatedOutcome<D::Id>, EvalError> {
    begin_query_evaluated(query, kept, ctx)?;
    match query {
        // A parsed `SELECT` ends in a projection, which already names only the
        // pattern's variables; a caller-built one need not, so a shared blank's column
        // (see `crate::blank_scope`) is dropped from the answer here either way.
        Query::Select { pattern, .. } | Query::Ask { pattern, .. } => {
            let evaluated = if distinct_planning == DistinctPlanning::Factorized
                && kept.is_some()
                && matches!(query, Query::Select { .. })
                && ctx.evidence_verdict.is_none()
                && crate::join_plan::DisjointBgp::allows(
                    ctx.property_functions,
                    ctx.shapes,
                    ctx.evidence_input.is_some(),
                )
                && let Some(plan) =
                    crate::join_plan::FactorizedDistinct::build(pattern, &ctx.growth)?
            {
                evaluate_factorized_distinct(pattern, &plan, ctx)?
            } else if let Some(settled) = eval_settling_rows(query, pattern, ctx)? {
                settled
            } else {
                eval_answer_pattern(pattern, ctx)?
            };
            finish_solution_query(query, evaluated, None, ctx)
        }
        Query::Construct {
            template, pattern, ..
        } => {
            let (graph, certificate) = crate::construct::eval_construct(template, pattern, ctx)?;
            Ok(match certificate {
                None => EvaluatedOutcome::Complete(Outcome::Graph(graph)),
                Some(certificate) => EvaluatedOutcome::Truncated {
                    outcome: Outcome::Graph(graph),
                    certificate,
                },
            })
        }
        Query::Describe {
            pattern, targets, ..
        } => {
            let (graph, certificate) = crate::describe_query::eval_describe(pattern, targets, ctx)?;
            Ok(match certificate {
                None => EvaluatedOutcome::Complete(Outcome::Graph(graph)),
                Some(certificate) => EvaluatedOutcome::Truncated {
                    outcome: Outcome::Graph(graph),
                    certificate,
                },
            })
        }
    }
}

/// Evaluate a top-level [`Query`] form over `ctx`'s dataset, requiring completion.
///
/// The **completion-only** entry point; see [`eval`] for why a trip reaching it is
/// refused rather than answered, and for the measurement configuration that is welcome
/// here.
///
/// # Errors
///
/// Propagates [`EvalError`] from evaluation.
pub fn evaluate_query<D: DatasetView + Sync>(
    query: &Query,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Outcome<D::Id>, EvalError> {
    query.validate_hidden_variables()?;
    let source_query = query;
    let joined = crate::blank_scope::join_shared_blanks_in_query(query);
    let query = joined.as_ref().unwrap_or(query);
    let normalized = crate::join_plan::normalize_query(query);
    let query = normalized.as_ref().unwrap_or(query);
    let source_schema = if joined.is_some() || normalized.is_some() {
        match source_query {
            Query::Select { pattern, .. } => {
                Some(VarSchema::shared_resident(VarSchema::from_vars(
                    syntactic_schema(pattern)
                        .vars()
                        .iter()
                        .filter(|variable| !crate::blank_scope::is_joined_blank(variable))
                        .cloned(),
                )))
            }
            _ => None,
        }
    } else {
        None
    };
    let previous_plan = ctx.plan.take();
    let result = evaluate_query_over(query, None, ctx).and_then(|outcome| {
        Ok(match (outcome, source_schema) {
            (Outcome::Solutions(rows), Some(schema)) => {
                Outcome::Solutions(rows.reorder_like_admitted(&schema, &ctx.growth)?)
            }
            (outcome, _) => outcome,
        })
    });
    ctx.plan = previous_plan;
    result
}

/// [`evaluate_query`], numbering `query` through `kept` when its owner keeps a plan
/// cache for it (see [`prepare_query_context_over`]). A query whose shared blank labels
/// are joined here is a new tree, and is numbered afresh.
pub(crate) fn evaluate_query_over<D: DatasetView + Sync>(
    query: &Query,
    kept: Option<&crate::plan::PlanCache>,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Outcome<D::Id>, EvalError> {
    if ctx.dataset.storage_live_budget().is_some()
        && ctx.bounded_workspace == WorkspaceAdmission::Unpriced
    {
        return Err(EvalError::WorkspaceUnpriced(
            "raw evaluation without an engine drain reservation",
        ));
    }
    // As [`eval`]: a query handed in here has not passed admission, so the shared
    // blank labels admission joins are joined here.
    let joined = crate::blank_scope::join_shared_blanks_in_query(query);
    let (query, kept) = match joined.as_ref() {
        Some(joined) => (joined, None),
        None => (query, kept),
    };
    match evaluate_query_evaluated_over(query, kept, DistinctPlanning::Ordinary, ctx)? {
        EvaluatedOutcome::Complete(outcome) => Ok(outcome),
        EvaluatedOutcome::Truncated {
            outcome,
            certificate,
        } => Err(certificate.completion_error(
            Some(CompletionForm {
                query: query_form_keyword(query),
                result: outcome.form_label(),
            }),
            &ctx.growth,
        )),
    }
}

/// The keyword of `query`'s form, as the query spells it.
const fn query_form_keyword(query: &Query) -> &'static str {
    match query {
        Query::Select { .. } => "SELECT",
        Query::Construct { .. } => "CONSTRUCT",
        Query::Describe { .. } => "DESCRIBE",
        Query::Ask { .. } => "ASK",
    }
}

/// Freeze constructed `(s, p, o)` cells into a standalone dataset.
///
/// The one place the auxiliary graph is built, so the owned and interned doors
/// cannot differ in how they spell it. An empty slice — the common case, and the
/// only case for a query with no list constructor in it — yields an empty but
/// positionally valid dataset rather than an error or an absent graph.
pub(crate) fn freeze_constructed(
    cells: &[(TermValue, TermValue, TermValue)],
    selected: &[usize],
    workspace: &crate::WorkspaceCapability,
) -> Result<purrdf_core::DatasetHandle, EvalError> {
    let mut frame = crate::workspace::LexicalFrame::new(workspace);
    let native = (|| {
        let mut memory = purrdf_lex::allocation::Memory::new(&mut frame);
        let mut builder = purrdf_core::RdfDatasetBuilder::new();
        for &index in selected {
            let (subject, predicate, object) = &cells[index];
            let s = builder.intern_value_with_memory(subject, &mut memory)?;
            let p = builder.intern_value_with_memory(predicate, &mut memory)?;
            let o = builder.intern_value_with_memory(object, &mut memory)?;
            builder.push_quad_with_memory(s, p, o, None, &mut memory)?;
        }
        let mut dataset = builder.freeze_with_memory(&mut memory)?;
        dataset.warm_query_indexes_with_memory(&mut memory)?;
        Ok::<_, purrdf_core::NativeBuildError>(dataset)
    })();
    let mut dataset = Some(match native {
        Ok(dataset) => dataset,
        Err(purrdf_core::NativeBuildError::Storage(error)) => {
            return Err(frame.storage_error(error, "constructed auxiliary graph"));
        }
        Err(purrdf_core::NativeBuildError::Diagnostic(error)) => {
            return Err(EvalError::RetainedDiagnostic(
                frame.finish_diagnostic(&mut Some(error))?,
            ));
        }
    });
    frame.finish_dataset(&mut dataset)
}

type MaterializedSolutions = (Vec<String>, Vec<Vec<Option<TermValue>>>);

/// Materialize a [`SolutionSeq`] into dataset-independent egress form: the
/// projected variable names plus the owned [`TermValue`] rows (a `None` cell is
/// an unbound binding). The interned-`TermId` space ends here.
///
/// Shared by the engine's `SparqlResult` materializer and the SERVICE result
/// path, both of which turn an interned solution sequence into owned
/// term values via the per-query [`ScratchInterner`](crate::scratch::ScratchInterner).
pub(crate) fn materialize_solutions<D: DatasetView + Sync>(
    seq: &SolutionSeq<D::Id>,
    ctx: &EvalCtx<'_, D>,
) -> Result<MaterializedSolutions, EvalError> {
    let names = seq.schema.vars();
    if !ctx.growth.is_bounded() {
        // Nothing is admitted, so nothing is retained or sized for admission: the same
        // fallible reservations and copies, without the accounting arithmetic.
        let mut variables = crate::workspace::vector(names.len(), "materialized solution names")?;
        for name in names {
            variables.push(crate::workspace::string(
                name.as_str(),
                "materialized solution name",
            )?);
        }
        let mut rows = crate::workspace::vector(seq.rows.len(), "materialized solution bag")?;
        for row in &seq.rows {
            let mut out = crate::workspace::vector(row.len(), "materialized solution row")?;
            for cell in row {
                out.push(
                    cell.map(|t| ctx.scratch.try_value_of(ctx.dataset, t))
                        .transpose()
                        .map_err(EvalError::source_read)?,
                );
            }
            rows.push(out);
        }
        return ctx
            .dataset
            .checked_read(|_| (variables, rows))
            .map_err(|error| ctx.workspace.source_error(error));
    }
    let names_bytes = names
        .len()
        .checked_mul(size_of::<String>())
        .ok_or(EvalError::WorkspaceBoundOverflow)?;
    ctx.growth
        .retain(u64::try_from(names_bytes).map_err(|_| EvalError::WorkspaceBoundOverflow)?)?;
    let mut variables = crate::workspace::vector(names.len(), "materialized solution names")?;
    for name in names {
        ctx.growth.retain(
            u64::try_from(name.as_str().len()).map_err(|_| EvalError::WorkspaceBoundOverflow)?,
        )?;
        variables.push(crate::workspace::string(
            name.as_str(),
            "materialized solution name",
        )?);
    }
    let rows_bytes = seq
        .rows
        .len()
        .checked_mul(size_of::<Vec<Option<TermValue>>>())
        .ok_or(EvalError::WorkspaceBoundOverflow)?;
    ctx.growth
        .retain(u64::try_from(rows_bytes).map_err(|_| EvalError::WorkspaceBoundOverflow)?)?;
    let mut rows = crate::workspace::vector(seq.rows.len(), "materialized solution bag")?;
    for row in &seq.rows {
        let row_bytes = row
            .len()
            .checked_mul(size_of::<Option<TermValue>>())
            .ok_or(EvalError::WorkspaceBoundOverflow)?;
        ctx.growth
            .retain(u64::try_from(row_bytes).map_err(|_| EvalError::WorkspaceBoundOverflow)?)?;
        let mut out = crate::workspace::vector(row.len(), "materialized solution row")?;
        for cell in row {
            out.push(
                cell.map(|t| {
                    ctx.scratch
                        .try_value_of_admitted(ctx.dataset, t, &ctx.growth, |error| {
                            ctx.workspace.source_error(error)
                        })
                })
                .transpose()?,
            );
        }
        rows.push(out);
    }
    ctx.dataset
        .checked_read(|_| (variables, rows))
        .map_err(|error| ctx.workspace.source_error(error))
}

#[cfg(test)]
mod tests {
    use super::*;
    use purrdf_core::RdfDatasetBuilder;
    use purrdf_sparql_algebra::{Child, NamedNode, NamedNodePattern};

    #[test]
    fn ordinary_runner_lateral_box_and_pending_spill_refuse_before_child_entry() {
        use crate::workspace::owned_row_regressions::{Refusal, account};
        use std::sync::atomic::Ordering;

        let dataset = RdfDatasetBuilder::new().freeze().unwrap();
        let node = GraphPattern::Lateral {
            left: Child::new(GraphPattern::empty_bgp()),
            right: Child::new(GraphPattern::empty_bgp()),
        };
        let GraphPattern::Lateral { left, right } = &node else {
            unreachable!()
        };
        let parent = GraphPattern::Slice {
            inner: Child::new(node.clone()),
            start: 0,
            length: None,
        };
        for spill in [false, true] {
            // Prepare the existing caller-owned arguments before the measured
            // account. The selected method's first new grant is the spill or box.
            let mut ctx = EvalCtx::new(dataset.as_ref());
            let child = eval_evaluated(left, &mut ctx).unwrap();
            let lift = crate::governor::lift::Lift::at_admitted(&node, &ctx.growth)
                .unwrap()
                .detach();
            let crate::binop::LateralStart::Sequence(sequence) =
                crate::binop::begin_lateral(&node, right, lift, child, &mut ctx).unwrap()
            else {
                panic!("one real left row suspends the right child");
            };
            assert!(sequence.has_row());
            let first = if spill {
                Some(OrdinaryFrame {
                    position: OrdinaryPosition::Borrowed(&parent),
                    boundary: NodeBoundary::enter(&parent, &mut ctx).unwrap(),
                    after: OrdinaryAfter::Slice {
                        start: 0,
                        length: None,
                        lift: crate::governor::lift::Lift::at_admitted(&parent, &ctx.growth)
                            .unwrap()
                            .detach(),
                    },
                })
            } else {
                None
            };
            let base = crate::workspace::QueryWorkspace::<Refusal>::control_bytes().unwrap();
            let (workspace, ledger, _) = account(base);
            ctx.growth = workspace.capability();
            let mut runner = OrdinaryRunner {
                state: OrdinaryState {
                    pending: crate::AdmittedVec::new(&ctx.growth),
                    active: None,
                    first,
                    next_delivery: DeliveryTarget::None,
                },
                ctx: &mut ctx,
            };
            assert_eq!(
                ledger.live.load(Ordering::Relaxed),
                base,
                "empty pending storage has no native grant"
            );
            let error = runner
                .state
                .schedule_correlated(
                    OrdinaryPosition::Borrowed(&node),
                    &node,
                    right,
                    OrdinaryCorrelation::Lateral(sequence),
                    runner.ctx,
                )
                .err()
                .expect("first new spill or box grant refuses");
            assert!(matches!(error, EvalError::WorkspaceStopped));
            assert!(runner.state.pending.is_empty());
            drop(runner);
            assert!(!ctx.in_substituted_exists);
            assert!(ctx.active_copied_pattern.is_none());
            assert!(ctx.correlated_node_maps.last().is_none());
            assert_eq!(workspace.take_failure().unwrap().identity, 7);
            assert_eq!(ledger.clones.load(Ordering::Relaxed), 0);
            assert!(workspace.take_failure().is_none());
            ctx.growth = crate::WorkspaceCapability::resident();
            let healthy = eval_evaluated(&GraphPattern::empty_bgp(), &mut ctx).unwrap();
            assert_eq!(healthy.rows().rows.len(), 1);
            drop(healthy);
            drop(ctx);
            assert_eq!(ledger.live.load(Ordering::Relaxed), base);
            drop(workspace);
            assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
        }
    }

    #[test]
    fn ordinary_runner_exists_box_refusal_precedes_copied_scope_installation() {
        use crate::workspace::owned_row_regressions::{Refusal, account};
        use std::sync::atomic::Ordering;

        let dataset = RdfDatasetBuilder::new().freeze().unwrap();
        let expression =
            purrdf_sparql_algebra::Expression::Exists(Child::new(GraphPattern::empty_bgp()));
        let node = GraphPattern::Filter {
            inner: Child::new(GraphPattern::empty_bgp()),
            expr: expression.clone(),
        };
        let _definition = crate::expr::force_exists_strategy_for_test(
            crate::expr::ForcedExistsStrategy::Definition,
        );
        // Bounded production evaluation keeps the FILTER on its suspended-row
        // route. Prepare its existing inputs on a separate ample account, then
        // refuse the actual suspended child's first grant on the target account.
        let (preparation_workspace, preparation_ledger, preparation_base) = account(1_000_000);
        let mut ctx = EvalCtx::new(dataset.as_ref());
        ctx.growth = preparation_workspace.capability();
        let child = eval_evaluated(&GraphPattern::empty_bgp(), &mut ctx).unwrap();
        let lift = crate::governor::lift::Lift::at_admitted(&node, &ctx.growth)
            .unwrap()
            .detach();
        let crate::expr::FilterStart::Sequence(sequence) =
            crate::expr::begin_filter_child(&node, &expression, lift, child, &mut ctx).unwrap()
        else {
            panic!("one FILTER row");
        };
        let crate::expr::FilterSequenceStep::Suspend(sequence, crate::vm::Suspend::Exists(site)) =
            sequence.step(&node, &expression, &mut ctx).unwrap()
        else {
            panic!("actual EXISTS suspension");
        };
        let (decision, record) = sequence
            .prepare_exists(site, &expression, &mut ctx)
            .unwrap();
        let crate::expr::ExistsDecision::Child(decision) = decision else {
            panic!("actual Definition child event");
        };
        let base = crate::workspace::QueryWorkspace::<Refusal>::control_bytes().unwrap();
        let (workspace, ledger, _) = account(base);
        ctx.growth = workspace.capability();
        let mut runner = OrdinaryRunner {
            state: OrdinaryState {
                pending: crate::AdmittedVec::new(&ctx.growth),
                active: None,
                first: None,
                next_delivery: DeliveryTarget::None,
            },
            ctx: &mut ctx,
        };
        let error = runner
            .state
            .schedule_exists(
                OrdinaryPosition::Borrowed(&node),
                OrdinaryExpression::Filter(sequence),
                decision,
                record,
                runner.ctx,
            )
            .err()
            .expect("actual suspended EXISTS box refuses its first grant");
        assert!(matches!(error, EvalError::WorkspaceStopped));
        assert!(runner.state.first.is_none());
        assert!(runner.state.pending.is_empty());
        drop(runner);
        assert!(!ctx.in_substituted_exists);
        assert!(ctx.active_copied_pattern.is_none());
        assert!(ctx.correlated_node_maps.last().is_none());
        assert_eq!(workspace.take_failure().unwrap().identity, 7);
        assert_eq!(ledger.clones.load(Ordering::Relaxed), 0);
        assert!(workspace.take_failure().is_none());
        ctx.growth = crate::WorkspaceCapability::resident();
        let healthy = eval_evaluated(&GraphPattern::empty_bgp(), &mut ctx).unwrap();
        assert_eq!(healthy.rows().rows.len(), 1);
        drop(healthy);
        drop(ctx);
        assert_eq!(
            preparation_ledger.live.load(Ordering::Relaxed),
            preparation_base
        );
        drop(preparation_workspace);
        assert_eq!(preparation_ledger.live.load(Ordering::Relaxed), 0);
        assert_eq!(ledger.live.load(Ordering::Relaxed), base);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn ordinary_runner_nested_results_release_all_grants_after_the_last_output() {
        use crate::workspace::owned_row_regressions::account;
        use std::sync::atomic::Ordering;

        let dataset = RdfDatasetBuilder::new().freeze().unwrap();
        let _definition = crate::expr::force_exists_strategy_for_test(
            crate::expr::ForcedExistsStrategy::Definition,
        );
        for kind in 0..3 {
            let mut pattern = GraphPattern::empty_bgp();
            for _ in 0..3 {
                pattern = match kind {
                    0 => GraphPattern::Lateral {
                        left: Child::new(GraphPattern::empty_bgp()),
                        right: Child::new(pattern),
                    },
                    1 => GraphPattern::Filter {
                        inner: Child::new(GraphPattern::empty_bgp()),
                        expr: purrdf_sparql_algebra::Expression::Exists(Child::new(pattern)),
                    },
                    _ => GraphPattern::LeftJoin {
                        left: Child::new(pattern),
                        right: Child::new(GraphPattern::empty_bgp()),
                        expression: None,
                    },
                };
            }
            let (workspace, ledger, base) = account(1_000_000);
            let mut ctx = EvalCtx::new(dataset.as_ref());
            ctx.growth = workspace.capability();
            let result = eval_evaluated(&pattern, &mut ctx).unwrap();
            assert_eq!(result.rows().rows.len(), 1);
            assert!(!ctx.in_substituted_exists);
            assert!(ctx.active_copied_pattern.is_none());
            assert!(ctx.correlated_node_maps.last().is_none());
            assert!(ledger.live.load(Ordering::Relaxed) > base);
            drop(ctx);
            drop(workspace);
            assert!(
                ledger.live.load(Ordering::Relaxed) > 0,
                "output keeps its original grant"
            );
            drop(result);
            assert_eq!(
                ledger.live.load(Ordering::Relaxed),
                0,
                "completion and last output drop leave no native grant"
            );
        }
    }

    #[test]
    fn native_evidence_owner_is_lazy_and_shared_before_workers_create_records() {
        use purrdf_core::evidence::{EvidenceCombination, SearchCompleteness};

        let dataset = RdfDatasetBuilder::new().freeze().unwrap();
        let ordinary = EvalCtx::new(&dataset);
        let ordinary_worker = ordinary.fork_copy_for_test().unwrap();
        assert!(ordinary.native_evidence.lock().unwrap().is_none());
        assert!(ordinary_worker.native_evidence.lock().unwrap().is_none());
        let mut relations = crate::PropertyFunctionRegistry::default();
        relations.register(
            "http://example.org/unused-relation",
            Arc::new(crate::property_fn::MemoryRelation::new(1, 1, Vec::new()).unwrap()),
        );
        let pattern = GraphPattern::empty_bgp();
        let tree = crate::plan::Tree::build(&pattern);
        let mut unused = EvalCtx::new(&dataset).with_property_functions(&relations);
        unused.install_plan(&tree);
        assert!(!unused.may_have_evidence());
        let unused_worker = unused.fork_copy_for_test().unwrap();
        assert!(!unused_worker.may_have_evidence());
        assert!(unused.native_evidence.lock().unwrap().is_none());
        assert!(unused_worker.native_evidence.lock().unwrap().is_none());
        let context = EvalCtx::new(&dataset).with_property_functions(&relations);
        let virtual_row = crate::RowEvidence::default();
        assert!(
            context
                .existential_evidence([&virtual_row], &virtual_row)
                .unwrap()
                .is_virtual()
        );
        assert!(context.native_evidence.lock().unwrap().is_none());
        let first_worker = context.fork_copy_for_test().unwrap();
        let second_worker = context.fork_copy_for_test().unwrap();
        let function = context.child_for_user_fn().unwrap().unwrap();
        assert!(
            context
                .evidence_owner()
                .unwrap()
                .retained_owner(&context.growth)
                .unwrap()
                .is_none(),
            "forks share only the admitted control until a real record is needed"
        );
        let first = first_worker.existential_evidence([], &virtual_row).unwrap();
        for child in [&context, &second_worker, &function] {
            let next = child.existential_evidence([], &virtual_row).unwrap();
            first
                .combine(&next, EvidenceCombination::Alternatives)
                .unwrap();
            let negative = child.negative_evidence(&virtual_row).unwrap();
            first
                .combine(&negative, EvidenceCombination::Conjunction)
                .unwrap();
        }
        let foreign = crate::QueryEvidence::new(&context.growth).unwrap();
        let original = foreign
            .with_completeness(&virtual_row, SearchCompleteness::Undetermined, None)
            .unwrap();
        assert!(
            first
                .combine(&original, EvidenceCombination::Conjunction)
                .is_err()
        );
        let admitted = context.bind_native_evidence(&original).unwrap();
        assert_eq!(
            first
                .combine(&admitted, EvidenceCombination::Conjunction)
                .unwrap()
                .with_record(purrdf_core::evidence::EvidenceRecord::completeness)
                .unwrap(),
            SearchCompleteness::Undetermined
        );
        let other_query = EvalCtx::new(&dataset).with_property_functions(&relations);
        let other = other_query.existential_evidence([], &virtual_row).unwrap();
        assert!(
            first
                .combine(&other, EvidenceCombination::Alternatives)
                .is_err()
        );
    }

    #[test]
    fn native_term_lookup_retains_known_ids_absence_and_shared_fork_state() {
        let workspace = crate::WorkspaceCapability::resident();
        let lookup = TermLookup::default();
        let mut builder = RdfDatasetBuilder::new();
        let id = builder.intern_iri("https://example.org/known").unwrap();
        let known = TermValue::Iri("https://example.org/known".to_owned());
        let missing = TermValue::Iri("https://example.org/missing".to_owned());
        assert_eq!(
            lookup.lookup(&known, &workspace, |_| Ok(Some(id))).unwrap(),
            Some(id)
        );
        let worker = lookup.fork_admitted(&workspace).unwrap();
        assert_eq!(
            worker
                .lookup(&known, &workspace, |_| panic!("known identity was reread"))
                .unwrap(),
            Some(id)
        );
        let reads = std::cell::Cell::new(0);
        for _ in 0..3 {
            assert_eq!(
                worker
                    .lookup(&missing, &workspace, |_| {
                        reads.set(reads.get() + 1);
                        Ok(None)
                    })
                    .unwrap(),
                None
            );
        }
        assert_eq!(reads.get(), 1);
        assert_eq!(
            lookup
                .lookup(&missing, &workspace, |_| panic!(
                    "shared absence was reread"
                ))
                .unwrap(),
            None
        );
    }

    #[test]
    fn native_term_lookup_disambiguates_collision_bucket_with_original_rdf_equality() {
        let workspace = crate::WorkspaceCapability::resident();
        let lookup = TermLookup::<TermId>::default();
        let first = TermValue::Iri("https://example.org/first".to_owned());
        let second = TermValue::Iri("https://example.org/second".to_owned());
        let mut builder = RdfDatasetBuilder::new();
        let first_id = builder.intern_iri("https://example.org/first").unwrap();
        let second_id = builder.intern_iri("https://example.org/second").unwrap();
        let shared = lookup.shared(&workspace).unwrap();
        let mut bucket = crate::AdmittedVec::new(&workspace);
        // Put a distinct real value in the bucket selected by the second hash.
        // This tests actual equality rather than assuming the hash is identity.
        bucket
            .push(TermLookupEntry {
                value: workspace.clone_term(&first).unwrap(),
                id: Some(first_id),
            })
            .unwrap();
        shared
            .lock()
            .unwrap()
            .insert_admitted(workspace.term_hash(&second).unwrap(), bucket, &workspace)
            .unwrap();
        assert_eq!(
            lookup
                .lookup(&second, &workspace, |_| Ok(Some(second_id)))
                .unwrap(),
            Some(second_id)
        );
        assert_eq!(
            lookup
                .lookup(&second, &workspace, |_| panic!(
                    "exact collision entry was reread"
                ))
                .unwrap(),
            Some(second_id)
        );
    }

    #[test]
    fn native_term_lookup_keeps_a_failed_read_distinct_from_absence() {
        let workspace = crate::WorkspaceCapability::resident();
        let lookup = TermLookup::<TermId>::default();
        let value = TermValue::Iri("https://example.org/value".to_owned());
        assert!(matches!(
            lookup.lookup(&value, &workspace, |_| Err(
                EvalError::WorkspaceBoundOverflow
            )),
            Err(EvalError::WorkspaceBoundOverflow)
        ));
        let called = std::cell::Cell::new(false);
        assert_eq!(
            lookup
                .lookup(&value, &workspace, |_| {
                    called.set(true);
                    Ok(None)
                })
                .unwrap(),
            None
        );
        assert!(
            called.get(),
            "a failure must not have been retained as absence"
        );
    }

    #[test]
    fn cell_row_ceiling_checks_inclusive_layout_without_disengaging_observations() {
        use crate::{QueryGovernors, Solution};

        let dataset = RdfDatasetBuilder::new().freeze().expect("empty dataset");
        let dimension = purrdf_core::ResourceDimension::IntermediateCells;
        let largest =
            usize::try_from(isize::MAX).expect("addressable layout bound") / size_of::<Solution>();
        assert!(std::alloc::Layout::array::<Solution>(largest).is_ok());
        assert!(std::alloc::Layout::array::<Solution>(largest + 1).is_err());
        let largest_limit = u64::try_from(largest).expect("layout bound fits the governor");
        for (limit, columns, expected) in [
            (0, 1, Some(0)),
            (10, 3, Some(3)),
            (10, 0, None),
            (largest_limit, 1, Some(largest)),
            (largest_limit + 1, 1, None),
        ] {
            let governors = QueryGovernors::UNBOUNDED.with_max_intermediate_cells(limit);
            let ctx =
                EvalCtx::new(&dataset).with_governors(Arc::new(GovernorState::new(&governors)));
            assert_eq!(ctx.cell_row_ceiling(columns), expected);
        }
        let state = Arc::new(GovernorState::new(&QueryGovernors::METERED));
        let ctx = EvalCtx::new(&dataset).with_governors(Arc::clone(&state));
        assert!(state.is_engaged_in(dimension));
        assert_eq!(ctx.cell_row_ceiling(1), None);
        assert_eq!(ctx.cell_row_ceiling(3), None);
        ctx.observe_cells(7, 3).expect("bookkeeping observation");
        assert_eq!(state.evidence().consumed_in(dimension), 21);
        ctx.observe_cells(4, 3).expect("smaller bag observation");
        assert_eq!(state.evidence().consumed_in(dimension), 21, "peak, not sum");
        let ctx = EvalCtx::new(&dataset);
        assert_eq!(ctx.cell_row_ceiling(1), None);
    }

    #[test]
    fn temporary_positive_numbering_is_once_per_correlated_copy() {
        purrdf_stack::on_stack(64 * 1024 * 1024, || {
            let dataset = RdfDatasetBuilder::new().freeze().expect("empty dataset");
            for depth in [32, 64, 128, 256, 512] {
                let mut right = GraphPattern::empty_bgp();
                for _ in 0..depth {
                    right = GraphPattern::Join {
                        left: Child::new(right),
                        right: Child::new(GraphPattern::empty_bgp()),
                    };
                }
                let pattern = GraphPattern::Lateral {
                    left: Child::new(GraphPattern::Values {
                        variables: vec![Variable::new("outer")],
                        bindings: (0..32)
                            .map(|index| {
                                vec![Some(purrdf_sparql_algebra::GroundTerm::NamedNode(
                                    NamedNode::new(format!("http://example.org/outer{index}"))
                                        .expect("fixture IRI"),
                                ))]
                            })
                            .collect(),
                    }),
                    right: Child::new(right),
                };
                let mut ctx = EvalCtx::new(&*dataset);
                let result = eval(&pattern, &mut ctx).expect("complete lateral bag");
                assert_eq!(result.rows.len(), 32);
                assert_eq!(result.schema.vars(), &[Variable::new("outer")]);
                assert_eq!(
                    ctx.temporary_positive_numberings, 32,
                    "each copied Join tree is classified once, independent of depth"
                );
                assert!(ctx.positive_shape.is_none());
            }
        })
        .expect("deep evaluation stack");
    }

    use crate::shapes::{
        ShapeEstimate, ShapeOffer, ShapeOperator, ShapeProvider, ShapeRegistry, ShapeRequest,
        ShapeRuntime,
    };

    struct RootJoin;
    impl ShapeProvider for RootJoin {
        fn offer(
            &self,
            request: ShapeRequest<'_>,
            _: &crate::WorkspaceCapability,
        ) -> Result<Option<ShapeOffer>, EvalError> {
            let GraphPattern::Join { left, right } = request.pattern else {
                return Ok(None);
            };
            if !matches!(&**left, GraphPattern::Join { .. })
                || !matches!(&**right, GraphPattern::Join { .. })
            {
                return Ok(None);
            }
            Ok(Some(ShapeOffer::from_shared(
                "copied root join",
                Arc::new(Self),
                ShapeEstimate::default(),
            )))
        }
    }
    impl ShapeOperator for RootJoin {
        fn execute(&self, runtime: &mut dyn ShapeRuntime) -> Result<(), EvalError> {
            let Some(left) = runtime.input(&[0])? else {
                return Ok(());
            };
            let Some(right) = runtime.input(&[1])? else {
                return Ok(());
            };
            let (Some(left), Some(right)) = (left.row(0), right.row(0)) else {
                return Ok(());
            };
            let _ = runtime.emit(&[left, right])?;
            Ok(())
        }
    }

    #[test]
    fn abandoned_ordinary_delivery_restores_context_for_reuse() {
        let mut builder = RdfDatasetBuilder::new();
        let predicate = builder.intern_iri("http://example.org/p").unwrap();
        for iri in [
            "http://example.org/a",
            "http://example.org/b",
            "http://example.org/c",
        ] {
            let value = builder.intern_iri(iri).unwrap();
            builder.push_quad(value, predicate, value, None).unwrap();
        }
        let dataset = builder.freeze().unwrap();
        for text in [
            "SELECT ?value WHERE { VALUES ?value { <http://example.org/a> <http://example.org/b> <http://example.org/c> } }",
            "SELECT ?value WHERE { ?value <http://example.org/p> ?value }",
        ] {
            let query = purrdf_sparql_algebra::SparqlParser::new()
                .parse_query(text)
                .unwrap();
            let pattern = query_pattern(&query);
            let mut context = EvalCtx::new(dataset.as_ref());
            context.bgp_cursor_sources = Some(crate::bgp::BgpSourceFactory::for_view());
            context.cursor_delivery = CursorDelivery::Live;
            let mut pending = ResidentPending {
                child: Some(QueryExecution::new(pattern, false, true, &context)),
                ctx: &mut context,
            };
            assert!(matches!(
                pending.child.as_mut().unwrap().poll(pending.ctx).unwrap(),
                QueryPoll::Rows(_)
            ));
            drop(pending);
            let reused = eval_evaluated(&GraphPattern::empty_bgp(), &mut context).unwrap();
            assert_eq!(reused.rows().rows.len(), 1);
        }
    }

    /// A live-byte limit that refuses storage while a `GRAPH` or a contextual `GROUP` takes a
    /// block ends the evaluation with a certificate. Both keep their child's certificate
    /// outside the stream frame, and the refusal releases the partial groups of a `GROUP`.
    #[test]
    fn a_live_refusal_inside_a_delivered_block_truncates_a_graph_and_a_contextual_group() {
        struct Host;
        impl purrdf_core::WorkspaceReservation for Host {
            type Error = std::convert::Infallible;
            fn resize(&mut self, _: u64) -> Result<(), Self::Error> {
                Ok(())
            }
        }
        let mut builder = RdfDatasetBuilder::new();
        let predicate = builder.intern_iri("http://example.org/p").unwrap();
        let graph = builder.intern_iri("http://example.org/g").unwrap();
        for index in 0..40 {
            let value = builder
                .intern_iri(&format!("http://example.org/{index}"))
                .unwrap();
            builder
                .push_quad(value, predicate, value, Some(graph))
                .unwrap();
        }
        let dataset = builder.freeze().unwrap();
        let parse = |text: &str| {
            let query = purrdf_sparql_algebra::SparqlParser::new()
                .parse_query(text)
                .unwrap();
            query_pattern(&query).clone()
        };
        let scan = "GRAPH <http://example.org/g> { ?s ?p ?o }";
        let named = parse(&format!("SELECT * {{ {scan} }}"));
        let variable = parse("SELECT * { GRAPH ?g { ?s ?p ?o } }");
        let GraphPattern::ProjectStar { inner, .. } = &named else {
            panic!("a star projection over the scan");
        };
        let subject = Variable::new("s");
        let group = GraphPattern::Apply {
            left: Child::new(GraphPattern::empty_bgp()),
            right: Child::new(GraphPattern::Group {
                inner: inner.clone(),
                variables: vec![subject.clone()],
                aggregates: vec![(
                    Variable::new("n"),
                    purrdf_sparql_algebra::AggregateExpression::new(
                        purrdf_sparql_algebra::AggregateFunction::Count,
                        vec![purrdf_sparql_algebra::Expression::Variable(subject.clone())],
                        Vec::new(),
                        Vec::new(),
                        false,
                    )
                    .unwrap(),
                )],
            }),
            policy: Box::new(purrdf_sparql_algebra::algebra::ApplicationPolicy {
                dataset_required: false,
                row_pipeline: false,
                reduced_adjacent: false,
                group_domain: Some(Box::new([subject])),
                inputs: Vec::new(),
                optional: None,
            }),
        };
        for pattern in [&named, &variable, &group] {
            let run = |limit: u64| {
                let workspace = crate::workspace::QueryWorkspace::owned_with_live_limit(
                    Box::new(Host),
                    0,
                    Some(limit),
                )
                .unwrap();
                let governors = crate::QueryGovernors::UNBOUNDED.with_max_live_bytes(limit);
                let state = GovernorState::with_workspace(&governors, workspace.capability());
                let mut ctx = EvalCtx::new(dataset.as_ref()).with_governors(Arc::new(state));
                ctx.growth = workspace.capability();
                ctx.bgp_cursor_sources = Some(crate::bgp::BgpSourceFactory::for_view());
                ctx.cursor_delivery = CursorDelivery::Growing;
                let mut delivered = 0;
                let mut consume = |rows: &SolutionSeq<_>, _: &mut EvalCtx<'_, _>| {
                    delivered += rows.rows.len();
                    Ok(std::ops::ControlFlow::Continue(()))
                };
                let evaluated =
                    eval_yielding(pattern, &mut RowConsumer::of_answer(&mut consume), &mut ctx);
                match evaluated {
                    Ok(Evaluated::Complete(_)) => Some(delivered),
                    // Storage that the evaluation itself needs is refused as an error.
                    Ok(Evaluated::Truncated(_)) | Err(EvalError::WorkspaceStopped) => None,
                    Err(error) => panic!("{limit}: {error:?}"),
                }
            };
            let first = crate::workspace::QueryWorkspace::<std::convert::Infallible>::
                control_bytes_with_live(true)
                .unwrap();
            let (mut refused, mut completed) = (0, None);
            for limit in (first..200_000).step_by(128) {
                match run(limit) {
                    None => refused += 1,
                    Some(delivered) => {
                        completed = Some(delivered);
                        break;
                    }
                }
            }
            assert!(refused > 0, "a small limit is refused");
            assert_eq!(completed, Some(40), "a sufficient limit gives every row");
        }
    }

    #[test]
    fn callback_unwind_restores_node_boundary_and_context_is_reusable() {
        let dataset = RdfDatasetBuilder::new().freeze().expect("empty dataset");
        let pattern = GraphPattern::Slice {
            inner: Child::new(GraphPattern::empty_bgp()),
            start: 0,
            length: Some(2),
        };
        let mut shapes = ShapeRegistry::new();
        shapes.register("root join", Arc::new(RootJoin));
        let mut ctx = EvalCtx::new(&*dataset).with_shapes(&shapes);
        let original = (ctx.cap_at, ctx.ledger_node, ctx.node_facts);
        for unwind in [true, false] {
            let called = std::cell::Cell::new(false);
            let mut consume = |rows: &SolutionSeq<_>, ctx: &mut EvalCtx<'_, _>| {
                called.set(true);
                assert_eq!(rows.rows.len(), 1);
                assert!(ctx.cap_pushdown.is_some());
                assert!(ctx.cap_at.is_some());
                assert!(
                    ctx.evidence_search
                        .as_ref()
                        .is_some_and(|frames| frames.len() >= 2)
                );
                assert!(!unwind, "caller callback unwinds with entered node scopes");
                Err(EvalError::WorkspaceUnpriced("caller callback error"))
            };
            let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                eval_yielding(&pattern, &mut RowConsumer::new(&mut consume), &mut ctx)
            }));
            assert!(called.get(), "the real answer callback must be reached");
            if unwind {
                assert!(caught.is_err());
            } else {
                assert!(matches!(
                    caught.expect("returned error does not unwind"),
                    Err(EvalError::WorkspaceUnpriced("caller callback error"))
                ));
            }
            assert!(ctx.cap_pushdown.is_none());
            assert_eq!((ctx.cap_at, ctx.ledger_node, ctx.node_facts), original);
            assert!(
                ctx.evidence_search
                    .as_ref()
                    .is_none_or(|frames| frames.is_empty())
            );
            let answer = eval(&GraphPattern::empty_bgp(), &mut ctx).expect("healthy context reuse");
            assert_eq!(answer.rows.len(), 1);
        }
    }

    #[test]
    fn copied_join_shape_offer_sees_the_positive_scope_before_its_inputs() {
        let dataset = RdfDatasetBuilder::new().freeze().expect("empty dataset");
        let unit_join = || GraphPattern::Join {
            left: Child::new(GraphPattern::empty_bgp()),
            right: Child::new(GraphPattern::empty_bgp()),
        };
        let pattern = GraphPattern::Lateral {
            left: Child::new(GraphPattern::empty_bgp()),
            right: Child::new(GraphPattern::Join {
                left: Child::new(unit_join()),
                right: Child::new(unit_join()),
            }),
        };
        let mut shapes = ShapeRegistry::new();
        shapes.register("root join", Arc::new(RootJoin));
        let mut ctx = EvalCtx::new(&dataset).with_shapes(&shapes);
        let answer = eval(&pattern, &mut ctx).expect("copied root Join answer");
        assert_eq!(answer.rows.len(), 1);
        assert_eq!(ctx.temporary_positive_numberings, 1);
    }

    #[test]
    fn nested_lateral_contained_failure_restores_all_entered_parents() {
        use crate::shapes::{
            ShapeEstimate, ShapeOffer, ShapeOperator, ShapeProvider, ShapeRegistry, ShapeRequest,
            ShapeRuntime,
        };

        struct PanicJoin;
        impl ShapeProvider for PanicJoin {
            fn offer(
                &self,
                request: ShapeRequest<'_>,
                _: &crate::WorkspaceCapability,
            ) -> Result<Option<ShapeOffer>, EvalError> {
                let GraphPattern::Join { left, right } = request.pattern else {
                    return Ok(None);
                };
                if matches!(&**left, GraphPattern::Join { .. })
                    && matches!(&**right, GraphPattern::Join { .. })
                {
                    return Ok(Some(ShapeOffer::from_shared(
                        "panic in copied join",
                        Arc::new(Self),
                        ShapeEstimate::default(),
                    )));
                }
                Ok(None)
            }
        }
        impl ShapeOperator for PanicJoin {
            fn execute(&self, _: &mut dyn ShapeRuntime) -> Result<(), EvalError> {
                panic!("nested copied LATERAL child unwinds");
            }
        }

        let dataset = RdfDatasetBuilder::new().freeze().expect("empty dataset");
        let unit_join = || GraphPattern::Join {
            left: Child::new(GraphPattern::empty_bgp()),
            right: Child::new(GraphPattern::empty_bgp()),
        };
        let copied_root = GraphPattern::Join {
            left: Child::new(unit_join()),
            right: Child::new(unit_join()),
        };
        let inner = GraphPattern::Lateral {
            left: Child::new(GraphPattern::empty_bgp()),
            right: Child::new(copied_root),
        };
        let outer = GraphPattern::Lateral {
            left: Child::new(GraphPattern::empty_bgp()),
            right: Child::new(inner),
        };
        let pattern = GraphPattern::Slice {
            inner: Child::new(outer),
            start: 0,
            length: Some(1),
        };
        let mut shapes = ShapeRegistry::new();
        shapes.register("panic in copied join", Arc::new(PanicJoin));
        let mut ctx = EvalCtx::new(&dataset).with_shapes(&shapes);
        let original_ledger = (ctx.ledger_node, ctx.node_facts);
        let error = eval(&pattern, &mut ctx).expect_err("host panic is contained");
        assert!(error.to_string().contains("physical shape"), "{error}");
        assert!(ctx.cap_pushdown.is_none());
        assert!(ctx.cap_at.is_none());
        assert_eq!((ctx.ledger_node, ctx.node_facts), original_ledger);
        assert!(ctx.correlated_node_maps.last().is_none());
        assert!(ctx.deferred_exists.is_none());
        assert!(ctx.active_copied_pattern.is_none());
        assert!(
            ctx.evidence_search
                .as_ref()
                .is_none_or(|search| search.is_empty())
        );
        let answered = eval(&GraphPattern::empty_bgp(), &mut ctx).expect("context is reusable");
        assert_eq!(answered.rows.len(), 1);
    }

    #[test]
    fn temporary_positive_numbering_restores_nested_success_and_error_scopes() {
        let dataset = RdfDatasetBuilder::new().freeze().expect("empty dataset");
        let outer = GraphPattern::Join {
            left: Child::new(GraphPattern::empty_bgp()),
            right: Child::new(GraphPattern::empty_bgp()),
        };
        let source = crate::plan::Tree::build(&outer);
        let mut ctx = EvalCtx::new(&*dataset);
        ctx.install_plan(&source);
        ctx.positive_shape = Some(source.handle());
        let key = source.handle().key();
        for fail in [false, true] {
            let inner = GraphPattern::Join {
                left: Child::new(GraphPattern::empty_bgp()),
                right: Child::new(if fail {
                    GraphPattern::Service {
                        name: NamedNodePattern::NamedNode(
                            NamedNode::new("http://example.org/unavailable").expect("service IRI"),
                        ),
                        inner: Child::new(GraphPattern::empty_bgp()),
                        silent: false,
                    }
                } else {
                    GraphPattern::empty_bgp()
                }),
            };
            let result = eval_evaluated(&inner, &mut ctx);
            assert_eq!(result.is_err(), fail);
            assert_eq!(
                ctx.positive_shape
                    .as_ref()
                    .map(crate::plan::PlanHandle::key),
                Some(key)
            );
            assert_eq!(
                ctx.plan.as_ref().map(crate::plan::PlanHandle::key),
                Some(key)
            );
            assert_eq!(ctx.plan_node(&outer), Some(crate::plan::NodeId::ROOT));
        }
        ctx.positive_shape = None;
        let leaf = GraphPattern::empty_bgp();
        ctx.temporary_positive_numberings = 0;
        eval_evaluated(&leaf, &mut ctx).expect("unit leaf");
        eval_evaluated(&outer, &mut ctx).expect("source-known join");
        assert_eq!(ctx.temporary_positive_numberings, 0);
        assert!(ctx.positive_shape.is_none());
    }

    #[test]
    fn temporary_positive_numbering_restores_after_a_caught_unwind() {
        let dataset = RdfDatasetBuilder::new().freeze().expect("empty dataset");
        let outer = GraphPattern::Join {
            left: Child::new(GraphPattern::empty_bgp()),
            right: Child::new(GraphPattern::empty_bgp()),
        };
        let source = crate::plan::Tree::build(&outer);
        let mut ctx = EvalCtx::new(&*dataset);
        ctx.install_plan(&source);
        ctx.positive_shape = Some(source.handle());
        let key = source.handle().key();
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let copied = outer.clone();
            let tree = crate::plan::Tree::build(&copied);
            let mut guard = ctx.enter_positive_shape(tree.handle());
            assert_eq!(guard.positive_region(&copied), Some(false));
            let nested = outer.clone();
            eval_evaluated(&nested, &mut guard).expect("nested unit bag");
            assert_eq!(
                guard
                    .positive_shape
                    .as_ref()
                    .map(crate::plan::PlanHandle::key),
                Some(tree.handle().key())
            );
            panic!("caller unwinds while a temporary tree is alive");
        }));
        assert!(caught.is_err());
        assert_eq!(
            ctx.positive_shape
                .as_ref()
                .map(crate::plan::PlanHandle::key),
            Some(key)
        );
        assert_eq!(
            ctx.plan.as_ref().map(crate::plan::PlanHandle::key),
            Some(key)
        );
        let answered = eval_evaluated(&outer, &mut ctx).expect("context remains reusable");
        let Evaluated::Complete(rows) = answered else {
            panic!("unit bag completes")
        };
        assert_eq!(rows.rows.len(), 1);
    }

    #[test]
    fn detached_scope_tokens_restore_nested_map_and_shape_in_lifo_order() {
        let dataset = RdfDatasetBuilder::new().freeze().expect("empty dataset");
        let pattern = GraphPattern::empty_bgp();
        let tree = crate::plan::Tree::build(&pattern);
        let mut ctx = EvalCtx::new(&*dataset);
        let outer = ctx
            .begin_substituted_exists(Some(crate::expr::SubstitutionSourceMap::default()), None)
            .expect("outer map admitted");
        let inner = ctx
            .begin_substituted_exists(Some(crate::expr::SubstitutionSourceMap::default()), None)
            .expect("inner map admitted");
        let positive = ctx.begin_positive_shape(tree.handle());
        assert!(ctx.in_substituted_exists);
        assert_eq!(ctx.correlated_node_maps.iter().count(), 2);
        assert!(ctx.positive_shape.is_some());

        positive.restore(&mut ctx);
        inner.restore(&mut ctx);
        assert!(ctx.positive_shape.is_none());
        assert!(ctx.in_substituted_exists);
        assert_eq!(ctx.correlated_node_maps.iter().count(), 1);
        outer.restore(&mut ctx);
        assert!(!ctx.in_substituted_exists);
        assert!(ctx.deferred_exists.is_none());
        assert_eq!(ctx.correlated_node_maps.iter().count(), 0);
    }

    #[test]
    fn late_values_reservation_stops_at_the_first_over_budget_identity() {
        use purrdf_sparql_algebra::{BlankNode, GroundTerm, SparqlParser};

        const INPUTS: usize = 128;
        let dataset = RdfDatasetBuilder::new().freeze().expect("empty source");
        let mut query = SparqlParser::new()
            .parse_query("SELECT (BNODE() AS ?fresh) WHERE {}")
            .expect("allocation query");
        let Query::Select { pattern, .. } = &mut query else {
            panic!("SELECT form");
        };
        *pattern = GraphPattern::Join {
            left: pattern.clone().into(),
            right: GraphPattern::Values {
                variables: vec![Variable::new("input")],
                bindings: (0..INPUTS)
                    .map(|index| {
                        vec![Some(GroundTerm::BlankNode(BlankNode::new(format!(
                            "late{index:04}"
                        ))))]
                    })
                    .collect(),
            }
            .into(),
        };
        let state = Arc::new(GovernorState::new(
            &crate::QueryGovernors::UNBOUNDED.with_max_scratch_bytes(0),
        ));
        let mut ctx = EvalCtx::new(dataset.as_ref()).with_governors(Arc::clone(&state));
        let outcome = evaluate_query_evaluated(&query, &mut ctx)
            .expect("admission exhaustion remains a governor outcome");
        assert!(matches!(outcome, EvaluatedOutcome::Truncated { .. }));
        assert_eq!(ctx.bnode_counter, 0, "the allocator never started");
        assert_eq!(
            ctx.scratch.minted_bytes(),
            40,
            "only the first eight-byte label was retained"
        );
        assert_eq!(
            state.tripped(),
            Some(TrippedGovernor::Budget {
                dimension: purrdf_core::ResourceDimension::ScratchBytes,
                limit: 0,
                consumed: 40,
            })
        );
        // Each input costs a retained eight-byte label and an owned blank;
        // the independent fresh result costs a six-byte label and owned blank.
        let required = INPUTS as u64 * 80 + 76;
        for limit in [required, required + 1] {
            let state = Arc::new(GovernorState::new(
                &crate::QueryGovernors::UNBOUNDED.with_max_scratch_bytes(limit),
            ));
            let mut ctx = EvalCtx::new(dataset.as_ref()).with_governors(Arc::clone(&state));
            let EvaluatedOutcome::Complete(Outcome::Solutions(rows)) =
                evaluate_query_evaluated(&query, &mut ctx)
                    .expect("inclusive input reservation budget")
            else {
                panic!("all injected inputs and the allocator complete");
            };
            assert_eq!(rows.rows.len(), INPUTS);
            assert_eq!(state.tripped(), None);
            assert_eq!(
                state.consumed_in(purrdf_core::ResourceDimension::ScratchBytes),
                required
            );
        }
    }

    #[test]
    fn arena_clear_replacement_and_independent_copy_preserve_shared_scratch_accounting() {
        use purrdf_sparql_algebra::SparqlParser;
        let dataset = RdfDatasetBuilder::new().freeze().expect("empty source");
        let query = SparqlParser::new()
            .parse_query("SELECT (BNODE() AS ?blank) WHERE {}")
            .expect("allocation query");
        for mode in ["clear", "replace", "copy"] {
            let state = Arc::new(GovernorState::new(&crate::QueryGovernors::METERED));
            let mut ctx = EvalCtx::new(dataset.as_ref()).with_governors(Arc::clone(&state));
            assert!(matches!(
                evaluate_query_evaluated(&query, &mut ctx).expect("first run"),
                EvaluatedOutcome::Complete(_)
            ));
            assert_eq!(
                state.consumed_in(purrdf_core::ResourceDimension::ScratchBytes),
                76
            );
            match mode {
                "clear" => ctx.scratch.clear(),
                "replace" => ctx.scratch = ScratchInterner::default(),
                "copy" => ctx.scratch = ctx.scratch.clone(),
                _ => unreachable!("enumerated arena transitions"),
            }
            assert!(matches!(
                evaluate_query_evaluated(&query, &mut ctx).expect("second run"),
                EvaluatedOutcome::Complete(_)
            ));
            let expected = if mode == "copy" { 228 } else { 152 };
            assert_eq!(
                state.consumed_in(purrdf_core::ResourceDimension::ScratchBytes),
                expected,
                "{mode}"
            );
            ctx.charge_scratch_growth().expect("repeated checkpoint");
            assert_eq!(
                state.consumed_in(purrdf_core::ResourceDimension::ScratchBytes),
                expected,
                "no double charge after {mode}"
            );
        }
        let original = Arc::new(GovernorState::new(&crate::QueryGovernors::METERED));
        let mut ctx = EvalCtx::new(dataset.as_ref()).with_governors(Arc::clone(&original));
        evaluate_query_evaluated(&query, &mut ctx).expect("initial receipt");
        ctx = ctx.with_governors(Arc::clone(&original));
        evaluate_query_evaluated(&query, &mut ctx).expect("same receipt, another allocation");
        assert_eq!(
            original.consumed_in(purrdf_core::ResourceDimension::ScratchBytes),
            152,
            "reattaching the same Arc preserves previously charged growth"
        );
        let replacement = Arc::new(GovernorState::new(&crate::QueryGovernors::METERED));
        ctx = ctx.with_governors(Arc::clone(&replacement));
        evaluate_query_evaluated(&query, &mut ctx).expect("new receipt, retained arena");
        assert_eq!(
            replacement.consumed_in(purrdf_core::ResourceDimension::ScratchBytes),
            228,
            "the new receipt accounts both retained blanks and its new allocation"
        );
        assert_eq!(
            original.consumed_in(purrdf_core::ResourceDimension::ScratchBytes),
            152,
            "a new receipt cannot change the old evidence"
        );
    }

    #[test]
    fn bnode_mint_prefix_rejects_an_illegal_prefix() {
        let ds = RdfDatasetBuilder::new().freeze().expect("freeze empty");
        for illegal in ["a b", "-lead", "<urn:x>", "a\tb", "a/b"] {
            let err = EvalCtx::new(&ds)
                .with_bnode_mint_prefix(illegal)
                .expect_err(&format!("{illegal:?} must be rejected"));
            assert!(
                matches!(&err, EvalError::NativeDiagnostic(diagnostic)
                    if diagnostic.kind() == crate::error::NativeDiagnosticKind::Config),
                "{illegal:?} -> {err:?}"
            );
            assert!(
                err.to_string().contains(illegal) || err.to_string().contains("prefix"),
                "error message should name the problem: {err}"
            );
        }
    }

    #[test]
    fn bnode_mint_prefix_accepts_a_shapes_style_prefix() {
        // The exact shape `focus_tag` (crates/shapes/src/rules.rs) mints:
        // leading `f`, alphanumeric/`-`-hex-escaped body, trailing `_`.
        let ds = RdfDatasetBuilder::new().freeze().expect("freeze empty");
        let ctx = EvalCtx::new(&ds)
            .with_bnode_mint_prefix("f2d616263-2d_")
            .expect("shapes-style prefix must be accepted");
        assert_eq!(ctx.bnode_mint_prefix.as_deref(), Some("f2d616263-2d_"));
    }

    #[test]
    fn unrecognized_version_is_refused_at_evaluation_admission() {
        use purrdf_sparql_algebra::SparqlParser;

        let ds = RdfDatasetBuilder::new().freeze().expect("freeze empty");
        let query = SparqlParser::new()
            .parse_query("VERSION \"0.9\"\nSELECT * WHERE { ?s ?p ?o }")
            .expect("VERSION is syntax-only; any string parses");
        let mut ctx = EvalCtx::new(&ds);
        let err = evaluate_query(&query, &mut ctx).expect_err("unrecognized VERSION is refused");
        assert!(matches!(err, EvalError::Unsupported { .. }), "got {err:?}");
        assert!(
            err.to_string().contains("0.9"),
            "error should name the declared version: {err}"
        );
    }

    #[test]
    fn recognized_versions_evaluate_normally() {
        use purrdf_sparql_algebra::SparqlParser;

        let ds = RdfDatasetBuilder::new().freeze().expect("freeze empty");
        for version in ["1.2", "1.2-basic"] {
            let query = SparqlParser::new()
                .parse_query(&format!(
                    "VERSION \"{version}\"\nSELECT * WHERE {{ ?s ?p ?o }}"
                ))
                .expect("parse");
            let mut ctx = EvalCtx::new(&ds);
            let outcome = evaluate_query(&query, &mut ctx)
                .unwrap_or_else(|e| panic!("VERSION {version:?} must evaluate: {e}"));
            assert!(
                matches!(outcome, Outcome::Solutions(seq) if seq.is_empty()),
                "empty dataset yields no solutions"
            );
        }
    }

    #[test]
    fn basic_profile_refuses_a_triple_term_and_names_it() {
        use purrdf_sparql_algebra::SparqlParser;

        let ds = RdfDatasetBuilder::new().freeze().expect("freeze empty");
        let query = SparqlParser::new()
            .parse_query(
                "VERSION \"1.2-basic\"\n\
                 PREFIX : <http://example.org/>\n\
                 SELECT * WHERE { ?r :reifies <<( ?s ?p ?o )>> }",
            )
            .expect("triple terms parse under any VERSION (syntax-only)");
        let mut ctx = EvalCtx::new(&ds);
        let err = evaluate_query(&query, &mut ctx)
            .expect_err("a triple term outside the Basic profile is refused");
        assert!(matches!(err, EvalError::Unsupported { .. }), "got {err:?}");
        assert!(
            err.to_string().contains("triple term"),
            "error should name the offending construct: {err}"
        );
    }

    #[test]
    fn basic_profile_answers_a_within_profile_query() {
        use purrdf_sparql_algebra::SparqlParser;

        let mut b = RdfDatasetBuilder::new();
        let s = b.intern_iri("http://example.org/s").unwrap();
        let p = b.intern_iri("http://example.org/p").unwrap();
        let o = b.intern_iri("http://example.org/o").unwrap();
        b.push_quad(s, p, o, None).unwrap();
        let ds = b.freeze().expect("freeze");

        let query = SparqlParser::new()
            .parse_query(
                "VERSION \"1.2-basic\"\n\
                 SELECT * WHERE { ?s ?p ?o . FILTER(BOUND(?s)) }",
            )
            .expect("parse");
        let mut ctx = EvalCtx::new(&ds);
        let outcome = evaluate_query(&query, &mut ctx)
            .expect("a query that stays inside the Basic profile still answers");
        assert!(
            matches!(outcome, Outcome::Solutions(seq) if seq.len() == 1),
            "expected the one matching solution"
        );
    }

    #[test]
    fn full_profile_version_is_unaffected_by_the_basic_gate() {
        use purrdf_sparql_algebra::SparqlParser;

        let ds = RdfDatasetBuilder::new().freeze().expect("freeze empty");
        let query = SparqlParser::new()
            .parse_query(
                "VERSION \"1.2\"\n\
                 PREFIX : <http://example.org/>\n\
                 SELECT * WHERE { ?r :reifies <<( ?s ?p ?o )>> }",
            )
            .expect("parse");
        let mut ctx = EvalCtx::new(&ds);
        let outcome = evaluate_query(&query, &mut ctx)
            .expect("VERSION \"1.2\" admits triple terms; the Basic gate never runs");
        assert!(
            matches!(outcome, Outcome::Solutions(seq) if seq.is_empty()),
            "empty dataset yields no solutions"
        );
    }

    /// A declared `VERSION` never subtracts this engine's first-party
    /// extensions — see [`admit_version`]'s "Why a declared `VERSION` does not
    /// subtract this engine's extensions" for the reasoning this test pins.
    ///
    /// The quad-producing `CONSTRUCT` template is the load-bearing example: it
    /// is a documented PurRDF extension that SPARQL 1.2 does not define, and
    /// the same query must evaluate identically whether it declares `"1.2"`,
    /// declares `"1.2-basic"`, or declares nothing. Asserting all three in ONE
    /// test is the point: the specification's §4.3.1 conformance chain makes
    /// `"1.2"` a superset of `"1.2-basic"`, so a future gate that refused the
    /// extension under `"1.2"` while [`crate::basic_profile`] kept admitting it
    /// would invert that chain — and would fail here rather than ship.
    #[test]
    fn declared_version_12_admits_the_quad_construct_extension() {
        use purrdf_core::TermRef;
        use purrdf_sparql_algebra::SparqlParser;

        const TARGET: &str = "http://example.org/out";

        let mut b = RdfDatasetBuilder::new();
        let s = b.intern_iri("http://example.org/s").unwrap();
        let p = b.intern_iri("http://example.org/p").unwrap();
        let o = b.intern_iri("http://example.org/o").unwrap();
        b.push_quad(s, p, o, None).unwrap();
        let ds = b.freeze().expect("freeze");

        // Every version label this engine recognizes, plus the undeclared case.
        for prologue in ["VERSION \"1.2\"\n", "VERSION \"1.2-basic\"\n", ""] {
            let query = SparqlParser::new()
                .parse_query(&format!(
                    "{prologue}CONSTRUCT GRAPH <{TARGET}> {{ ?s ?p ?o }} WHERE {{ ?s ?p ?o }}"
                ))
                .unwrap_or_else(|e| panic!("{prologue:?} must parse: {e}"));
            let mut ctx = EvalCtx::new(&ds);
            let outcome = evaluate_query(&query, &mut ctx).unwrap_or_else(|e| {
                panic!(
                    "a declared VERSION must not refuse the quad-producing CONSTRUCT \
                     ({prologue:?}): {e}"
                )
            });
            let Outcome::Graph(out) = outcome else {
                panic!("CONSTRUCT yields a graph result");
            };
            // Admitted AND evaluated with its extension semantics intact: the one
            // statement lands in the named graph, not silently in the default one.
            assert_eq!(out.quad_count(), 1, "{prologue:?}");
            let quad = out.quads().next().expect("the one instantiated statement");
            let graph = quad
                .g
                .unwrap_or_else(|| panic!("{prologue:?}: emitted a default-graph triple"));
            assert!(
                matches!(out.as_ref().resolve(graph), TermRef::Iri(iri) if iri == TARGET),
                "{prologue:?}: the statement landed in the wrong graph"
            );
        }
    }

    #[test]
    fn empty_bgp_is_the_unit_sequence() {
        let ds = RdfDatasetBuilder::new().freeze().expect("freeze empty");
        let mut ctx = EvalCtx::new(&ds);
        let seq = eval(&GraphPattern::Bgp { patterns: vec![] }, &mut ctx).expect("empty BGP");
        // The identity table Z: exactly one solution that binds nothing.
        assert_eq!(seq.len(), 1);
        assert!(seq.schema.is_empty());
    }

    #[test]
    fn lateral_of_units_is_the_unit_sequence() {
        let ds = RdfDatasetBuilder::new().freeze().expect("freeze empty");
        let mut ctx = EvalCtx::new(&ds);
        // LATERAL(Z, Z): the left unit table drives one substituted evaluation of
        // the right unit table, merging to a single binding-nothing solution.
        let pattern = GraphPattern::Lateral {
            left: Child::new(GraphPattern::Bgp { patterns: vec![] }),
            right: Child::new(GraphPattern::Bgp { patterns: vec![] }),
        };
        let seq = eval(&pattern, &mut ctx).expect("LATERAL of units");
        assert_eq!(seq.len(), 1);
        assert!(seq.schema.is_empty());
    }

    #[test]
    fn filter_exists_builds_inner_index_once_across_outer_rows() {
        use purrdf_sparql_algebra::{
            Expression, NamedNode, NamedNodePattern, TermPattern, TriplePattern, Variable,
        };

        // Three typed subjects; two carry a :stereo, one does not — the class-without-stereotype
        // anti-join shape: the outer var `?class` appears in the inner ONLY in a BGP
        // triple position (no expression correlation), so the uncorrelated fast path
        // is taken and the inner index must be reused across the three outer rows.
        let mut b = RdfDatasetBuilder::new();
        let ty = b
            .intern_iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#type")
            .unwrap();
        let cls = b.intern_iri("http://ex/Class").unwrap();
        let stereo = b.intern_iri("http://ex/stereo").unwrap();
        let a = b.intern_iri("http://ex/a").unwrap();
        let bb = b.intern_iri("http://ex/b").unwrap();
        let c = b.intern_iri("http://ex/c").unwrap();
        let s = b.intern_iri("http://ex/S").unwrap();
        b.push_quad(a, ty, cls, None).unwrap();
        b.push_quad(bb, ty, cls, None).unwrap();
        b.push_quad(c, ty, cls, None).unwrap();
        b.push_quad(a, stereo, s, None).unwrap();
        b.push_quad(bb, stereo, s, None).unwrap();
        let ds = b.freeze().expect("freeze");

        let vp = |n: &str| TermPattern::Variable(Variable::new(n));
        let pred = |iri: &str| NamedNodePattern::NamedNode(NamedNode::new_unchecked(iri));
        let bgp = |s, p, o| GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: s,
                predicate: p,
                object: o,
            }],
        };

        // outer: ?class a ?ctype (3 rows). inner: ?class :stereo ?st.
        let outer = bgp(
            vp("class"),
            pred("http://www.w3.org/1999/02/22-rdf-syntax-ns#type"),
            vp("ctype"),
        );
        let inner = bgp(vp("class"), pred("http://ex/stereo"), vp("st"));
        let outer_for_low_level_check = outer.clone();
        let inner_for_low_level_check = inner.clone();
        let filter = GraphPattern::Filter {
            expr: Expression::Exists(Child::new(inner)),
            inner: Child::new(outer),
        };

        let mut ctx = EvalCtx::new(&ds);
        let seq = eval(&filter, &mut ctx).expect("filter exists");
        // EXISTS keeps the two subjects with a :stereo (a, b); drops c.
        assert_eq!(seq.len(), 2);

        // The `ctx.exists_inner_cache.len()` check this test used to make against
        // `ctx` directly no longer applies: this EXISTS reaches no unsafe builtin,
        // so `expr::eval_filter` routes it through
        // `crate::parallel::par_chunk_try_map_init`, which runs the per-row loop on
        // a FORKED child context (`EvalCtx::fork_for_worker`), not `ctx` itself —
        // even below the parallel threshold, exactly one child is forked and reused
        // across every outer row. So the cache still builds exactly once per query,
        // just on that (discarded-after-use) child rather than on `ctx`. Reproduce
        // the same shape here directly (drive `eval_ebv` for each outer row over one
        // shared ctx, exactly as the child's per-row loop does) to keep exercising
        // the "no per-row index rebuild" invariant.
        let mut child_ctx = EvalCtx::new(&ds);
        let outer_seq = eval(&outer_for_low_level_check, &mut child_ctx).expect("outer bgp");
        let exists_expr = Expression::Exists(Child::new(inner_for_low_level_check));
        let mut kept = 0;
        for row in &outer_seq.rows {
            if crate::expr::eval_ebv(&exists_expr, row, &outer_seq.schema, &mut child_ctx)
                .expect("ebv")
                == Some(true)
            {
                kept += 1;
            }
        }
        assert_eq!(kept, 2);
        assert_eq!(
            child_ctx.exists_inner_cache.len(),
            1,
            "the inner pattern AND its probe index were built exactly once despite \
             three outer rows — the per-row index rebuild is gone"
        );
    }

    #[test]
    fn schema_fingerprint_distinguishes_variable_lists() {
        use purrdf_sparql_algebra::Variable;
        let s = |names: &[&str]| VarSchema::from_vars(names.iter().map(|n| Variable::new(*n)));
        // Order matters, separator prevents boundary collisions, equal lists match.
        assert_ne!(
            schema_fingerprint(&s(&["a", "b"])),
            schema_fingerprint(&s(&["b", "a"]))
        );
        assert_ne!(
            schema_fingerprint(&s(&["ab", "c"])),
            schema_fingerprint(&s(&["a", "bc"]))
        );
        assert_eq!(
            schema_fingerprint(&s(&["x", "y"])),
            schema_fingerprint(&s(&["x", "y"]))
        );
    }

    /// Determinism smoke test: a query exercising BGP, JOIN, a
    /// non-filtered OPTIONAL, and MINUS evaluated once with the parallel path
    /// FORCED (via [`crate::parallel::force_parallel_for_test`]) and once with
    /// the sequential path FORCED must produce byte-identical `Vec<Solution>`
    /// rows (schema and row order both). This is a narrower, faster-running
    /// tripwire than the full [`crate::parallel_determinism_gate`] sweep — it
    /// catches an ordering regression in any of those four read-only nodes
    /// immediately, something the conformance suite's multiset comparisons
    /// would not.
    #[test]
    fn parallel_and_sequential_paths_agree_bit_for_bit() {
        use purrdf_sparql_algebra::{
            NamedNode, NamedNodePattern, TermPattern, TriplePattern, Variable,
        };

        // :a :knows :b . :b :knows :c .
        // :a :likes :cake . :b :likes :tea . :c :likes :juice .
        // :tea :extra :hot .
        // :a :bad :x .
        let mut b = RdfDatasetBuilder::new();
        let knows = b.intern_iri("http://ex/knows").unwrap();
        let likes = b.intern_iri("http://ex/likes").unwrap();
        let extra = b.intern_iri("http://ex/extra").unwrap();
        let bad = b.intern_iri("http://ex/bad").unwrap();
        let a = b.intern_iri("http://ex/a").unwrap();
        let bb = b.intern_iri("http://ex/b").unwrap();
        let c = b.intern_iri("http://ex/c").unwrap();
        let cake = b.intern_iri("http://ex/cake").unwrap();
        let tea = b.intern_iri("http://ex/tea").unwrap();
        let juice = b.intern_iri("http://ex/juice").unwrap();
        let hot = b.intern_iri("http://ex/hot").unwrap();
        let x = b.intern_iri("http://ex/x").unwrap();
        b.push_quad(a, knows, bb, None).unwrap();
        b.push_quad(bb, knows, c, None).unwrap();
        b.push_quad(a, likes, cake, None).unwrap();
        b.push_quad(bb, likes, tea, None).unwrap();
        b.push_quad(c, likes, juice, None).unwrap();
        b.push_quad(tea, extra, hot, None).unwrap();
        b.push_quad(a, bad, x, None).unwrap();
        let ds = b.freeze().expect("freeze");

        let vp = |n: &str| TermPattern::Variable(Variable::new(n));
        let pred = |iri: &str| NamedNodePattern::NamedNode(NamedNode::new_unchecked(iri));
        let bgp = |s, p, o| GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: s,
                predicate: p,
                object: o,
            }],
        };

        // { ?x :knows ?y } JOIN { ?y :likes ?z } OPTIONAL { ?z :extra ?w } MINUS { ?x :bad ?v }
        let knows_bgp = bgp(vp("x"), pred("http://ex/knows"), vp("y"));
        let likes_bgp = bgp(vp("y"), pred("http://ex/likes"), vp("z"));
        let join = GraphPattern::Join {
            left: Child::new(knows_bgp),
            right: Child::new(likes_bgp),
        };
        let extra_bgp = bgp(vp("z"), pred("http://ex/extra"), vp("w"));
        let optional = GraphPattern::LeftJoin {
            left: Child::new(join),
            right: Child::new(extra_bgp),
            expression: None,
        };
        let bad_bgp = bgp(vp("x"), pred("http://ex/bad"), vp("v"));
        let pattern = GraphPattern::Minus {
            left: Child::new(optional),
            right: Child::new(bad_bgp),
        };

        let run = |forced: bool| {
            let _guard = crate::parallel::force_parallel_for_test(forced);
            let mut ctx = EvalCtx::new(&ds);
            let seq = eval(&pattern, &mut ctx).expect("eval");
            (seq.schema.vars().to_vec(), seq.rows)
        };

        let (schema_par, rows_par) = run(true);
        let (schema_seq, rows_seq) = run(false);

        assert_eq!(
            schema_par, schema_seq,
            "schema must match regardless of path"
        );
        assert_eq!(
            rows_par, rows_seq,
            "parallel and sequential paths must produce byte-identical row order"
        );
        // Sanity: the MINUS removes the x=a row (it has a :bad edge); only the
        // x=b/y=c/z=juice row (with ?w unbound, no :extra match) survives.
        assert_eq!(rows_seq.len(), 1);
    }

    /// Determinism smoke test: `FILTER(REGEX(...) && ?a > k)` — the
    /// `b_scan_filter` bench shape — evaluated once with the parallel path FORCED
    /// and once with the sequential path FORCED must produce byte-identical rows.
    #[test]
    fn filter_regex_and_numeric_forced_parallel_and_sequential_agree() {
        use purrdf_core::RdfLiteral;
        use purrdf_sparql_algebra::{
            Expression, Function, Literal, NamedNode, NamedNodePattern, TermPattern, TriplePattern,
            Variable,
        };

        use purrdf_xsd::datatype::XSD_INTEGER as XINT;

        let mut b = RdfDatasetBuilder::new();
        let name = b.intern_iri("http://ex/name").unwrap();
        let age = b.intern_iri("http://ex/age").unwrap();
        let p1 = b.intern_iri("http://ex/p1").unwrap();
        let p2 = b.intern_iri("http://ex/p2").unwrap();
        let p3 = b.intern_iri("http://ex/p3").unwrap();
        let name1 = b.intern_literal(RdfLiteral::simple("Name1002")).unwrap();
        let name2 = b.intern_literal(RdfLiteral::simple("Name1003")).unwrap();
        let name3 = b.intern_literal(RdfLiteral::simple("Name2002")).unwrap();
        let typed_int = |v: &str| RdfLiteral {
            lexical_form: v.to_owned(),
            datatype: Some(XINT.to_owned()),
            language: None,
            direction: None,
        };
        let age1 = b.intern_literal(typed_int("45")).unwrap();
        let age2 = b.intern_literal(typed_int("30")).unwrap();
        let age3 = b.intern_literal(typed_int("50")).unwrap();
        b.push_quad(p1, name, name1, None).unwrap();
        b.push_quad(p1, age, age1, None).unwrap();
        b.push_quad(p2, name, name2, None).unwrap();
        b.push_quad(p2, age, age2, None).unwrap();
        b.push_quad(p3, name, name3, None).unwrap();
        b.push_quad(p3, age, age3, None).unwrap();
        let ds = b.freeze().expect("freeze");

        let vp = |n: &str| TermPattern::Variable(Variable::new(n));
        let pred = |iri: &str| NamedNodePattern::NamedNode(NamedNode::new_unchecked(iri));
        let bgp = |s, p, o| GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: s,
                predicate: p,
                object: o,
            }],
        };

        let name_bgp = bgp(vp("x"), pred("http://ex/name"), vp("n"));
        let age_bgp = bgp(vp("x"), pred("http://ex/age"), vp("a"));
        let join = GraphPattern::Join {
            left: Child::new(name_bgp),
            right: Child::new(age_bgp),
        };

        let regex = Expression::FunctionCall(
            Function::Regex,
            vec![
                Expression::Variable(Variable::new("n")),
                Expression::Literal(Literal::new_simple("^Name1[0-9][0-9]2$")),
            ]
            .into(),
        );
        let numeric = Expression::Greater(
            Child::new(Expression::Variable(Variable::new("a"))),
            Child::new(Expression::Literal(Literal::new_typed(
                "40",
                NamedNode::new_unchecked(XINT),
            ))),
        );
        let cond = Expression::and(regex, numeric);
        let pattern = GraphPattern::Filter {
            expr: cond,
            inner: Child::new(join),
        };

        let run = |forced: bool| {
            let _guard = crate::parallel::force_parallel_for_test(forced);
            let mut ctx = EvalCtx::new(&ds);
            let seq = eval(&pattern, &mut ctx).expect("eval");
            (seq.schema.vars().to_vec(), seq.rows)
        };

        let (schema_par, rows_par) = run(true);
        let (schema_seq, rows_seq) = run(false);

        assert_eq!(
            schema_par, schema_seq,
            "schema must match regardless of path"
        );
        assert_eq!(
            rows_par, rows_seq,
            "parallel and sequential FILTER paths must produce byte-identical row order"
        );
        // Only p1 (`Name1002`, age 45) satisfies both the regex and the numeric bound.
        assert_eq!(rows_seq.len(), 1);
    }

    /// Determinism smoke test: `FILTER EXISTS { ... }` evaluated once with
    /// the parallel FILTER path FORCED and once with the sequential path FORCED
    /// must produce byte-identical rows. `EXISTS` reaches no stateful builtin, so
    /// [`crate::parallel::is_parallel_safe`] must accept it.
    #[test]
    fn filter_exists_forced_parallel_and_sequential_agree() {
        use purrdf_sparql_algebra::{
            Expression, NamedNode, NamedNodePattern, TermPattern, TriplePattern, Variable,
        };

        // :a, :b carry a :stereo; :c does not.
        let mut b = RdfDatasetBuilder::new();
        let ty = b
            .intern_iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#type")
            .unwrap();
        let cls = b.intern_iri("http://ex/Class").unwrap();
        let stereo = b.intern_iri("http://ex/stereo").unwrap();
        let a = b.intern_iri("http://ex/a").unwrap();
        let bb = b.intern_iri("http://ex/b").unwrap();
        let c = b.intern_iri("http://ex/c").unwrap();
        let s = b.intern_iri("http://ex/S").unwrap();
        b.push_quad(a, ty, cls, None).unwrap();
        b.push_quad(bb, ty, cls, None).unwrap();
        b.push_quad(c, ty, cls, None).unwrap();
        b.push_quad(a, stereo, s, None).unwrap();
        b.push_quad(bb, stereo, s, None).unwrap();
        let ds = b.freeze().expect("freeze");

        let vp = |n: &str| TermPattern::Variable(Variable::new(n));
        let pred = |iri: &str| NamedNodePattern::NamedNode(NamedNode::new_unchecked(iri));
        let bgp = |s, p, o| GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: s,
                predicate: p,
                object: o,
            }],
        };

        let outer = bgp(
            vp("class"),
            pred("http://www.w3.org/1999/02/22-rdf-syntax-ns#type"),
            vp("ctype"),
        );
        let inner = bgp(vp("class"), pred("http://ex/stereo"), vp("st"));
        let pattern = GraphPattern::Filter {
            expr: Expression::Exists(Child::new(inner)),
            inner: Child::new(outer),
        };

        let run = |forced: bool| {
            let _guard = crate::parallel::force_parallel_for_test(forced);
            let mut ctx = EvalCtx::new(&ds);
            let seq = eval(&pattern, &mut ctx).expect("eval");
            (seq.schema.vars().to_vec(), seq.rows)
        };

        let (schema_par, rows_par) = run(true);
        let (schema_seq, rows_seq) = run(false);

        assert_eq!(
            schema_par, schema_seq,
            "schema must match regardless of path"
        );
        assert_eq!(
            rows_par, rows_seq,
            "parallel and sequential FILTER EXISTS paths must produce byte-identical row order"
        );
        // EXISTS keeps the two subjects with a :stereo (a, b); drops c.
        assert_eq!(rows_seq.len(), 2);
    }

    /// Determinism smoke test: `OPTIONAL { ... FILTER ... }` (the inline
    /// `LeftJoin` filter, [`crate::binop`]'s `left_outer_join_filtered`) evaluated
    /// once with the parallel path FORCED and once with the sequential path FORCED
    /// must produce byte-identical rows, including left-alone padded rows for a
    /// left solution whose only compatible right row fails the filter.
    #[test]
    fn optional_filter_forced_parallel_and_sequential_agree() {
        use purrdf_sparql_algebra::{
            Expression, NamedNode, NamedNodePattern, TermPattern, TriplePattern, Variable,
        };

        use purrdf_xsd::datatype::XSD_INTEGER as XINT;

        // :a :knows :b (age 50) — passes the OPTIONAL filter (age > 40).
        // :a :knows :c (age 10) — right row exists but fails the filter ⇒ left-alone.
        let mut b = RdfDatasetBuilder::new();
        let knows = b.intern_iri("http://ex/knows").unwrap();
        let age = b.intern_iri("http://ex/age").unwrap();
        let a = b.intern_iri("http://ex/a").unwrap();
        let bb = b.intern_iri("http://ex/b").unwrap();
        let c = b.intern_iri("http://ex/c").unwrap();
        let age50 = b
            .intern_literal(purrdf_core::RdfLiteral {
                lexical_form: "50".to_owned(),
                datatype: Some(XINT.to_owned()),
                language: None,
                direction: None,
            })
            .unwrap();
        let age10 = b
            .intern_literal(purrdf_core::RdfLiteral {
                lexical_form: "10".to_owned(),
                datatype: Some(XINT.to_owned()),
                language: None,
                direction: None,
            })
            .unwrap();
        b.push_quad(a, knows, bb, None).unwrap();
        b.push_quad(a, knows, c, None).unwrap();
        b.push_quad(bb, age, age50, None).unwrap();
        b.push_quad(c, age, age10, None).unwrap();
        let ds = b.freeze().expect("freeze");

        let vp = |n: &str| TermPattern::Variable(Variable::new(n));
        let pred = |iri: &str| NamedNodePattern::NamedNode(NamedNode::new_unchecked(iri));
        let bgp = |s, p, o| GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: s,
                predicate: p,
                object: o,
            }],
        };

        // left = { ?x :knows ?y }: the two rows (x=a,y=b) and (x=a,y=c) exercise
        // both "filter passes" (b, age 50) and "compatible right row exists but
        // fails the filter ⇒ left-alone" (c, age 10) in one shape.
        let left = bgp(vp("x"), pred("http://ex/knows"), vp("y"));
        let right = bgp(vp("y"), pred("http://ex/age"), vp("a"));
        let cond = Expression::Greater(
            Child::new(Expression::Variable(Variable::new("a"))),
            Child::new(Expression::Literal(
                purrdf_sparql_algebra::Literal::new_typed("40", NamedNode::new_unchecked(XINT)),
            )),
        );
        let pattern = GraphPattern::LeftJoin {
            left: Child::new(left),
            right: Child::new(right),
            expression: Some(cond),
        };

        let run = |forced: bool| {
            let _guard = crate::parallel::force_parallel_for_test(forced);
            let mut ctx = EvalCtx::new(&ds);
            let seq = eval(&pattern, &mut ctx).expect("eval");
            (seq.schema.vars().to_vec(), seq.rows)
        };

        let (schema_par, rows_par) = run(true);
        let (schema_seq, rows_seq) = run(false);

        assert_eq!(
            schema_par, schema_seq,
            "schema must match regardless of path"
        );
        assert_eq!(
            rows_par, rows_seq,
            "parallel and sequential OPTIONAL-FILTER paths must produce byte-identical row order"
        );
        // x=a/y=b/age=50 passes the filter; x=a/y=c fails it and falls back to a
        // left-alone row (y/a unbound) — two rows total.
        assert_eq!(rows_seq.len(), 2);
    }

    // -----------------------------------------------------------------------
    // The partial-lift channel, end to end
    // -----------------------------------------------------------------------

    /// A [`crate::StopSignal`] that fires on its `n`-th poll and latches thereafter.
    ///
    /// A latched-from-the-start signal only ever truncates the first node, which proves
    /// nothing about the lift; firing part-way through is what puts committed rows in the
    /// evaluator's hands at the moment it stops.
    #[derive(Debug)]
    struct StopOnPoll {
        /// Polls remaining before the signal fires.
        remaining: std::sync::atomic::AtomicU64,
    }

    impl crate::StopSignal for StopOnPoll {
        fn poll(&self) -> Option<purrdf_core::StopCause> {
            // `try_update` (the non-deprecated name for this atomic) postdates the
            // workspace MSRV floor, so the original name is kept here.
            #[allow(deprecated)]
            let previous = self
                .remaining
                .fetch_update(
                    std::sync::atomic::Ordering::Relaxed,
                    std::sync::atomic::Ordering::Relaxed,
                    |left| Some(left.saturating_sub(1)),
                )
                .unwrap_or(0);
            // Latching: once the countdown reaches zero it stays there, so every later
            // poll answers the same cause.
            (previous == 0).then_some(purrdf_core::StopCause::Cancelled)
        }
    }

    /// The fixture for the channel tests: a two-hop `knows` chain with `likes` edges, so
    /// a LATERAL over it emits one block per left row and a truncation lands between
    /// blocks.
    fn chain_dataset() -> Arc<RdfDataset> {
        let mut b = RdfDatasetBuilder::new();
        let knows = b.intern_iri("https://example.org/knows").unwrap();
        let likes = b.intern_iri("https://example.org/likes").unwrap();
        let a = b.intern_iri("https://example.org/a").unwrap();
        let bb = b.intern_iri("https://example.org/b").unwrap();
        let c = b.intern_iri("https://example.org/c").unwrap();
        let tea = b.intern_iri("https://example.org/tea").unwrap();
        let cake = b.intern_iri("https://example.org/cake").unwrap();
        b.push_quad(a, knows, bb, None).unwrap();
        b.push_quad(bb, knows, c, None).unwrap();
        b.push_quad(a, likes, tea, None).unwrap();
        b.push_quad(bb, likes, cake, None).unwrap();
        b.push_quad(c, likes, tea, None).unwrap();
        b.freeze().expect("freeze")
    }

    /// `LATERAL { ?x :knows ?y } { ?y :likes ?z }`: the right side is evaluated once per
    /// left row, which is the commit boundary the channel is tested at.
    fn lateral_plan() -> GraphPattern {
        use purrdf_sparql_algebra::{NamedNode, NamedNodePattern, TermPattern, TriplePattern};
        let vp = |n: &str| TermPattern::Variable(Variable::new(n));
        let pred = |iri: &str| NamedNodePattern::NamedNode(NamedNode::new_unchecked(iri));
        let bgp = |s, p, o| GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: s,
                predicate: p,
                object: o,
            }],
        };
        GraphPattern::Lateral {
            left: Child::new(bgp(vp("x"), pred("https://example.org/knows"), vp("y"))),
            right: Child::new(bgp(vp("y"), pred("https://example.org/likes"), vp("z"))),
        }
    }

    #[test]
    fn a_certified_partial_is_always_a_prefix_of_the_ungoverned_answer() {
        // The certificate's whole purpose, exercised through production code: for every
        // point at which the execution can be stopped, whatever crosses as a certified
        // lower bound must be an initial segment of what the ungoverned run returns.
        // A fabricated row — one the true answer does not contain — fails this at the
        // first budget that produces it.
        let ds = chain_dataset();
        let plan = lateral_plan();

        let mut ctx = EvalCtx::new(&ds);
        let full = eval(&plan, &mut ctx).expect("ungoverned");
        assert!(!full.rows.is_empty(), "the fixture must produce rows");

        let mut saw_partial_with_rows = false;
        let mut saw_complete = false;
        // Upper end raised from the pre-Values-Insertion 30: each `LATERAL` left row
        // now evaluates `Join(Bgp, Values)` on the right (Values Insertion's leaf
        // join, `crate::expr::substitute_pattern`) instead of a single term-rewritten
        // `Bgp`, so completing the fixture's rows costs a few more node-entry polls
        // than before. The exact count is an implementation detail; the margin is
        // generous rather than tight.
        //
        // NOT tightened back by the shared-str term-text change (`SubstitutionRow`'s
        // term text now lives behind `Arc<str>` — see `purrdf_sparql_algebra::
        // NamedNode`'s doc): that removed per-leaf TEXT allocation, but the governor
        // polls PLAN NODES, and the extra `Join`/`Values` node this test's bound
        // widening accounts for is still built once per left row regardless — the
        // node COUNT this bound tracks is unchanged by making that node's content
        // cheap to construct.
        for budget in 1..=40_u64 {
            let signal = Arc::new(StopOnPoll {
                remaining: std::sync::atomic::AtomicU64::new(budget),
            });
            let governors = crate::QueryGovernors::UNBOUNDED.with_stop_signal(signal);
            let state = Arc::new(GovernorState::new(&governors));
            let mut ctx = EvalCtx::new(&ds).with_governors(state);

            match eval_evaluated(&plan, &mut ctx).expect("governed eval") {
                Evaluated::Complete(seq) => {
                    saw_complete = true;
                    assert_eq!(
                        seq.rows, full.rows,
                        "a completed governed run must be byte-identical to the \
                         ungoverned one"
                    );
                }
                Evaluated::Truncated(truncation) => {
                    assert_eq!(
                        truncation.bound(),
                        crate::governor::soundness::SpineClass::Certain,
                        "every node on this plan's spine is prefix-monotone"
                    );
                    let rows = truncation
                        .certain_rows()
                        .expect("a lower bound carries its rows");
                    assert!(
                        rows.rows.len() <= full.rows.len()
                            && full.rows[..rows.rows.len()] == rows.rows[..],
                        "budget {budget}: the certified rows must be an initial segment \
                         of the true answer, not merely a subset of it"
                    );
                    saw_partial_with_rows |= !rows.rows.is_empty();
                }
            }
        }

        assert!(
            saw_complete,
            "the largest budgets must let the query finish, or the test proves nothing \
             about the complete path"
        );
        assert!(
            saw_partial_with_rows,
            "some budget must stop the execution with rows already committed, or the \
             lift is never exercised"
        );
    }

    #[test]
    fn an_already_latched_stop_signal_truncates_before_any_work() {
        let ds = chain_dataset();
        let plan = lateral_plan();
        let flag = crate::CancellationFlag::new();
        flag.cancel();
        let governors = crate::QueryGovernors::UNBOUNDED.with_stop_signal(Arc::new(flag));
        let state = Arc::new(GovernorState::new(&governors));
        let mut ctx = EvalCtx::new(&ds).with_governors(state);

        let Evaluated::Truncated(truncation) =
            eval_evaluated(&plan, &mut ctx).expect("governed eval")
        else {
            panic!("a latched stop signal must truncate the first node entered");
        };
        assert_eq!(
            truncation.tripped(),
            TrippedGovernor::Stopped {
                cause: purrdf_core::StopCause::Cancelled,
            }
        );
        assert!(truncation.rows().is_empty());
        assert_eq!(
            truncation
                .rows()
                .schema
                .vars()
                .iter()
                .map(Variable::as_str)
                .collect::<Vec<_>>(),
            ["x", "y", "z"],
            "an early stop preserves the algebra's projected columns"
        );
        assert_eq!(
            truncation.bound(),
            crate::governor::soundness::SpineClass::Certain,
            "the empty bag is a sound lower bound"
        );

        // The completion-only entry point refuses to hand a partial back as an answer.
        let flag = crate::CancellationFlag::new();
        flag.cancel();
        let governors = crate::QueryGovernors::UNBOUNDED.with_stop_signal(Arc::new(flag));
        let mut governed =
            EvalCtx::new(&ds).with_governors(Arc::new(GovernorState::new(&governors)));
        assert!(
            eval(&plan, &mut governed).is_err(),
            "a truncation reaching the completion-only entry point must be refused"
        );
    }
}

/// The syntactic schema against a recursive reading of the same algebra, over generated
/// shapes, and at a depth no recursive reading could reach on a small stack.
#[cfg(test)]
mod syntactic_schema_tests {
    use purrdf_sparql_algebra::{
        AggregateExpression, AggregateFunction, Chain, Child, Expression, GraphPattern, NamedNode,
        NamedNodePattern, PropertyFunctionCall, PropertyPathExpression, TermPattern, TriplePattern,
        Variable,
    };

    use super::syntactic_schema;
    use crate::solution::VarSchema;

    // ── The recursive reference ────────────────────────────────────────────────────

    fn reference_term(term: &TermPattern, schema: &mut VarSchema) {
        match term {
            TermPattern::Variable(variable) => {
                schema.push(variable.clone());
            }
            TermPattern::Triple(triple) => reference_triple(triple, schema),
            TermPattern::NamedNode(_) | TermPattern::BlankNode(_) | TermPattern::Literal(_) => {}
        }
    }

    fn reference_triple(triple: &TriplePattern, schema: &mut VarSchema) {
        reference_term(&triple.subject, schema);
        if let NamedNodePattern::Variable(variable) = &triple.predicate {
            schema.push(variable.clone());
        }
        reference_term(&triple.object, schema);
    }

    fn reference(pattern: &GraphPattern) -> VarSchema {
        match pattern {
            GraphPattern::Bgp { patterns } => {
                let mut schema = VarSchema::default();
                for pattern in patterns {
                    reference_triple(pattern, &mut schema);
                }
                schema
            }
            GraphPattern::Path {
                subject, object, ..
            } => {
                let mut schema = VarSchema::default();
                reference_term(subject, &mut schema);
                reference_term(object, &mut schema);
                schema
            }
            GraphPattern::Join { left, right }
            | GraphPattern::LeftJoin { left, right, .. }
            | GraphPattern::Lateral { left, right }
            | GraphPattern::Apply { left, right, .. } => reference(left).union(&reference(right)),
            GraphPattern::Union { arms } => {
                arms.iter().fold(VarSchema::default(), |schema, arm| {
                    schema.union(&reference(arm))
                })
            }
            GraphPattern::Minus { left, .. } => reference(left),
            GraphPattern::Distinct { inner } | GraphPattern::Reduced { inner } => {
                VarSchema::from_vars(
                    reference(inner)
                        .vars()
                        .iter()
                        .filter(|v| !v.is_hidden())
                        .cloned(),
                )
            }
            GraphPattern::Filter { inner, .. }
            | GraphPattern::OrderBy { inner, .. }
            | GraphPattern::Slice { inner, .. }
            | GraphPattern::Service { inner, .. } => reference(inner),
            GraphPattern::Graph { name, inner } => {
                let mut schema = reference(inner);
                if let NamedNodePattern::Variable(variable) = name {
                    schema.push(variable.clone());
                }
                schema
            }
            GraphPattern::Extend {
                inner, variable, ..
            } => {
                let mut schema = reference(inner);
                schema.push(variable.clone());
                schema
            }
            GraphPattern::Unfold {
                inner,
                element,
                companion,
                ..
            } => {
                let mut schema = reference(inner);
                schema.push(element.clone());
                if let Some(companion) = companion {
                    schema.push(companion.clone());
                }
                schema
            }
            GraphPattern::Values { variables, .. } | GraphPattern::Project { variables, .. } => {
                VarSchema::from_vars(variables.iter().cloned())
            }
            GraphPattern::ProjectStar { variables, .. } => {
                VarSchema::from_vars(variables.iter().cloned())
            }
            GraphPattern::Group {
                variables,
                aggregates,
                ..
            } => {
                let mut schema = VarSchema::from_vars(variables.iter().cloned());
                for (variable, _) in aggregates {
                    schema.push(variable.clone());
                }
                schema
            }
            GraphPattern::PropertyFunction(call) => {
                let mut schema = VarSchema::default();
                for term in call.subject_args.iter().chain(&call.object_args) {
                    reference_term(term, &mut schema);
                }
                schema
            }
        }
    }

    // ── A deterministic shape generator ────────────────────────────────────────────

    const NAMES: [&str; 6] = ["a", "b", "c", "d", "e", "f"];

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

        fn variable(&mut self) -> Variable {
            let index = self.choose(NAMES.len() + 1);
            NAMES
                .get(index)
                .map_or_else(|| Variable::hidden("join"), |name| Variable::new(*name))
        }

        fn variables(&mut self) -> Vec<Variable> {
            (0..self.choose(4)).map(|_| self.variable()).collect()
        }
    }

    fn iri(local: &str) -> NamedNode {
        NamedNode::new_unchecked(format!("http://example.org/{local}"))
    }

    fn predicate(choices: &mut Choices) -> NamedNodePattern {
        if choices.choose(3) == 0 {
            NamedNodePattern::Variable(choices.variable())
        } else {
            NamedNodePattern::NamedNode(iri("p"))
        }
    }

    fn term(choices: &mut Choices) -> TermPattern {
        match choices.choose(if choices.budget > 0 { 4 } else { 3 }) {
            0 => TermPattern::NamedNode(iri("n")),
            1 | 2 => TermPattern::Variable(choices.variable()),
            _ => {
                choices.budget -= 1;
                TermPattern::Triple(Child::new(triple(choices)))
            }
        }
    }

    fn triple(choices: &mut Choices) -> TriplePattern {
        TriplePattern {
            subject: term(choices),
            predicate: predicate(choices),
            object: term(choices),
        }
    }

    fn aggregate(choices: &mut Choices) -> (Variable, AggregateExpression) {
        (
            choices.variable(),
            AggregateExpression::new(
                AggregateFunction::Count,
                Vec::new(),
                Vec::new(),
                Vec::new(),
                false,
            )
            .expect("a bare COUNT is a well-formed aggregate"),
        )
    }

    fn pattern(choices: &mut Choices) -> GraphPattern {
        if !choices.spend() {
            return GraphPattern::Bgp {
                patterns: vec![triple(choices)],
            };
        }
        let expression = Expression::Variable(Variable::new("v"));
        match choices.choose(21) {
            0 | 1 => GraphPattern::Bgp {
                patterns: (0..choices.choose(3)).map(|_| triple(choices)).collect(),
            },
            2 => GraphPattern::Path {
                subject: term(choices),
                path: PropertyPathExpression::NamedNode(iri("p")),
                object: term(choices),
            },
            3 => GraphPattern::Join {
                left: Child::new(pattern(choices)),
                right: Child::new(pattern(choices)),
            },
            4 => GraphPattern::LeftJoin {
                left: Child::new(pattern(choices)),
                right: Child::new(pattern(choices)),
                expression: None,
            },
            5 => GraphPattern::Lateral {
                left: Child::new(pattern(choices)),
                right: Child::new(pattern(choices)),
            },
            6 => GraphPattern::Union {
                arms: Chain::try_from(
                    (0..2 + choices.choose(2))
                        .map(|_| pattern(choices))
                        .collect::<Vec<_>>(),
                )
                .expect("at least two arms"),
            },
            7 => GraphPattern::Minus {
                left: Child::new(pattern(choices)),
                right: Child::new(pattern(choices)),
            },
            8 => GraphPattern::Filter {
                expr: expression,
                inner: Child::new(pattern(choices)),
            },
            9 => GraphPattern::OrderBy {
                inner: Child::new(pattern(choices)),
                expression: Vec::new(),
            },
            10 => GraphPattern::Distinct {
                inner: Child::new(pattern(choices)),
            },
            11 => GraphPattern::Reduced {
                inner: Child::new(pattern(choices)),
            },
            12 => GraphPattern::Slice {
                inner: Child::new(pattern(choices)),
                start: 0,
                length: None,
            },
            13 => GraphPattern::Graph {
                name: predicate(choices),
                inner: Child::new(pattern(choices)),
            },
            14 => GraphPattern::Service {
                name: NamedNodePattern::NamedNode(iri("endpoint")),
                inner: Child::new(pattern(choices)),
                silent: false,
            },
            15 => GraphPattern::Extend {
                inner: Child::new(pattern(choices)),
                variable: choices.variable(),
                expression,
            },
            16 => GraphPattern::Unfold {
                inner: Child::new(pattern(choices)),
                expression,
                element: choices.variable(),
                companion: (choices.choose(2) == 0).then(|| choices.variable()),
            },
            17 => GraphPattern::Values {
                variables: choices.variables(),
                bindings: Vec::new(),
            },
            18 => GraphPattern::Project {
                inner: Child::new(pattern(choices)),
                variables: choices.variables(),
            },
            19 => GraphPattern::Group {
                inner: Child::new(pattern(choices)),
                variables: choices.variables(),
                aggregates: (0..choices.choose(3)).map(|_| aggregate(choices)).collect(),
            },
            _ => GraphPattern::PropertyFunction(PropertyFunctionCall {
                iri: "http://example.org/rel".to_owned(),
                subject_args: (0..choices.choose(3)).map(|_| term(choices)).collect(),
                object_args: (0..choices.choose(3)).map(|_| term(choices)).collect(),
            }),
        }
    }

    // ── The tests ──────────────────────────────────────────────────────────────────

    /// The fold derives exactly the schema the recursion derives — the same columns in
    /// the same order — for every generated shape.
    #[test]
    fn the_fold_agrees_with_its_recursive_reference_on_generated_shapes() {
        let mut widths = std::collections::BTreeSet::new();
        for seed in 0..500_u64 {
            let mut choices = Choices::new(seed);
            let shape = pattern(&mut choices);
            let ours = syntactic_schema(&shape);
            let expected = reference(&shape);
            assert_eq!(*ours, expected, "seed {seed}: {shape:?}");
            assert_eq!(ours.vars(), expected.vars(), "seed {seed}: {shape:?}");
            widths.insert(ours.len());
        }
        assert!(
            widths.len() > 3,
            "the generator produces schemas of several widths ({widths:?})"
        );
    }

    /// A pattern under a hundred thousand `DISTINCT`s, a join spine of that height with
    /// a fresh column at every level, and a quoted triple nested a hundred thousand deep
    /// each derive their schema on a 128 KiB stack.
    #[test]
    fn a_hundred_thousand_level_shape_is_derived_on_a_128_kib_thread() {
        const DEPTH: usize = 100_000;
        let (shallow, wide, quoted) = purrdf_stack::on_stack(128 * 1024, || {
            let leaf = || GraphPattern::Bgp {
                patterns: vec![TriplePattern {
                    subject: TermPattern::Variable(Variable::new("s")),
                    predicate: NamedNodePattern::NamedNode(iri("p")),
                    object: TermPattern::Variable(Variable::new("o")),
                }],
            };
            let mut distinct = leaf();
            let mut spine = leaf();
            let mut term = TermPattern::Variable(Variable::new("deep"));
            for level in 0..DEPTH {
                distinct = GraphPattern::Distinct {
                    inner: Child::new(distinct),
                };
                spine = GraphPattern::Join {
                    left: Child::new(spine),
                    right: Child::new(GraphPattern::Extend {
                        inner: Child::new(leaf()),
                        variable: Variable::new(format!("x{level}")),
                        expression: Expression::Variable(Variable::new("s")),
                    }),
                };
                term = TermPattern::Triple(Child::new(TriplePattern {
                    subject: TermPattern::NamedNode(iri("n")),
                    predicate: NamedNodePattern::NamedNode(iri("p")),
                    object: term,
                }));
            }
            let quoted = GraphPattern::Bgp {
                patterns: vec![TriplePattern {
                    subject: TermPattern::Variable(Variable::new("s")),
                    predicate: NamedNodePattern::Variable(Variable::new("p")),
                    object: term,
                }],
            };
            (
                syntactic_schema(&distinct).vars().to_vec(),
                syntactic_schema(&spine).len(),
                syntactic_schema(&quoted).vars().to_vec(),
            )
        })
        .expect("spawn");
        assert_eq!(shallow, [Variable::new("s"), Variable::new("o")]);
        assert_eq!(wide, 2 + DEPTH);
        assert_eq!(
            quoted,
            [
                Variable::new("s"),
                Variable::new("p"),
                Variable::new("deep")
            ]
        );
    }
}
