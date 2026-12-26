// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The native [`SparqlEngine`] implementation and its parse-memoizing plan cache.
//!
//! [`NativeSparqlEngine`] is the single required impl of the `purrdf-core`
//! `SparqlEngine` seam on the query path. Ordinary query entry points accept operationally
//! infallible [`DatasetView`] backends such as [`RdfDataset`] and validated pack
//! views. Lazy backends that can fail during execution use the distinct
//! [`FallibleDatasetView`] entry points, which return a completeness certificate or
//! a typed operational failure with evidence.
//!
//! One entry point per outcome type, and per-call governors only. The ordinary `query*`
//! methods are exactly ungoverned and exactly complete; a caller that wants execution
//! ceilings names them at the call
//! ([`NativeSparqlEngine::query_governed`]) and receives a [`GovernedOutcome`], which
//! distinguishes a complete result from an exhausted budget with certified partial
//! answers. No governor state is ever held on the engine.
//!
//! The bounded [`PlanCache`] memoizes parsing and registry admission. Callers can
//! also prepare compiler-produced algebra directly and share its immutable plan
//! across worker-local engines without retaining a global evaluation lock.

mod bounded_workspace;
mod evidence_answer;
mod result_stream;
pub use result_stream::{FallibleSelectStreamError, SelectStreamError};
mod select_cursor;
pub use select_cursor::{FallibleSelectCursor, FallibleSelectSettlement, PreparedSelectCursor};
pub(crate) mod coordinates;
pub(crate) use coordinates::now as prepare_coordinate_now;
pub use coordinates::{
    ExecutionCoordinateObserver, ExecutionSources, QueryCoordinates, ReceiptError,
    SuppliedQueryCoordinates,
};
mod graph_build;
pub use graph_build::{FallibleGraphBuildResult, GraphBuildError, GraphBuildStats};

use std::cell::RefCell;
use std::sync::Arc;

use crate::execution::PreparedExecution;
use purrdf_core::{
    DatasetView, FallibleDatasetView, GraphMatch, MutableDataset, RdfDataset, RdfDiagnostic,
    SparqlEngine, SparqlRequest, SparqlResult, TermValue, ViewOperationStatus,
};
use purrdf_sparql_algebra::{ParserOptions, Query, SparqlParser, Variable};

use crate::dataset_spec::ActiveDataset;
use crate::eval::{
    EvalCtx, EvalOptions, EvaluatedOutcome, LossVocabulary, Outcome, StandpointPredicates,
    evaluate_query_evaluated_over, evaluate_query_over, query_pattern,
};
use crate::governor::ledger::ChargeLedger;
use crate::governor::soundness::SpineClass;
use crate::governor::{GovernorState, NonMonotoneBarrier, QueryExplanation, QueryGovernors};
use crate::interned::{InternedGoverned, InternedOutcome, InternedRequest, InternedSolutions};
use crate::join_plan::DistinctPlanning;
use crate::plan_cache::{BoundedCache, BoundedOrderCache};
use crate::plan_memory::{PlanCharge, PlanMemoryObserver};
use crate::substitute::Prebindings;
use crate::update::{GraphResolver, UpdateAbort, eval_update};
use crate::xpath_regex::Selection;
use crate::{
    BudgetExhausted, CompleteSparqlResult, FallibleScopedResult, FallibleSparqlError,
    FallibleSparqlResult, GovernedEvidence, GovernedFallibleOutcome, GovernedFallibleSparqlResult,
    GovernedOutcome, GovernedUpdateOutcome, PartialAnswers, PartialSparqlResult, RelationIdentity,
};
use crate::{CacheLimits, CacheStats};

mod prepared_fallible;

/// The prepared request and the original measuring account shared by EXPLAIN entries.
#[derive(Clone, Copy)]
struct ExplanationExecution<'a> {
    prepared: &'a PreparedQuery,
    substitutions: Prebindings<'a>,
    state: &'a crate::workspace::SharedWorkspace<GovernorState>,
    certify_bounds: bool,
}

type MeasuredPlan = (
    QueryExplanation,
    Option<crate::governor::ledger::CertifiedBounds>,
);

#[derive(Clone, Copy)]
enum PlanSurveyMode {
    Admission,
    Explain,
    ExplainWithBounds,
}

#[derive(Clone, Copy)]
struct PlanSurveyContext<'a, 'providers> {
    relations: &'a crate::property_fn::PropertyFunctionRegistry<'providers>,
    factorized_count: bool,
    factorized_distinct: bool,
}

impl<'a, 'providers> PlanSurveyContext<'a, 'providers> {
    fn new(
        options: &QueryOptions<'a, 'providers>,
        prebindings: bool,
        evidence_source: bool,
    ) -> Self {
        let relations = options.property_functions();
        Self {
            relations,
            // Admission of the original shape cannot assume a rewritten GROUP
            // still has a plain, disconnected BGP as its input.
            factorized_count: !prebindings
                && crate::join_plan::DisjointBgp::allows(
                    relations,
                    options.env.shapes(),
                    evidence_source,
                ),
            factorized_distinct: false,
        }
    }

    /// A row cursor does not use the retained SELECT executor.
    const fn retained(mut self) -> Self {
        self.factorized_distinct = self.factorized_count;
        self
    }

    fn distinct_planning<D: DatasetView>(self, query: &Query) -> DistinctPlanning {
        if self.factorized_distinct
            && matches!(query, Query::Select { .. })
            && Sequencing::for_view::<D>() == Sequencing::Free
        {
            DistinctPlanning::Factorized
        } else {
            DistinctPlanning::Ordinary
        }
    }
}

/// A reusable key buffer retains its original array's admission. Replacement
/// uses the current invocation's capability while the old array remains alive.
#[derive(Debug, Default)]
struct PlanKeyScratch {
    bytes: Vec<u8>,
    allocation: Option<crate::WorkspaceAllocation>,
}

impl PlanKeyScratch {
    fn reserve(
        &mut self,
        capacity: usize,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<(), crate::EvalError> {
        workspace.reserve_vec(&mut self.bytes, &mut self.allocation, capacity)
    }
}

/// Immutable cache identities use the existing native shared owner and original
/// admitted byte array. Recency clones only this shared identity.
#[derive(Debug, Clone)]
struct PreparedCacheKey(crate::workspace::SharedWorkspace<crate::workspace::AdmittedVec<u8>>);

impl PreparedCacheKey {
    fn copy_from(
        bytes: &[u8],
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Self, crate::EvalError> {
        let mut owned = crate::workspace::AdmittedVec::with_capacity(bytes.len(), workspace)?;
        for byte in bytes {
            owned.push(*byte)?;
        }
        Ok(Self(crate::workspace::SharedWorkspace::new_admitted(
            owned, workspace,
        )?))
    }

    fn len(&self) -> usize {
        self.0.len()
    }

    fn retained_size_bytes(&self) -> usize {
        self.len()
            .saturating_add(crate::workspace::SharedWorkspace::<
                crate::workspace::AdmittedVec<u8>,
            >::control_bytes())
    }
}

impl std::borrow::Borrow<[u8]> for PreparedCacheKey {
    fn borrow(&self) -> &[u8] {
        &self.0
    }
}

impl PartialEq for PreparedCacheKey {
    fn eq(&self, other: &Self) -> bool {
        self.0[..] == other.0[..]
    }
}
impl Eq for PreparedCacheKey {}
impl std::hash::Hash for PreparedCacheKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&self.0[..], state);
    }
}

/// A native parse publishes its original containers and grant as one consuming
/// carrier. Lexical SharedText leaves retain their independent original owners.
#[derive(Debug)]
pub(crate) struct AdmittedQuery {
    query: Query,
    allocation: crate::WorkspaceAllocation,
    live_bytes: usize,
}

impl AdmittedQuery {
    pub(crate) fn into_parts(self) -> (Query, crate::WorkspaceAllocation, usize) {
        (self.query, self.allocation, self.live_bytes)
    }
}

type PreparedHandle = crate::workspace::SharedWorkspace<PreparedQuery>;

/// Every failure destroys partial payloads before their original native frame.
struct PreparingQuery {
    query: Query,
    source: Option<Box<Query>>,
    source_schema: Option<crate::solution::SharedSchema>,
    relations: String,
    aggregates: String,
    frame: crate::workspace::LexicalFrame,
}

/// A parsed, ready-to-evaluate query (the cached unit of the [`PlanCache`]).
#[derive(Debug)]
pub struct PreparedQuery {
    coordinate_identity: std::sync::OnceLock<purrdf_hash::hex::Digest32>,
    /// Mathematical laws, carrier bindings and selected numerical policy.
    geo: purrdf_geo_kernel::GeoQueryIdentity,
    /// The parsed algebra. Private — see [`Self::query`] for why, and for the
    /// guarantee that privacy buys.
    query: Query,
    /// The algebra as parsed, before preparation joined each assignment of a
    /// pre-bound name with the bound value; `None` when that rewrite changed nothing.
    /// See [`Self::source_query`].
    source: Option<Box<Query>>,
    /// The source SELECT's visible column order when admission changes it. This
    /// is egress metadata, never a projection barrier inside the algebra.
    source_schema: Option<crate::solution::SharedSchema>,
    /// The identity of the property-function registry this plan was parsed and
    /// feasibility-ordered against — empty when there was none.
    ///
    /// Carried on the plan rather than left implicit because a plan and a registry can
    /// DISAGREE, and the disagreement is silent in the worst direction: a plan parsed
    /// with no registry lowered a registered relation's predicate to an ordinary triple
    /// pattern, so handing that plan to a governed entry along with the registry would
    /// evaluate a BGP scan that matches nothing and answer the empty bag. The
    /// prepared-plan entries compare this against the registry in their
    /// [`QueryOptions`] and refuse the mismatch (see
    /// [`NativeSparqlEngine::query_prepared_governed_view`]), which turns the one
    /// remaining way to reach that wrong answer into a diagnostic.
    relations: String,
    /// The identity of the custom-aggregate registry this plan was parsed and
    /// admitted against — empty when there was none. The exact twin of
    /// [`Self::relations`], for the exact same reason: a plan admitted a
    /// `Custom` aggregate call against ONE registry (its arity checked, its
    /// registration confirmed) must not silently run against ANOTHER registry
    /// that happens to resolve the same IRI to a DIFFERENT aggregate — see
    /// `check_plan_matches_relations`, which now checks this alongside
    /// [`Self::relations`].
    aggregates: String,
    memory: PlanCharge,
    /// The numbered tree of [`Self::query`], built on the first evaluation of this plan
    /// and shared by every later one. See [`crate::plan::PlanCache`].
    pub(crate) plan: crate::plan::PlanCache,
    /// Retained payload bytes measured through the original native memory owner.
    measured_retained_bytes: Option<usize>,
    // Parsed/rewrite containers die before their original allocation grant.
    _allocation: Option<crate::WorkspaceAllocation>,
}

/// A contextual plan whose initial bindings have already been compiled.
///
/// Its execution entry accepts no ordinary request substitutions: contextual and
/// ordinary prebinding are separate, deliberately typed admission contracts.
#[derive(Clone, Debug)]
pub struct PreparedRdflibQuery {
    prepared: Arc<PreparedQuery>,
    projection_names: Option<Vec<String>>,
}

impl PreparedRdflibQuery {
    /// The admitted, immutable contextual algebra.
    #[must_use]
    pub fn query(&self) -> &Query {
        self.prepared.query()
    }

    /// Conservative retained storage, using the shared prepared-plan accounting.
    #[must_use]
    pub fn retained_size_bytes(&self) -> usize {
        self.prepared
            .retained_size_bytes()
            .saturating_add(size_of::<Self>())
            .saturating_add(self.projection_names.as_ref().map_or(0, |names| {
                names
                    .capacity()
                    .saturating_mul(size_of::<String>())
                    .saturating_add(
                        names
                            .iter()
                            .map(String::capacity)
                            .fold(0, usize::saturating_add),
                    )
            }))
    }

    fn publish(&self, mut result: SparqlResult) -> SparqlResult {
        if let Some(names) = &self.projection_names
            && let SparqlResult::Solutions { variables, .. } = &mut result
        {
            variables.clone_from(names);
        }
        result
    }
}

impl PreparedQuery {
    /// Apply the evaluator's VERSION and language profile checks before
    /// executing this plan through another query backend.
    ///
    /// # Errors
    /// Returns a diagnostic for an unknown version or an excluded construct.
    pub fn admit_version(&self) -> Result<(), RdfDiagnostic> {
        crate::eval::admit_version(crate::eval::AdmittedRequest::Query(self.query()))
            .map_err(|error| EvaluationFailure::from(error).into_diagnostic())
    }

    /// The laws, binding identity and execution policy this plan was prepared under.
    #[must_use]
    pub const fn geo_identity(&self) -> purrdf_geo_kernel::GeoQueryIdentity {
        self.geo
    }
    /// Structurally admit and feasibility-order algebra a caller built or rewrote.
    ///
    /// This uses the same term, row, registry and call checks as
    /// [`NativeSparqlEngine::prepare_algebra`]. It neither renders query text nor
    /// reparses it. Pass the registries under which the rewrite will execute;
    /// their identities are retained with the admitted plan.
    ///
    /// The admitted algebra is read-only after this returns — see [`Self::query`].
    /// Call this constructor again to admit and order a changed query; there is no
    /// way to edit one in place.
    ///
    /// # Errors
    ///
    /// Refuses malformed algebra, unregistered or invalid calls, infeasible
    /// property-function orders, and registry declaration panics. Diagnostics
    /// identify the algebra, property-function or aggregate admission failure.
    pub fn rewritten(query: Query, options: &QueryOptions<'_, '_>) -> Result<Self, RdfDiagnostic> {
        Self::from_algebra::<false>(query, options, &PlanMemoryObserver::default())
    }

    /// Whether this plan has the shape
    /// [`NativeSparqlEngine::open_call_cursor`] reads one row per pull: a `SELECT`
    /// over the default dataset whose pattern is one property-function call under
    /// nothing but projections, `OFFSET`-free `LIMIT`s, variable-renaming `BIND`s and
    /// `FILTER`s it can evaluate row by row — see
    /// [`CallReadShape::read_on_demand`](crate::CallReadShape::read_on_demand).
    ///
    /// A question about the algebra and nothing else. It resolves no relation and
    /// opens nothing, so `true` says the plan *can* be read on demand, not that the
    /// open will succeed: the open still makes every refusal the governed lane makes
    /// (an unregistered relation, an undeclared mode, a relation that refuses). And
    /// `false` is never a refusal of the query: the governed lane reads every such
    /// plan exactly as before, all of it before its first row is readable.
    ///
    /// Asked of the plan rather than of where its text came from, because the
    /// shape is what decides whether one invocation held open *is* the answer. A
    /// caller's hand-written `SELECT ?c WHERE { (?c) <pf> ("q") FILTER(?c != <x>) }`
    /// is that shape exactly as a rendered one is; a text with a join or an
    /// `ORDER BY` is not, whoever wrote it.
    #[must_use]
    pub fn is_call_read(&self) -> bool {
        self.call_read_shape()
            .is_ok_and(|shape| shape.read_on_demand().is_ok())
    }

    /// The calls this plan's answer is drawn from — which of them each projected
    /// column's values come from, and whether the plan is one call read on demand.
    ///
    /// The one description [`Self::is_call_read`] and
    /// [`NativeSparqlEngine::open_call_cursor`] read, handed out whole: a composition
    /// layer that asks a column's call a second question reads the call here, as this
    /// plan admitted it, rather than parsing the text again.
    ///
    /// # Errors
    ///
    /// [`CallReadRefusal`](crate::CallReadRefusal) naming a form other than `SELECT`.
    pub fn call_read_shape(&self) -> Result<crate::CallReadShape<'_>, crate::CallReadRefusal> {
        crate::CallReadShape::of(&self.query)
    }

    fn from_algebra<const CONTEXTUAL: bool>(
        query: Query,
        options: &QueryOptions<'_, '_>,
        memory: &PlanMemoryObserver,
    ) -> Result<Self, RdfDiagnostic> {
        let planned = admit_algebra_with::<CONTEXTUAL>(
            &query,
            options.property_functions(),
            options.aggregates(),
            &crate::DetHashSet::default(),
        )?;
        let relations = crate::property_fn_plan::registry_fingerprint(options.property_functions())
            .map_err(|e| {
                RdfDiagnostic::error(
                    eval_diagnostic_code(&e, "native-sparql-property-function"),
                    e.to_string(),
                )
            })?;
        let aggregates =
            crate::agg_fn::registry_fingerprint(options.aggregates()).map_err(|e| {
                RdfDiagnostic::error(
                    eval_diagnostic_code(&e, "native-sparql-aggregate-function"),
                    e.to_string(),
                )
            })?;
        let source_schema = changed_source_schema_admitted(
            &query,
            planned.as_ref(),
            &crate::WorkspaceCapability::resident(),
        )
        .map_err(|error| EvaluationFailure::from(error).into_diagnostic())?;
        Ok(Self::admitted(
            planned.unwrap_or(query),
            None,
            source_schema,
            relations,
            aggregates,
            memory,
            options.geo.query_identity(),
        ))
    }

    #[expect(
        clippy::large_types_passed_by_value,
        reason = "The complete selected geographic cache identity is moved into this plan owner; borrowing would require a second full identity copy"
    )]
    fn admitted(
        query: Query,
        source: Option<Box<Query>>,
        source_schema: Option<crate::solution::SharedSchema>,
        relations: String,
        aggregates: String,
        memory: &PlanMemoryObserver,
        geo: purrdf_geo_kernel::GeoQueryIdentity,
    ) -> Self {
        let bytes = plan_payload_bytes(
            &query,
            source.as_deref(),
            source_schema.as_deref(),
            relations.capacity(),
            aggregates.capacity(),
        );
        Self {
            coordinate_identity: std::sync::OnceLock::new(),
            geo,
            query,
            source,
            source_schema,
            relations,
            aggregates,
            memory: PlanCharge::new(memory, bytes),
            plan: crate::plan::PlanCache::default(),
            measured_retained_bytes: None,
            _allocation: None,
        }
    }

    fn restore_layout<I: purrdf_core::ViewTermId>(
        &self,
        outcome: Outcome<I>,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Outcome<I>, crate::EvalError> {
        match outcome {
            Outcome::Solutions(rows) => Ok(Outcome::Solutions(
                self.restore_solution_layout(rows, workspace)?,
            )),
            outcome => Ok(outcome),
        }
    }

    pub(crate) fn restore_solution_layout<I: purrdf_core::ViewTermId>(
        &self,
        rows: crate::solution::SolutionSeq<I>,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<crate::solution::SolutionSeq<I>, crate::EvalError> {
        match &self.source_schema {
            Some(schema) => rows.reorder_like_admitted(schema, workspace),
            None => Ok(rows),
        }
    }

    pub(crate) fn restore_evaluated_layout<I: purrdf_core::ViewTermId>(
        &self,
        evaluated: EvaluatedOutcome<I>,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<EvaluatedOutcome<I>, crate::EvalError> {
        let Some(schema) = &self.source_schema else {
            return Ok(evaluated);
        };
        match evaluated {
            EvaluatedOutcome::Complete(outcome) => Ok(EvaluatedOutcome::Complete(
                self.restore_layout(outcome, workspace)?,
            )),
            EvaluatedOutcome::Truncated {
                outcome,
                certificate,
            } => {
                let (rows, proof) = certificate.split();
                Ok(EvaluatedOutcome::Truncated {
                    outcome: self.restore_layout(outcome, workspace)?,
                    certificate: crate::governor::lift::Truncation::new(
                        rows.reorder_like_admitted(schema, workspace)?,
                        proof,
                    ),
                })
            }
        }
    }

    /// The admitted algebra.
    ///
    /// Read-only by construction: this plan's `relations` and `aggregates`
    /// fingerprints were computed from — and its feasibility order was derived
    /// against — exactly this tree, at admission time. An earlier revision of this
    /// type exposed the field this returns as `pub query: Query`, so a caller could
    /// overwrite it and produce a `PreparedQuery` whose algebra disagreed with its
    /// own fingerprints or had never passed admission at all; every entry point
    /// that accepts a `&PreparedQuery` had to defend against that by revalidating
    /// in full on every call. Privatizing the field removes the forgery rather than
    /// only detecting it: there is no longer a constructor or a setter that can
    /// hand back a `PreparedQuery` whose fields disagree, so a caller holding one
    /// holds a value that was admitted, in full, exactly once.
    #[must_use]
    pub fn query(&self) -> &Query {
        &self.query
    }

    /// The algebra as the query text parsed, before preparation rewrote it for the
    /// names it pre-binds: each assignment of a pre-bound name is moved to a fresh
    /// variable joined with the bound value, so [`Self::query`] no longer shows
    /// that the text assigned the name. A caller judging what the text itself
    /// contains (SHACL's pre-binding restrictions, say) reads this one. It is
    /// [`Self::query`] whenever that rewrite changed nothing.
    #[must_use]
    pub fn source_query(&self) -> &Query {
        self.source.as_deref().unwrap_or(&self.query)
    }

    /// Conservative current payload charge for this admitted plan. Shared strings
    /// are charged per occurrence. Excludes allocator overhead, the outer plan's
    /// `Arc` header, shared accounting storage, and the numbered plan tree the first
    /// evaluation builds and later evaluations share.
    #[must_use]
    pub fn retained_size_bytes(&self) -> usize {
        if let Some(bytes) = self.measured_retained_bytes {
            return bytes;
        }
        plan_payload_bytes(
            &self.query,
            self.source.as_deref(),
            self.source_schema.as_deref(),
            self.relations.capacity(),
            self.aggregates.capacity(),
        )
    }

    /// Observe admitted allocations even after the preparing cache is dropped.
    #[must_use]
    pub fn memory_observer(&self) -> PlanMemoryObserver {
        self.memory.observer()
    }
}

pub(crate) fn parse_admitted_query(
    text: &str,
    options: &ParserOptions,
    base: Option<&str>,
    names: &[&str],
    workspace: &crate::WorkspaceCapability,
) -> Result<AdmittedQuery, EvaluationFailure> {
    use crate::workspace::LexicalFrame;
    use purrdf_lex::allocation::Memory;
    use purrdf_sparql_algebra::ParseError;
    let mut frame = LexicalFrame::new(workspace);
    let result = {
        let admission: &mut dyn purrdf_sparql_algebra::parser::ParserAdmission = &mut frame;
        let mut memory = Memory::new(admission);
        SparqlParser::parse_query_admitted(text, options, base, names, &mut memory)
    };
    match result {
        Ok(query) => {
            let live_bytes = frame.admitted_bytes();
            let allocation = match frame.into_allocation() {
                Some(allocation) => allocation,
                None => workspace.charge(0)?,
            };
            Ok(AdmittedQuery {
                query,
                allocation,
                live_bytes,
            })
        }
        Err(ParseError::Storage(error)) => {
            Err(frame.storage_error(error, "native query parser").into())
        }
        Err(error) => {
            let error_bytes = frame.admitted_bytes();
            let mut memory = Memory::resume(&mut frame, error_bytes);
            let presentation =
                error
                    .try_presentation_with_memory(&mut memory)
                    .map_err(|error| {
                        EvaluationFailure::Evaluation(
                            memory
                                .admission_mut()
                                .storage_error(error, "query parse presentation"),
                        )
                    })?;
            let mut diagnostic =
                RdfDiagnostic::try_error_with_memory("native-sparql-query-parse", &"", &mut memory)
                    .map_err(|error| {
                        EvaluationFailure::Evaluation(
                            memory
                                .admission_mut()
                                .storage_error(error, "query parse diagnostic"),
                        )
                    })?
                    .with_presentation(presentation);
            diagnostic.detail = None;
            drop(error);
            memory.release_bytes(error_bytes).map_err(|error| {
                EvaluationFailure::Evaluation(
                    memory
                        .admission_mut()
                        .storage_error(error, "query parse error payload"),
                )
            })?;
            memory
                .add_bytes(crate::RetainedDiagnostic::control_bytes())
                .map_err(|error| {
                    EvaluationFailure::Evaluation(
                        memory
                            .admission_mut()
                            .storage_error(error, "query parse diagnostic control"),
                    )
                })?;
            let allocation = frame
                .into_allocation()
                .expect("retained diagnostic control has an original grant");
            Err(crate::RetainedDiagnostic::from_admitted(diagnostic, allocation)?.into())
        }
    }
}

fn prepared_payload_bytes_with_memory(
    query: &Query,
    source: Option<&Query>,
    schema: Option<&crate::solution::VarSchema>,
    relations: usize,
    aggregates: usize,
    memory: &mut purrdf_lex::allocation::Memory<'_, crate::workspace::LexicalFrame>,
) -> Result<usize, EvaluationFailure> {
    let query = query
        .retained_size_bytes_with_memory(memory)
        .map_err(|error| {
            EvaluationFailure::Evaluation(
                memory
                    .admission_mut()
                    .storage_error(error, "prepared query retention observation"),
            )
        })?;
    let source = match source {
        Some(source) => source
            .retained_size_bytes_with_memory(memory)
            .map_err(|error| {
                EvaluationFailure::Evaluation(
                    memory
                        .admission_mut()
                        .storage_error(error, "prepared source retention observation"),
                )
            })?,
        None => 0,
    };
    size_of::<PreparedQuery>()
        .checked_add(query.saturating_sub(size_of::<Query>()))
        .and_then(|n| n.checked_add(source))
        .and_then(|n| n.checked_add(relations))
        .and_then(|n| n.checked_add(aggregates))
        .and_then(|n| {
            n.checked_add(schema.map_or(0, |schema| {
                schema
                    .retained_size_bytes()
                    .saturating_add(2 * size_of::<usize>())
            }))
        })
        .ok_or_else(|| crate::EvalError::WorkspaceBoundOverflow.into())
}

fn plan_payload_bytes(
    query: &Query,
    source: Option<&Query>,
    source_schema: Option<&crate::solution::VarSchema>,
    relations_capacity: usize,
    aggregates_capacity: usize,
) -> usize {
    size_of::<PreparedQuery>()
        .saturating_add(
            query
                .retained_size_bytes()
                .saturating_sub(size_of::<Query>()),
        )
        .saturating_add(source.map_or(0, Query::retained_size_bytes))
        .saturating_add(relations_capacity)
        .saturating_add(aggregates_capacity)
        .saturating_add(source_schema.map_or(0, |schema| {
            schema
                .retained_size_bytes()
                .saturating_add(2 * size_of::<usize>())
        }))
}

/// Retain an observable source header only when the admitted layout differs.
fn changed_source_schema_admitted(
    source: &Query,
    planned: Option<&Query>,
    workspace: &crate::WorkspaceCapability,
) -> Result<Option<crate::solution::SharedSchema>, crate::EvalError> {
    let Query::Select { pattern, .. } = source else {
        return Ok(None);
    };
    let Some(planned) = planned else {
        return Ok(None);
    };
    let visible = |pattern: &purrdf_sparql_algebra::GraphPattern| {
        let schema = crate::eval::syntactic_schema_admitted(pattern, workspace)?;
        if schema
            .vars()
            .iter()
            .any(crate::blank_scope::is_joined_blank)
        {
            crate::solution::VarSchema::from_vars_admitted(
                schema
                    .vars()
                    .iter()
                    .filter(|variable| !crate::blank_scope::is_joined_blank(variable))
                    .cloned(),
                workspace,
            )?
            .shared_admitted(workspace)
        } else {
            Ok(schema)
        }
    };
    let source = visible(pattern)?;
    Ok((*source != *visible(query_pattern(planned))?).then_some(source))
}

/// Admit `query`: structurally valid, and feasibility ordered against the supplied
/// registries.
///
/// # Why the evaluator's depth guard is deliberately NOT here
///
/// [`crate::governor::soundness::validate_graph_pattern_depth`] measures a plan's
/// height against the stack the EVALUATION runs on, and running it here would look
/// like the obvious place: admission is once, and the plan is immutable afterwards.
/// It is the wrong place, for two reasons. The stack a plan is evaluated on is not
/// the one it is admitted on — a prepared plan runs later, on whatever thread the
/// caller evaluates it from — so only the evaluation can measure it. And on `wasm32`
/// that guard also applies a graph-pattern count the parser, which has no nesting limit,
/// does not,
/// an acceptance boundary this crate states and tests — `prepared_admission.rs`'s
/// `parsed_and_compiler_preparation_preserve_flat_operator_boundary_acceptance`.
/// Preparation accepts **everything the parser accepts**; the evaluator's guard belongs to
/// EXECUTION. Moving a count guard here was tried and turned preparing a flat
/// `OPTIONAL {} OPTIONAL {} …` spine — and one of this workspace's own generated corpus
/// queries — into a refusal. That is over-refusal: nothing looks broken, a refusal
/// reads as strictness, and a caller that only prepares a plan gets an error for a
/// plan that was always legal to prepare.
///
/// The stack-safety backstop admission DOES need is already here: [`admit_structure`]
/// refuses, iteratively and typed, a tree whose walks do not fit the stack left on the
/// admitting thread, before the recursive feasibility pass below descends it.
///
/// `parameters` are the variables a prepared execution will bind on every run — see
/// [`NativeSparqlEngine::prepare_execution`] — and are counted as bound where that
/// binding lands. Every other admission passes the empty set and assumes nothing.
fn admit_algebra_with<const CONTEXTUAL: bool>(
    query: &Query,
    relations: &crate::property_fn::PropertyFunctionRegistry<'_>,
    aggregates: &crate::agg_fn::AggregateRegistry,
    parameters: &crate::DetHashSet<Variable>,
) -> Result<Option<Query>, RdfDiagnostic> {
    admit_structure_with::<CONTEXTUAL>(query)?;
    crate::property_fn_plan::plan_query(query, relations, aggregates, parameters).map_err(|e| {
        let code = e.diagnostic_code().to_owned();
        let message = e.to_string();
        RdfDiagnostic::from_native_error(code, message, e).unwrap_or_else(RdfDiagnostic::from)
    })
}

/// A parse-memoizing cache keyed on `(base IRI, extension-function namespace set,
/// property-function namespace set, property-function exact-IRI set,
/// property-function registry fingerprint, declared execution parameters, query text)`.
///
/// The declared execution parameters are there for the reason the fingerprints are,
/// one step further on: a plan [`NativeSparqlEngine::prepare_execution`] admits counts
/// its parameters as bound, so it may have ordered — or admitted at all — a
/// property-function call the same text prepared with no parameters cannot serve. A
/// key without them would hand a caller that binds nothing a plan that is only sound
/// when every parameter is bound. Every entry but `prepare_execution` declares none.
/// The rewrite the parameters were admitted under is in the key beside them, because
/// the SHACL pre-binding rewrite reaches calls the ordinary one does not.
///
/// The registry fingerprints are there because a cached entry is not merely a parse: a query
/// carrying a property-function call is also **feasibility-ordered** against the
/// registry's declarations before it is stored (the feasibility-ordering pass). Two
/// differently-configured registries can order the same text differently, so a key
/// without the registry's fingerprint would hand the second host the first host's plan.
/// The exact-IRI set joins the namespace set for the same reason as the namespace
/// set itself: it too decides which triples become calls
/// ([`ParserOptions::property_fn_iris`]), so two configurations that agree on
/// everything else but differ there must not share a plan.
#[derive(Debug)]
pub struct PlanCache {
    entries: BoundedCache<PreparedCacheKey, PreparedHandle>,
    memory: PlanMemoryObserver,
    /// The buffer [`Self::prepare_with_relations`] builds its lookup key in, reused
    /// across calls.
    ///
    /// The key is a pure function of the request, so on a HIT — which is every
    /// repeat of a query text, and a SHACL validation is one query text per focus
    /// node — nothing needs to own it past the probe. Building it into a fresh
    /// `Vec` charged one allocation to every prepare for bytes discarded a line
    /// later. This buffer is grown once to the largest key seen and then reused;
    /// only the MISS path, which is already parsing and planning, allocates the
    /// owned `Arc<[u8]>` the map retains. Its contents carry no meaning between
    /// calls: each call clears it before writing.
    key_scratch: PlanKeyScratch,
}

impl Drop for PlanCache {
    fn drop(&mut self) {
        for plan in self.entries.values() {
            plan.memory.detach();
        }
    }
}

purrdf_hash::default_from_new!(PlanCache);

impl PlanCache {
    /// A fresh, empty cache under the default [`CacheLimits`]; [`Default`] delegates here.
    #[must_use]
    pub fn new() -> Self {
        Self::with_limits(CacheLimits::default())
    }

    /// The number of memoized plans held.
    ///
    /// Retention is bounded by both entry and byte ceilings. Pass changing data
    /// as substitutions to a prepared plan instead of splicing it into query text.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.stats().entries
    }

    /// Whether no plan is memoized.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// An empty cache with explicit retention ceilings. A miss always prepares
    /// the complete query; disabled retention never disables execution.
    #[must_use]
    pub fn with_limits(limits: CacheLimits) -> Self {
        Self {
            entries: BoundedCache::new(limits),
            memory: PlanMemoryObserver::default(),
            key_scratch: PlanKeyScratch::default(),
        }
    }

    /// Retained storage and lifetime hit/miss/eviction counters.
    #[must_use]
    pub fn stats(&self) -> CacheStats {
        self.entries.stats()
    }

    /// Observe live admitted allocations separately from retained cache bytes.
    #[must_use]
    pub fn memory_observer(&self) -> PlanMemoryObserver {
        self.memory.clone()
    }

    /// Parse `query` (memoized) into a [`PreparedQuery`], under
    /// [`ParserOptions::default`].
    pub fn prepare(
        &mut self,
        query: &str,
        base_iri: Option<&str>,
    ) -> Result<Arc<PreparedQuery>, RdfDiagnostic> {
        self.prepare_with(query, base_iri, &ParserOptions::default())
    }

    /// Parse `query` (memoized) into a [`PreparedQuery`] with explicit
    /// [`ParserOptions`] (e.g. an extension-function namespace alias).
    pub fn prepare_with(
        &mut self,
        query: &str,
        base_iri: Option<&str>,
        options: &ParserOptions,
    ) -> Result<Arc<PreparedQuery>, RdfDiagnostic> {
        self.prepare_with_relations(
            query,
            base_iri,
            options,
            &crate::property_fn::PropertyFunctionRegistry::EMPTY,
            &crate::agg_fn::AggregateRegistry::EMPTY,
        )
    }

    /// [`Self::prepare_with`], resolving any property-function call against `relations`
    /// and any custom-aggregate call against `aggregates`.
    ///
    /// This is where a call's **admission** happens, and it happens here rather than at
    /// evaluation time on purpose: an unregistered IRI, an arity mismatch, and a chain
    /// no relation can serve are all configuration errors, and a caller's governor
    /// budget is for the work its query does, not for discovering the query could never
    /// have run. An empty `relations`/`aggregates` (including
    /// [`PropertyFunctionRegistry::EMPTY`](crate::property_fn::PropertyFunctionRegistry::EMPTY)/[`AggregateRegistry::EMPTY`](crate::agg_fn::AggregateRegistry::EMPTY),
    /// the canonical "no registry" value) does not soften any of them — a call node
    /// with nothing to resolve against IS the unregistered case.
    ///
    /// # Errors
    ///
    /// An [`RdfDiagnostic`] if the query text does not parse (`native-sparql-query-parse`),
    /// if a property-function call cannot be admitted (`native-sparql-property-function`),
    /// or if a custom-aggregate call cannot be admitted (`native-sparql-aggregate-function`).
    pub fn prepare_with_relations(
        &mut self,
        query: &str,
        base_iri: Option<&str>,
        options: &ParserOptions,
        relations: &crate::property_fn::PropertyFunctionRegistry<'_>,
        aggregates: &crate::agg_fn::AggregateRegistry,
    ) -> Result<Arc<PreparedQuery>, RdfDiagnostic> {
        // The cache key must include the base IRI AND the extension-function
        // namespace set: the same text under a different base or namespace
        // configuration parses to a different algebra. The property-function
        // namespace set, the property-function exact-IRI set, and the two registry
        // fingerprints join it for the same reason one step later: together they
        // decide which triples become calls, how those calls are ordered, and which
        // `Custom` aggregate IRIs are admitted at all. Without the aggregate
        // fingerprint in the key, two callers configuring DIFFERENT aggregate
        // registries but sharing every other cache-key component would receive the
        // SAME cached `PreparedQuery` — whichever caller populated the cache first —
        // and the second caller's evaluation would then fail
        // `check_plan_matches_relations` against a plan it never actually prepared.
        let fingerprint =
            crate::property_fn_plan::registry_fingerprint(relations).map_err(|e| {
                RdfDiagnostic::error(
                    eval_diagnostic_code(&e, "native-sparql-property-function"),
                    e.to_string(),
                )
            })?;
        let agg_fingerprint = crate::agg_fn::registry_fingerprint(aggregates).map_err(|e| {
            RdfDiagnostic::error(
                eval_diagnostic_code(&e, "native-sparql-aggregate-function"),
                e.to_string(),
            )
        })?;
        self.prepare_keyed(
            query,
            base_iri,
            options,
            relations,
            aggregates,
            &fingerprint,
            &agg_fingerprint,
            &[],
            &[],
            &purrdf_geo_kernel::binding::STANDARD_PROFILE,
        )
    }

    /// [`Self::prepare_with_relations`] against an already-derived
    /// [`ExtensionEnv`](crate::extension_env::ExtensionEnv), which is the same
    /// request with nothing recomputed.
    ///
    /// The environment derived its effective [`ParserOptions`] and both
    /// instance-tier registry fingerprints once, at construction. The
    /// registry-taking entry above must derive them per call because it is handed
    /// loose registries and has nowhere to have cached anything — and a SHACL
    /// validation issues one query per focus node, so that per-call derivation is a
    /// full `describe()` walk and digest per focus node, on a path whose scratch
    /// buffer exists precisely so a cache hit allocates nothing. A caller holding an
    /// environment pays neither.
    ///
    /// # Errors
    ///
    /// As [`Self::prepare_with_relations`].
    pub fn prepare_in_env(
        &mut self,
        query: &str,
        base_iri: Option<&str>,
        env: &crate::extension_env::ExtensionEnv<'_>,
    ) -> Result<Arc<PreparedQuery>, RdfDiagnostic> {
        self.prepare_execution_plan(
            query,
            base_iri,
            env,
            &[],
            &[],
            &purrdf_geo_kernel::binding::STANDARD_PROFILE,
        )
    }

    /// [`Self::prepare_in_env`] for a prepared execution that will bind every name in
    /// `parameters` on every run, admitted with those names counted as bound.
    ///
    /// `parameters` must be sorted and free of repeats, so that one set of declared
    /// names reaches one cache entry whatever order a caller spelled it in —
    /// [`NativeSparqlEngine::prepare_execution`] is the caller that establishes both.
    /// Crate-private because a plan admitted on that promise is only sound behind a
    /// handle that refuses to run with a parameter unbound, and
    /// [`PreparedExecution`] is that handle.
    pub(crate) fn prepare_execution_plan(
        &mut self,
        query: &str,
        base_iri: Option<&str>,
        env: &crate::extension_env::ExtensionEnv<'_>,
        parameters: &[&str],
        exempt: &[&str],
        geo: &purrdf_geo_kernel::GeoProfile,
    ) -> Result<Arc<PreparedQuery>, RdfDiagnostic> {
        debug_assert!(
            parameters.windows(2).all(|pair| pair[0] < pair[1]),
            "declared execution parameters reach the plan cache sorted and without repeats"
        );
        self.prepare_keyed(
            query,
            base_iri,
            env.parser_options(),
            env.relations(),
            env.aggregates(),
            env.relations_fingerprint(),
            env.aggregates_fingerprint(),
            parameters,
            exempt,
            geo,
        )
    }

    /// The one parse-memoize-admit body both prepare entries share, given the
    /// registry fingerprints already in hand.
    ///
    /// Taking them as parameters rather than deriving them is what lets
    /// [`Self::prepare_in_env`] reuse an environment's precomputed values while
    /// [`Self::prepare_with_relations`] derives its own, without the two lanes
    /// growing separate copies of the key construction, the probe, the admission,
    /// or the eviction accounting.
    #[allow(
        clippy::too_many_arguments,
        reason = "every parameter is a distinct component of the cache key or of \
                  admission; bundling them into a struct would reintroduce the \
                  hand-assembled grouping ExtensionEnv exists to remove"
    )]
    fn prepare_keyed(
        &mut self,
        query: &str,
        base_iri: Option<&str>,
        options: &ParserOptions,
        relations: &crate::property_fn::PropertyFunctionRegistry<'_>,
        aggregates: &crate::agg_fn::AggregateRegistry,
        fingerprint: &str,
        agg_fingerprint: &str,
        parameters: &[&str],
        exempt: &[&str],
        geo: &purrdf_geo_kernel::GeoProfile,
    ) -> Result<Arc<PreparedQuery>, RdfDiagnostic> {
        let workspace = crate::WorkspaceCapability::resident();
        let prepared = self
            .prepare_keyed_admitted(
                query,
                base_iri,
                options,
                relations,
                aggregates,
                fingerprint,
                agg_fingerprint,
                parameters,
                exempt,
                geo,
                &workspace,
            )
            .map_err(EvaluationFailure::into_diagnostic)?;
        prepared.caller_arc().ok_or_else(|| {
            RdfDiagnostic::error(
                "native-sparql-algebra",
                "a resident cache key returned a native allocation owner",
            )
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "The cache key keeps explicit geographic binding/policy, registry, parameter and native workspace inputs as distinct borrowed components"
    )]
    pub(crate) fn prepare_execution_plan_admitted(
        &mut self,
        query: &str,
        base_iri: Option<&str>,
        env: &crate::extension_env::ExtensionEnv<'_>,
        parameters: &[&str],
        exempt: &[&str],
        geo: &purrdf_geo_kernel::GeoProfile,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<PreparedHandle, EvaluationFailure> {
        self.prepare_keyed_admitted(
            query,
            base_iri,
            env.parser_options(),
            env.relations(),
            env.aggregates(),
            env.relations_fingerprint(),
            env.aggregates_fingerprint(),
            parameters,
            exempt,
            geo,
            workspace,
        )
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "the existing cache identity and registry inputs remain separate borrowed components"
    )]
    fn prepare_keyed_admitted(
        &mut self,
        text: &str,
        base_iri: Option<&str>,
        options: &ParserOptions,
        relations: &crate::property_fn::PropertyFunctionRegistry<'_>,
        aggregates: &crate::agg_fn::AggregateRegistry,
        fingerprint: &str,
        agg_fingerprint: &str,
        parameters: &[&str],
        exempt: &[&str],
        geo: &purrdf_geo_kernel::GeoProfile,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<PreparedHandle, EvaluationFailure> {
        let result = self.build_keyed_admitted(
            text,
            base_iri,
            options,
            relations,
            aggregates,
            fingerprint,
            agg_fingerprint,
            parameters,
            exempt,
            geo,
            workspace,
        );
        if result.is_err() && workspace.is_bounded() {
            // A failed invocation leaves no new reusable array charged to its
            // source. Existing successful cache entries retain their own grants.
            drop(core::mem::take(&mut self.key_scratch));
        }
        result
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "the existing cache identity and registry inputs remain separate borrowed components"
    )]
    fn build_keyed_admitted(
        &mut self,
        text: &str,
        base_iri: Option<&str>,
        options: &ParserOptions,
        relations: &crate::property_fn::PropertyFunctionRegistry<'_>,
        aggregates: &crate::agg_fn::AggregateRegistry,
        fingerprint: &str,
        agg_fingerprint: &str,
        parameters: &[&str],
        exempt: &[&str],
        geo: &purrdf_geo_kernel::GeoProfile,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<PreparedHandle, EvaluationFailure> {
        use crate::workspace::{AdmittedVec, LexicalFrame, SharedWorkspace};
        use purrdf_lex::allocation::Memory;

        crate::user_fn::validate_standard_parser(options, workspace)?;
        PlanCacheKey {
            geo: geo.query_identity(),
            query: text,
            base_iri,
            options,
            relations: fingerprint,
            aggregates: agg_fingerprint,
            parameters,
            exempt,
        }
        .write_into(&mut self.key_scratch, workspace)?;
        if let Some(prepared) = self.entries.get(self.key_scratch.bytes.as_slice()) {
            return Ok(prepared);
        }
        let key = PreparedCacheKey::copy_from(&self.key_scratch.bytes, workspace)?;
        let count = parameters
            .len()
            .checked_add(exempt.len())
            .ok_or(crate::EvalError::WorkspaceBoundOverflow)?;
        let mut names = AdmittedVec::with_capacity(count, workspace)?;
        for name in parameters.iter().chain(exempt) {
            names.push(*name)?;
        }

        let admitted = parse_admitted_query(text, options, base_iri, &names, workspace)?;
        let (query, allocation, original_live) = admitted.into_parts();
        let mut preparing = PreparingQuery {
            query,
            source: None,
            source_schema: None,
            relations: String::new(),
            aggregates: String::new(),
            frame: LexicalFrame::from_allocation(workspace, allocation, original_live),
        };
        let mut memory = Memory::resume(&mut preparing.frame, original_live);
        let keep_source = crate::substitute::needs_assignment_join_with_memory(
            &preparing.query,
            &names,
            &mut memory,
        )
        .map_err(EvaluationFailure::from)?;
        let source_begin = memory.admitted_bytes();
        preparing.source = if keep_source {
            let source = preparing
                .query
                .clone_with_memory(&mut memory)
                .map_err(|error| {
                    EvaluationFailure::Evaluation(
                        memory
                            .admission_mut()
                            .storage_error(error, "prepared source AST"),
                    )
                })?;
            let bytes = core::alloc::Layout::new::<Query>().size();
            memory.add_bytes(bytes).map_err(|error| {
                EvaluationFailure::Evaluation(
                    memory
                        .admission_mut()
                        .storage_error(error, "prepared source box"),
                )
            })?;
            let source = purrdf_lex::allocation::try_boxed(source).map_err(|_| {
                crate::EvalError::AllocationFailed {
                    construct: "prepared source box",
                }
            })?;
            Some(source)
        } else {
            None
        };
        let source_live = memory
            .admitted_bytes()
            .checked_sub(source_begin)
            .ok_or(crate::EvalError::WorkspaceBoundOverflow)?;
        crate::substitute::join_assignments_with_prebinding_with_memory(
            &mut preparing.query,
            &names,
            &mut memory,
        )
        .map_err(EvaluationFailure::from)?;
        drop(names);

        admit_structure_with_memory::<true>(&preparing.query, &mut memory)?;
        let before_plan = memory.admitted_bytes();
        let planned = crate::property_fn_plan::plan_query_with_memory(
            &preparing.query,
            relations,
            aggregates,
            parameters,
            &mut memory,
        )?;
        preparing.source_schema =
            changed_source_schema_admitted(&preparing.query, planned.as_ref(), workspace)?;
        if let Some(planned) = planned {
            let original_bytes = before_plan
                .checked_sub(source_live)
                .ok_or(crate::EvalError::WorkspaceBoundOverflow)?;
            drop(core::mem::replace(&mut preparing.query, planned));
            memory.release_bytes(original_bytes).map_err(|error| {
                EvaluationFailure::Evaluation(
                    memory
                        .admission_mut()
                        .storage_error(error, "prepared replaced AST"),
                )
            })?;
        }
        preparing.relations = memory.string(fingerprint).map_err(|error| {
            EvaluationFailure::Evaluation(
                memory
                    .admission_mut()
                    .storage_error(error, "prepared relation identity"),
            )
        })?;
        preparing.aggregates = memory.string(agg_fingerprint).map_err(|error| {
            EvaluationFailure::Evaluation(
                memory
                    .admission_mut()
                    .storage_error(error, "prepared aggregate identity"),
            )
        })?;
        // Retention statistics walk under the original memory, but confer no
        // admission on the tree: every buffer above already holds its birth grant.
        let bytes = prepared_payload_bytes_with_memory(
            &preparing.query,
            preparing.source.as_deref(),
            preparing.source_schema.as_deref(),
            preparing.relations.capacity(),
            preparing.aggregates.capacity(),
            &mut memory,
        )?;
        let charge = PlanCharge::new(&self.memory, bytes);
        let plan = crate::plan::PlanCache::default();
        let value = PreparedQuery {
            coordinate_identity: std::sync::OnceLock::new(),
            geo: geo.query_identity(),
            query: preparing.query,
            source: preparing.source,
            source_schema: preparing.source_schema,
            relations: preparing.relations,
            aggregates: preparing.aggregates,
            memory: charge,
            plan,
            measured_retained_bytes: Some(bytes),
            _allocation: preparing.frame.into_allocation(),
        };
        let prepared = if workspace.is_bounded() {
            SharedWorkspace::new_admitted(value, workspace)?
        } else {
            Arc::new(value).into()
        };
        let retained = key
            .retained_size_bytes()
            .checked_add(bytes)
            .and_then(|n| {
                n.checked_add(
                    SharedWorkspace::<PreparedQuery>::control_bytes()
                        .saturating_sub(size_of::<PreparedQuery>()),
                )
            })
            .ok_or(crate::EvalError::WorkspaceBoundOverflow)?;
        if self.entries.insert_with_eviction_admitted(
            key,
            prepared.clone(),
            retained,
            workspace,
            |plan| plan.memory.detach(),
        )? {
            prepared.memory.retain();
        }
        Ok(prepared)
    }
}

/// Every component a plan-cache key is built from, borrowed for the duration of
/// one prepare.
///
/// Length-prefixed fields cannot alias when a caller's configuration contains
/// separator characters. List lengths distinguish namespace-set boundaries.
struct PlanCacheKey<'a> {
    geo: purrdf_geo_kernel::GeoQueryIdentity,
    /// The query text.
    query: &'a str,
    /// The base IRI the query is parsed against, if any.
    base_iri: Option<&'a str>,
    /// The parser options whose namespace and IRI lists shape the parse.
    options: &'a ParserOptions,
    /// The property-function registry's fingerprint.
    relations: &'a str,
    /// The aggregate registry's fingerprint.
    aggregates: &'a str,
    /// The declared execution parameters, sorted and without repeats.
    parameters: &'a [&'a str],
    /// The further names declared pre-bound without a value, sorted and without
    /// repeats: they decide what the grouping check admits.
    exempt: &'a [&'a str],
}

impl PlanCacheKey<'_> {
    /// The length prefixes every key carries whatever its lists hold: the base IRI
    /// field, the three option lists' lengths, the parameter list's length, and the
    /// relations, aggregates and query fields.
    const FIXED_LENGTH_PREFIXES: usize = 9;

    /// Frame the same request identity into its original reusable array. Storage
    /// mode distinguishes allocation certificates, never SPARQL behavior.
    fn write_into(
        &self,
        out: &mut PlanKeyScratch,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<(), crate::EvalError> {
        fn length(out: &mut Vec<u8>, value: usize) {
            out.extend_from_slice(&(value as u64).to_le_bytes());
        }
        fn field(out: &mut Vec<u8>, value: &str) {
            purrdf_hash::frame::frame_le(out, value.as_bytes());
        }
        let Self {
            geo,
            query,
            base_iri,
            options,
            relations,
            aggregates,
            parameters,
            exempt,
        } = *self;
        let lists = [
            &options.extension_fn_namespaces,
            &options.property_fn_namespaces,
            &options.property_fn_iris,
        ];
        let mut capacity = 2usize
            .checked_add(purrdf_geo_kernel::GeoQueryIdentity::FRAMED_BYTES)
            .ok_or(crate::EvalError::WorkspaceBoundOverflow)?
            .checked_add(Self::FIXED_LENGTH_PREFIXES * size_of::<u64>())
            .ok_or(crate::EvalError::WorkspaceBoundOverflow)?;
        for value in [base_iri.unwrap_or(""), relations, aggregates, query] {
            capacity = capacity
                .checked_add(value.len())
                .ok_or(crate::EvalError::WorkspaceBoundOverflow)?;
        }
        for list in lists {
            for value in list {
                capacity = capacity
                    .checked_add(size_of::<u64>())
                    .and_then(|n| n.checked_add(value.len()))
                    .ok_or(crate::EvalError::WorkspaceBoundOverflow)?;
            }
        }
        for value in parameters.iter().chain(exempt) {
            capacity = capacity
                .checked_add(size_of::<u64>())
                .and_then(|n| n.checked_add(value.len()))
                .ok_or(crate::EvalError::WorkspaceBoundOverflow)?;
        }
        out.reserve(capacity, workspace)?;
        let out = &mut out.bytes;
        out.clear();
        out.push(u8::from(workspace.is_bounded()));
        out.push(u8::from(base_iri.is_some()));
        field(out, base_iri.unwrap_or(""));
        for list in lists {
            length(out, list.len());
            for value in list {
                field(out, value);
            }
        }
        length(out, parameters.len());
        for value in parameters {
            field(out, value);
        }
        length(out, exempt.len());
        for value in exempt {
            field(out, value);
        }
        for value in [relations, aggregates, query] {
            field(out, value);
        }
        geo.append_to(out);
        debug_assert_eq!(
            out.len(),
            capacity,
            "the framed key fills its exact admitted layout"
        );
        Ok(())
    }
}

/// The native, RDF-1.2-first multiset SPARQL engine.
///
/// Domain-vocabulary seams are **caller configuration**, never engine constants:
///
/// - [`QueryOptions::env`] (built via
///   [`crate::extension_env::ExtensionEnv::over_options`] or one of its siblings)
///   configures the extension-function namespace set (default: EMPTY — extension
///   functions are off and a call-position IRI is an ordinary custom function). A
///   deployment whose queries spell the closed function set under its own
///   namespace (e.g. `http://example.org/ns/gmeow/`) supplies that namespace here
///   so that prefix's function calls parse as extension calls.
/// - [`Self::with_standpoint_predicates`] supplies the `accordingTo`/`sharpens`
///   predicate table that `heldIn` and loss-aware `CONSTRUCT` read from
///   the caller's data. Without it, `heldIn` is a hard evaluation error.
/// - [`Self::with_loss_vocabulary`] supplies the `ProjectionLoss` vocabulary IRIs
///   emitted by loss-aware `CONSTRUCT` when a reifier is dropped. Without it,
///   loss declarations stay inactive.
pub struct NativeSparqlEngine {
    cache: RefCell<PlanCache>,
    /// The dataset-aware BGP join-order cache, shared across this engine's queries so
    /// the static query corpus re-plans each BGP once per dataset.
    order_cache: BoundedOrderCache,
    resolver: Option<Arc<dyn GraphResolver>>,
    /// The caller-supplied standpoint predicate table threaded into every
    /// evaluation context. `None` (the default) means `heldIn` hard-errors
    /// and `CONSTRUCT` emits no standpoint-scope loss attribution.
    standpoint_predicates: Option<Arc<StandpointPredicates>>,
    /// The caller-supplied loss-declaration vocabulary threaded into every
    /// evaluation context. `None` (the default) means loss-aware `CONSTRUCT`
    /// emits no in-band loss declarations.
    loss_vocabulary: Option<Arc<LossVocabulary>>,
    /// Evaluation-time options threaded into every per-query context. Defaults to
    /// production settings; tests and benches override individual flags through
    /// [`Self::with_eval_options`].
    eval_options: EvalOptions,
    /// Explicit native regex law, inherited by every query and UPDATE context.
    xpath_regex: Option<Selection>,
}

// `dyn GraphResolver` is not `Debug`, so derive can't apply; report its presence by
// hand (`Some(..)`/`None`) and keep the cache's own `Debug`.
impl std::fmt::Debug for NativeSparqlEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeSparqlEngine")
            .field("cache", &self.cache)
            .field("order_cache", &self.order_cache)
            .field(
                "resolver",
                match &self.resolver {
                    Some(_) => &"Some(..)",
                    None => &"None",
                },
            )
            .field("standpoint_predicates", &self.standpoint_predicates)
            .field("loss_vocabulary", &self.loss_vocabulary)
            .field("eval_options", &self.eval_options)
            .field("xpath_regex", &self.xpath_regex)
            .finish()
    }
}

purrdf_hash::default_from_new!(NativeSparqlEngine);

impl NativeSparqlEngine {
    /// Obtain native retained allocation admission from the original view for
    /// caller-owned query controls, such as a per-stratum constraint scope.
    /// A bounded view supplies its actual owned reservation; resident views
    /// retain the ordinary allocation-free capability.
    ///
    /// # Errors
    /// Preserves native reservation, allocator and layout failures.
    pub fn workspace_for_view<D: DatasetView<ReadError = std::convert::Infallible>>(
        dataset: &D,
    ) -> Result<crate::WorkspaceCapability, RdfDiagnostic> {
        Self::workspace_for_view_admitted(dataset).map_err(EvaluationFailure::into_diagnostic)
    }

    /// Obtain the view's original retained reservation without projecting its failure.
    /// # Errors
    /// Preserves native admission and allocator failures as typed evaluation causes.
    pub fn workspace_for_view_admitted<D: DatasetView<ReadError = std::convert::Infallible>>(
        dataset: &D,
    ) -> Result<crate::WorkspaceCapability, EvaluationFailure> {
        bounded_workspace::reserve_reporting(dataset)
            .map(|reporting| reporting.capability())
            .map_err(|error| match error {
                bounded_workspace::AdmissionError::Query(error) => {
                    EvaluationFailure::Diagnostic(error)
                }
                bounded_workspace::AdmissionError::Evaluation(error) => {
                    EvaluationFailure::Evaluation(error)
                }
                bounded_workspace::AdmissionError::Operational(never) => match never {},
                bounded_workspace::AdmissionError::AllocationFailed(construct) => {
                    EvaluationFailure::Evaluation(crate::EvalError::AllocationFailed { construct })
                }
            })
    }

    /// A fresh engine with an empty plan cache and no `LOAD` resolver; [`Default`]
    /// delegates here.
    #[must_use]
    pub fn new() -> Self {
        Self {
            cache: RefCell::new(PlanCache::new()),
            order_cache: BoundedOrderCache::default(),
            resolver: None,
            standpoint_predicates: None,
            loss_vocabulary: None,
            eval_options: EvalOptions::default(),
            xpath_regex: None,
        }
    }

    /// Configure prepared-plan retention on a new engine. Existing plans held by
    /// callers remain valid; replacing cache policy drops only cache ownership.
    #[must_use]
    pub fn with_plan_cache_limits(mut self, limits: CacheLimits) -> Self {
        self.cache = RefCell::new(PlanCache::with_limits(limits));
        self
    }

    /// Prepared-plan retention and lifetime lookup counters.
    #[must_use]
    pub fn plan_cache_stats(&self) -> CacheStats {
        self.cache.borrow().stats()
    }

    /// Observe admitted plan lifetimes independently of cache ownership.
    #[must_use]
    pub fn plan_memory_observer(&self) -> PlanMemoryObserver {
        self.cache.borrow().memory_observer()
    }

    /// Configure bounded join-order retention, independently of prepared plans.
    #[must_use]
    pub fn with_order_cache_limits(mut self, limits: CacheLimits) -> Self {
        self.order_cache = std::sync::Mutex::new(BoundedCache::new(limits));
        self
    }

    /// Join-order retention and lifetime lookup counters. Statistics fingerprints
    /// key ordering hints only; they never authorize reuse of query answers.
    #[must_use]
    pub fn order_cache_stats(&self) -> CacheStats {
        self.order_cache
            .lock()
            .expect("order cache lock poisoned")
            .stats()
    }

    /// Prepare typed compiler-produced algebra without serialization or parsing.
    ///
    /// Resolves and feasibility-orders property-function calls and admits custom
    /// aggregates against the supplied registries, just like text preparation.
    /// Dataset/version/governor admission still runs at execution. The caller
    /// retains the returned immutable plan; it is not inserted in the text cache.
    ///
    /// # Errors
    /// Returns a diagnostic for malformed algebra, invalid or infeasible calls,
    /// or registry declaration failures.
    pub fn prepare_algebra(
        &self,
        query: Query,
        options: &QueryOptions<'_, '_>,
    ) -> Result<Arc<PreparedQuery>, RdfDiagnostic> {
        PreparedQuery::from_algebra::<false>(query, options, &self.plan_memory_observer())
            .map(Arc::new)
    }

    /// Prepare RDFLib contextual assignment algebra through the shared native
    /// admission and execution homes. Initial bindings are compiled once into
    /// the plan; execute this plan without ordinary request substitutions.
    pub fn prepare_rdflib_query(
        &self,
        text: &str,
        base_iri: Option<&str>,
        bindings: &[(Variable, purrdf_sparql_algebra::GroundTerm)],
        options: &QueryOptions<'_, '_>,
    ) -> Result<PreparedRdflibQuery, RdfDiagnostic> {
        self.prepare_rdflib_query_for::<false>(text, base_iri, bindings, options)
    }

    fn prepare_rdflib_query_for<const SINGLE_GRAPH: bool>(
        &self,
        text: &str,
        base_iri: Option<&str>,
        bindings: &[(Variable, purrdf_sparql_algebra::GroundTerm)],
        options: &QueryOptions<'_, '_>,
    ) -> Result<PreparedRdflibQuery, RdfDiagnostic> {
        let parser = base_iri.map_or_else(SparqlParser::new, |base| {
            SparqlParser::new().with_base_iri(base)
        });
        let parsed = parser
            .parse_rdflib_query_with(text, options.env.parser_options())
            .map_err(|error| parse_diagnostic(&error, "native-sparql-query-parse"))?;
        let (compiled, projection_names) = crate::rdflib::compile::<SINGLE_GRAPH>(parsed, bindings);
        PreparedQuery::from_algebra::<true>(compiled, options, &self.plan_memory_observer())
            .map(Arc::new)
            .map(|prepared| PreparedRdflibQuery {
                prepared,
                projection_names,
            })
    }

    /// Compile and execute RDFLib contextual mappings from owned host bindings.
    ///
    /// # Errors
    /// Returns binding, admission, configuration or evaluation diagnostics.
    pub fn query_rdflib_with_options_view<
        'd,
        D: DatasetView<ReadError = std::convert::Infallible> + Sync,
    >(
        &'d self,
        dataset: &'d D,
        request: SparqlRequest<'_>,
        options: &QueryOptions<'d, 'd>,
        single_graph: bool,
    ) -> Result<SparqlResult, RdfDiagnostic> {
        let bindings = crate::substitute::build_probes(Prebindings::Owned(request.substitutions))?;
        let prepared = if single_graph {
            self.prepare_rdflib_query_for::<true>(
                request.query,
                request.base_iri,
                &bindings,
                options,
            )?
        } else {
            self.prepare_rdflib_query(request.query, request.base_iri, &bindings, options)?
        };
        self.query_rdflib_prepared_view(dataset, &prepared, options)
    }

    /// Execute a contextual plan through the shared prepared-plan evaluator.
    ///
    /// # Errors
    /// Returns the shared admission, dataset, configuration or evaluation diagnostic.
    pub fn query_rdflib_prepared_view<
        'd,
        D: DatasetView<ReadError = std::convert::Infallible> + Sync,
    >(
        &'d self,
        dataset: &'d D,
        prepared: &PreparedRdflibQuery,
        options: &QueryOptions<'d, 'd>,
    ) -> Result<SparqlResult, RdfDiagnostic> {
        self.query_prepared_view(dataset, &prepared.prepared, &[], options)
            .map(|result| prepared.publish(result))
    }

    /// Execute a contextual plan under the shared query governors.
    ///
    /// # Errors
    /// Returns the shared admission, configuration or evaluation diagnostic.
    pub fn query_rdflib_prepared_governed_view<
        D: DatasetView<ReadError = std::convert::Infallible> + Sync,
    >(
        &self,
        dataset: &D,
        prepared: &PreparedRdflibQuery,
        options: &QueryOptions<'_, '_>,
        governors: &QueryGovernors,
    ) -> Result<GovernedOutcome, RdfDiagnostic> {
        if governors.is_engaged_in(purrdf_core::ResourceDimension::LiveBytes) {
            return Err(
                EvaluationFailure::from(crate::EvalError::config(LIVE_SELECT_REQUIRED))
                    .into_diagnostic(),
            );
        }
        let outcome = self.query_prepared_governed_view(
            dataset,
            &prepared.prepared,
            &[],
            options,
            governors,
        )?;
        Ok(match outcome {
            GovernedOutcome::Complete {
                result,
                evidence,
                relations,
                coordinates,
            } => GovernedOutcome::Complete {
                result: prepared.publish(result),
                evidence,
                relations,
                coordinates,
            },
            GovernedOutcome::BudgetExhausted(mut exhausted) => {
                use crate::governed::{PartialAnswers, PartialSparqlResult};
                let publish = |partial: PartialSparqlResult| {
                    let positional = partial.is_positional_prefix();
                    PartialSparqlResult::new(prepared.publish(partial.into_result()), positional)
                };
                exhausted.partial = match exhausted.partial {
                    PartialAnswers::Certain(partial) => PartialAnswers::Certain(publish(partial)),
                    PartialAnswers::AtMost(partial) => PartialAnswers::AtMost(publish(partial)),
                    PartialAnswers::Unknown(barrier) => PartialAnswers::Unknown(barrier),
                };
                GovernedOutcome::BudgetExhausted(exhausted)
            }
        })
    }

    /// The number of plans this engine's cache currently memoizes — see
    /// [`PlanCache::len`] for what a growing count means.
    #[must_use]
    pub fn cached_plan_count(&self) -> usize {
        self.cache.borrow().len()
    }

    /// Parse a query through this engine's memoizing plan cache.
    ///
    /// Callers that inspect query algebra before evaluation can retain the
    /// returned plan and pass it to [`Self::query_prepared`], avoiding a second
    /// parse or cache lookup.
    ///
    /// # Errors
    ///
    /// Returns an [`RdfDiagnostic`] if the query text does not parse.
    pub fn prepare_query(
        &self,
        query: &str,
        base_iri: Option<&str>,
    ) -> Result<Arc<PreparedQuery>, RdfDiagnostic> {
        self.prepare_query_with_options(query, base_iri, &QueryOptions::EMPTY)
    }

    /// [`Self::prepare_query`] against the [`QueryOptions`] the plan will be evaluated
    /// under — the registry-aware parse.
    ///
    /// A caller that holds a plan across executions (the CLI's view-op seam, the
    /// entailment lane's rewritten plan) must prepare it here when it has a
    /// property-function registry, and hand the SAME options to the governed entry that
    /// runs it: the registry decides which predicates became call nodes, so a plan
    /// prepared without it has already lost every relation the query named.
    ///
    /// # Errors
    ///
    /// Returns an [`RdfDiagnostic`] if the query text does not parse, or if a
    /// property-function call cannot be admitted against the registry.
    pub fn prepare_query_with_options(
        &self,
        query: &str,
        base_iri: Option<&str>,
        options: &QueryOptions<'_, '_>,
    ) -> Result<Arc<PreparedQuery>, RdfDiagnostic> {
        self.prepare_for(query, base_iri, options.env, options.geo)
    }

    /// Prepare native query text through the original parser/cache admission.
    ///
    /// # Errors
    /// Preserves the original semantic diagnostic or physical refusal.
    pub fn prepare_query_admitted(
        &self,
        query: &str,
        base_iri: Option<&str>,
        options: &QueryOptions<'_, '_>,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<crate::SharedWorkspace<PreparedQuery>, EvaluationFailure> {
        self.prepare_for_admitted(query, base_iri, options.env, options.geo, workspace)
    }

    /// Inspect the cached algebra a borrowed request will execute, before any
    /// variable substitution.
    ///
    /// Every declared substitution and every name the request declares pre-bound
    /// participate in the existing plan admission and cache identity. This is the same path as
    /// [`Self::query_interned_view`], so a bound property-function input is not
    /// audited as a free input. No dataset is accessed and no function body or
    /// regex program is executed or linked here. Execution still performs its
    /// ordinary registry, source, storage and finite resource admission.
    ///
    /// # Errors
    /// Returns a diagnostic for malformed query text or infeasible declarations
    /// under the actual extension environment and pre-binding rewrite.
    pub fn prepare_interned_request(
        &self,
        request: InternedRequest<'_>,
        options: &QueryOptions<'_, '_>,
    ) -> Result<Arc<PreparedQuery>, RdfDiagnostic> {
        let admitted = RequestParameters::of(
            Prebindings::Borrowed(request.substitutions),
            options.declared_prebound,
        );
        self.prepare_request(
            request.query,
            request.base_iri,
            options.env,
            &admitted,
            options.geo,
        )
    }

    /// Evaluate a plan returned by [`Self::prepare_query`] or
    /// [`Self::prepare_query_with_options`].
    ///
    /// `options` must name the same property-function registry the plan was prepared
    /// against — the identical requirement [`Self::query_prepared_governed_view`]
    /// states, checked the same way: a plan/registry disagreement refuses the plan
    /// rather than silently evaluating it under the wrong (or no) registry, because a
    /// plan prepared without a registry has already lowered every relation's predicate
    /// to an ordinary triple pattern.
    ///
    /// # Errors
    ///
    /// Propagates evaluation errors as an [`RdfDiagnostic`], and refuses
    /// (`native-sparql-property-function`) a plan prepared against a different registry
    /// than `options` supplies.
    pub fn query_prepared(
        &self,
        dataset: &Arc<RdfDataset>,
        prepared: &PreparedQuery,
        substitutions: &[(String, TermValue)],
        options: &QueryOptions<'_, '_>,
    ) -> Result<SparqlResult, RdfDiagnostic> {
        self.query_prepared_view(&**dataset, prepared, substitutions, options)
    }

    /// [`Self::query_prepared`] over an operationally infallible [`DatasetView`]. The concrete
    /// [`Self::query_prepared`] is a thin wrapper that derefs its
    /// `Arc<RdfDataset>` and calls this.
    ///
    /// Operational storage must use [`Self::query_prepared_fallible_view`], which
    /// retains the typed root cause and exact evidence without an unadmitted
    /// diagnostic allocation on reporting refusal.
    ///
    /// A backend whose reads can fail cannot use this diagnostic-only egress:
    ///
    /// ```compile_fail
    /// use purrdf_core::DatasetView;
    /// use purrdf_sparql_eval::{NativeSparqlEngine, PreparedQuery, QueryOptions};
    /// fn incomplete_contract<D: DatasetView + Sync>(engine: &NativeSparqlEngine, view: &D, plan: &PreparedQuery) {
    ///     engine.query_prepared_view(view, plan, &[], &QueryOptions::EMPTY);
    /// }
    /// ```
    ///
    /// ```no_run
    /// use std::convert::Infallible;
    /// use purrdf_core::{DatasetView, RdfDiagnostic, SparqlResult};
    /// use purrdf_sparql_eval::{NativeSparqlEngine, PreparedQuery, QueryOptions};
    /// fn complete_contract<D: DatasetView<ReadError = Infallible> + Sync>(engine: &NativeSparqlEngine, view: &D, plan: &PreparedQuery) -> Result<SparqlResult, RdfDiagnostic> {
    ///     engine.query_prepared_view(view, plan, &[], &QueryOptions::EMPTY)
    /// }
    /// ```
    ///
    /// # Errors
    ///
    /// Propagates evaluation errors as an [`RdfDiagnostic`], and refuses
    /// (`native-sparql-property-function`) a plan prepared against a different registry
    /// than `options` supplies (see [`Self::query_prepared`]).
    pub fn query_prepared_view<'d, D: DatasetView<ReadError = std::convert::Infallible> + Sync>(
        &'d self,
        dataset: &'d D,
        prepared: &PreparedQuery,
        substitutions: &[(String, TermValue)],
        options: &QueryOptions<'d, 'd>,
    ) -> Result<SparqlResult, RdfDiagnostic> {
        let publication = crate::user_fn::RefusalPublication::default();
        checked_query_read(dataset, &publication, || {
            let options = publication.options(dataset, *options)?;
            let workspace = bounded_workspace::reserve(
                dataset,
                &prepared.query,
                !substitutions.is_empty(),
                &options,
            )?;
            RequestParameters::none().check_admitted(
                prepared,
                &options,
                &workspace.capability(),
            )?;
            self.query_prepared_admitted(
                dataset,
                prepared,
                substitutions,
                &options,
                Sequencing::Free,
                &workspace,
            )
        })
    }

    /// Evaluate a prepared query over an operationally fallible view and return a
    /// result only after the view supplies a final ready checkpoint.
    ///
    /// Operational reads execute sequentially so page-request order and exact budget
    /// boundaries are deterministic. Resident `Infallible` reads retain native
    /// parallel execution even through this backend-generic typed entry.
    ///
    /// `options` must name the same property-function registry the plan was prepared
    /// against — the identical requirement [`Self::query_prepared`] states, checked the
    /// same way: a plan/registry disagreement refuses the plan rather than silently
    /// evaluating it under the wrong (or no) registry.
    ///
    /// # Errors
    ///
    /// Returns [`FallibleSparqlError::Operational`] when either checkpoint or any
    /// lazy read fails. That root cause takes precedence over an evaluator diagnostic,
    /// and all internal partial rows are discarded. Returns
    /// [`FallibleSparqlError::Query`] when the view remains ready and either ordinary
    /// evaluation fails or `prepared` was prepared against a different registry than
    /// `options` supplies (`native-sparql-property-function`).
    pub fn query_prepared_fallible_view<'d, D>(
        &'d self,
        dataset: &'d D,
        prepared: &PreparedQuery,
        substitutions: &[(String, TermValue)],
        options: &QueryOptions<'d, 'd>,
    ) -> FallibleSparqlResult<D::Error, D::Evidence>
    where
        D: FallibleDatasetView + Sync,
    {
        preflight_fallible_view(dataset)?;
        let reporting = reserve_fallible_reporting(dataset)?;
        self.query_prepared_fallible_view_admitted(
            dataset,
            prepared,
            &AdmittedSubstitutions::prepared(substitutions),
            options,
            reporting.execution(),
        )
    }

    /// [`Self::query_prepared_fallible_view`] for a plan admitted with the parameters
    /// `substitutions` carries — the body both it and [`Self::query_fallible_view`] run.
    fn query_prepared_fallible_view_admitted<'d, D>(
        &'d self,
        dataset: &'d D,
        prepared: &PreparedQuery,
        substitutions: &AdmittedSubstitutions<'_>,
        options: &QueryOptions<'d, 'd>,
        workspace: crate::workspace::QueryWorkspace<D::ReadError>,
    ) -> FallibleSparqlResult<D::Error, D::Evidence>
    where
        D: FallibleDatasetView + Sync,
    {
        preflight_fallible_view(dataset)?;
        let workspace = reserve_fallible_execution(dataset, workspace)?;
        let publication = crate::user_fn::RefusalPublication::default();
        let options = publication
            .options(dataset, *options)
            .map_err(|diagnostic| {
                fallible_admission_failure(
                    dataset,
                    bounded_workspace::AdmissionError::Query(diagnostic),
                )
            })?;
        let evaluation = (|| {
            substitutions
                .parameters
                .check_admitted(prepared, &options, &workspace.capability())?;
            self.query_prepared_admitted(
                dataset,
                prepared,
                substitutions.values,
                &options,
                Sequencing::for_view::<D>(),
                &workspace,
            )
        })();
        publication.finish(
            finish_fallible_query(dataset, evaluation, Some(&workspace)),
            |error| matches!(error, FallibleSparqlError::Query { .. }),
        )
    }

    /// One owned-result evaluation after its caller admits the plan and workspace.
    fn query_prepared_admitted<'d, D: DatasetView + Sync>(
        &'d self,
        dataset: &'d D,
        prepared: &PreparedQuery,
        substitutions: &[(String, TermValue)],
        options: &QueryOptions<'d, 'd>,
        sequencing: Sequencing,
        workspace: &crate::workspace::QueryWorkspace<D::ReadError>,
    ) -> Result<SparqlResult, EvaluationFailure> {
        let mut ctx = self.query_ctx(dataset, options, workspace)?;
        ctx.options.force_sequential |= sequencing == Sequencing::Sequential;
        coordinates::capture_query(
            &ctx,
            prepared,
            Prebindings::Owned(substitutions),
            options,
            coordinates::Consumer::Discarded,
        )?;
        let outcome =
            evaluate_with_substitutions(prepared, Prebindings::Owned(substitutions), &mut ctx)?;
        materialize(&outcome, &ctx)
    }

    /// Parse and execute one request over an operationally fallible view.
    ///
    /// This is the convenience sibling of
    /// [`query_prepared_fallible_view`](Self::query_prepared_fallible_view). Parsing
    /// still uses the engine's memoizing plan cache, through the same registry-aware
    /// path [`Self::prepare_query_with_options`] uses, so `options.property_functions()`
    /// decides which predicates are calls; execution applies the same preflight/final
    /// completeness checkpoints and deterministic sequential scope.
    ///
    /// # Errors
    ///
    /// Returns a typed [`FallibleSparqlError`] carrying evidence for either an
    /// operational root cause or an ordinary parse/evaluation diagnostic.
    pub fn query_fallible_view<'d, D>(
        &'d self,
        dataset: &'d D,
        request: SparqlRequest<'_>,
        options: &QueryOptions<'d, 'd>,
    ) -> FallibleSparqlResult<D::Error, D::Evidence>
    where
        D: FallibleDatasetView + Sync,
    {
        preflight_fallible_view(dataset)?;
        let reporting = reserve_fallible_reporting(dataset)?;
        let substitutions = AdmittedSubstitutions::requested_admitted(
            request.substitutions,
            options.declared_prebound,
            &reporting.capability(),
        )
        .map_err(|error| {
            let failure = reporting.failure().map_or_else(
                || bounded_workspace::AdmissionError::from(error),
                bounded_workspace::AdmissionError::Operational,
            );
            fallible_admission_failure(dataset, failure)
        })?;
        let prepared = match self.prepare_request_admitted(
            request.query,
            request.base_iri,
            options.env,
            &substitutions.parameters,
            options.geo,
            &reporting.capability(),
        ) {
            Ok(prepared) => prepared,
            Err(error) => {
                return finish_fallible_query(dataset, Err(error), Some(&reporting.execution()));
            }
        };
        self.query_prepared_fallible_view_admitted(
            dataset,
            &prepared,
            &substitutions,
            options,
            reporting.execution(),
        )
    }

    /// Parse and execute one request under caller-supplied execution governors.
    ///
    /// The governed sibling of [`SparqlEngine::query`], and the only public entry point
    /// through which a governor trip is an *outcome* rather than a failure: it returns a
    /// [`GovernedOutcome`], which is either the complete result or the exhausted budget
    /// with the partial answers the execution reached (see [`PartialAnswers`] for what
    /// those are allowed to claim). A genuine parse or evaluation failure is still an
    /// [`RdfDiagnostic`] — a query that has no answer must never be reported as a query
    /// that ran out of budget.
    ///
    /// # Governors are per call, never per engine
    ///
    /// The live accounting state is built fresh here, for this execution, and dropped with
    /// it. There is deliberately no `with_governors` builder on the engine: consumption is
    /// cumulative, so a state held on the engine would drain one query's budget into the
    /// next and produce an intermittent "this query was fine yesterday" bug that no single
    /// test run can catch. This is the same rule the demand-paging tier states for
    /// [`PagedQueryView`](purrdf_core::ir::PagedQueryView) — caches, evidence, and limits
    /// are operation-local.
    ///
    /// Pass [`QueryGovernors::UNBOUNDED`] to decline every ceiling explicitly, or
    /// [`QueryGovernors::METERED`] to measure an execution without bounding it.
    ///
    /// # Options are a parameter, not an overload
    ///
    /// `options` carries the registries and rewrites this execution runs under —
    /// pass [`QueryOptions::EMPTY`] to configure none. It is required rather than
    /// defaulted because a [`PropertyFunctionRegistry`](crate::property_fn::PropertyFunctionRegistry)
    /// is *parse* configuration: an entry that could not be handed one would parse a
    /// registered relation's predicate as an ordinary triple pattern and answer the
    /// empty bag, silently. See [`QueryOptions`].
    ///
    /// # Errors
    ///
    /// Propagates parse and evaluation errors as an [`RdfDiagnostic`]. A tripped governor
    /// is **not** an error and does not surface here.
    pub fn query_governed(
        &self,
        dataset: &Arc<RdfDataset>,
        request: SparqlRequest<'_>,
        options: &QueryOptions<'_, '_>,
        governors: &QueryGovernors,
    ) -> Result<GovernedOutcome, RdfDiagnostic> {
        self.query_governed_view(&**dataset, request, options, governors)
    }

    /// [`Self::query_governed`] over any [`DatasetView`] backend: the per-call governed
    /// body both it and [`Self::query_governed_with_source_view`] run.
    ///
    /// # Errors
    /// Returns the original parse, admission or evaluation diagnostic.
    pub fn query_governed_view<'d, D: DatasetView + Sync>(
        &'d self,
        dataset: &'d D,
        request: SparqlRequest<'_>,
        options: &QueryOptions<'d, 'd>,
        governors: &QueryGovernors,
    ) -> Result<GovernedOutcome, RdfDiagnostic> {
        let publication = crate::user_fn::RefusalPublication::default();
        checked_query_read(dataset, &publication, || {
            let options = publication.options(dataset, *options)?;
            let reporting = bounded_workspace::reserve_reporting(dataset)
                .map_err(bounded_workspace::AdmissionError::into_diagnostic::<D>)?;
            let planning = reporting.execution();
            let admitted = AdmittedSubstitutions::requested_admitted(
                request.substitutions,
                options.declared_prebound,
                &planning.capability(),
            )?;
            let prepared = self.prepare_request_admitted(
                request.query,
                request.base_iri,
                options.env,
                &admitted.parameters,
                options.geo,
                &planning.capability(),
            )?;
            check_live_select(&prepared, governors)?;
            let governed = if governors.is_engaged_in(purrdf_core::ResourceDimension::LiveBytes) {
                Some(
                    bounded_workspace::reserve_governed_reporting(dataset, governors)
                        .map_err(bounded_workspace::AdmissionError::into_diagnostic::<D>)?,
                )
            } else {
                None
            };
            let workspace = governed
                .as_ref()
                .map_or(planning, bounded_workspace::ReportingWorkspace::execution);
            let state = admit_live_select_state(governors, &workspace.capability())?;
            self.query_governed_prepared_admitted(
                dataset,
                &prepared,
                &admitted,
                &options,
                &state,
                Sequencing::Free,
                &workspace,
                &mut QueryCoordinates::NotStarted,
            )
            .map(AdmittedGovernedOutcome::into_caller)
        })
    }

    /// [`Self::query_governed`] over any [`DatasetView`] backend,
    /// for a plan already returned by [`Self::prepare_query`] or
    /// [`Self::prepare_query_with_options`].
    ///
    /// Governors are per call here too — `governors` configures this one execution and
    /// nothing else, so the same `prepared` plan can be run under different budgets
    /// without one run's consumption reaching the next.
    ///
    /// `options` must name the same property-function registry the plan was prepared
    /// against: the registry decides both which predicates became call nodes and which
    /// relation each call resolves to, and the admission estimate prices a call from its
    /// declared row bound.
    ///
    /// # Errors
    ///
    /// Propagates evaluation errors as an [`RdfDiagnostic`]. A tripped governor is **not**
    /// an error and does not surface here.
    pub fn query_prepared_governed_view<
        D: DatasetView<ReadError = std::convert::Infallible> + Sync,
    >(
        &self,
        dataset: &D,
        prepared: &PreparedQuery,
        substitutions: &[(String, TermValue)],
        options: &QueryOptions<'_, '_>,
        governors: &QueryGovernors,
    ) -> Result<GovernedOutcome, RdfDiagnostic> {
        let publication = crate::user_fn::RefusalPublication::default();
        checked_query_read(dataset, &publication, || {
            let options = publication.options(dataset, *options)?;
            check_live_select(prepared, governors)?;
            let reporting = bounded_workspace::reserve_governed_reporting(dataset, governors)
                .map_err(bounded_workspace::AdmissionError::into_diagnostic::<D>)?;
            let workspace = reporting.execution();
            let state = admit_live_select_state(governors, &workspace.capability())?;
            self.query_governed_prepared_admitted(
                dataset,
                prepared,
                &AdmittedSubstitutions::prepared(substitutions),
                &options,
                &state,
                Sequencing::Free,
                &workspace,
                &mut QueryCoordinates::NotStarted,
            )
            .map(AdmittedGovernedOutcome::into_caller)
        })
    }

    /// Open `prepared` — a `SELECT` that projects exactly one property-function call,
    /// under optional `LIMIT`s and row-by-row `FILTER`s — as a
    /// [`CallCursor`](crate::CallCursor): the call's
    /// solutions read one at a time as the caller asks, with the invocation held open
    /// between reads, instead of drained into an answer before the first is readable.
    ///
    /// The invocation is the one [`Self::query_prepared_governed_view`] makes for the
    /// same plan under [`QueryGovernors::UNBOUNDED`]: the same registry admission, the
    /// same arguments, the same declared-mode check, the same row licence, the same
    /// per-row width check and unification. So every prefix of what the cursor yields
    /// is a prefix of that answer, row for row; what the caller decides is how much of
    /// it is ever produced. Its receipt is taken when the caller stops —
    /// [`CallCursor::settle`](crate::CallCursor::settle) — rather than when the
    /// relation runs out, because a caller that stopped early is exactly the caller the
    /// receipt must still describe.
    ///
    /// `options` must name the registry the plan was prepared against, as for every
    /// prepared-plan entry. Whether a plan has the shape this reads is answerable
    /// without opening anything: [`PreparedQuery::is_call_read`].
    ///
    /// # Errors
    ///
    /// A plan whose registry disagrees with `options`, a query that is not one
    /// projected call (an `OFFSET`, a dataset clause, a `FILTER` it cannot evaluate row
    /// by row, any other operator between the call and the root), and every failure the governed lane raises before the invocation's
    /// first row: an unregistered relation, an arity or access mode it does not
    /// declare, a relation that refuses to open.
    pub fn open_call_cursor<'query>(
        &self,
        prepared: &PreparedQuery,
        options: &QueryOptions<'_, 'query>,
    ) -> Result<crate::CallCursor<'query>, RdfDiagnostic> {
        self.open_call_cursor_admitted(prepared, options, &crate::WorkspaceCapability::resident())
            .map_err(EvaluationFailure::into_diagnostic)
    }

    /// Open the same production read with inseparable native storage admission.
    /// Returned cells are read through [`crate::CallCursor::next_admitted_row`].
    ///
    /// # Errors
    /// Returns the original plan, producer or workspace admission refusal.
    pub fn open_call_cursor_admitted<'query>(
        &self,
        prepared: &PreparedQuery,
        options: &QueryOptions<'_, 'query>,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<crate::CallCursor<'query>, EvaluationFailure> {
        let mut frame = crate::workspace::LexicalFrame::new(workspace);
        let mut memory = purrdf_lex::allocation::Memory::new(&mut frame);
        check_plan_matches_registries_with_memory(prepared, options, &[], &mut memory)?;
        let refused = |refusal: crate::CallReadRefusal| {
            refusal.into_diagnostic_admitted(workspace).map_or_else(
                EvaluationFailure::Evaluation,
                EvaluationFailure::RetainedDiagnostic,
            )
        };
        let shape = prepared.call_read_shape().map_err(refused)?;
        let read = shape.one_call().map_err(refused)?;
        // What a `FILTER` over the call is evaluated in: this engine's own context
        // configuration (`Self::eval_ctx`), the query's base IRI, and `NOW()` read once,
        // here — every value the materialised lane's single context would carry.
        let filtering = crate::property_fn_eval::FilterContext {
            options: self.eval_options,
            xpath_regex: options.xpath_regex.or(self.xpath_regex),
            disjoint_language_strings: options.disjoint_language_strings,
            standpoint_predicates: self.standpoint_predicates.clone(),
            loss_vocabulary: self.loss_vocabulary.clone(),
            base_iri: prepared
                .query
                .base_iri()
                .map(|base| crate::eval::EffectiveBase::copy(base.as_str(), workspace))
                .transpose()?,
            now: coordinates::now(options.now, workspace)?,
        };
        crate::property_fn_eval::open_call_cursor(
            read,
            options.property_functions(),
            filtering,
            options.candidate_scope,
            workspace,
            options.geo,
        )
        .map_err(EvaluationFailure::from)
    }

    /// Open an admitted property read with its original caller-owned search evidence.
    ///
    /// # Errors
    /// Preserves native source, declaration and workspace refusal.
    pub fn open_call_cursor_evidence<'query, I: purrdf_core::ViewTermId>(
        &self,
        prepared: &PreparedQuery,
        options: &QueryOptions<'_, 'query>,
        workspace: &crate::WorkspaceCapability,
        source: &dyn crate::EvidenceSource<I>,
    ) -> Result<crate::CallCursor<'query>, EvaluationFailure> {
        let mut cursor = self.open_call_cursor_admitted(prepared, options, workspace)?;
        cursor
            .bind_search_evidence(
                source,
                options.property_functions(),
                options.candidate_scope,
            )
            .map_err(EvaluationFailure::from)?;
        Ok(cursor)
    }

    /// Construct and configure one query context before evaluation begins. Keeping
    /// the context and its options in one builder keeps ordinary and governed
    /// executions on the same options application seam. On `wasm32` the construction
    /// frame must return before recursive evaluation so its temporary contexts consume
    /// no space underneath that evaluation on the fixed shadow stack.
    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn query_ctx<'d, D: DatasetView + Sync>(
        &'d self,
        dataset: &'d D,
        options: &QueryOptions<'d, 'd>,
        workspace: &crate::workspace::QueryWorkspace<D::ReadError>,
    ) -> Result<EvalCtx<'d, D>, EvaluationFailure> {
        apply_query_options(self.eval_ctx(dataset, workspace, options)?, options)
    }

    /// The context every governed lane evaluates in: governors attached, `options`
    /// applied (a federated source among them, when the request carries one), and
    /// witnessing armed.
    ///
    /// One builder for both governed egresses — the owned [`GovernedOutcome`] below and
    /// the borrowed [`Self::query_governed_interned_in_operation`] — because what
    /// distinguishes a governed context from an ungoverned one is exactly what a second
    /// builder could forget. Witnessing is the case in point: a governed outcome carries
    /// a `RelationIdentity`, which has a slot for the witness, so the execution can
    /// REPORT a relation that declares its index was not whole instead of refusing the
    /// query. See `EvalCtx::witnessing`: the flag is a fact about the return type, never
    /// a caller's preference, and a governed lane that left it unset would hand back a
    /// receipt whose witness said nothing about relations that were invoked.
    // On `wasm32` return the context-construction frame before recursive evaluation,
    // including the temporary context moved while attaching governors.
    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn governed_ctx<'d, D: DatasetView + Sync>(
        &'d self,
        dataset: &'d D,
        state: impl Into<crate::workspace::SharedWorkspace<GovernorState>>,
        options: &QueryOptions<'d, 'd>,
        workspace: &crate::workspace::QueryWorkspace<D::ReadError>,
    ) -> Result<EvalCtx<'d, D>, EvaluationFailure> {
        let state: crate::workspace::SharedWorkspace<GovernorState> = state.into();
        let mut options = *options;
        // Copy policy even for an unengaged state; EMPTY's default must not survive
        // an explicit UNBOUNDED request or a future metering fast path.
        options.max_udf_depth = state.max_udf_depth();
        let mut ctx = self
            .query_ctx(dataset, &options, workspace)?
            .with_governor_owner(state);
        ctx.witnessing = true;
        Ok(ctx)
    }

    /// The governed evaluation body behind the owned egress: admit the plan under
    /// `state`'s ceilings, build the context, apply `options`, evaluate on the
    /// trip-aware channel, materialize.
    ///
    /// Every governed entry that answers with an owned [`GovernedOutcome`] — per-call or
    /// operation-scoped, local or federated, over an infallible or a fallible view —
    /// reaches evaluation through here, so the charge points, the admission estimate,
    /// and the options application are wired once. The two axes the entries differ on
    /// are parameters: `options.remote` (a federated entry carries one) and who owns
    /// `state` (a per-call entry built it; an operation entry was handed the one its
    /// whole operation charges). The one governed entry that does not answer with an owned
    /// outcome, [`Self::query_governed_interned_in_operation`], shares this body's
    /// context builder ([`Self::governed_ctx`]) and its verdict ([`resolve_governed`])
    /// and differs only in the egress, which borrows the outcome instead of owning it.
    fn query_governed_prepared_in_state<'d, D: DatasetView + Sync>(
        &'d self,
        dataset: &'d D,
        prepared: &PreparedQuery,
        substitutions: &AdmittedSubstitutions<'_>,
        options: &QueryOptions<'d, 'd>,
        state: &Arc<GovernorState>,
        sequencing: Sequencing,
    ) -> Result<GovernedOutcome, RdfDiagnostic> {
        let publication = crate::user_fn::RefusalPublication::default();
        checked_query_read(dataset, &publication, || {
            if state.is_engaged_in(purrdf_core::ResourceDimension::LiveBytes) {
                return Err(EvaluationFailure::from(crate::EvalError::config(
                    LIVE_SELECT_REQUIRED,
                )));
            }
            let options = publication.options(dataset, *options)?;
            let workspace = bounded_workspace::reserve(
                dataset,
                &prepared.query,
                !substitutions.values.is_empty(),
                &options,
            )?;
            self.query_governed_prepared_admitted(
                dataset,
                prepared,
                substitutions,
                &options,
                &crate::workspace::SharedWorkspace::from(state.clone()),
                sequencing,
                &workspace,
                &mut QueryCoordinates::NotStarted,
            )
            .map(AdmittedGovernedOutcome::into_caller)
        })
    }

    /// One governed measuring/evaluation body after its ingress admits workspace.
    #[allow(
        clippy::too_many_arguments,
        reason = "the shared governed body receives its caller-owned state and admitted workspace"
    )]
    fn query_governed_prepared_admitted<'d, D: DatasetView + Sync>(
        &'d self,
        dataset: &'d D,
        prepared: &PreparedQuery,
        substitutions: &AdmittedSubstitutions<'_>,
        options: &QueryOptions<'d, 'd>,
        state: &crate::workspace::SharedWorkspace<GovernorState>,
        sequencing: Sequencing,
        workspace: &crate::workspace::QueryWorkspace<D::ReadError>,
        capture: &mut QueryCoordinates,
    ) -> Result<AdmittedGovernedOutcome, EvaluationFailure> {
        if state.is_engaged_in(purrdf_core::ResourceDimension::LiveBytes)
            && !workspace.capability().has_live_limit()
        {
            return Err(crate::EvalError::config(LIVE_SELECT_REQUIRED).into());
        }
        if state.is_engaged_in(purrdf_core::ResourceDimension::LiveBytes)
            && let Some(trip) = state.tripped()
        {
            return Ok(live_select_exhausted(state, trip, capture.clone(), None));
        }
        let mut identity = None;
        let outcome = (|| {
            substitutions
                .parameters
                .check_admitted(prepared, options, &workspace.capability())?;
            // `prepared.relations` is the registry fingerprint computed once at prepare and
            // just validated against `options.property_functions()` above — reused rather than
            // re-derived, so this receipt's identity and the plan cache's key never disagree.
            identity = Some(relation_identity(
                prepared,
                options.property_functions(),
                &workspace.capability(),
            )?);
            let relations = &mut identity.as_mut().expect("registry identity admitted").value;
            let survey =
                PlanSurveyContext::new(options, !substitutions.values.is_empty(), false).retained();
            if let Some(refused) = self.admit_refusal(
                dataset,
                &prepared.query,
                survey,
                state,
                relations,
                workspace,
            ) {
                return refused.map(GovernedOutcome::BudgetExhausted);
            }
            let mut ctx = self.governed_ctx(dataset, state.clone(), options, workspace)?;
            ctx.options.force_sequential |= sequencing == Sequencing::Sequential;
            *capture = QueryCoordinates::started(
                &ctx.now,
                ctx.rng_state,
                options.now.is_some(),
                options.entropy_seed.is_some(),
            )?;
            *capture = coordinates::capture_query(
                &ctx,
                prepared,
                Prebindings::Owned(substitutions.values),
                options,
                coordinates::Consumer::Retained,
            )?;
            let evaluated = evaluate_governed_with_substitutions(
                prepared,
                Prebindings::Owned(substitutions.values),
                survey.distinct_planning::<D>(&prepared.query),
                &mut ctx,
            )
            .inspect_err(|_| {
                relations.witness = core::mem::take(&mut ctx.witness);
            })?;
            materialize_governed(evaluated, &mut ctx, state, relations, capture.clone())
        })();
        if matches!(
            outcome,
            Err(EvaluationFailure::Evaluation(
                crate::EvalError::WorkspaceStopped
            ))
        ) && let Some(trip) = state.record_live_denial()
        {
            return Ok(live_select_exhausted(
                state,
                trip,
                capture.clone(),
                identity,
            ));
        }
        outcome.map(|outcome| AdmittedGovernedOutcome {
            outcome,
            _identity: identity
                .expect("published outcome has an admitted registry identity")
                .frame,
        })
    }

    /// [`Self::query_governed`] with a
    /// [`ServiceResolver`](crate::remote::ServiceResolver) injected, so `SERVICE`
    /// clauses resolve through it.
    ///
    /// The governed sibling of [`Self::query_with_source`], and the entry a federated
    /// caller needs: without it, governing a federated query would mean choosing between
    /// a budget and a `SERVICE` clause. The source is handed this execution's stop signal
    /// through the evaluation context exactly as the ungoverned path hands it nothing, so
    /// a deadline can *prevent* a remote request rather than only be noticed once one has
    /// returned.
    ///
    /// This is exactly [`Self::query_governed`] with [`QueryOptions::remote`] set to
    /// `source` — the explicit `source` replaces whatever `options.remote` held — so the
    /// two spellings of a governed federated query cannot answer differently.
    ///
    /// # Errors
    ///
    /// Propagates parse and evaluation errors as an [`RdfDiagnostic`]. A tripped governor
    /// is **not** an error and does not surface here.
    pub fn query_governed_with_source(
        &self,
        dataset: &Arc<RdfDataset>,
        request: SparqlRequest<'_>,
        source: &(dyn crate::remote::ServiceResolver + Sync),
        options: &QueryOptions<'_, '_>,
        governors: &QueryGovernors,
    ) -> Result<GovernedOutcome, RdfDiagnostic> {
        self.query_governed(
            dataset,
            request,
            &QueryOptions {
                remote: Some(source),
                ..*options
            },
            governors,
        )
    }

    /// [`Self::query_governed_with_source`] over any [`DatasetView`] backend whose id type
    /// is the production [`TermId`](purrdf_core::TermId): the per-call governed body with
    /// [`QueryOptions::remote`] set to `source`.
    ///
    /// # Errors
    ///
    /// Propagates parse and evaluation errors as an [`RdfDiagnostic`]. A tripped governor
    /// is **not** an error and does not surface here.
    pub fn query_governed_with_source_view<
        'd,
        D: DatasetView<ReadError = std::convert::Infallible> + Sync,
    >(
        &'d self,
        dataset: &'d D,
        request: SparqlRequest<'_>,
        source: &'d (dyn crate::remote::ServiceResolver + Sync),
        options: &QueryOptions<'d, 'd>,
        governors: &QueryGovernors,
    ) -> Result<GovernedOutcome, RdfDiagnostic> {
        self.query_governed_view(
            dataset,
            request,
            &QueryOptions {
                remote: Some(source),
                ..*options
            },
            governors,
        )
    }

    /// One governed query of a **multi-query operation**, charged against a
    /// `state` the caller owns and reuses across every query of that operation.
    ///
    /// # Why a shared state, when `query_governed` forbids exactly that
    ///
    /// [`Self::query_governed`] builds its state per call and has no `with_governors`
    /// builder, because a state held on the *engine* would drain one caller's budget into
    /// an unrelated caller's query. That rule is about the **engine**, and it is not
    /// weakened here: the state is still owned by whoever is running the operation, still
    /// built per operation, and still dropped with it.
    ///
    /// The distinction this entry exists for is that some operations are not one query.
    /// A SHACL validation runs one `sh:sparql` query **per focus node** — hundreds of them
    /// for one call — and every one of those is the same caller's single request. Handing
    /// each a fresh [`QueryGovernors`] would give an N-focus validation N times the budget
    /// it asked for, which is not a budget. So the operation builds one
    /// [`GovernorState`] and every query inside it charges the same one; the state is
    /// `Sync`, so the operation may run its queries on workers.
    ///
    /// `options` carries what the operation configured: the SHACL-AF function registry
    /// and the property-function registry if it has them, the deterministic blank-mint
    /// prefix a rules run gives each focus node
    /// ([`EvalCtx::with_bnode_mint_prefix`]), and
    /// [`QueryOptions::declared_prebound`], the names the caller binds per run. Every
    /// substitution takes the one pre-binding rewrite, whatever
    /// [`QueryOptions::prebinding`] names.
    ///
    /// # Errors
    ///
    /// Propagates parse and evaluation errors as an [`RdfDiagnostic`]. A tripped governor
    /// is **not** an error and does not surface here.
    pub fn query_governed_in_operation<
        'd,
        D: DatasetView<ReadError = std::convert::Infallible> + Sync,
    >(
        &'d self,
        dataset: &'d D,
        request: SparqlRequest<'_>,
        options: &QueryOptions<'d, 'd>,
        state: &Arc<GovernorState>,
    ) -> Result<GovernedOutcome, RdfDiagnostic> {
        let publication = crate::user_fn::RefusalPublication::default();
        checked_query_read(dataset, &publication, || {
            if state.is_engaged_in(purrdf_core::ResourceDimension::LiveBytes) {
                return Err(EvaluationFailure::from(crate::EvalError::config(
                    LIVE_SELECT_REQUIRED,
                )));
            }
            let options = publication.options(dataset, *options)?;
            let reporting = bounded_workspace::reserve_reporting(dataset)
                .map_err(bounded_workspace::AdmissionError::into_diagnostic::<D>)?;
            let workspace = reporting.execution();
            let admitted = AdmittedSubstitutions::requested_admitted(
                request.substitutions,
                options.declared_prebound,
                &workspace.capability(),
            )?;
            let prepared = self.prepare_request_admitted(
                request.query,
                request.base_iri,
                options.env,
                &admitted.parameters,
                options.geo,
                &workspace.capability(),
            )?;
            self.query_governed_prepared_admitted(
                dataset,
                &prepared,
                &admitted,
                &options,
                &crate::workspace::SharedWorkspace::from(state.clone()),
                Sequencing::Free,
                &workspace,
                &mut QueryCoordinates::NotStarted,
            )
            .map(AdmittedGovernedOutcome::into_caller)
        })
    }

    /// Execute a prepared plan under a caller-owned multi-query operation budget.
    ///
    /// This is the prepared sibling of [`Self::query_governed_in_operation`]. It
    /// performs the same registry and execution admission without query text,
    /// parsing, or a plan-cache lookup. Worker-local engines can share the plan
    /// and governor state. Substitutions, prebinding, graph scope and deterministic
    /// blank-node mint prefixes remain per invocation in `options`.
    ///
    /// # Errors
    /// Propagates registry mismatch, admission and evaluation diagnostics. Budget
    /// exhaustion remains a typed [`GovernedOutcome`], never a complete result.
    pub fn query_prepared_governed_in_operation<
        'd,
        D: DatasetView<ReadError = std::convert::Infallible> + Sync,
    >(
        &'d self,
        dataset: &'d D,
        prepared: &PreparedQuery,
        substitutions: &[(String, TermValue)],
        options: &QueryOptions<'d, 'd>,
        state: &Arc<GovernorState>,
    ) -> Result<GovernedOutcome, RdfDiagnostic> {
        self.query_governed_prepared_in_state(
            dataset,
            prepared,
            &AdmittedSubstitutions::prepared(substitutions),
            options,
            state,
            Sequencing::Free,
        )
    }

    /// Parse and execute one request under caller-supplied governors over an
    /// operationally fallible view.
    ///
    /// The governed sibling of [`Self::query_fallible_view`], carrying both meters: the
    /// evidence type is a [`GovernedEvidence`] pair, so every outcome reports the view's
    /// pages and bytes **and** this execution's fuel, rows, and cells. Evaluation is
    /// sequential inside this operation for the same reason the ungoverned fallible path
    /// is — page-request order and exact budget boundaries stay deterministic.
    ///
    /// A resource trip returns a [`GovernedFallibleOutcome::Incomplete`] with
    /// the partial answers and the exact governor that stopped execution.
    ///
    /// # Errors
    ///
    /// Operational failures outrank query diagnostics and governor trips.
    /// Host cancellation and deadlines return the typed stop in
    /// [`FallibleSparqlError::BudgetExhausted`].
    #[allow(
        clippy::result_large_err,
        reason = "the Err side carries the two receipts a governed caller reads (the \
                  view's evidence and this execution's ResourceVectors) plus the certified \
                  partial answers; boxing it would put an allocation on the reporting path \
                  of every non-complete outcome to save one move per query"
    )]
    pub fn query_governed_fallible_view<'d, D>(
        &'d self,
        dataset: &'d D,
        request: SparqlRequest<'_>,
        options: &QueryOptions<'d, 'd>,
        governors: &QueryGovernors,
    ) -> GovernedFallibleSparqlResult<D::Error, GovernedEvidence<D::Evidence>>
    where
        D: FallibleDatasetView + Sync,
    {
        // Built before the preflight so that a view that failed on the way in still
        // reports a (zeroed, honest) governor receipt beside its root cause.
        let reporting = reserve_governed_reporting(dataset, governors)?;
        let state = admit_governor_state(dataset, governors, &reporting.execution())?;
        prepared_fallible::preflight_governed_fallible_view(dataset, &state)?;
        let admitted = AdmittedSubstitutions::requested_admitted(
            request.substitutions,
            options.declared_prebound,
            &reporting.capability(),
        )
        .map_err(|error| {
            let failure = reporting.failure().map_or_else(
                || bounded_workspace::AdmissionError::from(error),
                bounded_workspace::AdmissionError::Operational,
            );
            fallible_admission_failure(dataset, failure)
                .map_evidence(|view| GovernedEvidence::new(view, state.evidence()))
        })?;
        let prepared = match self.prepare_request_admitted(
            request.query,
            request.base_iri,
            options.env,
            &admitted.parameters,
            options.geo,
            &reporting.capability(),
        ) {
            Ok(prepared) => prepared,
            Err(error) => {
                return finish_governed_fallible_query(
                    dataset,
                    &state,
                    Err(error),
                    Some(&reporting.execution()),
                    &QueryCoordinates::NotStarted,
                );
            }
        };
        self.query_prepared_governed_fallible_admitted(
            dataset,
            &prepared,
            &admitted,
            options,
            &state,
            &reporting.execution(),
        )
    }

    /// [`Self::query_governed_fallible_view`] with a federation source injected.
    ///
    /// This is the composed carrier boundary for a lazy local view plus remote
    /// `SERVICE` calls: the returned [`GovernedEvidence`] contains the local view's
    /// page/byte receipt and the evaluator's remote-request, fuel, row, and cell receipt
    /// from the same operation. Operational failure keeps its usual precedence over an
    /// evaluator diagnostic or governor trip.
    ///
    /// Exactly [`Self::query_governed_fallible_view`] with [`QueryOptions::remote`] set to
    /// `source`; the explicit `source` replaces whatever `options.remote` held.
    ///
    /// # Errors
    ///
    /// Returns the same typed outcomes as [`Self::query_governed_fallible_view`]. A
    /// federation failure while the view remains ready is a query diagnostic; a local
    /// view failure remains [`FallibleSparqlError::Operational`].
    #[allow(
        clippy::result_large_err,
        reason = "the Err side carries both operation receipts and certified partial answers"
    )]
    pub fn query_governed_fallible_with_source_view<'d, D>(
        &'d self,
        dataset: &'d D,
        request: SparqlRequest<'_>,
        source: &'d (dyn crate::remote::ServiceResolver + Sync),
        options: &QueryOptions<'d, 'd>,
        governors: &QueryGovernors,
    ) -> GovernedFallibleSparqlResult<D::Error, GovernedEvidence<D::Evidence>>
    where
        D: FallibleDatasetView + Sync,
    {
        self.query_governed_fallible_view(
            dataset,
            request,
            &QueryOptions {
                remote: Some(source),
                ..*options
            },
            governors,
        )
    }

    /// Parse and execute one SPARQL **UPDATE** request under caller-supplied execution
    /// governors.
    ///
    /// The governed sibling of [`SparqlEngine::update`], and the only entry through which a
    /// governor trip on a mutation is an *outcome* rather than a failure: it returns a
    /// [`GovernedUpdateOutcome`], which says the request applied or that a governor stopped
    /// it. A genuine parse or evaluation failure is still an [`RdfDiagnostic`].
    ///
    /// # A trip applies nothing — that is the contract, not a best effort
    ///
    /// On [`GovernedUpdateOutcome::BudgetExhausted`] the caller's `dataset` handle is left
    /// **exactly** as it was found: not re-frozen, not equal-but-rebuilt, the same `Arc`.
    /// That holds however far the request got — a five-operation request whose fifth
    /// operation trips discards the first four with it, because a store carrying part of a
    /// request nobody was told about is corrupt in a way no later query can detect. It is
    /// structural rather than defensive: every operation applies to a copy-on-write branch
    /// of the frozen base, and the single assignment that publishes that branch sits on the
    /// applied path alone (see [`crate::update`] for the full mutation model).
    ///
    /// There is deliberately no partial-mutation payload on the outcome, for the reason
    /// [`GovernedUpdateOutcome`] states.
    ///
    /// # Which ceilings bind a mutation
    ///
    /// Everything an UPDATE's `WHERE` clause does is charged exactly as the same pattern
    /// inside a `SELECT` is — fuel, the intermediate-cell peak, scratch bytes, remote
    /// requests, the recursion guard — and the stop signal is polled at the evaluator's
    /// charge points, before each operation of the request, and before the `LOAD` host seam
    /// issues any I/O. Bulk graph declarations also poll before each entry, and the
    /// private frozen branch polls once more before publication; neither checkpoint
    /// adds a quad mutation charge.
    ///
    /// [`QueryGovernors::with_max_answers`] is the one ceiling that does **not** apply: it
    /// bounds the answer sequence a caller receives, and an UPDATE has none. A request's
    /// size is bounded by the ceilings on the work that computes it, which is what those
    /// other dimensions are. Setting only an answer cap on an update therefore governs
    /// nothing, and is stated here rather than silently approximated by capping some
    /// unrelated quantity.
    ///
    /// # Governors are per call, never per engine
    ///
    /// The live accounting state is built here, for this request, and dropped with it —
    /// the same rule, for the same reason, as [`Self::query_governed`].
    ///
    /// # Options are a parameter, not an overload
    ///
    /// `options` carries the registries this request's `WHERE` clauses run under —
    /// pass [`QueryOptions::EMPTY`] to configure none. Required for the identical
    /// reason [`Self::query_governed`] requires it: a
    /// [`PropertyFunctionRegistry`](crate::property_fn::PropertyFunctionRegistry) is
    /// *parse* configuration, and an UPDATE's `WHERE` is a triple-pattern context —
    /// an entry that could not be handed a registry would parse a registered
    /// relation's predicate as an ordinary triple pattern and either match nothing
    /// or hard-error, never dispatch the call. See [`QueryOptions`].
    ///
    /// # Errors
    ///
    /// Propagates parse and evaluation errors as an [`RdfDiagnostic`]. A tripped governor
    /// is **not** an error and does not surface here.
    pub fn update_governed(
        &self,
        dataset: &mut Arc<RdfDataset>,
        request: SparqlRequest<'_>,
        options: &QueryOptions<'_, '_>,
        governors: &QueryGovernors,
    ) -> Result<GovernedUpdateOutcome, RdfDiagnostic> {
        self.update_governed_over(
            Arc::clone(dataset).into(),
            request,
            options,
            governors,
            |frozen| *dataset = frozen,
        )
    }

    /// Run the same transactional UPDATE while retaining the frozen storage owner.
    /// The destination is replaced only after evaluation, freeze and final stop polling.
    ///
    /// # Errors
    /// Returns the original parse or evaluation diagnostic, leaving the destination unchanged.
    pub fn update_governed_handle(
        &self,
        dataset: &mut purrdf_core::DatasetHandle,
        request: SparqlRequest<'_>,
        options: &QueryOptions<'_, '_>,
        governors: &QueryGovernors,
    ) -> Result<GovernedUpdateOutcome, RdfDiagnostic> {
        self.update_governed_over(dataset.clone(), request, options, governors, |frozen| {
            *dataset = frozen.into();
        })
    }

    fn update_governed_over(
        &self,
        dataset: purrdf_core::DatasetHandle,
        request: SparqlRequest<'_>,
        options: &QueryOptions<'_, '_>,
        governors: &QueryGovernors,
        publish: impl FnOnce(Arc<RdfDataset>),
    ) -> Result<GovernedUpdateOutcome, RdfDiagnostic> {
        if governors.is_engaged_in(purrdf_core::ResourceDimension::LiveBytes) {
            return Err(
                EvaluationFailure::from(crate::EvalError::config(LIVE_SELECT_REQUIRED))
                    .into_diagnostic(),
            );
        }
        let update = self.parse_update(&request, options.env)?;
        let publication = crate::user_fn::RefusalPublication::default();
        let mut options = publication.options(dataset.as_ref(), *options)?;
        // UPDATE forwards options through UpdateEvalConfig, not governed_ctx.
        options.max_udf_depth = governors.max_udf_depth();
        let state = Arc::new(GovernorState::new(governors));
        let mut m = MutableDataset::new_with_graph_existence(dataset, options.graph_existence);
        let cfg = crate::update::UpdateEvalConfig {
            xpath_regex: options.xpath_regex.or(self.xpath_regex),
            standpoint_predicates: self.standpoint_predicates.as_ref(),
            order_cache: &self.order_cache,
            governors: Some(&state),
            options,
        };
        let mut coordinates = QueryCoordinates::NotStarted;
        let tripped = match eval_update(
            &update,
            &mut m,
            self.load_resolver(&options),
            &cfg,
            Some(&mut coordinates),
        ) {
            // A request that ran to the end still does not publish while a trip is latched
            // on the state. The two are normally the same fact — every site that observes a
            // governor also aborts the request — but "normally" is the wrong strength for
            // the one assignment that can corrupt a store, so the publish seam asks the
            // state directly rather than inferring the answer from the control flow that
            // reached it. This is what makes `Applied` mean "no governor stopped this",
            // rather than "no governor stopped this on any path anybody has thought of".
            Ok(()) => {
                // A stop that fired during the final operation must be observed before
                // the only publication assignment. Polling here is deliberately
                // independent of fuel engagement.
                let _ = state.poll_stop();
                state.tripped()
            }
            Err(UpdateAbort::Failed(diagnostic)) => {
                return publication.finish(Err(diagnostic), |_| true);
            }
            Err(UpdateAbort::Tripped(tripped)) => Some(tripped),
        };
        match tripped {
            None => {
                let frozen = m.freeze()?;
                // Freeze can do work after the earlier poll. Observe a stop there
                // before the only assignment that publishes this private branch.
                let _ = state.poll_stop();
                if let Some(tripped) = state.tripped() {
                    return Ok(GovernedUpdateOutcome::BudgetExhausted {
                        tripped,
                        evidence: state.evidence(),
                        coordinates,
                    });
                }
                publish(frozen);
                Ok(GovernedUpdateOutcome::Applied {
                    evidence: state.evidence(),
                    coordinates,
                })
            }
            Some(tripped) => {
                // `m` is dropped here with every mutation the request had reached in it.
                // Dropping the branch IS the rollback; the destination was never written.
                drop(m);
                Ok(GovernedUpdateOutcome::BudgetExhausted {
                    tripped,
                    evidence: state.evidence(),
                    coordinates,
                })
            }
        }
    }

    /// Parse one UPDATE request into algebra, under the [`ParserOptions`] `env`
    /// derives — the `prepare_for`-equivalent for updates: a registered relation's
    /// predicate is recognized as a call node by EXACT IRI here exactly as it is on
    /// the query lane, and a namespace the environment declares is recognized here
    /// exactly as it is there.
    ///
    /// That parity is the point of taking the environment rather than a loose
    /// registry. An UPDATE that read a different parse configuration from the query
    /// lane would mean `DELETE { … } WHERE { ?s <rel> ?o }` and `SELECT … WHERE { ?s
    /// <rel> ?o }` disagreeing about whether `<rel>` is a call — the same text, the
    /// same host, two meanings decided by which verb introduced it.
    ///
    /// UPDATE deliberately bypasses the plan cache: these requests are side-effecting and
    /// are not the hot static-query set the cache exists for; caching a mutating statement
    /// would be a correctness hazard. Shared by the two UPDATE seams so that a governed and
    /// an ungoverned request of the same text, under the same environment, parse
    /// identically — including the base IRI.
    fn parse_update(
        &self,
        request: &SparqlRequest<'_>,
        env: &crate::extension_env::ExtensionEnv<'_>,
    ) -> Result<purrdf_sparql_algebra::Update, RdfDiagnostic> {
        let mut parser = SparqlParser::new();
        if let Some(base) = request.base_iri {
            parser = parser.with_base_iri(base);
        }
        let options = env.parser_options();
        parser
            .parse_update_with(request.query, options)
            .map_err(|e| parse_diagnostic(&e, "native-sparql-update-parse"))
    }

    /// The one **ungoverned** options-carrying UPDATE entry, parameterized by
    /// [`QueryOptions`]: injects a property-function registry (and, symmetrically, a
    /// SHACL-AF function registry and a deterministic blank-mint prefix) into the
    /// `WHERE` evaluation of every `DELETE`/`INSERT … WHERE` in the request.
    /// [`SparqlEngine::update`] is this entry under [`QueryOptions::EMPTY`] — the
    /// ungoverned sibling of [`Self::update_governed`], the same relationship
    /// [`Self::query_with_options_view`] has to [`Self::query_governed`].
    ///
    /// # Errors
    ///
    /// Propagates parse and evaluation errors as an [`RdfDiagnostic`].
    pub fn update_with_options(
        &self,
        dataset: &mut Arc<RdfDataset>,
        request: SparqlRequest<'_>,
        options: &QueryOptions<'_, '_>,
    ) -> Result<(), RdfDiagnostic> {
        let update = self.parse_update(&request, options.env)?;
        let publication = crate::user_fn::RefusalPublication::default();
        let options = publication.options(&**dataset, *options)?;
        // Atomicity is structural: branch a COW MutableDataset off the frozen base,
        // apply every op to the delta, and only on FULL success freeze back. Any
        // error drops `m` and leaves `*dataset` untouched.
        let mut m =
            MutableDataset::new_with_graph_existence(Arc::clone(dataset), options.graph_existence);
        let cfg = crate::update::UpdateEvalConfig {
            xpath_regex: options.xpath_regex.or(self.xpath_regex),
            standpoint_predicates: self.standpoint_predicates.as_ref(),
            order_cache: &self.order_cache,
            // Exactly ungoverned, exactly as this seam was before governors existed —
            // `None` is the absence of the state, not an unbounded one, so no charge site
            // or stop poll is reachable from here at all. A caller who wants ceilings on a
            // mutation names them at `NativeSparqlEngine::update_governed`.
            governors: None,
            options,
        };
        match eval_update(&update, &mut m, self.load_resolver(&options), &cfg, None) {
            Ok(()) => {}
            Err(UpdateAbort::Failed(diagnostic)) => {
                return publication.finish(Err(diagnostic), |_| true);
            }
            // Unreachable by construction: a trip can only originate from the
            // `GovernorState` this seam declines to build, so there is no governor here to
            // stop anything. Stated as an invariant rather than re-rendered as a
            // diagnostic, because a diagnostic on this arm would be a place for a real
            // trip to hide if the invariant ever broke.
            Err(UpdateAbort::Tripped(tripped)) => unreachable!(
                "the ungoverned UPDATE seam attaches no GovernorState, yet {} was reported",
                tripped.label()
            ),
        }
        *dataset = m.freeze()?;
        Ok(())
    }

    /// The `LOAD` source one UPDATE request runs under: the request's own
    /// ([`QueryOptions::load`]) when it names one, otherwise the engine's
    /// ([`Self::with_resolver`]). Both UPDATE seams read it here so the precedence is
    /// stated once.
    fn load_resolver<'r>(
        &'r self,
        options: &QueryOptions<'r, 'r>,
    ) -> Option<&'r dyn GraphResolver> {
        match options.load {
            Some(load) => Some(load),
            None => self.resolver.as_deref(),
        }
    }

    /// Install a host `GraphResolver` so SPARQL `LOAD <iri>` can fetch its source.
    /// A request that names its own ([`QueryOptions::load`]) uses that one instead.
    /// Without either, `LOAD` fails (`native-sparql-load-no-resolver`) and `LOAD SILENT`
    /// succeeds with nothing loaded.
    #[must_use]
    pub fn with_resolver(mut self, resolver: Arc<dyn GraphResolver>) -> Self {
        self.resolver = Some(resolver);
        self
    }

    /// Supply the caller's standpoint predicate table (see
    /// [`StandpointPredicates`]): the `accordingTo`/`sharpens` domain predicate
    /// IRIs that `heldIn` and loss-aware `CONSTRUCT` read from the queried
    /// data. There is **no built-in default** — evaluating `heldIn` on an engine
    /// without this configuration is a hard error.
    #[must_use]
    pub fn with_standpoint_predicates(mut self, predicates: StandpointPredicates) -> Self {
        self.standpoint_predicates = Some(Arc::new(predicates));
        self
    }

    /// Supply the caller's loss-declaration vocabulary (see [`LossVocabulary`]):
    /// the `ProjectionLoss`/`lossCode`/`lostReifies` IRIs emitted by loss-aware
    /// `CONSTRUCT` when a reifier is dropped by the template. There is **no
    /// built-in default** — without this configuration loss declarations stay
    /// inactive and a dropped reifier is projected like a plain `CONSTRUCT`.
    #[must_use]
    pub fn with_loss_vocabulary(mut self, vocab: LossVocabulary) -> Self {
        self.loss_vocabulary = Some(Arc::new(vocab));
        self
    }

    /// Set the evaluation-time options threaded into every per-query context.
    /// Production callers should leave the defaults; tests and benchmarks use
    /// this to flip individual measurement seams (e.g. the differential planner-
    /// correctness test forces the structural BGP order).
    #[must_use]
    pub fn with_eval_options(mut self, options: EvalOptions) -> Self {
        self.eval_options = options;
        self
    }

    /// Select an explicit dated native XPath law and finite per-operation bounds.
    ///
    /// This configures ordinary, prepared, governed and fallible queries, worker
    /// and function-body contexts, on-demand row filters and UPDATE `WHERE`.
    /// No selection retains compatibility behavior. Pattern-language errors stay
    /// expression errors; operational refusals abort the request with their code.
    #[must_use]
    pub const fn with_xpath_regex(
        mut self,
        profile: purrdf_core::xsd_regex::xpath::Profile,
        limits: purrdf_core::xsd_regex::xpath::Limits,
    ) -> Self {
        self.xpath_regex = Some(Selection::new(profile, limits));
        self
    }

    /// The explicitly selected native XPath law and finite bounds, if any.
    #[must_use]
    pub const fn xpath_regex(
        &self,
    ) -> Option<(
        purrdf_core::xsd_regex::xpath::Profile,
        purrdf_core::xsd_regex::xpath::Limits,
    )> {
        Selection::parts(self.xpath_regex)
    }

    /// Parse and feasibility-order one request against the environment that will be
    /// in scope for its evaluation.
    ///
    /// The registry becomes parse configuration through
    /// [`crate::extension_env::derive_parser_options`], which is the one
    /// implementation of that derivation in this crate — see its doc comment and
    /// [`ExtensionEnv::new`](crate::extension_env::ExtensionEnv::new) for why the
    /// union is EXACT-match on [`ParserOptions::property_fn_iris`] and never PREFIX
    /// on [`ParserOptions::property_fn_namespaces`]. A host that wants a whole
    /// namespace recognized declares it in the environment's base options.
    ///
    /// # Why the environment, and not a field on the engine
    ///
    /// This engine used to hold its own base [`ParserOptions`] and derive from those.
    /// That made TWO sources of parse configuration: the engine's field, which
    /// reached every ordinary query, and the environment's base options, which
    /// reached only the function-body bind. A host could declare a relation namespace
    /// on an environment and watch it apply to `sh:SPARQLFunction` bodies and to
    /// nothing else — the declared IRI lowering to an ordinary triple pattern in a
    /// `sh:sparql` body, matching nothing, and conforming green. That is the silent
    /// reclassification this environment exists to make impossible, surviving at a
    /// sibling door because the door read a different configuration.
    ///
    /// There is now one source. An environment is the only thing that says how a
    /// SPARQL text is read, so a door cannot read a different one.
    ///
    /// An empty environment contributes nothing, so a query on a host that has not
    /// configured the seam parses under exactly the options it always did.
    fn prepare_for(
        &self,
        query: &str,
        base_iri: Option<&str>,
        env: &crate::extension_env::ExtensionEnv<'_>,
        geo: &purrdf_geo_kernel::GeoProfile,
    ) -> Result<Arc<PreparedQuery>, RdfDiagnostic> {
        self.cache
            .borrow_mut()
            .prepare_execution_plan(query, base_iri, env, &[], &[], geo)
    }

    /// [`Self::prepare_for`] for a request that carries substitutions: the plan is
    /// admitted with every substituted name counted as bound wherever the request's
    /// rewrite binds it, exactly as [`Self::prepare_execution`] admits its declared
    /// parameters.
    ///
    /// A request's substitutions are bound on every run of it — each one carries its
    /// value — so they are the same promise a prepared execution's parameters are.
    /// Admitting the plan without them refused a property-function call whose input is
    /// a substituted variable, in every term kind, as reachable only in a free mode the
    /// relation does not serve, although the rewrite binds that input before the call
    /// is ever invoked. The admission's reach is the request's own rewrite lane, which
    /// is part of the plan-cache key, so a request and a prepared execution with the
    /// same names under the same lane share one plan. A request with no substitutions
    /// reaches the same entry [`Self::prepare_for`] does.
    fn prepare_request(
        &self,
        query: &str,
        base_iri: Option<&str>,
        env: &crate::extension_env::ExtensionEnv<'_>,
        admitted: &RequestParameters<'_>,
        geo: &purrdf_geo_kernel::GeoProfile,
    ) -> Result<Arc<PreparedQuery>, RdfDiagnostic> {
        self.cache.borrow_mut().prepare_execution_plan(
            query,
            base_iri,
            env,
            &admitted.names,
            &admitted.exempt,
            geo,
        )
    }

    fn prepare_for_admitted(
        &self,
        query: &str,
        base_iri: Option<&str>,
        env: &crate::extension_env::ExtensionEnv<'_>,
        geo: &purrdf_geo_kernel::GeoProfile,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<PreparedHandle, EvaluationFailure> {
        self.cache.borrow_mut().prepare_execution_plan_admitted(
            query,
            base_iri,
            env,
            &[],
            &[],
            geo,
            workspace,
        )
    }

    fn prepare_request_admitted(
        &self,
        query: &str,
        base_iri: Option<&str>,
        env: &crate::extension_env::ExtensionEnv<'_>,
        admitted: &RequestParameters<'_>,
        geo: &purrdf_geo_kernel::GeoProfile,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<PreparedHandle, EvaluationFailure> {
        self.cache.borrow_mut().prepare_execution_plan_admitted(
            query,
            base_iri,
            env,
            &admitted.names,
            &admitted.exempt,
            geo,
            workspace,
        )
    }

    /// Bind every SPARQL-bodied function in `functions` against `env`: parse each
    /// body under the environment's effective [`ParserOptions`] and
    /// feasibility-order it against the environment's relation registry.
    ///
    /// # Why binding is a separate step, and why it happens here
    ///
    /// A `sh:SPARQLFunction` declaration is read once, when a shapes graph is
    /// loaded. The relation registry it must be interpreted against is a
    /// call-scoped table a host installs per validation, and the same shapes graph
    /// is routinely validated many times under different ones. There is therefore
    /// no single parse of a body that is correct for every validation, and a body
    /// parsed at load time — as one was, under no options at all — silently lowered
    /// every registered relation IRI to an ordinary triple pattern. Binding is the
    /// moment the two finally meet, and it is the only moment at which the answer
    /// is knowable.
    ///
    /// It lives on the engine because the engine owns the [`PlanCache`], and a body
    /// is a SPARQL text like any other: memoized on the same key, admitted by the
    /// same `admit_algebra_with`, feasibility-ordered by the same pass, and accounted
    /// against the same eviction and memory ceilings. A private cache for function
    /// bodies would have been a second, unevicted, unaccounted copy of machinery
    /// that already exists and is already correct.
    ///
    /// Binding also moves a class of error earlier. A body naming a relation IRI
    /// that is declared but unregistered, or whose relation chain no declared
    /// access mode can serve, now fails HERE — once, before any focus node is
    /// visited — rather than per row, deep inside an evaluation, as a failure whose
    /// message names a row rather than a declaration.
    ///
    /// # Errors
    ///
    /// An [`RdfDiagnostic`] naming the function whose body failed, wrapping the
    /// parse or admission diagnostic. A registry with no SPARQL-bodied functions
    /// reads nothing and cannot fail.
    pub fn bind_functions(
        &self,
        functions: crate::user_fn::UserFunctionRegistry,
        env: &crate::extension_env::ExtensionEnv<'_>,
    ) -> Result<crate::user_fn::BoundFunctionRegistry, RdfDiagnostic> {
        functions
            .validate_standard(&crate::WorkspaceCapability::resident())
            .map_err(|error| EvaluationFailure::from(error).into_diagnostic())?;
        let mut bodies = crate::DetHashMap::with_hasher(crate::DetHasher::new());
        for (iri, func) in functions.sparql_bodied() {
            let prepared = self
                .cache
                .borrow_mut()
                .prepare_in_env(&func.body, None, env)
                .map_err(|e| {
                    // The engine's own diagnostic names the offending IRI inside the
                    // body; the declaration that carried it is knowable only here,
                    // and a shapes author needs both to find the edit to make. The
                    // code is preserved so the failure still classifies as whatever
                    // it actually was — a parse error, an unregistered relation, an
                    // infeasible chain — rather than collapsing into one code that
                    // means "something about a function".
                    RdfDiagnostic::error(
                        e.code,
                        format!("SHACL-AF function <{iri}> body: {}", e.message),
                    )
                })?;
            bodies.insert(iri.clone(), prepared);
        }
        Ok(crate::user_fn::BoundFunctionRegistry::from_prepared(
            functions,
            bodies,
            env.id(),
        ))
    }

    /// Build the per-query evaluation context, threading the engine-level
    /// configuration (order cache + standpoint predicate table + loss vocabulary +
    /// eval options) into it. Caller coordinates are selected before sampling;
    /// only an input the request omits is read from the host.
    fn eval_ctx<'d, D: DatasetView + Sync>(
        &'d self,
        dataset: &'d D,
        workspace: &crate::workspace::QueryWorkspace<D::ReadError>,
        options: &QueryOptions<'d, 'd>,
    ) -> Result<EvalCtx<'d, D>, crate::EvalError> {
        let capability = workspace.capability();
        let mut ctx = EvalCtx::new_admitted(dataset, &capability, || {
            Ok((
                coordinates::now(options.now, &capability)?,
                match options.entropy_seed {
                    Some(seed) => seed,
                    None => crate::clock::entropy_seed()?,
                },
            ))
        })?
        .with_eval_options(self.eval_options);
        ctx.xpath_regex = self.xpath_regex;
        ctx.bounded_workspace = crate::eval::WorkspaceAdmission::Admitted;
        ctx.workspace = workspace.clone();
        ctx.growth = workspace.capability();
        if workspace.is_bounded() {
            ctx.options.force_sequential = true;
        } else {
            ctx = ctx.with_bounded_order_cache(&self.order_cache);
        }
        if let Some(predicates) = &self.standpoint_predicates {
            ctx = ctx.with_shared_standpoint_predicates(Arc::clone(predicates));
        }
        if let Some(vocab) = &self.loss_vocabulary {
            ctx = ctx.with_shared_loss_vocabulary(Arc::clone(vocab));
        }
        Ok(ctx)
    }

    /// Explain what the engine will do with `query_text` against `dataset`, and what it
    /// costs: the cost-based BGP join orders, the per-node charge ledger, the planner's
    /// prediction beside the cardinality that actually materialised, and the identity of
    /// the charge schedule all of it was priced under.
    ///
    /// [`QueryExplanation::join_orders`] is the value this method used to return: for every
    /// BGP with at least two triple patterns, its patterns in the order the planner
    /// selected, with BGPs visited in a left-to-right DFS over the algebra so subqueries,
    /// `OPTIONAL`/`UNION` branches, and `GRAPH` blocks all appear in query-text order.
    ///
    /// # This **evaluates** the query
    ///
    /// It has to. A ledger of what a query cost cannot be derived from its text, and the
    /// planner's error — the one thing an EXPLAIN is for — is only observable by putting
    /// the estimate beside the count. The evaluation runs under
    /// [`QueryGovernors::METERED`], which engages every counter at a ceiling nothing can
    /// reach: the query is measured, never bounded, so the explanation describes the run a
    /// caller would actually get. Engine state is still not mutated (the plan cache's
    /// memoized parse aside, exactly as every other entry point warms it).
    ///
    /// The consequence to expect is that a query which fails to *evaluate* now fails to
    /// explain, with the same diagnostic — a `SERVICE` clause on an engine with no
    /// federation source being the practical case. That is the honest report: there is no
    /// cost to describe for work that cannot be done.
    ///
    /// # Errors
    ///
    /// Returns an [`RdfDiagnostic`] if the query text does not parse, or if evaluating it
    /// fails.
    pub fn explain_query(
        &self,
        dataset: &Arc<RdfDataset>,
        query_text: &str,
        base_iri: Option<&str>,
    ) -> Result<QueryExplanation, RdfDiagnostic> {
        self.explain_query_view(&**dataset, query_text, base_iri)
    }

    /// Measure a resident query and separately certify its supported output bounds.
    ///
    /// This opt-in report does not change the existing planner estimates or the
    /// intermediate-cell admission decision.
    ///
    /// # Errors
    ///
    /// Returns the diagnostic from preparing, measuring, or certifying the plan.
    pub fn explain_query_with_bounds(
        &self,
        dataset: &Arc<RdfDataset>,
        query_text: &str,
        base_iri: Option<&str>,
    ) -> Result<crate::CertifiedQueryExplanation, RdfDiagnostic> {
        self.explain_for_mode(
            &**dataset,
            query_text,
            base_iri,
            &QueryOptions::EMPTY,
            None,
            true,
        )
        .map(|(explanation, bounds)| {
            crate::CertifiedQueryExplanation::new(
                explanation,
                bounds.expect("certified measurement allocates a bound table"),
            )
        })
    }

    /// [`Self::explain_query`] over any [`DatasetView`] backend whose id type is the
    /// production [`TermId`](purrdf_core::TermId). The cost-based join order is computed against the given
    /// view's cardinalities exactly as the concrete path does.
    ///
    /// # Errors
    ///
    /// Returns an [`RdfDiagnostic`] if the query text does not parse, or if evaluating it
    /// fails.
    pub fn explain_query_view<D: DatasetView<ReadError = std::convert::Infallible> + Sync>(
        &self,
        dataset: &D,
        query_text: &str,
        base_iri: Option<&str>,
    ) -> Result<QueryExplanation, RdfDiagnostic> {
        self.explain_query_with_options_view(dataset, query_text, base_iri, &QueryOptions::EMPTY)
    }

    /// [`Self::explain_query`] with the full [`QueryOptions`] a query evaluation takes —
    /// the SHACL-AF function registry, the property-function registry, AND the
    /// custom-aggregate registry together in one call, so a query that calls into more
    /// than one of them can be explained AT ALL, correctly, in one shot.
    ///
    /// This is the entry [`Self::explain_query`] is defined in terms of, with every
    /// field at [`QueryOptions::EMPTY`]. There is no narrower per-registry explain
    /// entry to fall into instead: a single-registry entry could under-declare a
    /// query that needs more than one registry and silently explain a narrower query
    /// than the one that was asked about (see [`QueryOptions`]'s own documentation),
    /// so every caller holding a property-function registry, a custom-aggregate
    /// registry, or both names them here, exactly as [`Self::query_with_options_view`]
    /// is the non-explain twin that already requires this for [`SparqlEngine::query`]'s
    /// extension seams.
    ///
    /// The measuring run applies the original query context options, including
    /// blank minting and a `SERVICE` source. This text-only convenience supplies
    /// no substitutions; use [`Self::explain_governed_fallible_view`] to measure
    /// typed request bindings and caller-selected ceilings together.
    ///
    /// # Errors
    ///
    /// Returns an [`RdfDiagnostic`] if the query text does not parse, or if evaluating it
    /// fails.
    pub fn explain_query_with_options(
        &self,
        dataset: &Arc<RdfDataset>,
        query_text: &str,
        base_iri: Option<&str>,
        options: &QueryOptions<'_, '_>,
    ) -> Result<QueryExplanation, RdfDiagnostic> {
        self.explain_query_with_options_view(&**dataset, query_text, base_iri, options)
    }

    /// [`Self::explain_query_with_options`] over any [`DatasetView`] backend whose id
    /// type is the production [`TermId`](purrdf_core::TermId).
    ///
    /// # Errors
    ///
    /// Returns an [`RdfDiagnostic`] if the query text does not parse, or if evaluating it
    /// fails.
    pub fn explain_query_with_options_view<
        D: DatasetView<ReadError = std::convert::Infallible> + Sync,
    >(
        &self,
        dataset: &D,
        query_text: &str,
        base_iri: Option<&str>,
        options: &QueryOptions<'_, '_>,
    ) -> Result<QueryExplanation, RdfDiagnostic> {
        self.explain_for(dataset, query_text, base_iri, options, None)
    }

    /// [`Self::explain_query_with_options`] with a host stop signal attached to the
    /// evaluation it measures.
    ///
    /// The evaluation still runs under [`QueryGovernors::METERED`] — every dimension
    /// counted, none bounded — with `stop` polled at every charge point, exactly as a
    /// governed query polls it. That is what lets a host that must stay responsive (a
    /// cooperative scheduler, a request deadline, a user's cancel) explain a query at all:
    /// the measuring run is as long as the query's own, and without a signal it is
    /// uninterruptible.
    ///
    /// A signal that fires cuts the measuring run short. The explanation is still
    /// returned, and says so: its [`QueryExplanation::evidence`] reports the
    /// [`TrippedGovernor::Stopped`](purrdf_core::TrippedGovernor::Stopped) cause, and its
    /// ledger holds what had been charged when the signal was observed. Those numbers
    /// describe a truncated run, not the query, so a caller that wants the query's cost
    /// reads the evidence first. A signal that never fires changes nothing: the
    /// explanation is the one [`Self::explain_query_with_options`] returns.
    ///
    /// # Errors
    ///
    /// Returns an [`RdfDiagnostic`] if the query text does not parse, or if evaluating it
    /// fails.
    pub fn explain_query_with_stop_signal(
        &self,
        dataset: &Arc<RdfDataset>,
        query_text: &str,
        base_iri: Option<&str>,
        options: &QueryOptions<'_, '_>,
        stop: Arc<dyn crate::governor::StopSignal>,
    ) -> Result<QueryExplanation, RdfDiagnostic> {
        self.explain_for(&**dataset, query_text, base_iri, options, Some(stop))
    }

    /// Measure a query over operational storage, publishing its explanation only
    /// after the final ready read checkpoint.
    ///
    /// The view's own cardinalities determine the join order. Reporting and certified
    /// execution workspace remain reserved through measurement and publication; no
    /// resident dataset is constructed. The successful tuple carries the explanation
    /// and the view's exact operational evidence.
    ///
    /// # Errors
    ///
    /// A typed [`FallibleSparqlError::Operational`] discards the explanation and takes
    /// precedence over parse/evaluation diagnostics. Ordinary query failures retain
    /// their diagnostic and final operational evidence.
    pub fn explain_query_fallible_view<D>(
        &self,
        dataset: &D,
        query_text: &str,
        base_iri: Option<&str>,
    ) -> FallibleScopedResult<crate::RetainedQueryExplanation, D::Error, D::Evidence>
    where
        D: FallibleDatasetView + Sync,
    {
        self.explain_query_with_options_fallible_view(
            dataset,
            query_text,
            base_iri,
            &QueryOptions::EMPTY,
        )
    }

    /// [`Self::explain_query_fallible_view`] with the same registries and request
    /// source as [`Self::explain_query_with_options`]. The resident EXPLAIN option
    /// semantics apply to the same native measuring context.
    ///
    /// Operational reads are sequential, even without a live memory ceiling, so
    /// request order and failure evidence are deterministic. Resident `Infallible`
    /// views retain their ordinary parallel capability through this typed entry.
    /// Bounded storage refuses unpriced supplied options before plan-cache lookup
    /// or dataset data reads.
    ///
    /// # Errors
    ///
    /// As [`Self::explain_query_fallible_view`], including typed workspace refusals.
    pub fn explain_query_with_options_fallible_view<'d, D>(
        &'d self,
        dataset: &'d D,
        query_text: &str,
        base_iri: Option<&str>,
        options: &QueryOptions<'d, 'd>,
    ) -> FallibleScopedResult<crate::RetainedQueryExplanation, D::Error, D::Evidence>
    where
        D: FallibleDatasetView + Sync,
    {
        self.explain_fallible_for(dataset, query_text, base_iri, options, None)
    }

    /// [`Self::explain_query_with_options_fallible_view`] with a host stop signal
    /// polled by its metered measuring run.
    ///
    /// A stop alone returns an explanation with `Stopped` governor evidence, exactly
    /// as [`Self::explain_query_with_stop_signal`] does. A quiet signal leaves the
    /// explanation unchanged. Operational failure takes precedence over either
    /// outcome and prevents any explanation from being published.
    ///
    /// # Errors
    ///
    /// As [`Self::explain_query_fallible_view`].
    pub fn explain_query_with_stop_signal_fallible_view<'d, D>(
        &'d self,
        dataset: &'d D,
        query_text: &str,
        base_iri: Option<&str>,
        options: &QueryOptions<'d, 'd>,
        stop: Arc<dyn crate::governor::StopSignal>,
    ) -> FallibleScopedResult<crate::RetainedQueryExplanation, D::Error, D::Evidence>
    where
        D: FallibleDatasetView + Sync,
    {
        self.explain_fallible_for(dataset, query_text, base_iri, options, Some(stop))
    }

    /// Admit reporting before preparation and retain both guards until the final
    /// storage checkpoint decides whether the measured explanation may escape.
    fn explain_fallible_for<'d, D>(
        &'d self,
        dataset: &'d D,
        query_text: &str,
        base_iri: Option<&str>,
        options: &QueryOptions<'d, 'd>,
        stop: Option<Arc<dyn crate::governor::StopSignal>>,
    ) -> FallibleScopedResult<crate::RetainedQueryExplanation, D::Error, D::Evidence>
    where
        D: FallibleDatasetView + Sync,
    {
        let governors = match stop {
            Some(signal) => QueryGovernors::METERED.with_stop_signal(signal),
            None => QueryGovernors::METERED,
        };
        self.explain_governed_fallible_view(
            dataset,
            SparqlRequest {
                query: query_text,
                base_iri,
                substitutions: &[],
            },
            options,
            &governors,
        )
        .map(|(explanation, evidence)| (explanation, evidence.view))
        .map_err(|error| error.map_evidence(|evidence| evidence.view))
    }

    /// Measure the same admitted request and ceilings as
    /// [`Self::query_governed_fallible_view`] over the caller's captured view.
    ///
    /// Typed substitutions use the native preparation and substitution owners.
    /// The ledger describes the substituted query actually measured. Numeric
    /// ceilings, including zero, and caller cancellation reach that execution
    /// unchanged. A healthy stopped or forecast-refused run returns its measured
    /// explanation with the actual governor trip; it does not certify complete
    /// query answers. Both success and failure carry the original view and
    /// governor receipts. The retained explanation owns its native buffers after
    /// the source and invocation context are destroyed.
    ///
    /// # Errors
    /// Preserves typed operational refusal ahead of query diagnostics or stops.
    /// No explanation is published after an operationally failed read or a failed
    /// final checkpoint. Allocation and control refusals retain their native forms.
    #[allow(
        clippy::result_large_err,
        reason = "the failure carries the original operational and governor receipts"
    )]
    pub fn explain_governed_fallible_view<'d, D>(
        &'d self,
        dataset: &'d D,
        request: SparqlRequest<'_>,
        options: &QueryOptions<'d, 'd>,
        governors: &QueryGovernors,
    ) -> FallibleScopedResult<
        crate::RetainedQueryExplanation,
        D::Error,
        GovernedEvidence<D::Evidence>,
    >
    where
        D: FallibleDatasetView + Sync,
    {
        preflight_fallible_view(dataset).map_err(|error| {
            error.map_evidence(|view| {
                GovernedEvidence::new(view, GovernorState::new(governors).evidence())
            })
        })?;
        let reporting = reserve_governed_reporting(dataset, governors)?;
        let state = admit_governor_state(dataset, governors, &reporting.execution())?;
        let admitted = AdmittedSubstitutions::requested_admitted(
            request.substitutions,
            options.declared_prebound,
            &reporting.capability(),
        )
        .map_err(|error| {
            let failure = reporting.failure().map_or_else(
                || bounded_workspace::AdmissionError::from(error),
                bounded_workspace::AdmissionError::Operational,
            );
            fallible_admission_failure(dataset, failure)
                .map_evidence(|view| GovernedEvidence::new(view, state.evidence()))
        })?;
        let prepared = match self.prepare_request_admitted(
            request.query,
            request.base_iri,
            options.env,
            &admitted.parameters,
            options.geo,
            &reporting.capability(),
        ) {
            Ok(prepared) => prepared,
            Err(error) => {
                return finish_fallible_read(dataset, Err(error), Some(&reporting.execution()))
                    .map(|(explanation, view)| {
                        (explanation, GovernedEvidence::new(view, state.evidence()))
                    })
                    .map_err(|error| {
                        error.map_evidence(|view| GovernedEvidence::new(view, state.evidence()))
                    });
            }
        };
        let workspace =
            reserve_fallible_execution(dataset, reporting.execution()).map_err(|error| {
                error.map_evidence(|view| GovernedEvidence::new(view, state.evidence()))
            })?;
        let publication = crate::user_fn::RefusalPublication::default();
        let options = publication
            .options(dataset, *options)
            .map_err(|diagnostic| {
                fallible_admission_failure(
                    dataset,
                    bounded_workspace::AdmissionError::Query(diagnostic),
                )
                .map_evidence(|view| GovernedEvidence::new(view, state.evidence()))
            })?;
        let mut capture = QueryCoordinates::NotStarted;
        let measured = admitted
            .parameters
            .check_admitted(&prepared, &options, &workspace.capability())
            .and_then(|()| {
                self.explain_prepared(
                    dataset,
                    ExplanationExecution {
                        prepared: &prepared,
                        substitutions: Prebindings::Owned(admitted.values),
                        state: &state,
                        certify_bounds: false,
                    },
                    &options,
                    Sequencing::for_view::<D>(),
                    &workspace,
                    &mut capture,
                )
            });
        let measured = measured.and_then(|(explanation, _)| {
            // Every surviving metadata buffer already carries its original owner.
            // Publication adds only its concrete immutable shared control.
            let capability = workspace.capability();
            Ok(crate::RetainedQueryExplanation::new(
                explanation,
                workspace.clone(),
                &capability,
            )?)
        });
        if let Some(error) = workspace.take_failure() {
            return Err(fallible_admission_failure(
                dataset,
                bounded_workspace::AdmissionError::Operational(error),
            )
            .map_evidence(|view| {
                GovernedEvidence::new(view, state.evidence()).with_coordinates(capture.clone())
            }));
        }
        publication
            .finish(
                finish_fallible_read(dataset, measured, Some(&workspace)),
                |error| matches!(error, FallibleSparqlError::Query { .. }),
            )
            .map(|(explanation, view)| {
                (
                    explanation,
                    GovernedEvidence::new(view, state.evidence()).with_coordinates(capture.clone()),
                )
            })
            .map_err(|error| {
                error.map_evidence(|view| {
                    GovernedEvidence::new(view, state.evidence()).with_coordinates(capture.clone())
                })
            })
    }

    /// The resident diagnostic projection of the shared admitted measuring body.
    fn explain_for<'d, D: DatasetView + Sync>(
        &'d self,
        dataset: &'d D,
        query_text: &str,
        base_iri: Option<&str>,
        options: &QueryOptions<'d, 'd>,
        stop: Option<Arc<dyn crate::governor::StopSignal>>,
    ) -> Result<QueryExplanation, RdfDiagnostic> {
        self.explain_for_mode(dataset, query_text, base_iri, options, stop, false)
            .map(|(explanation, _)| explanation)
    }

    fn explain_for_mode<'d, D: DatasetView + Sync>(
        &'d self,
        dataset: &'d D,
        query_text: &str,
        base_iri: Option<&str>,
        options: &QueryOptions<'d, 'd>,
        stop: Option<Arc<dyn crate::governor::StopSignal>>,
        certify_bounds: bool,
    ) -> Result<MeasuredPlan, RdfDiagnostic> {
        let publication = crate::user_fn::RefusalPublication::default();
        checked_query_read_with_permit(dataset, &publication, || {
            let options = match publication.options(dataset, *options) {
                Ok(options) => options,
                Err(error) => return (Err(error.into()), None),
            };
            let reporting = match bounded_workspace::reserve_reporting(dataset) {
                Ok(reporting) => reporting,
                Err(error) => return (Err(error.into_diagnostic::<D>().into()), None),
            };
            let workspace = reporting.execution();
            let prepared = match self.prepare_for_admitted(
                query_text,
                base_iri,
                options.env,
                options.geo,
                &workspace.capability(),
            ) {
                Ok(prepared) => prepared,
                Err(error) => return (Err(error), Some((reporting, None))),
            };
            let execution = match bounded_workspace::reserve_execution(dataset, workspace) {
                Ok(execution) => execution,
                Err(error) => {
                    return (
                        Err(error.into_diagnostic::<D>().into()),
                        Some((reporting, None)),
                    );
                }
            };
            let governors = match stop {
                Some(signal) => QueryGovernors::METERED.with_stop_signal(signal),
                None => QueryGovernors::METERED,
            };
            let capability = execution.capability();
            let state = match crate::workspace::SharedWorkspace::new_admitted(
                GovernorState::with_workspace(&governors, capability.clone()),
                &capability,
            ) {
                Ok(state) => state,
                Err(error) => {
                    return (Err(error.into()), Some((reporting, Some(execution))));
                }
            };
            let measured = self.explain_prepared(
                dataset,
                ExplanationExecution {
                    prepared: &prepared,
                    substitutions: Prebindings::Owned(&[]),
                    state: &state,
                    certify_bounds,
                },
                &options,
                Sequencing::Free,
                &execution,
                &mut QueryCoordinates::NotStarted,
            );
            (measured, Some((reporting, Some(execution))))
        })
    }

    /// One survey, measuring evaluation and receipt assembly for every EXPLAIN
    /// entry. Its caller holds the admitted workspace through final publication.
    fn explain_prepared<'d, D: DatasetView + Sync>(
        &'d self,
        dataset: &'d D,
        execution: ExplanationExecution<'_>,
        options: &QueryOptions<'d, 'd>,
        sequencing: Sequencing,
        workspace: &crate::workspace::QueryWorkspace<D::ReadError>,
        capture: &mut QueryCoordinates,
    ) -> Result<MeasuredPlan, EvaluationFailure> {
        let ExplanationExecution {
            prepared,
            substitutions,
            state,
            certify_bounds,
        } = execution;
        let capability = workspace.capability();
        let relations = options.property_functions();
        let aggregates = options.aggregates();
        let mode = if certify_bounds {
            PlanSurveyMode::ExplainWithBounds
        } else {
            PlanSurveyMode::Explain
        };
        let estimates = crate::bgp::Estimates::for_state(Some(state));
        let context = PlanSurveyContext::new(options, !substitutions.is_empty(), false);
        let mut survey = self.survey_plan_admitted(
            dataset,
            &prepared.query,
            context,
            estimates,
            mode,
            workspace,
        )?;
        // Direct governed execution admits the un-substituted shape first. Keep
        // that same verdict, then number the actual rewritten measuring tree.
        let judged = self.judged_cells(
            dataset,
            &prepared.query,
            context,
            state,
            survey.peak_cells(),
            workspace,
        )?;
        let refused = record_plan_refusal(state, judged).is_some();
        let substituted = (!refused && !substitutions.is_empty())
            .then(|| runtime_substitution(&prepared.query, substitutions, &capability))
            .transpose()?;
        let (query, plan) = substituted
            .as_ref()
            .map_or((&prepared.query, Some(&prepared.plan)), |substituted| {
                (&substituted.query, None)
            });
        if substituted.is_some() {
            survey = self.survey_plan_admitted(
                dataset,
                query,
                PlanSurveyContext::new(options, false, false),
                estimates,
                mode,
                workspace,
            )?;
        }
        // All immutable metadata and the terminal ledger destination exist before
        // measuring. A sticky operational refusal requires no snapshot allocation.
        let profile = crate::ProfileIdentity::current_admitted(&capability)?;
        let registered = relations.describe_admitted(&capability)?;
        let registered_aggregates = aggregates.describe_admitted(&capability)?;
        let (ledger, publication) =
            ChargeLedger::for_plan_admitted(survey.shape(), &survey.estimates, &capability)?;
        let mut ctx = self
            .governed_ctx(dataset, (*state).clone(), options, workspace)?
            .with_charge_ledger(ledger);
        ctx.options.force_sequential |= sequencing == Sequencing::Sequential;
        *capture = QueryCoordinates::started(
            &ctx.now,
            ctx.rng_state,
            options.now.is_some(),
            options.entropy_seed.is_some(),
        )?;
        *capture = coordinates::capture_query(
            &ctx,
            prepared,
            substitutions,
            options,
            coordinates::Consumer::Retained,
        )?;
        // Every worker reports to this original admitted owner. Installing it
        // before any fork prevents a worker-local report from being lost.
        ctx.shape_state.ensure_reports(&capability)?;
        if !refused {
            evaluate_query_evaluated_over(query, plan, DistinctPlanning::Ordinary, &mut ctx)
                .map_err(EvaluationFailure::Evaluation)?;
        }
        let shapes = ctx.shape_state.take_reports(&capability)?;
        let explanation = QueryExplanation::from_admitted(
            profile,
            survey.orders,
            publication.finish(),
            registered,
            registered_aggregates,
            state.evidence(),
            (shapes, dataset.statement_indexes(), survey.statistics),
        );
        Ok((explanation, survey.certificates))
    }

    fn survey_plan_admitted<D: DatasetView + Sync>(
        &self,
        dataset: &D,
        query: &Query,
        context: PlanSurveyContext<'_, '_>,
        estimates: crate::bgp::Estimates,
        mode: PlanSurveyMode,
        workspace: &crate::workspace::QueryWorkspace<D::ReadError>,
    ) -> Result<crate::bgp::PlanSurvey, crate::EvalError> {
        let _ = self;
        let capability = workspace.capability();
        let active_dataset = ActiveDataset::from_query_dataset_admitted(
            query.dataset(),
            dataset,
            &capability,
            |error| workspace.source_error(error),
        )?;
        let tree = crate::plan::Tree::build_admitted(query_pattern(query), &capability)?;
        let mut survey = crate::bgp::PlanSurvey::for_shape_admitted(tree.shape(), &capability)?;
        survey.record_statistics = !matches!(mode, PlanSurveyMode::Admission);
        survey.input = estimates;
        survey.factorized_count = context.factorized_count;
        survey.factorized_distinct =
            context.distinct_planning::<D>(query) == DistinctPlanning::Factorized;
        if matches!(mode, PlanSurveyMode::ExplainWithBounds) {
            survey.certify_admitted()?;
        }
        crate::bgp::survey_pattern_plans_admitted(
            dataset,
            &active_dataset,
            GraphMatch::Default,
            query_pattern(query),
            context.relations,
            &mut survey,
            workspace,
        )?;
        Ok(survey)
    }

    /// The forecast the intermediate-cell ceiling judges, given the `forecast`
    /// surveyed with the estimates `state` plans from. Header statistics are
    /// no bound on the rows of a join, so a ranked forecast over the ceiling
    /// proves no breach: the plan is surveyed again from counted rows.
    fn judged_cells<D: DatasetView + Sync>(
        &self,
        dataset: &D,
        query: &Query,
        context: PlanSurveyContext<'_, '_>,
        state: &GovernorState,
        forecast: u64,
        workspace: &crate::workspace::QueryWorkspace<D::ReadError>,
    ) -> Result<u64, crate::EvalError> {
        let dimension = purrdf_core::ResourceDimension::IntermediateCells;
        if crate::bgp::Estimates::for_state(Some(state)) == crate::bgp::Estimates::Exact
            || !state.is_engaged_in(dimension)
            || forecast <= state.limits().get(dimension)
        {
            return Ok(forecast);
        }
        let survey = self.survey_plan_admitted(
            dataset,
            query,
            context,
            crate::bgp::Estimates::Exact,
            PlanSurveyMode::Admission,
            workspace,
        )?;
        Ok(survey.peak_cells())
    }

    /// Decide whether `query` may be evaluated at all under `state`'s ceilings, refusing it
    /// when the cost planner already predicts a breach.
    ///
    /// # Why refusing beats reporting
    ///
    /// Every other governor is a *meter*: it observes consumption and stops the execution
    /// once a ceiling is crossed, which means the work that crossed it has already been
    /// done. For fuel or a row count that is fine — the overshoot is one charge point. For
    /// the intermediate-cardinality ceiling it is not, because the work that crosses it is
    /// a single allocation of the bag that crossed it: by the time the meter can report a
    /// materialized cross product, the cross product is in memory. On `wasm32` the
    /// distinction is total rather than merely uncomfortable — an allocation trap aborts
    /// the module, so there is no execution left to return a [`GovernedOutcome`] at all.
    /// Admission is the only mechanism that can act before that point.
    ///
    /// # Determinism, and what an estimate is allowed to claim
    ///
    /// The decision is a pure function of the query as written, the dataset's cardinality
    /// statistics, and the ceiling. The cost model probes the same statistics the join
    /// planner probes, composes them with order-stable arithmetic, and the plan walk visits
    /// nodes in algebra order — so the same query over the same data under the same ceiling
    /// is refused, or admitted, identically on every run and every machine. Nothing here
    /// reads a clock, a thread count, or a hash-map iteration order.
    ///
    /// "As written" is exact: pre-binding substitutions are applied *after* this decision,
    /// so the estimate is the un-substituted plan's. That direction is the safe one — a
    /// substitution can only bind a variable, never free one, so the plan it produces is no
    /// larger than the one priced here — and it is also what keeps the decision independent
    /// of which substitutions a caller happened to pass. The cost is that a heavily
    /// pre-bound query can be refused on its unbound shape; the live ceiling would then have
    /// admitted it, and raising the ceiling to the reported estimate is what gets it run.
    ///
    /// An estimate is an estimate, so the refusal is stated as one: it is reported as
    /// [`TrippedGovernor::Refused`](purrdf_core::TrippedGovernor::Refused), which carries
    /// the *estimate* rather than a consumption it never measured, and it is never a
    /// completeness claim — the outcome is a budget-exhausted one whose certified partial
    /// answer is empty for row- and graph-producing forms. A refused `ASK` is unknown:
    /// its materialized `false` shape cannot soundly represent an unsettled boolean. An
    /// over-estimate therefore costs a caller an answer; it cannot hand them a wrong one.
    /// An under-estimate changes nothing: the live ceiling is still in force and still
    /// trips.
    ///
    /// Returns the refusal as a bare [`BudgetExhausted`] rather than as a
    /// [`GovernedOutcome`], because both governed egresses — the owned one and
    /// [`Self::query_governed_interned_in_operation`] — need the same refusal and
    /// only one of them has a `GovernedOutcome` to put it in.
    fn admit_refusal<D: DatasetView + Sync>(
        &self,
        dataset: &D,
        query: &Query,
        context: PlanSurveyContext<'_, '_>,
        state: &GovernorState,
        identity: &mut RelationIdentity,
        workspace: &crate::workspace::QueryWorkspace<D::ReadError>,
    ) -> Option<Result<BudgetExhausted, EvaluationFailure>> {
        let dimension = purrdf_core::ResourceDimension::IntermediateCells;
        if !state.is_engaged_in(dimension) {
            return None;
        }
        let estimate = self
            .survey_plan_admitted(
                dataset,
                query,
                context,
                crate::bgp::Estimates::for_state(Some(state)),
                PlanSurveyMode::Admission,
                workspace,
            )
            .and_then(|survey| {
                let forecast = survey.peak_cells();
                self.judged_cells(dataset, query, context, state, forecast, workspace)
            });
        let estimate = match estimate {
            Ok(estimate) => estimate,
            Err(error) => return Some(Err(EvaluationFailure::Evaluation(error))),
        };
        let tripped = record_plan_refusal(state, estimate)?;
        let result = match empty_result_for(query, &workspace.capability()) {
            Ok(result) => result,
            Err(error) => return Some(Err(error.into())),
        };
        Some(Ok(BudgetExhausted {
            coordinates: QueryCoordinates::NotStarted,
            tripped,
            evidence: state.evidence(),
            relations: core::mem::replace(identity, RelationIdentity::EMPTY),
            // For SELECT and graph forms this is a certified lower bound over nothing:
            // every item here is an answer, and there are none. ASK has no public witness
            // set, however; its `false` value would read as a settled answer, so the helper
            // withholds it as unknown.
            partial: certain_partial(result, true),
        }))
    }

    /// The one **ungoverned** options-carrying query entry, parameterized by
    /// [`QueryOptions`]: selects the substitution rewrite
    /// ([`QueryOptions::prebinding`]), optionally injects a SHACL-AF function
    /// registry and a property-function registry, and optionally installs a
    /// deterministic blank-mint prefix ([`EvalCtx::with_bnode_mint_prefix`]) so every
    /// blank this evaluation mints carries a caller-supplied identity — the seam the
    /// SHACL rules engine uses to make distinct focus nodes mint distinct `CONSTRUCT`
    /// blanks at mint time.
    ///
    /// This is the ungoverned sibling of [`Self::query_governed_in_operation`], and
    /// the body every narrower ungoverned entry above delegates to. Under
    /// [`QueryOptions::EMPTY`] it behaves exactly like [`SparqlEngine::query`].
    ///
    /// # Errors
    ///
    /// Propagates parse/evaluation errors as an [`RdfDiagnostic`].
    pub fn query_with_options_view<
        'd,
        D: DatasetView<ReadError = std::convert::Infallible> + Sync,
    >(
        &'d self,
        dataset: &'d D,
        request: SparqlRequest<'_>,
        options: &QueryOptions<'d, 'd>,
    ) -> Result<SparqlResult, RdfDiagnostic> {
        let publication = crate::user_fn::RefusalPublication::default();
        checked_query_read(dataset, &publication, || {
            let options = publication.options(dataset, *options)?;
            let reporting = bounded_workspace::reserve_reporting(dataset)
                .map_err(bounded_workspace::AdmissionError::into_diagnostic::<D>)?;
            let workspace = reporting.execution();
            let admitted = AdmittedSubstitutions::requested_admitted(
                request.substitutions,
                options.declared_prebound,
                &workspace.capability(),
            )?;
            let prepared = self.prepare_request_admitted(
                request.query,
                request.base_iri,
                options.env,
                &admitted.parameters,
                options.geo,
                &workspace.capability(),
            )?;
            self.query_prepared_admitted(
                dataset,
                &prepared,
                request.substitutions,
                &options,
                Sequencing::Free,
                &workspace,
            )
        })
    }

    /// Prepare `query` once as a **parameterized execution** that can be bound and
    /// run many times.
    ///
    /// This is the object [`PlanCache`]'s documentation points callers at: pass
    /// changing data as substitutions to a prepared plan rather than splicing it into
    /// query text. Splicing mints a new query, and a new query misses the plan cache,
    /// is re-parsed and is re-admitted; binding a parameter writes a cell.
    ///
    /// `parameters` names the variables the caller will bind. They are interned here,
    /// once, so running never rebuilds a `Variable` from a borrow.
    ///
    /// They are also what a property-function call in `query` is admitted against. A
    /// call is admitted HERE, once, in the access pattern the text shows — and a
    /// parameter is a variable in the text but bound on every run, since a run with a
    /// parameter unbound is refused. So a call whose argument is a parameter is
    /// admitted with that argument bound. Every run applies the one pre-binding rewrite,
    /// which binds a parameter in EVERY property-function call — an `OPTIONAL` arm, a
    /// sub-`SELECT` and an `EXISTS` body included — so every call is admitted with it
    /// bound. A relation that declares a mode for that bound pattern is invoked in it,
    /// which is what lets one prepared execution ask a producer a point question per
    /// run rather than scan it.
    ///
    /// `options`' [`QueryOptions::declared_prebound`] names further variables the
    /// caller's context binds without a slot here — a name its context leaves unbound
    /// on this run, say. Exactly as on a request, the grouping check reads them as
    /// pre-bound; they take no slot and no value.
    ///
    /// # Pre-bound variables on the engine lanes
    ///
    /// A parameter, like a request's substitution, is one value for the whole
    /// evaluation, at every depth. An assignment of one is not refused. Where the name
    /// is already in scope a `BIND` to it is no SPARQL query (§18.2.1) and fails to
    /// parse. Every other assignment joins with the bound value where it is made
    /// (§18.5), by one rule at every depth, a sub-`SELECT` that does not project the
    /// name and an `EXISTS` body included, so an assigned term other than the bound
    /// one leaves the assigning pattern no row. No scope has a `?p` of its own.
    /// `MINUS` sees the bound value on both operands whether or not an operand
    /// mentions `?p`, so every right row subtracts every left row. rdflib 7.6's
    /// `initBindings` is not the reference here: it rebinds a pre-bound name wherever
    /// the query assigns it, and the engine follows the single join rule instead.
    /// A `VALUES ?p { … }`
    /// joins with the bound value where it is written, by the same rule at every
    /// depth: it keeps only the rows that agree with the bound value (none, when it
    /// lists only others), whether it sits in the query's `WHERE` group, an `OPTIONAL`
    /// arm, a `MINUS` operand, an `EXISTS` body or a sub-`SELECT`, so `OPTIONAL {
    /// VALUES ?p { :z } }` keeps each left row unextended. Every row a sub-`SELECT`
    /// makes carries the bound value before it is deduplicated or grouped.
    /// The SHACL lanes are stricter by specification: SHACL 1.2 SPARQL Extensions,
    /// Appendix A forbids `MINUS` and a `VALUES` over a pre-bound name in a SHACL
    /// query, and `purrdf-shapes` refuses both when a shapes graph loads.
    ///
    /// # Errors
    ///
    /// [`RdfDiagnostic`] if `query` does not parse or is refused admission, or if
    /// `parameters` repeats a name — a repeated parameter has no single slot to bind
    /// and would make [`PreparedExecution::bind`] ambiguous about which occurrence it
    /// set.
    ///
    /// # Examples
    ///
    /// ```
    /// # use purrdf_sparql_eval::{NativeSparqlEngine, QueryOptions};
    /// let engine = NativeSparqlEngine::new();
    /// let execution = engine.prepare_execution(
    ///     "SELECT ?o WHERE { ?this <http://example.org/p> ?o }",
    ///     None,
    ///     &["this"],
    ///     &QueryOptions::EMPTY,
    /// )?;
    /// assert_eq!(execution.parameters().len(), 1);
    /// assert_eq!(execution.slot("this"), Some(0));
    /// assert_eq!(execution.slot("absent"), None);
    /// # Ok::<(), purrdf_core::RdfDiagnostic>(())
    /// ```
    pub fn prepare_execution(
        &self,
        query: &str,
        base_iri: Option<&str>,
        parameters: &[&str],
        options: &QueryOptions<'_, '_>,
    ) -> Result<PreparedExecution, RdfDiagnostic> {
        self.prepare_execution_admitted(
            query,
            base_iri,
            parameters,
            options,
            &crate::WorkspaceCapability::resident(),
        )
        .map_err(EvaluationFailure::into_diagnostic)
    }

    /// Prepare a parameterized native read without detaching its plan or slots.
    ///
    /// # Errors
    /// Returns the original parameter/plan diagnostic or native refusal.
    pub fn prepare_execution_admitted(
        &self,
        query: &str,
        base_iri: Option<&str>,
        parameters: &[&str],
        options: &QueryOptions<'_, '_>,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<PreparedExecution, EvaluationFailure> {
        for (index, name) in parameters.iter().enumerate() {
            if parameters[..index].contains(name) {
                return Err(EvaluationFailure::native_diagnostic(
                    "native-sparql-execution-parameter",
                    &format_args!("parameter {name:?} is declared more than once"),
                    workspace,
                ));
            }
        }
        // Sorted for the plan cache key, so one declaration reaches one entry whatever
        // order it was spelled in; the handle below keeps declaration order, which is
        // what its slots are numbered by.
        let mut declared =
            crate::AdmittedVec::from_iter_admitted(parameters.iter().copied(), workspace)?;
        declared.sort_unstable();
        // The further names `options` declares pre-bound with no slot here — exactly
        // what a request's `declared_prebound` is to its substitutions, and in the same
        // sorted, repeat-free form, without any name a slot already declares.
        let mut exempt = crate::AdmittedVec::from_iter_admitted(
            options
                .declared_prebound
                .iter()
                .copied()
                .filter(|name| declared.binary_search(name).is_err()),
            workspace,
        )?;
        exempt.sort_unstable();
        exempt.dedup();
        let prepared = self.cache.borrow_mut().prepare_execution_plan_admitted(
            query,
            base_iri,
            options.env,
            &declared,
            &exempt,
            options.geo,
            workspace,
        )?;
        // The whole admission check, run ONCE here rather than on every run of this
        // execution: the algebra soundness walk, the feasibility replanning walk,
        // and the agreement between this plan and `options`' registries. Nothing it
        // establishes can come undone — the plan behind the `Arc` is immutable and
        // unreachable for mutation, and a later run that supplied DIFFERENT registries
        // is caught by the fingerprint comparison the run still performs. This is the
        // same refusal a first run would have produced, raised earlier; see
        // [`check_prepared_registries_unchanged`]. The replanning walk runs under the
        // same declared parameters the plan was admitted under.
        let mut frame = crate::workspace::LexicalFrame::new(workspace);
        let mut memory = purrdf_lex::allocation::Memory::new(&mut frame);
        admit_structure_with_memory::<true>(&prepared.query, &mut memory)?;
        check_plan_matches_registries_with_memory(&prepared, options, &declared, &mut memory)?;
        if workspace.is_bounded() {
            PreparedExecution::new_admitted(prepared, parameters, workspace)
                .map_err(EvaluationFailure::from)
        } else {
            let prepared = prepared.caller_arc().ok_or_else(|| {
                EvaluationFailure::native_diagnostic(
                    "native-sparql-algebra",
                    &"a resident cache key returned a native allocation owner",
                    workspace,
                )
            })?;
            Ok(PreparedExecution::new(
                prepared,
                parameters
                    .iter()
                    .map(|name| crate::substitute::interned_variable(name))
                    .collect(),
            ))
        }
    }

    /// Run `execution` against `dataset` with its current bindings.
    ///
    /// The plan is already prepared and admitted, so this does no cache probe and no
    /// parse; and the bindings are read from the execution's own parallel slices, so
    /// passing them costs no list to build. It still checks the ONE thing prepare
    /// could not have fixed in advance: that `options` names the SAME
    /// property-function and custom-aggregate registries
    /// [`Self::prepare_execution`] admitted the plan against (see the internal
    /// `check_plan_matches_relations`). `execution` and `options` are supplied by
    /// two different calls, so nothing else stops a caller from preparing under one
    /// registry and running under another; without this check that disagreement
    /// would evaluate silently rather than refuse, because a plan prepared with no
    /// registry has already lowered every registered relation's predicate to an
    /// ordinary triple pattern, and a `Custom` aggregate call was admitted (its
    /// arity checked) against whichever registry resolved its IRI at prepare time.
    ///
    /// `&mut execution` is what makes an execution already in flight unreachable —
    /// see [`crate::execution`] for why that is a guarantee rather than a limitation.
    ///
    /// A `compile_fail` block alone passes for *any* error, including a typo, so the
    /// pair below follows the precedent at [`crate::property_fn::RankFidelity`]: the
    /// twin that differs only in the field under test — here, whether the nested
    /// call reaches the SAME handle or a DIFFERENT one — is the half that shows the
    /// handle is the reason the first one fails to compile.
    ///
    /// Re-entering the same handle from inside its own run is a borrow-check error:
    ///
    /// ```compile_fail,E0499
    /// # use purrdf_core::RdfDatasetBuilder;
    /// # use purrdf_sparql_eval::{NativeSparqlEngine, QueryOptions};
    /// let engine = NativeSparqlEngine::new();
    /// let data = RdfDatasetBuilder::new().freeze().unwrap();
    /// let mut execution = engine
    ///     .prepare_execution("ASK {}", None, &[], &QueryOptions::EMPTY)
    ///     .unwrap();
    /// engine
    ///     .execute(&mut execution, &*data, &QueryOptions::EMPTY, |_outcome| {
    ///         // The SAME handle, borrowed again while the outer call above still
    ///         // holds it: `cannot borrow `execution` as mutable more than once`.
    ///         engine
    ///             .execute(&mut execution, &*data, &QueryOptions::EMPTY, |_| ())
    ///             .unwrap();
    ///     })
    ///     .unwrap();
    /// ```
    ///
    /// — while the byte-identical twin, differing only in reaching a SECOND,
    /// DISTINCT handle from the nested call, compiles and runs:
    ///
    /// ```
    /// # use purrdf_core::RdfDatasetBuilder;
    /// # use purrdf_sparql_eval::{NativeSparqlEngine, QueryOptions};
    /// let engine = NativeSparqlEngine::new();
    /// let data = RdfDatasetBuilder::new().freeze().unwrap();
    /// let mut execution_a = engine
    ///     .prepare_execution("ASK {}", None, &[], &QueryOptions::EMPTY)
    ///     .unwrap();
    /// let mut execution_b = engine
    ///     .prepare_execution("ASK {}", None, &[], &QueryOptions::EMPTY)
    ///     .unwrap();
    /// engine
    ///     .execute(&mut execution_a, &*data, &QueryOptions::EMPTY, |_outcome| {
    ///         // A DIFFERENT handle, borrowed while the outer call above holds
    ///         // `execution_a`: two distinct borrows, so this is unremarkable.
    ///         engine
    ///             .execute(&mut execution_b, &*data, &QueryOptions::EMPTY, |_| ())
    ///             .unwrap();
    ///     })
    ///     .unwrap();
    /// ```
    ///
    /// # Errors
    ///
    /// [`RdfDiagnostic`] if any parameter is still unbound, if `options` supplies a
    /// property-function or custom-aggregate registry that disagrees with the one
    /// `execution` was prepared against (`native-sparql-property-function` or
    /// `native-sparql-aggregate-function`), or if evaluation fails. An unbound
    /// parameter is refused rather than treated as unrestricted: running a query
    /// whose focus was never supplied would answer over every subject, which is a
    /// silently wider answer rather than a visible mistake.
    pub fn execute<'d, D: DatasetView<ReadError = std::convert::Infallible> + Sync, R>(
        &'d self,
        execution: &mut PreparedExecution,
        dataset: &'d D,
        options: &QueryOptions<'d, 'd>,
        visit: impl FnOnce(InternedOutcome<'_, '_, D>) -> R,
    ) -> Result<R, RdfDiagnostic> {
        self.execute_ungoverned(
            execution,
            dataset,
            options,
            false,
            Sequencing::Free,
            None,
            visit,
        )
        .map(|(answer, _)| answer)
    }

    /// Run a retained prepared execution over operational storage, keeping the
    /// scoped visit inside its read/reporting reservation and returning the exact
    /// final operational evidence beside the visitor's caller-owned value.
    ///
    /// Operational reads execute sequentially; resident `Infallible` reads retain
    /// native parallel capability. Publish visitor output only after this returns
    /// `Ok`; a failed read during the visit discards its return value.
    ///
    /// # Errors
    /// A typed operational cause outranks parameter, evaluation and visitor-drain
    /// diagnostics. No result or partial return value escapes an incomplete read.
    pub fn execute_fallible<'d, D, R>(
        &'d self,
        execution: &mut PreparedExecution,
        dataset: &'d D,
        options: &QueryOptions<'d, 'd>,
        visit: impl FnOnce(InternedOutcome<'_, '_, D>) -> R,
    ) -> FallibleScopedResult<R, D::Error, D::Evidence>
    where
        D: FallibleDatasetView + Sync,
    {
        self.execute_fallible_input(execution, dataset, options, false, None, visit)
            .map(|((value, _), evidence)| (value, evidence))
    }

    /// Execute the original prepared plan with claim declarations over an
    /// operationally fallible source. Visitor output and the relation witness
    /// become publishable only with the final successful read receipt.
    ///
    /// # Errors
    /// Preserves original operational, source, declaration and admission causes.
    /// A read refusal discards visitor output and resets retained execution state.
    pub fn execute_witnessed_evidence_fallible<'d, D, R>(
        &'d self,
        execution: &mut PreparedExecution,
        dataset: &'d D,
        options: &QueryOptions<'d, 'd>,
        source: &'d dyn crate::EvidenceSource<D::Id>,
        visit: impl FnOnce(InternedOutcome<'_, '_, D>) -> R,
    ) -> FallibleScopedResult<(R, crate::witness::RelationWitness), D::Error, D::Evidence>
    where
        D: FallibleDatasetView + Sync,
    {
        self.execute_fallible_input(execution, dataset, options, true, Some(source), visit)
    }

    fn execute_fallible_input<'d, D, R>(
        &'d self,
        execution: &mut PreparedExecution,
        dataset: &'d D,
        options: &QueryOptions<'d, 'd>,
        witnessing: bool,
        source: Option<&'d dyn crate::EvidenceSource<D::Id>>,
        visit: impl FnOnce(InternedOutcome<'_, '_, D>) -> R,
    ) -> FallibleScopedResult<(R, crate::witness::RelationWitness), D::Error, D::Evidence>
    where
        D: FallibleDatasetView + Sync,
    {
        let result = (|| {
            preflight_fallible_view(dataset)?;
            let reporting = reserve_fallible_reporting(dataset)?;
            let workspace = reserve_fallible_execution(dataset, reporting.execution())?;
            let publication = crate::user_fn::RefusalPublication::default();
            let options = publication
                .options(dataset, *options)
                .map_err(|diagnostic| {
                    fallible_admission_failure(
                        dataset,
                        bounded_workspace::AdmissionError::Query(diagnostic),
                    )
                })?;
            let evaluated = self.execute_ungoverned_admitted(
                execution,
                dataset,
                &options,
                witnessing,
                Sequencing::for_view::<D>(),
                source,
                &workspace,
                visit,
            );
            if let Some(error) = workspace.take_failure() {
                return Err(fallible_admission_failure(
                    dataset,
                    bounded_workspace::AdmissionError::Operational(error),
                ));
            }
            publication.finish(
                finish_fallible_read(dataset, evaluated, Some(&workspace)),
                |error| matches!(error, FallibleSparqlError::Query { .. }),
            )
        })();
        if result.is_err() {
            execution.reset_after_failure(&crate::WorkspaceCapability::resident());
        }
        result
    }

    /// [`Self::execute`], handing back beside `visit`'s answer the
    /// [`RelationWitness`](crate::RelationWitness) of the run: which index
    /// generation, and which service level, every registered relation the run
    /// invoked stood behind.
    ///
    /// The ungoverned lane with a witness slot, which is exactly what makes it a
    /// second entry rather than a flag: whether an execution records what its
    /// relations attested is a fact about its return type (see the governed lanes'
    /// context builder), and this is the prepared door whose return type carries the
    /// record. A caller that runs one prepared question many times and must hold
    /// each answer to the index generation an earlier read pinned needs the record
    /// of every run, and the governed twin
    /// ([`Self::execute_governed_in_operation`]) would charge each of those runs for
    /// an admission survey and a registry description it declines to use.
    ///
    /// Because the witness can carry it, a relation that declares its index was not
    /// whole is **reported** here rather than refused: its
    /// [`ServiceLevel::Incomplete`](crate::ServiceLevel) is in the witness, as it is
    /// on every witnessed lane, and it is the caller's to act on. [`Self::execute`],
    /// which has nowhere to put it, refuses the query instead.
    ///
    /// # Errors
    ///
    /// As [`Self::execute`], except that a relation's declared shortfall is not one.
    pub fn execute_witnessed<'d, D: DatasetView<ReadError = std::convert::Infallible> + Sync, R>(
        &'d self,
        execution: &mut PreparedExecution,
        dataset: &'d D,
        options: &QueryOptions<'d, 'd>,
        visit: impl FnOnce(InternedOutcome<'_, '_, D>) -> R,
    ) -> Result<(R, crate::witness::RelationWitness), RdfDiagnostic> {
        self.execute_ungoverned(
            execution,
            dataset,
            options,
            true,
            Sequencing::Free,
            None,
            visit,
        )
    }

    /// Execute the original prepared plan with its original claim/search
    /// declarations and relation witness. Rows borrow the same native evaluator
    /// result and retain their original dictionaries; no plan or producer is
    /// replayed to obtain evidence.
    ///
    /// # Errors
    /// Preserves original source, declaration, evaluation and admission failures.
    pub fn execute_witnessed_evidence<
        'd,
        D: DatasetView<ReadError = std::convert::Infallible> + Sync,
        R,
    >(
        &'d self,
        execution: &mut PreparedExecution,
        dataset: &'d D,
        options: &QueryOptions<'d, 'd>,
        source: &'d dyn crate::EvidenceSource<D::Id>,
        visit: impl FnOnce(InternedOutcome<'_, '_, D>) -> R,
    ) -> Result<(R, crate::witness::RelationWitness), RdfDiagnostic> {
        self.execute_ungoverned(
            execution,
            dataset,
            options,
            true,
            Sequencing::Free,
            Some(source),
            visit,
        )
    }

    /// Execute the original witnessed body under an already-owned native authority.
    /// The visitor runs before evaluator scratch is released.
    ///
    /// # Errors
    /// Preserves the original semantic, source and physical refusal.
    pub fn execute_witnessed_admitted<
        'd,
        D: DatasetView<ReadError = std::convert::Infallible> + Sync,
        R,
    >(
        &'d self,
        execution: &mut PreparedExecution,
        dataset: &'d D,
        options: &QueryOptions<'d, 'd>,
        source: Option<&'d dyn crate::EvidenceSource<D::Id>>,
        capability: &crate::WorkspaceCapability,
        visit: impl FnOnce(InternedOutcome<'_, '_, D>) -> R,
    ) -> Result<(R, crate::witness::RelationWitness), EvaluationFailure> {
        self.execute_read_witnessed_admitted(
            execution,
            dataset,
            options,
            source,
            &ReadOperation::from_capability(capability),
            visit,
        )
    }

    /// Execute witnessed evidence with the caller's existing allocation authority.
    /// The enclosing operation checks final operational status after consuming all
    /// returned values. Direct read and admission causes remain typed.
    ///
    /// # Errors
    /// Preserves the original evaluation or storage refusal.
    pub fn execute_read_witnessed_admitted<'d, D: DatasetView + Sync, R>(
        &'d self,
        execution: &mut PreparedExecution,
        dataset: &'d D,
        options: &QueryOptions<'d, 'd>,
        source: Option<&'d dyn crate::EvidenceSource<D::Id>>,
        operation: &ReadOperation<D::ReadError>,
        visit: impl FnOnce(InternedOutcome<'_, '_, D>) -> R,
    ) -> Result<(R, crate::witness::RelationWitness), EvaluationFailure> {
        let publication = crate::user_fn::RefusalPublication::default();
        let workspace = &operation.workspace;
        let result = (|| {
            let options = publication.options(dataset, *options)?;
            self.execute_ungoverned_admitted(
                execution,
                dataset,
                &options,
                true,
                Sequencing::for_view::<D>(),
                source,
                workspace,
                visit,
            )
        })();
        if result.is_err() {
            execution.reset_after_failure(&workspace.capability());
        }
        result
    }

    /// The one body behind [`Self::execute`] and [`Self::execute_witnessed`]:
    /// `witnessing` is whether the caller's return type has a slot for the witness,
    /// and the witness returned is empty exactly when it does not.
    #[allow(
        clippy::too_many_arguments,
        reason = "one execution waist carries the original evidence source beside its existing witness and sequencing policies"
    )]
    fn execute_ungoverned<'d, D: DatasetView + Sync, R>(
        &'d self,
        execution: &mut PreparedExecution,
        dataset: &'d D,
        options: &QueryOptions<'d, 'd>,
        witnessing: bool,
        sequencing: Sequencing,
        source: Option<&'d dyn crate::EvidenceSource<D::Id>>,
        visit: impl FnOnce(InternedOutcome<'_, '_, D>) -> R,
    ) -> Result<(R, crate::witness::RelationWitness), RdfDiagnostic> {
        let result = {
            let publication = crate::user_fn::RefusalPublication::default();
            checked_query_read(dataset, &publication, || {
                let options = publication.options(dataset, *options)?;
                let workspace = bounded_workspace::reserve(
                    dataset,
                    &execution.prepared.query,
                    !execution.parameters().is_empty(),
                    &options,
                )?;
                self.execute_ungoverned_admitted(
                    execution, dataset, &options, witnessing, sequencing, source, &workspace, visit,
                )
            })
        };
        if result.is_err() {
            execution.reset_after_failure(&crate::WorkspaceCapability::resident());
        }
        result
    }

    /// The scoped visit and retained scratch share the ingress's admitted guard.
    #[allow(
        clippy::too_many_arguments,
        reason = "the shared execution body preserves its visitor and witness policy beside the admitted guard"
    )]
    fn execute_ungoverned_admitted<'d, D: DatasetView + Sync, R>(
        &'d self,
        execution: &mut PreparedExecution,
        dataset: &'d D,
        options: &QueryOptions<'d, 'd>,
        witnessing: bool,
        sequencing: Sequencing,
        source: Option<&'d dyn crate::EvidenceSource<D::Id>>,
        workspace: &crate::workspace::QueryWorkspace<D::ReadError>,
        visit: impl FnOnce(InternedOutcome<'_, '_, D>) -> R,
    ) -> Result<(R, crate::witness::RelationWitness), EvaluationFailure> {
        let unbound = execution.unbound();
        if !unbound.is_empty() {
            return Err(EvaluationFailure::native_diagnostic(
                "native-sparql-execution-parameter",
                &format_args!("parameters still unbound: {unbound}"),
                &workspace.capability(),
            ));
        }
        check_prepared_registries_unchanged(&execution.prepared, options, &workspace.capability())?;
        let ctx = self.eval_ctx(dataset, workspace, options)?;
        let mut ctx = apply_query_options(ctx, options)?;
        if let Some(source) = source {
            ctx = ctx.with_evidence_source(source)?;
        }
        ctx.witnessing = witnessing;
        ctx.options.force_sequential |= sequencing == Sequencing::Sequential;
        coordinates::capture_query(
            &ctx,
            &execution.prepared,
            execution.coordinate_bindings(),
            options,
            coordinates::Consumer::Discarded,
        )?;
        // This run's scratch interner comes from the execution's retained workspace
        // rather than from the context's own lazy one — emptied by the previous run
        // but still holding its tables. See `execution::ExecutionWorkspace`.
        if dataset.storage_live_budget().is_none() && !workspace.capability().is_bounded() {
            ctx.scratch = execution.check_out_workspace();
        }
        let evaluated = {
            // The substituted plan, from the execution's own retained tree where it
            // has one. Both lanes reach it through the same call, so which rewrite
            // ran is a property of `options` in one place rather than of two call
            // sites. Scoped so its borrow of `execution` ends before the workspace
            // goes back.
            match execution.substituted_admitted(&workspace.capability()) {
                Ok(substituted) => {
                    evaluate_query_over(substituted.query(), substituted.plan(), &mut ctx)
                        .map_err(EvaluationFailure::Evaluation)
                }
                Err(refused) => Err(refused),
            }
        };
        // `visit` runs BEFORE the workspace goes back, because the outcome it reads
        // resolves `SolutionTerm::Computed` ids through this context's scratch.
        let answer = evaluated.and_then(|outcome| {
            let outcome = execution
                .prepared
                .restore_layout(outcome, &ctx.growth)
                .map_err(EvaluationFailure::Evaluation)?;
            Ok(visit(borrow_outcome(&outcome, &ctx)))
        });
        if dataset.storage_live_budget().is_none() && !workspace.capability().is_bounded() {
            execution.check_in_workspace(&mut ctx.scratch);
        }
        answer.map(|answer| (answer, core::mem::take(&mut ctx.witness)))
    }

    /// [`Self::execute`] under an operation budget: the governed twin, and the entry
    /// a SHACL validation running with governors installed uses.
    ///
    /// [`Self::execute`] is to [`Self::query_interned_view`] exactly what this is to
    /// [`Self::query_governed_interned_in_operation`] — same admission, same budget,
    /// same receipt, and the only difference from the `&str` door is where the plan
    /// and the bindings come from.
    ///
    /// # Why this exists rather than a flag on [`Self::execute`]
    ///
    /// A caller that can run governed or ungoverned has to be able to spell BOTH on
    /// the prepared door, or it keeps the `&str` door alive for one of the two
    /// branches — and a module whose queries reach the engine through two different
    /// doors can grow a third that quietly runs ungoverned. The SHACL side collapses
    /// every one of its queries into a single function precisely so governor
    /// inheritance is a property of the module rather than of separately-remembered
    /// call sites; without a governed prepared entry, preparing anything would split
    /// that door back open.
    ///
    /// # Errors
    ///
    /// As [`Self::execute`]: [`RdfDiagnostic`] if any parameter is still unbound, if
    /// `options` names a property-function or custom-aggregate registry that
    /// disagrees with the one `execution` was prepared against, or if evaluation
    /// fails. A tripped governor is **not** an error — it surfaces as
    /// [`InternedGoverned::BudgetExhausted`] carrying its certified partial answers,
    /// and `visit` does not run, exactly as on the `&str` door.
    pub fn execute_governed_in_operation<
        'd,
        D: DatasetView<ReadError = std::convert::Infallible> + Sync,
        R,
    >(
        &'d self,
        execution: &mut PreparedExecution,
        dataset: &'d D,
        options: &QueryOptions<'d, 'd>,
        state: &Arc<GovernorState>,
        visit: impl FnOnce(InternedOutcome<'_, '_, D>) -> R,
    ) -> Result<InternedGoverned<R>, RdfDiagnostic> {
        let result = {
            let publication = crate::user_fn::RefusalPublication::default();
            checked_query_read(dataset, &publication, || {
                let options = publication.options(dataset, *options)?;
                let workspace = bounded_workspace::reserve(
                    dataset,
                    &execution.prepared.query,
                    !execution.parameters().is_empty(),
                    &options,
                )?;
                self.execute_governed_in_workspace(
                    execution,
                    dataset,
                    &options,
                    &crate::SharedWorkspace::from(state.clone()),
                    &workspace,
                    visit,
                )
                .map(AdmittedInternedGoverned::into_caller)
            })
        };
        if result.is_err() || matches!(&result, Ok(InternedGoverned::BudgetExhausted(_))) {
            execution.reset_after_failure(&crate::WorkspaceCapability::resident());
        }
        result
    }

    /// Run the original governed visitor under an already-owned native authority.
    ///
    /// # Errors
    /// Preserves original preparation, evaluator and physical refusal.
    pub fn execute_governed_admitted<
        'd,
        D: DatasetView<ReadError = std::convert::Infallible> + Sync,
        R,
    >(
        &'d self,
        execution: &mut PreparedExecution,
        dataset: &'d D,
        options: &QueryOptions<'d, 'd>,
        governors: &QueryGovernors,
        capability: &crate::WorkspaceCapability,
        visit: impl FnOnce(InternedOutcome<'_, '_, D>) -> R,
    ) -> Result<AdmittedInternedGoverned<R>, EvaluationFailure> {
        self.execute_read_governed_admitted(
            execution,
            dataset,
            options,
            governors,
            &ReadOperation::from_capability(capability),
            visit,
        )
    }

    /// Run governed evaluation under an existing authority over either read kind.
    /// The enclosing operation owns final read-status checking after consumption.
    ///
    /// # Errors
    /// Preserves the original evaluation and direct operational causes.
    pub fn execute_read_governed_admitted<'d, D: DatasetView + Sync, R>(
        &'d self,
        execution: &mut PreparedExecution,
        dataset: &'d D,
        options: &QueryOptions<'d, 'd>,
        governors: &QueryGovernors,
        operation: &ReadOperation<D::ReadError>,
        visit: impl FnOnce(InternedOutcome<'_, '_, D>) -> R,
    ) -> Result<AdmittedInternedGoverned<R>, EvaluationFailure> {
        let publication = crate::user_fn::RefusalPublication::default();
        let workspace = &operation.workspace;
        let capability = &workspace.capability();
        let result = (|| {
            let options = publication.options(dataset, *options)?;
            let state = crate::SharedWorkspace::new_admitted(
                GovernorState::with_workspace(governors, capability.clone()),
                capability,
            )?;
            self.execute_governed_in_workspace(
                execution, dataset, &options, &state, workspace, visit,
            )
        })();
        if result.is_err()
            || matches!(&result, Ok(outcome) if matches!(outcome.outcome(), InternedGoverned::BudgetExhausted(_)))
        {
            execution.reset_after_failure(capability);
        }
        result
    }

    fn execute_governed_in_workspace<'d, D: DatasetView + Sync, R>(
        &'d self,
        execution: &mut PreparedExecution,
        dataset: &'d D,
        options: &QueryOptions<'d, 'd>,
        state: &crate::SharedWorkspace<GovernorState>,
        workspace: &crate::workspace::QueryWorkspace<D::ReadError>,
        visit: impl FnOnce(InternedOutcome<'_, '_, D>) -> R,
    ) -> Result<AdmittedInternedGoverned<R>, EvaluationFailure> {
        if state.is_engaged_in(purrdf_core::ResourceDimension::LiveBytes) {
            return Err(EvaluationFailure::from(crate::EvalError::config(
                LIVE_SELECT_REQUIRED,
            )));
        }
        let unbound = execution.unbound();
        if !unbound.is_empty() {
            return Err(EvaluationFailure::native_diagnostic(
                "native-sparql-execution-parameter",
                &format_args!("parameters still unbound: {unbound}"),
                &workspace.capability(),
            ));
        }
        check_prepared_registries_unchanged(&execution.prepared, options, &workspace.capability())?;
        let prepared = execution.prepared.clone();
        let mut identity_owner = relation_identity(
            &prepared,
            options.property_functions(),
            &workspace.capability(),
        )?;
        let survey =
            PlanSurveyContext::new(options, !execution.coordinate_bindings().is_empty(), false)
                .retained();
        if let Some(refused) = self.admit_refusal(
            dataset,
            &prepared.query,
            survey,
            state,
            &mut identity_owner.value,
            workspace,
        ) {
            return refused.and_then(|exhausted| {
                let exhausted = purrdf_lex::allocation::Memory::new(&mut identity_owner.frame)
                    .boxed(exhausted)
                    .map_err(|error| {
                        identity_owner
                            .frame
                            .storage_error(error, "governed exhaustion receipt")
                    })?;
                Ok(AdmittedInternedGoverned {
                    outcome: InternedGoverned::BudgetExhausted(exhausted),
                    identity: identity_owner.frame,
                })
            });
        }
        let mut ctx = self.governed_ctx(dataset, state.clone(), options, workspace)?;
        ctx.options.force_sequential |= Sequencing::for_view::<D>() == Sequencing::Sequential;
        let coordinates = coordinates::capture_query(
            &ctx,
            &prepared,
            execution.coordinate_bindings(),
            options,
            coordinates::Consumer::Retained,
        )?;
        // The retained workspace, exactly as on the ungoverned twin — and taken
        // here rather than inside `governed_ctx` so both lanes spell it at the same
        // level, beside the `substituted` call whose borrow it has to sit outside.
        if dataset.storage_live_budget().is_none() && !workspace.capability().is_bounded() {
            ctx.scratch = execution.check_out_workspace();
        }
        let evaluated = match execution.substituted_admitted(&workspace.capability()) {
            Ok(substituted) => evaluate_query_evaluated_over(
                substituted.query(),
                substituted.plan(),
                survey.distinct_planning::<D>(&prepared.query),
                &mut ctx,
            )
            .map_err(EvaluationFailure::Evaluation),
            Err(refused) => Err(refused),
        };
        let answer = evaluated.and_then(|evaluated| {
            let evaluated = prepared
                .restore_evaluated_layout(evaluated, &ctx.growth)
                .map_err(EvaluationFailure::Evaluation)?;
            Ok(
                match resolve_governed(
                    evaluated,
                    &mut ctx,
                    state,
                    &mut identity_owner.value,
                    coordinates,
                )? {
                    GovernedResolution::Complete {
                        outcome,
                        evidence,
                        relations,
                        coordinates,
                    } => InternedGoverned::Complete {
                        value: visit(borrow_outcome(&outcome, &ctx)),
                        evidence,
                        relations,
                        coordinates,
                    },
                    GovernedResolution::Exhausted(exhausted) => InternedGoverned::BudgetExhausted(
                        purrdf_lex::allocation::Memory::new(&mut identity_owner.frame)
                            .boxed(exhausted)
                            .map_err(|error| {
                                identity_owner
                                    .frame
                                    .storage_error(error, "governed exhaustion receipt")
                            })?,
                    ),
                },
            )
        });
        if dataset.storage_live_budget().is_none() && !workspace.capability().is_bounded() {
            execution.check_in_workspace(&mut ctx.scratch);
        }
        answer.map(|outcome| AdmittedInternedGoverned {
            outcome,
            identity: identity_owner.frame,
        })
    }

    /// [`Self::query_with_options_view`] on the **interned** egress: `visit` is
    /// handed the result while this evaluation is still alive.
    ///
    /// Same parse, same plan cache, same options, same evaluation — the one
    /// difference is what crosses out. [`Self::query_with_options_view`] ends the
    /// interned id space at the return: every cell becomes an owned [`TermValue`],
    /// every row a `Vec`, every variable a `String`, plus the auxiliary graph of
    /// constructed list cells. This hands `visit` the rows as the evaluator holds
    /// them, so a caller that reads two columns of a wide result pays for two
    /// columns. The auxiliary graph is deferred rather than skipped — `visit` asks
    /// for it at [`InternedSolutions::constructed_dataset`], and gets the graph the
    /// owned door would have attached.
    ///
    /// # Why the result cannot simply be returned
    ///
    /// A [`SolutionTerm::Computed`](crate::SolutionTerm) cell names a term minted
    /// into this execution's scratch arena, which dies with the context. Interned
    /// rows therefore do not outlive the evaluation, and a callback running inside
    /// it is the only sound way to lend them. `visit`'s own return value is
    /// unconstrained and is what this returns. The visit remains inside the checked
    /// read scope: publish its output only after this method returns `Ok`, because
    /// a term read during the visit can still invalidate the complete drain.
    ///
    /// # Errors
    ///
    /// Propagates parse/evaluation errors as an [`RdfDiagnostic`].
    pub fn query_interned_view<
        'd,
        D: DatasetView<ReadError = std::convert::Infallible> + Sync,
        R,
    >(
        &'d self,
        dataset: &'d D,
        request: InternedRequest<'_>,
        options: &QueryOptions<'d, 'd>,
        visit: impl FnOnce(InternedOutcome<'_, '_, D>) -> R,
    ) -> Result<R, RdfDiagnostic> {
        self.query_interned_input(dataset, request, options, None, None, |outcome, ctx| {
            Ok(visit(borrow_outcome(outcome, ctx)))
        })
    }

    /// Execute through the native interned lane with the caller's frozen claim
    /// declarations. Result rows retain their original evidence dictionary;
    /// inspecting their evidence does not materialize RDF or owned cell values.
    /// The source must describe the same frozen view as `dataset`. This row-only
    /// entry requires SELECT; other forms use [`Self::query_evidence_status_view`].
    ///
    /// # Errors
    /// Returns original source, admission, parse and evaluation failures. The
    /// visitor's output is publishable only after this method returns `Ok`.
    pub fn query_interned_evidence_view<
        'd,
        D: DatasetView<ReadError = std::convert::Infallible> + Sync,
        R,
    >(
        &'d self,
        dataset: &'d D,
        request: InternedRequest<'_>,
        options: &QueryOptions<'d, 'd>,
        source: &'d dyn crate::evidence_exec::EvidenceSource<D::Id>,
        visit: impl FnOnce(InternedOutcome<'_, '_, D>) -> R,
    ) -> Result<R, RdfDiagnostic> {
        self.query_interned_input(
            dataset,
            request,
            options,
            Some(source),
            None,
            |outcome, ctx| Self::visit_select_evidence(outcome, ctx, visit),
        )
    }

    /// Borrow SELECT rows and their original claim evidence over a fallible
    /// source. The final operational receipt certifies the caller-owned result.
    ///
    /// # Errors
    /// Preserves original read, declaration, parse and admission failures.
    /// ASK and graph forms require the answer or status entry point.
    pub fn query_interned_evidence_fallible_view<'d, D, R>(
        &'d self,
        dataset: &'d D,
        request: InternedRequest<'_>,
        options: &QueryOptions<'d, 'd>,
        source: &'d dyn crate::EvidenceSource<D::Id>,
        visit: impl FnOnce(InternedOutcome<'_, '_, D>) -> R,
    ) -> FallibleScopedResult<R, D::Error, D::Evidence>
    where
        D: FallibleDatasetView + Sync,
    {
        self.query_interned_fallible_input(
            dataset,
            request,
            options,
            source,
            None,
            |outcome, ctx| Self::visit_select_evidence(outcome, ctx, visit),
        )
    }

    fn visit_select_evidence<D: DatasetView + Sync, R>(
        outcome: &Outcome<D::Id>,
        ctx: &EvalCtx<'_, D>,
        visit: impl FnOnce(InternedOutcome<'_, '_, D>) -> R,
    ) -> Result<R, crate::EvalError> {
        if !matches!(outcome, Outcome::Solutions(_)) {
            return Err(crate::NativeDiagnostic::error(
                crate::NativeDiagnosticKind::Config,
                "ASK and graph evidence require query_evidence_status_view so semantic unknown remains visible",
                &ctx.growth,
            ));
        }
        Ok(visit(borrow_outcome(outcome, ctx)))
    }

    /// Publish the actual query outcome with native evidence status and reason
    /// counts at the requested tier. Non-SELECT status uses the original WHERE
    /// rows retained by that query form, never a replay or reconstructed bag.
    /// The boolean in an ASK outcome reports established membership; the status
    /// carries any semantic unknown rather than presenting it as closed absence.
    /// This entry does not render an RDF ledger.
    ///
    /// # Errors
    /// Returns the original read, declaration, evaluation or native count refusal.
    pub fn query_evidence_status_view<
        'd,
        D: DatasetView<ReadError = std::convert::Infallible> + Sync,
        R,
    >(
        &'d self,
        dataset: &'d D,
        request: InternedRequest<'_>,
        options: &QueryOptions<'d, 'd>,
        source: &'d dyn crate::evidence_exec::EvidenceSource<D::Id>,
        answer: purrdf_core::evidence::AnswerRequest,
        visit: impl FnOnce(InternedOutcome<'_, '_, D>, purrdf_core::evidence::AnswerStatus<'_>) -> R,
    ) -> Result<R, RdfDiagnostic> {
        self.query_evidence_answer_view(
            dataset,
            request,
            options,
            source,
            answer,
            |outcome, _, status| visit(outcome, status),
        )
    }

    /// Publish the original query outcome and semantic evidence status only
    /// after its fallible source reports complete operational reads.
    ///
    /// # Errors
    /// A native read failure remains operational and never becomes an unknown
    /// evidence row. Original declaration and evaluation failures are preserved.
    pub fn query_evidence_status_fallible_view<'d, D, R>(
        &'d self,
        dataset: &'d D,
        request: InternedRequest<'_>,
        options: &QueryOptions<'d, 'd>,
        source: &'d dyn crate::EvidenceSource<D::Id>,
        answer: purrdf_core::evidence::AnswerRequest,
        visit: impl FnOnce(InternedOutcome<'_, '_, D>, purrdf_core::evidence::AnswerStatus<'_>) -> R,
    ) -> FallibleScopedResult<R, D::Error, D::Evidence>
    where
        D: FallibleDatasetView + Sync,
    {
        self.query_evidence_answer_fallible_view(
            dataset,
            request,
            options,
            source,
            answer,
            |outcome, _, status| visit(outcome, status),
        )
    }

    /// Borrow the actual query outcome, its original evidence-bearing WHERE
    /// rows and requested answer status in one execution. SELECT lends its
    /// projected rows; ASK and graph forms lend their retained WHERE receipt.
    /// The row view supports explicit lazy ledger reads and accepted merges for
    /// every form, using caller-selected RDF representations and vocabulary.
    /// No ledger is rendered unless the visitor reads one.
    /// At the verdict tier, an explicit witness question consumes only its sound
    /// answer prefix. The original producer stops after filtering/modifiers;
    /// returned rows/graphs describe that prefix and status marks its unexamined
    /// suffix. Summary, rows and ledger tiers enumerate the whole result.
    ///
    /// # Errors
    /// Returns original source, read, evaluation and count-admission failures.
    /// Visitor output is publishable only after the complete call returns Ok.
    pub fn query_evidence_answer_view<
        'd,
        D: DatasetView<ReadError = std::convert::Infallible> + Sync,
        R,
    >(
        &'d self,
        dataset: &'d D,
        request: InternedRequest<'_>,
        options: &QueryOptions<'d, 'd>,
        source: &'d dyn crate::evidence_exec::EvidenceSource<D::Id>,
        answer: purrdf_core::evidence::AnswerRequest,
        visit: impl FnOnce(
            InternedOutcome<'_, '_, D>,
            InternedSolutions<'_, '_, D>,
            purrdf_core::evidence::AnswerStatus<'_>,
        ) -> R,
    ) -> Result<R, RdfDiagnostic> {
        self.query_interned_input(
            dataset,
            request,
            options,
            Some(source),
            Some(answer),
            |outcome, ctx| Self::visit_evidence_answer(outcome, ctx, answer, visit),
        )
    }

    /// Borrow the actual outcome, original evidence-bearing WHERE rows and
    /// requested answer status from one fallible execution. No dataset or row
    /// ledger is materialized to enter this path.
    ///
    /// # Errors
    /// Preserves original source, read, evaluation and count-admission failures.
    /// Caller output is publishable only after the complete method returns Ok.
    pub fn query_evidence_answer_fallible_view<'d, D, R>(
        &'d self,
        dataset: &'d D,
        request: InternedRequest<'_>,
        options: &QueryOptions<'d, 'd>,
        source: &'d dyn crate::EvidenceSource<D::Id>,
        answer: purrdf_core::evidence::AnswerRequest,
        visit: impl FnOnce(
            InternedOutcome<'_, '_, D>,
            InternedSolutions<'_, '_, D>,
            purrdf_core::evidence::AnswerStatus<'_>,
        ) -> R,
    ) -> FallibleScopedResult<R, D::Error, D::Evidence>
    where
        D: FallibleDatasetView + Sync,
    {
        self.query_interned_fallible_input(
            dataset,
            request,
            options,
            source,
            Some(answer),
            |outcome, ctx| Self::visit_evidence_answer(outcome, ctx, answer, visit),
        )
    }

    fn visit_evidence_answer<D: DatasetView + Sync, R>(
        outcome: &Outcome<D::Id>,
        ctx: &EvalCtx<'_, D>,
        answer: purrdf_core::evidence::AnswerRequest,
        visit: impl FnOnce(
            InternedOutcome<'_, '_, D>,
            InternedSolutions<'_, '_, D>,
            purrdf_core::evidence::AnswerStatus<'_>,
        ) -> R,
    ) -> Result<R, crate::EvalError> {
        let rows = match outcome {
            Outcome::Solutions(rows) => rows,
            _ => ctx.evidence_answer.as_ref().ok_or_else(|| {
                crate::NativeDiagnostic::error(
                    crate::NativeDiagnosticKind::Internal,
                    "a completed evidence query lost its original WHERE rows",
                    &ctx.growth,
                )
            })?,
        };
        let input = ctx.evidence_input.as_ref().ok_or_else(|| {
            crate::NativeDiagnostic::error(
                crate::NativeDiagnosticKind::Internal,
                "an evidence query lost its original declarations",
                &ctx.growth,
            )
        })?;
        input.with_answer_status(
            rows,
            answer,
            &ctx.growth,
            ctx.evidence_stop.is_none(),
            |status| {
                visit(
                    borrow_outcome(outcome, ctx),
                    InternedSolutions::new(rows, ctx),
                    status,
                )
            },
        )
    }

    /// One admission, evaluation and borrowed publication path for both inputs.
    fn query_interned_input<'d, D: DatasetView<ReadError = std::convert::Infallible> + Sync, R>(
        &'d self,
        dataset: &'d D,
        request: InternedRequest<'_>,
        options: &QueryOptions<'d, 'd>,
        source: Option<&'d dyn crate::evidence_exec::EvidenceSource<D::Id>>,
        answer: Option<purrdf_core::evidence::AnswerRequest>,
        visit: impl FnOnce(&Outcome<D::Id>, &EvalCtx<'_, D>) -> Result<R, crate::EvalError>,
    ) -> Result<R, RdfDiagnostic> {
        let publication = crate::user_fn::RefusalPublication::default();
        checked_query_read(dataset, &publication, || {
            let options = publication.options(dataset, *options)?;
            let reporting = bounded_workspace::reserve_reporting(dataset)
                .map_err(bounded_workspace::AdmissionError::into_diagnostic::<D>)?;
            let workspace = reporting.execution();
            self.query_interned_input_admitted(
                dataset, request, &options, source, answer, &workspace, visit,
            )
        })
    }

    fn query_interned_fallible_input<'d, D, R>(
        &'d self,
        dataset: &'d D,
        request: InternedRequest<'_>,
        options: &QueryOptions<'d, 'd>,
        source: &'d dyn crate::EvidenceSource<D::Id>,
        answer: Option<purrdf_core::evidence::AnswerRequest>,
        visit: impl FnOnce(&Outcome<D::Id>, &EvalCtx<'_, D>) -> Result<R, crate::EvalError>,
    ) -> FallibleScopedResult<R, D::Error, D::Evidence>
    where
        D: FallibleDatasetView + Sync,
    {
        preflight_fallible_view(dataset)?;
        let reporting = reserve_fallible_reporting(dataset)?;
        let workspace = reserve_fallible_execution(dataset, reporting.execution())?;
        let publication = crate::user_fn::RefusalPublication::default();
        let options = publication
            .options(dataset, *options)
            .map_err(|diagnostic| {
                fallible_admission_failure(
                    dataset,
                    bounded_workspace::AdmissionError::Query(diagnostic),
                )
            })?;
        let evaluated = self.query_interned_input_admitted(
            dataset,
            request,
            &options,
            Some(source),
            answer,
            &workspace,
            visit,
        );
        if let Some(error) = workspace.take_failure() {
            return Err(fallible_admission_failure(
                dataset,
                bounded_workspace::AdmissionError::Operational(error),
            ));
        }
        publication.finish(
            finish_fallible_read(dataset, evaluated, Some(&workspace)),
            |error| matches!(error, FallibleSparqlError::Query { .. }),
        )
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "the shared query body carries its original admitted owner beside the source and answer policy"
    )]
    fn query_interned_input_admitted<'d, D: DatasetView + Sync, R>(
        &'d self,
        dataset: &'d D,
        request: InternedRequest<'_>,
        options: &QueryOptions<'d, 'd>,
        source: Option<&'d dyn crate::EvidenceSource<D::Id>>,
        answer: Option<purrdf_core::evidence::AnswerRequest>,
        workspace: &crate::workspace::QueryWorkspace<D::ReadError>,
        visit: impl FnOnce(&Outcome<D::Id>, &EvalCtx<'_, D>) -> Result<R, crate::EvalError>,
    ) -> Result<R, EvaluationFailure> {
        let (prepared, _parameters) =
            self.prepare_interned_request_admitted(request, options, &workspace.capability())?;
        let mut ctx = self.query_ctx(dataset, options, workspace)?;
        ctx.options.force_sequential |= Sequencing::for_view::<D>() == Sequencing::Sequential;
        coordinates::capture_query(
            &ctx,
            &prepared,
            Prebindings::Borrowed(request.substitutions),
            options,
            coordinates::Consumer::Discarded,
        )?;
        let mut ctx = evidence_answer::attach_query_evidence(ctx, source, answer)?;
        let outcome = evaluate_with_substitutions(
            &prepared,
            Prebindings::Borrowed(request.substitutions),
            &mut ctx,
        )?;
        visit(&outcome, &ctx).map_err(EvaluationFailure::Evaluation)
    }

    fn prepare_interned_request_admitted<'a>(
        &self,
        request: InternedRequest<'a>,
        options: &QueryOptions<'a, '_>,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<(PreparedHandle, RequestParameters<'a>), EvaluationFailure> {
        let parameters = RequestParameters::of_admitted(
            Prebindings::Borrowed(request.substitutions),
            options.declared_prebound,
            workspace,
        )?;
        let prepared = self.prepare_request_admitted(
            request.query,
            request.base_iri,
            options.env,
            &parameters,
            options.geo,
            workspace,
        )?;
        Ok((prepared, parameters))
    }

    /// [`Self::query_governed_in_operation`] on the **interned** egress.
    ///
    /// The governed twin of [`Self::query_interned_view`], and the entry a SHACL
    /// validation running under an operation budget uses: the budget, the
    /// registries and the admission check are exactly
    /// [`Self::query_governed_in_operation`]'s, and only the completed result's
    /// shape differs. A trip is still reported as
    /// [`InternedGoverned::BudgetExhausted`] carrying its certified partial
    /// answers, and `visit` does not run in that case — there is no complete
    /// result to project.
    ///
    /// # Errors
    ///
    /// Propagates parse and evaluation errors as an [`RdfDiagnostic`]. A tripped
    /// governor is **not** an error and does not surface here.
    pub fn query_governed_interned_in_operation<
        'd,
        D: DatasetView<ReadError = std::convert::Infallible> + Sync,
        R,
    >(
        &'d self,
        dataset: &'d D,
        request: InternedRequest<'_>,
        options: &QueryOptions<'d, 'd>,
        state: &Arc<GovernorState>,
        visit: impl FnOnce(InternedOutcome<'_, '_, D>) -> R,
    ) -> Result<InternedGoverned<R>, RdfDiagnostic> {
        let publication = crate::user_fn::RefusalPublication::default();
        checked_query_read(dataset, &publication, || {
            if state.is_engaged_in(purrdf_core::ResourceDimension::LiveBytes) {
                return Err(EvaluationFailure::from(crate::EvalError::config(
                    LIVE_SELECT_REQUIRED,
                )));
            }
            let options = publication.options(dataset, *options)?;
            let reporting = bounded_workspace::reserve_reporting(dataset)
                .map_err(bounded_workspace::AdmissionError::into_diagnostic::<D>)?;
            let workspace = reporting.execution();
            let admitted = RequestParameters::of_admitted(
                Prebindings::Borrowed(request.substitutions),
                options.declared_prebound,
                &workspace.capability(),
            )?;
            let prepared = self.prepare_request_admitted(
                request.query,
                request.base_iri,
                options.env,
                &admitted,
                options.geo,
                &workspace.capability(),
            )?;
            admitted.check_admitted(&prepared, &options, &workspace.capability())?;
            let mut identity_owner = relation_identity(
                &prepared,
                options.property_functions(),
                &workspace.capability(),
            )?;
            let survey = PlanSurveyContext::new(&options, !request.substitutions.is_empty(), false)
                .retained();
            if let Some(refused) = self.admit_refusal(
                dataset,
                &prepared.query,
                survey,
                state,
                &mut identity_owner.value,
                &workspace,
            ) {
                return refused
                    .map(|exhausted| InternedGoverned::BudgetExhausted(Box::new(exhausted)));
            }
            let mut ctx = self.governed_ctx(dataset, state.clone(), &options, &workspace)?;
            let coordinates = coordinates::capture_query(
                &ctx,
                &prepared,
                Prebindings::Borrowed(request.substitutions),
                &options,
                coordinates::Consumer::Retained,
            )?;
            let evaluated = evaluate_governed_with_substitutions(
                &prepared,
                Prebindings::Borrowed(request.substitutions),
                survey.distinct_planning::<D>(&prepared.query),
                &mut ctx,
            )?;
            Ok(
                match resolve_governed(
                    evaluated,
                    &mut ctx,
                    state,
                    &mut identity_owner.value,
                    coordinates,
                )? {
                    GovernedResolution::Complete {
                        outcome,
                        evidence,
                        relations,
                        coordinates,
                    } => InternedGoverned::Complete {
                        value: visit(borrow_outcome(&outcome, &ctx)),
                        evidence,
                        relations,
                        coordinates,
                    },
                    GovernedResolution::Exhausted(exhausted) => {
                        InternedGoverned::BudgetExhausted(Box::new(exhausted))
                    }
                },
            )
        })
    }

    /// Like [`SparqlEngine::query`], but with a
    /// [`ServiceResolver`](crate::remote::ServiceResolver) injected so
    /// `SERVICE` clauses resolve through it. Without this, the default
    /// [`SparqlEngine::query`] path has no source and a `SERVICE` hard-fails,
    /// `SILENT` or not. This is the public entry the conformance harness and
    /// federated callers use.
    ///
    /// # Options are a parameter, not an overload
    ///
    /// `options` carries the registries and rewrites this execution runs under —
    /// pass [`QueryOptions::EMPTY`] to configure none — for the identical reason
    /// [`Self::query_governed`] requires it: a property-function registry is *parse*
    /// configuration, so an entry that could not be handed one would parse a
    /// registered relation's predicate as an ordinary triple pattern and answer the
    /// empty bag, silently, for every call whose `SERVICE` body is federated. The
    /// query's OUTER pattern resolves against `options.property_functions()` exactly
    /// as [`Self::query_with_options_view`] resolves it; a call node inside the
    /// `SERVICE` body itself is refused at forwarding regardless (see
    /// [`crate::remote::ServiceResolver`]).
    ///
    /// # Errors
    ///
    /// Propagates parse and evaluation errors as an [`RdfDiagnostic`].
    pub fn query_with_source(
        &self,
        dataset: &Arc<RdfDataset>,
        request: SparqlRequest<'_>,
        source: &(dyn crate::remote::ServiceResolver + Sync),
        options: &QueryOptions<'_, '_>,
    ) -> Result<SparqlResult, RdfDiagnostic> {
        self.query_with_source_view(&**dataset, request, source, options)
    }

    /// [`Self::query_with_source`] over any [`DatasetView`] backend whose id type is
    /// the production [`TermId`](purrdf_core::TermId).
    ///
    /// Exactly [`Self::query_with_options_view`] with [`QueryOptions::remote`] set to
    /// `source` — the explicit `source` replaces whatever `options.remote` held — so a
    /// federated query answers the same whichever of the two spellings carried its
    /// source.
    ///
    /// # Errors
    ///
    /// Propagates parse and evaluation errors as an [`RdfDiagnostic`].
    pub fn query_with_source_view<
        'd,
        D: DatasetView<ReadError = std::convert::Infallible> + Sync,
    >(
        &'d self,
        dataset: &'d D,
        request: SparqlRequest<'_>,
        source: &'d (dyn crate::remote::ServiceResolver + Sync),
        options: &QueryOptions<'d, 'd>,
    ) -> Result<SparqlResult, RdfDiagnostic> {
        self.query_with_options_view(
            dataset,
            request,
            &QueryOptions {
                remote: Some(source),
                ..*options
            },
        )
    }
}

pub(crate) const LIVE_SELECT_REQUIRED: &str =
    "a finite live-byte ceiling requires a per-call native prepared SELECT";

fn check_live_select(
    prepared: &PreparedQuery,
    governors: &QueryGovernors,
) -> Result<(), crate::EvalError> {
    if governors.is_engaged_in(purrdf_core::ResourceDimension::LiveBytes)
        && !matches!(prepared.query(), Query::Select { .. })
    {
        return Err(crate::EvalError::config(LIVE_SELECT_REQUIRED));
    }
    Ok(())
}

fn admit_live_select_state(
    governors: &QueryGovernors,
    workspace: &crate::WorkspaceCapability,
) -> Result<crate::workspace::SharedWorkspace<GovernorState>, crate::EvalError> {
    let state = GovernorState::with_workspace(governors, workspace.clone());
    let live = governors.is_engaged_in(purrdf_core::ResourceDimension::LiveBytes);
    if live {
        state.record_live_denial();
    }
    match crate::workspace::SharedWorkspace::new_admitted(state, workspace) {
        Err(crate::EvalError::WorkspaceStopped) if live && workspace.live_denial().is_some() => {
            // The original state had not evaluated anything when its owner was declined.
            let reporting = GovernorState::with_workspace(governors, workspace.clone());
            reporting.record_live_denial();
            crate::workspace::SharedWorkspace::new_admitted(reporting, workspace)
        }
        result => result,
    }
}

fn live_select_exhausted(
    state: &GovernorState,
    tripped: purrdf_core::TrippedGovernor,
    coordinates: QueryCoordinates,
    identity: Option<AdmittedRelationIdentity>,
) -> AdmittedGovernedOutcome {
    let AdmittedRelationIdentity { value, frame } =
        identity.unwrap_or_else(|| AdmittedRelationIdentity {
            value: RelationIdentity::EMPTY,
            frame: crate::workspace::LexicalFrame::new(state.workspace_capability()),
        });
    AdmittedGovernedOutcome {
        outcome: GovernedOutcome::BudgetExhausted(live_select_budget(
            state,
            tripped,
            coordinates,
            value,
        )),
        _identity: frame,
    }
}

fn live_select_budget(
    state: &GovernorState,
    tripped: purrdf_core::TrippedGovernor,
    coordinates: QueryCoordinates,
    relations: RelationIdentity,
) -> BudgetExhausted {
    BudgetExhausted {
        coordinates,
        tripped,
        evidence: state.evidence(),
        relations,
        partial: PartialAnswers::Unknown(NonMonotoneBarrier::named("SelectWorkspace")),
    }
}

/// Keep the original provider failure with its bounded source message.
fn source_read_diagnostic<D: DatasetView>(error: D::ReadError) -> RdfDiagnostic {
    let cause = crate::interned::ProviderReadCause::of::<D>(error);
    let error = crate::RetainedNativeFailure::error(
        crate::NativeDiagnosticKind::SourceRead,
        cause,
        &crate::WorkspaceCapability::resident(),
    );
    EvaluationFailure::Evaluation(error).into_diagnostic()
}

/// Keep evaluator failures allocation-free until the operational checkpoint has
/// had the first opportunity to publish its original typed cause.
#[derive(Debug, PartialEq, Eq)]
pub enum EvaluationFailure {
    /// Existing semantic diagnostic supplied by a caller or resident boundary.
    Diagnostic(RdfDiagnostic),
    /// Native diagnostic preserving its original complete admitted owner.
    RetainedDiagnostic(crate::RetainedDiagnostic),
    /// Original typed evaluator, layout, admission or allocator failure.
    Evaluation(crate::EvalError),
}

impl std::fmt::Display for EvaluationFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Diagnostic(error) => error.fmt(f),
            Self::RetainedDiagnostic(error) => error.diagnostic().fmt(f),
            Self::Evaluation(error) => error.fmt(f),
        }
    }
}
impl std::error::Error for EvaluationFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Diagnostic(error) => Some(error),
            Self::RetainedDiagnostic(error) => Some(error.diagnostic()),
            Self::Evaluation(error) => Some(error),
        }
    }
}

purrdf_lex::variant_from!(EvaluationFailure {
    Diagnostic(RdfDiagnostic),
    RetainedDiagnostic(crate::RetainedDiagnostic),
});

impl From<crate::EvalError> for EvaluationFailure {
    fn from(error: crate::EvalError) -> Self {
        match error {
            crate::EvalError::RetainedDiagnostic(diagnostic) => {
                Self::RetainedDiagnostic(diagnostic)
            }
            error => Self::Evaluation(error),
        }
    }
}

impl From<crate::substitute::GroundFailure> for EvaluationFailure {
    fn from(error: crate::substitute::GroundFailure) -> Self {
        match error {
            crate::substitute::GroundFailure::Diagnostic(error) => Self::RetainedDiagnostic(error),
            crate::substitute::GroundFailure::Operational(error) => Self::Evaluation(error),
        }
    }
}

/// The original allocation authority and typed failure owner of a composed read.
/// Clones share the first source refusal, including lookups driven during fusion.
#[derive(Debug)]
pub struct ReadOperation<E> {
    workspace: crate::workspace::QueryWorkspace<E>,
}

impl<E> Clone for ReadOperation<E> {
    fn clone(&self) -> Self {
        Self {
            workspace: self.workspace.clone(),
        }
    }
}

impl<E: Clone + std::error::Error + Send + Sync + 'static> ReadOperation<E> {
    /// The original native allocation authority; no second account is constructed.
    #[must_use]
    pub fn capability(&self) -> crate::WorkspaceCapability {
        self.workspace.capability()
    }
}

impl<E: Clone + core::fmt::Display> ReadOperation<E> {
    /// Retain a direct point-read refusal and stop the current native operation.
    /// Its original cause is returned at the enclosing fallible read boundary.
    #[must_use]
    pub fn source_error(&self, error: E) -> crate::EvalError {
        self.workspace.source_error(error)
    }
}

impl ReadOperation<std::convert::Infallible> {
    /// Borrow an existing authority for a source whose reads cannot fail.
    #[must_use]
    pub fn from_capability(capability: &crate::WorkspaceCapability) -> Self {
        Self {
            workspace: crate::workspace::QueryWorkspace::with_capability(capability),
        }
    }
}

/// Run a composed asynchronous read under one original source account.
/// The result is publishable only after this boundary returns success. This
/// includes source errors retained by deferred lookups and the final view status.
///
/// # Errors
/// Returns the original source refusal and receipt, or native admission failure.
#[allow(clippy::future_not_send)]
pub async fn with_fallible_read<D, F, Fut, R>(
    dataset: &D,
    operation: F,
) -> FallibleScopedResult<R, D::Error, D::Evidence>
where
    D: FallibleDatasetView + Sync,
    F: FnOnce(ReadOperation<D::Error>) -> Fut,
    Fut: Future<Output = R>,
{
    preflight_fallible_view(dataset)?;
    let reporting = reserve_fallible_reporting(dataset)?;
    let execution = reserve_fallible_execution(dataset, reporting.execution())?;
    let workspace = execution.clone();
    let result = operation(ReadOperation {
        workspace: workspace.clone(),
    })
    .await;
    finish_fallible_read(dataset, Ok(result), Some(&workspace))
}

impl EvaluationFailure {
    pub(crate) fn native_diagnostic(
        code: &str,
        message: &(impl std::fmt::Display + ?Sized),
        workspace: &crate::WorkspaceCapability,
    ) -> Self {
        match crate::RetainedDiagnostic::render(code, message, workspace) {
            Ok(diagnostic) => Self::RetainedDiagnostic(diagnostic),
            Err(error) => Self::Evaluation(error),
        }
    }

    /// Publish this failure as a resident diagnostic, preserving its native cause.
    /// A cause that refuses presentation produces an explicit diagnostic refusal;
    /// consumers can still inspect its original typed fields and source chain.
    ///
    /// # Panics
    /// Panics if a resident diagnostic allocation fails. Operationally bounded
    /// callers use the fallible query interfaces to retain allocation refusals.
    #[must_use]
    pub fn into_diagnostic(self) -> RdfDiagnostic {
        match self {
            Self::Diagnostic(diagnostic) => diagnostic,
            Self::RetainedDiagnostic(diagnostic) => diagnostic.diagnostic().clone(),
            Self::Evaluation(error) => crate::RetainedDiagnostic::from_evaluation(
                error,
                &crate::WorkspaceCapability::resident(),
            )
            .expect("resident query diagnostic allocation failed")
            .diagnostic()
            .clone(),
        }
    }
}

impl crate::user_fn::RefusalPublication {
    /// Borrow one request-local decorator only after the configured context is
    /// admitted. None preserves the ordinary healthy path without allocation.
    fn options<'a, D: DatasetView>(
        &'a self,
        _dataset: &D,
        mut options: QueryOptions<'a, 'a>,
    ) -> Result<QueryOptions<'a, 'a>, RdfDiagnostic> {
        if let Some(owner) = options.user_function_admission {
            options.user_function_admission = Some(self.admission(owner));
        }
        Ok(options)
    }
}

/// The publication boundary shared by generic query, materialization and scoped
/// visitor egresses. A sticky source failure outranks a query diagnostic or trip,
/// even if the final failing read occurred after the last algebra node. Resident
/// `Infallible` checks erase when these generic methods are monomorphized.
fn checked_query_read<D: DatasetView, T, E: Into<EvaluationFailure>>(
    dataset: &D,
    publication: &crate::user_fn::RefusalPublication,
    evaluate: impl FnOnce() -> Result<T, E>,
) -> Result<T, RdfDiagnostic> {
    checked_query_read_with_permit(dataset, publication, || (evaluate(), ()))
}

/// Keep a native producer's original scoped permits through the shared final
/// checked_read, including a ready evaluator failure. The result dies first.
fn checked_query_read_with_permit<D: DatasetView, T, E: Into<EvaluationFailure>, R>(
    dataset: &D,
    publication: &crate::user_fn::RefusalPublication,
    evaluate: impl FnOnce() -> (Result<T, E>, R),
) -> Result<T, RdfDiagnostic> {
    let (evaluation, _permit) = dataset
        .checked_read(|_| evaluate())
        .map_err(source_read_diagnostic::<D>)?;
    publication.finish(
        evaluation.map_err(|error| error.into().into_diagnostic()),
        |_| true,
    )
}

pub(crate) fn preflight_fallible_view<D>(
    dataset: &D,
) -> Result<(), FallibleSparqlError<D::Error, D::Evidence>>
where
    D: FallibleDatasetView + Sync,
{
    match dataset.operation_status() {
        ViewOperationStatus::Ready { .. } => Ok(()),
        ViewOperationStatus::Failed { error, evidence } => {
            Err(FallibleSparqlError::Operational { error, evidence })
        }
    }
}

pub(crate) fn finish_fallible_read<D, R>(
    dataset: &D,
    evaluation: Result<R, EvaluationFailure>,
    workspace: Option<&crate::workspace::QueryWorkspace<D::ReadError>>,
) -> FallibleScopedResult<R, D::Error, D::Evidence>
where
    D: FallibleDatasetView + Sync,
{
    if let Some(error) = workspace.and_then(crate::workspace::QueryWorkspace::take_failure) {
        return Err(fallible_admission_failure(
            dataset,
            bounded_workspace::AdmissionError::Operational(error),
        ));
    }
    match dataset.operation_status() {
        ViewOperationStatus::Failed { error, evidence } => {
            Err(FallibleSparqlError::Operational { error, evidence })
        }
        ViewOperationStatus::Ready { evidence } => {
            let failure = match evaluation {
                Ok(value) => return Ok((value, evidence)),
                Err(EvaluationFailure::Evaluation(crate::EvalError::RetainedDiagnostic(
                    diagnostic,
                ))) => EvaluationFailure::RetainedDiagnostic(diagnostic),
                Err(failure) => failure,
            };
            if let EvaluationFailure::Evaluation(error) = &failure {
                if let crate::EvalError::AllocationFailed { construct } = error {
                    return Err(FallibleSparqlError::AllocationFailed {
                        construct,
                        evidence,
                    });
                }
                if let Some(failure) = crate::QueryControlFailure::from_eval_error(error) {
                    return Err(FallibleSparqlError::ControlFailure { failure, evidence });
                }
            }
            let diagnostic = match failure {
                EvaluationFailure::RetainedDiagnostic(diagnostic) => Ok(diagnostic),
                EvaluationFailure::Diagnostic(diagnostic)
                    if dataset.storage_live_budget().is_none() =>
                {
                    crate::RetainedDiagnostic::resident(diagnostic)
                }
                EvaluationFailure::Diagnostic(_) => Err(crate::EvalError::WorkspaceUnpriced(
                    "raw query diagnostic without its original producer grant",
                )),
                EvaluationFailure::Evaluation(error) => match workspace {
                    Some(owner) => {
                        crate::RetainedDiagnostic::from_evaluation(error, &owner.capability())
                    }
                    None if dataset.storage_live_budget().is_none() => {
                        crate::RetainedDiagnostic::from_evaluation(
                            error,
                            &crate::WorkspaceCapability::default(),
                        )
                    }
                    None => Err(crate::EvalError::WorkspaceUnpriced(
                        "query diagnostic without its original execution account",
                    )),
                },
            };
            // Rendering and admission can change a source. A nonsticky refusal
            // retained by the original account outranks a formatting failure.
            if let Some(error) = workspace.and_then(crate::workspace::QueryWorkspace::take_failure)
            {
                return Err(fallible_admission_failure(
                    dataset,
                    bounded_workspace::AdmissionError::Operational(error),
                ));
            }
            match dataset.operation_status() {
                ViewOperationStatus::Failed { error, evidence } => {
                    Err(FallibleSparqlError::Operational { error, evidence })
                }
                ViewOperationStatus::Ready { evidence } => match diagnostic {
                    Ok(diagnostic) => Err(FallibleSparqlError::Query {
                        diagnostic,
                        evidence,
                    }),
                    Err(crate::EvalError::AllocationFailed { construct }) => {
                        Err(FallibleSparqlError::AllocationFailed {
                            construct,
                            evidence,
                        })
                    }
                    Err(error) => {
                        // LexicalFrame and Shared publication return only static
                        // physical failures; another cause is an invariant bug.
                        let failure = crate::QueryControlFailure::from_eval_error(&error).expect(
                            "native diagnostic publication returns a static physical failure",
                        );
                        Err(FallibleSparqlError::ControlFailure { failure, evidence })
                    }
                },
            }
        }
    }
}

type FallibleControlResult<D, T> = Result<
    T,
    FallibleSparqlError<<D as FallibleDatasetView>::Error, <D as FallibleDatasetView>::Evidence>,
>;

/// Admit receipt scaffolding before allocation, preserving a direct typed refusal
/// even when the source has not latched it into its operation status.
pub(crate) fn reserve_fallible_reporting<D>(
    dataset: &D,
) -> FallibleControlResult<
    D,
    bounded_workspace::ReportingWorkspace<
        impl purrdf_core::WorkspaceReservation<Error = D::ReadError> + '_,
        D::ReadError,
    >,
>
where
    D: FallibleDatasetView + Sync,
{
    bounded_workspace::reserve_reporting(dataset)
        .map_err(|error| fallible_admission_failure(dataset, error))
}

/// Preserve direct admission refusals even when the view has not latched them.
/// An existing sticky root still outranks the returned refusal or query diagnostic.
fn fallible_admission_failure<D>(
    dataset: &D,
    failure: bounded_workspace::AdmissionError<D::ReadError>,
) -> FallibleSparqlError<D::Error, D::Evidence>
where
    D: FallibleDatasetView + Sync,
{
    match dataset.operation_status() {
        ViewOperationStatus::Failed { error, evidence } => {
            FallibleSparqlError::Operational { error, evidence }
        }
        ViewOperationStatus::Ready { evidence } => match failure {
            bounded_workspace::AdmissionError::Query(diagnostic) => {
                finish_fallible_read::<D, ()>(dataset, Err(diagnostic.into()), None)
                    .expect_err("a diagnostic cannot publish success")
            }
            // A bounded view has no allocation owner to retain a rendered
            // configuration diagnostic, so the refusal keeps its static text.
            bounded_workspace::AdmissionError::Evaluation(crate::EvalError::Config(message))
                if message == LIVE_SELECT_REQUIRED && dataset.storage_live_budget().is_some() =>
            {
                FallibleSparqlError::ControlFailure {
                    failure: crate::QueryControlFailure::Configuration(LIVE_SELECT_REQUIRED),
                    evidence,
                }
            }
            bounded_workspace::AdmissionError::Evaluation(error) => {
                finish_fallible_read::<D, ()>(dataset, Err(error.into()), None)
                    .expect_err("an admission failure cannot publish success")
            }
            bounded_workspace::AdmissionError::Operational(error) => {
                FallibleSparqlError::Operational { error, evidence }
            }
            bounded_workspace::AdmissionError::AllocationFailed(construct) => {
                FallibleSparqlError::AllocationFailed {
                    construct,
                    evidence,
                }
            }
        },
    }
}

/// The certified execution guard stays with its ingress through publication.
fn reserve_fallible_execution<D>(
    dataset: &D,
    workspace: crate::workspace::QueryWorkspace<D::ReadError>,
) -> FallibleControlResult<
    D,
    bounded_workspace::ExecutionWorkspace<
        impl purrdf_core::WorkspaceReservation<Error = D::ReadError> + '_,
        D::ReadError,
    >,
>
where
    D: FallibleDatasetView + Sync,
{
    // Every fallible execution retains direct point-read causes, including when
    // a source has no live-memory budget and has not latched its returned error.
    let workspace = workspace.capture_direct_errors().map_err(|error| {
        fallible_admission_failure(dataset, bounded_workspace::AdmissionError::from(error))
    })?;
    bounded_workspace::reserve_execution(dataset, workspace)
        .map_err(|failure| fallible_admission_failure(dataset, failure))
}

fn finish_fallible_query<D>(
    dataset: &D,
    evaluation: Result<SparqlResult, EvaluationFailure>,
    workspace: Option<&crate::workspace::QueryWorkspace<D::ReadError>>,
) -> FallibleSparqlResult<D::Error, D::Evidence>
where
    D: FallibleDatasetView + Sync,
{
    if let Some(error) = workspace.and_then(crate::workspace::QueryWorkspace::take_failure) {
        return Err(fallible_admission_failure(
            dataset,
            bounded_workspace::AdmissionError::Operational(error),
        ));
    }
    let result = match evaluation {
        Ok(result) => retain_query_result(dataset, result, workspace)?,
        Err(diagnostic) => {
            return finish_fallible_read(dataset, Err(diagnostic), workspace)
                .map(|_: ((), _)| unreachable!());
        }
    };
    finish_fallible_read(dataset, Ok(result), workspace).map(|((result, _owner), evidence)| {
        CompleteSparqlResult {
            result,
            evidence: crate::RetainedEvidence::backend(evidence),
        }
    })
}

/// Freeze engine output under its independently owned account before the final
/// operational checkpoint can certify it. The original execution base remains
/// live through warm-up; only settled publication capacity is retained afterward.
fn retain_query_result<D: FallibleDatasetView + Sync>(
    dataset: &D,
    result: SparqlResult,
    workspace: Option<&crate::workspace::QueryWorkspace<D::ReadError>>,
) -> FallibleControlResult<
    D,
    (
        crate::RetainedSparqlResult,
        crate::workspace::QueryWorkspace<D::ReadError>,
    ),
> {
    let owner = match workspace {
        Some(workspace) => workspace.clone(),
        None if dataset.storage_live_budget().is_none() => {
            crate::workspace::QueryWorkspace::resident()
        }
        None => {
            return Err(fallible_admission_failure(
                dataset,
                crate::EvalError::WorkspaceUnpriced("publication without its owned account").into(),
            ));
        }
    };
    let publication: Result<(), crate::EvalError> = (|| {
        let retained = crate::retained::result_bytes(&result, &owner.capability())?;
        // Retained capacity includes the five in-place-sorted permutations and
        // the statement histogram. Admit them before any lazy cache is warmed.
        let warming = owner.charge(retained)?;
        crate::retained::warm_result(&result)?;
        drop(warming);
        let metadata = u64::try_from(
            size_of::<D::Evidence>()
                + 4 * size_of::<usize>()
                + 2 * size_of::<crate::workspace::QueryWorkspace<D::ReadError>>(),
        )
        .map_err(|_| crate::EvalError::WorkspaceBoundOverflow)?;
        owner.set_base(
            retained
                .checked_add(metadata)
                .ok_or(crate::EvalError::WorkspaceBoundOverflow)?,
        )?;
        Ok(())
    })();
    if let Err(error) = publication {
        let failure = match owner.take_failure() {
            Some(error) => bounded_workspace::AdmissionError::Operational(error),
            None => error.into(),
        };
        return Err(fallible_admission_failure(dataset, failure));
    }
    let result = crate::RetainedSparqlResult::new(result, owner.clone(), &owner.capability())
        .map_err(|error| {
            let failure = owner.take_failure().map_or_else(
                || error.into(),
                bounded_workspace::AdmissionError::Operational,
            );
            fallible_admission_failure(dataset, failure)
        })?;
    Ok((result, owner))
}

fn retain_partial_answers<D: FallibleDatasetView + Sync>(
    dataset: &D,
    partial: PartialAnswers,
    workspace: Option<&crate::workspace::QueryWorkspace<D::ReadError>>,
) -> FallibleControlResult<D, PartialAnswers<crate::RetainedPartialSparqlResult>> {
    let retain = |partial: PartialSparqlResult| {
        let positional = partial.is_positional_prefix();
        retain_query_result(dataset, partial.into_result(), workspace)
            .map(|(result, _owner)| crate::RetainedPartialSparqlResult::new(result, positional))
    };
    Ok(match partial {
        PartialAnswers::Certain(partial) => PartialAnswers::Certain(retain(partial)?),
        PartialAnswers::AtMost(partial) => PartialAnswers::AtMost(retain(partial)?),
        PartialAnswers::Unknown(barrier) => PartialAnswers::Unknown(barrier),
    })
}

/// Report a governed query over a fallible view at its final checkpoint.
///
/// The precedence is the ungoverned lane's, extended by one rule: an operational failure
/// still outranks everything derived after data became unavailable — including a governor
/// trip, because a budget that ran out while the data was already gone says nothing about
/// the budget.
#[allow(
    clippy::result_large_err,
    reason = "reports the same typed outcome its caller returns; see \
              `NativeSparqlEngine::query_governed_fallible_view`"
)]
fn finish_governed_fallible_query<D>(
    dataset: &D,
    state: &GovernorState,
    evaluation: Result<AdmittedGovernedOutcome, EvaluationFailure>,
    workspace: Option<&crate::workspace::QueryWorkspace<D::ReadError>>,
    capture: &QueryCoordinates,
) -> GovernedFallibleSparqlResult<D::Error, GovernedEvidence<D::Evidence>>
where
    D: FallibleDatasetView + Sync,
{
    let governors = state.evidence();
    if let Some(error) = workspace.and_then(crate::workspace::QueryWorkspace::take_failure) {
        return Err(fallible_admission_failure(
            dataset,
            bounded_workspace::AdmissionError::Operational(error),
        )
        .map_evidence(|evidence| {
            GovernedEvidence::new(evidence, governors.clone()).with_coordinates(capture.clone())
        }));
    }
    match dataset.operation_status() {
        ViewOperationStatus::Failed { error, evidence } => Err(FallibleSparqlError::Operational {
            error,
            evidence: GovernedEvidence::new(evidence, governors).with_coordinates(capture.clone()),
        }),
        ViewOperationStatus::Ready { .. } => {
            match evaluation {
                // The governor evidence inside the complete outcome is the same snapshot
                // as the one paired above, so it is read from one place rather than
                // carried twice.
                Ok(AdmittedGovernedOutcome {
                    outcome:
                        GovernedOutcome::Complete {
                            result, relations, ..
                        },
                    _identity: identity,
                }) => {
                    drop(relations);
                    drop(identity);
                    let (result, owner) = match retain_query_result(dataset, result, workspace) {
                        Ok(retained) => retained,
                        Err(
                            error @ FallibleSparqlError::ControlFailure {
                                failure: crate::QueryControlFailure::WorkspaceStopped,
                                ..
                            },
                        ) => {
                            let Some(tripped) = state.record_live_denial() else {
                                return Err(error.map_evidence(|view| {
                                    GovernedEvidence::new(view, governors)
                                        .with_coordinates(capture.clone())
                                }));
                            };
                            return match dataset.operation_status() {
                                ViewOperationStatus::Failed { error, evidence } => {
                                    Err(FallibleSparqlError::Operational {
                                        error,
                                        evidence: GovernedEvidence::new(evidence, state.evidence())
                                            .with_coordinates(capture.clone()),
                                    })
                                }
                                ViewOperationStatus::Ready { evidence } => {
                                    GovernedFallibleOutcome::from_trip(
                                        tripped,
                                        PartialAnswers::Unknown(NonMonotoneBarrier::named(
                                            "SelectWorkspace",
                                        )),
                                        GovernedEvidence::new(evidence, state.evidence())
                                            .with_coordinates(capture.clone()),
                                    )
                                }
                            };
                        }
                        Err(error) => {
                            // Publication grows after the snapshot above; a resize it
                            // was granted can have raised the live peak.
                            let governors =
                                if state.is_engaged_in(purrdf_core::ResourceDimension::LiveBytes) {
                                    state.evidence()
                                } else {
                                    governors
                                };
                            return Err(error.map_evidence(|view| {
                                GovernedEvidence::new(view, governors)
                                    .with_coordinates(capture.clone())
                            }));
                        }
                    };
                    let governors =
                        if state.is_engaged_in(purrdf_core::ResourceDimension::LiveBytes) {
                            state.evidence()
                        } else {
                            governors
                        };
                    let ((result, _owner), view) =
                        finish_fallible_read(dataset, Ok((result, owner)), workspace).map_err(
                            |error| {
                                error.map_evidence(|view| {
                                    GovernedEvidence::new(view, governors.clone())
                                        .with_coordinates(capture.clone())
                                })
                            },
                        )?;
                    Ok(GovernedFallibleOutcome::Complete(CompleteSparqlResult {
                        result,
                        evidence: crate::RetainedEvidence::backend(
                            GovernedEvidence::new(view, governors)
                                .with_coordinates(capture.clone()),
                        ),
                    }))
                }
                Ok(AdmittedGovernedOutcome {
                    outcome: GovernedOutcome::BudgetExhausted(exhausted),
                    _identity: identity,
                }) => {
                    let BudgetExhausted {
                        tripped,
                        evidence,
                        relations,
                        partial,
                        coordinates,
                    } = exhausted;
                    drop(relations);
                    drop(identity);
                    let exhausted = BudgetExhausted {
                        coordinates,
                        tripped,
                        evidence,
                        relations: RelationIdentity::EMPTY,
                        partial,
                    };
                    let partial = retain_partial_answers(dataset, exhausted.partial, workspace)
                        .map_err(|error| {
                            error.map_evidence(|view| {
                                GovernedEvidence::new(view, governors.clone())
                                    .with_coordinates(capture.clone())
                            })
                        })?;
                    let (partial, view) = finish_fallible_read(dataset, Ok(partial), workspace)
                        .map_err(|error| {
                            error.map_evidence(|view| {
                                GovernedEvidence::new(view, governors.clone())
                                    .with_coordinates(capture.clone())
                            })
                        })?;
                    GovernedFallibleOutcome::from_trip(
                        exhausted.tripped,
                        partial,
                        GovernedEvidence::new(view, governors).with_coordinates(capture.clone()),
                    )
                }
                Err(diagnostic) => {
                    finish_fallible_read::<D, ()>(dataset, Err(diagnostic), workspace)
                        .map_err(|error| {
                            error.map_evidence(|view| {
                                GovernedEvidence::new(view, governors)
                                    .with_coordinates(capture.clone())
                            })
                        })
                        .map(|_| unreachable!("a failed query cannot publish a complete answer"))
                }
            }
        }
    }
}

/// The one forecast verdict, shared by query execution and measured EXPLAIN.
fn record_plan_refusal(
    state: &GovernorState,
    estimate: u64,
) -> Option<purrdf_core::TrippedGovernor> {
    let dimension = purrdf_core::ResourceDimension::IntermediateCells;
    if !state.is_engaged_in(dimension) {
        return None;
    }
    let limit = state.limits().get(dimension);
    if estimate <= limit {
        return None;
    }
    // The original trip door gives an already-fired stop its defined precedence.
    Some(state.record_trip(purrdf_core::TrippedGovernor::Refused {
        dimension,
        limit,
        estimate,
    }))
}

/// The combined root-cause and zero-consumption receipt at reporting admission.
type GovernedReadFailure<D> = FallibleSparqlError<
    <D as FallibleDatasetView>::Error,
    GovernedEvidence<<D as FallibleDatasetView>::Evidence>,
>;

/// Construct the original governed owner while preserving its first typed refusal.
#[allow(
    clippy::result_large_err,
    reason = "the failure carries the original operational and governor receipts"
)]
fn admit_governor_state<D: FallibleDatasetView + Sync>(
    dataset: &D,
    governors: &QueryGovernors,
    workspace: &crate::workspace::QueryWorkspace<D::ReadError>,
) -> Result<crate::workspace::SharedWorkspace<GovernorState>, GovernedReadFailure<D>> {
    let capability = workspace.capability();
    crate::workspace::SharedWorkspace::new_admitted(
        GovernorState::with_workspace(governors, capability.clone()),
        &capability,
    )
    .map_err(|error| {
        let failure = workspace.take_failure().map_or_else(
            || bounded_workspace::AdmissionError::from(error),
            bounded_workspace::AdmissionError::Operational,
        );
        fallible_admission_failure(dataset, failure).map_evidence(|view| {
            GovernedEvidence::new(view, GovernorState::new(governors).evidence())
        })
    })
}

#[allow(
    clippy::result_large_err,
    reason = "the typed refusal retains the same operational and governor receipts as the public governed entry"
)]
fn reserve_governed_reporting<'a, D>(
    dataset: &'a D,
    governors: &QueryGovernors,
) -> Result<
    bounded_workspace::ReportingWorkspace<
        impl purrdf_core::WorkspaceReservation<Error = D::ReadError> + 'a,
        D::ReadError,
    >,
    GovernedReadFailure<D>,
>
where
    D: FallibleDatasetView + Sync,
{
    if governors.is_engaged_in(purrdf_core::ResourceDimension::LiveBytes) {
        let failure = crate::EvalError::config(LIVE_SELECT_REQUIRED).into();
        return Err(
            fallible_admission_failure(dataset, failure).map_evidence(|view| {
                GovernedEvidence::new(view, GovernorState::new(governors).evidence())
            }),
        );
    }
    match bounded_workspace::reserve_reporting(dataset) {
        Ok(reservation) => Ok(reservation),
        Err(failure) => {
            // This stack-only state has no silenced invocations and allocates nothing.
            // A tight session can therefore report its typed refusal without first
            // allocating the very governor owner whose admission it just declined.
            let zero = GovernorState::new(governors).evidence();
            Err(fallible_admission_failure(dataset, failure)
                .map_evidence(|evidence| GovernedEvidence::new(evidence, zero)))
        }
    }
}

/// The [`RdfDiagnostic`] code for an evaluation failure: the error's own
/// [`crate::error::EvalError::code`] when it names one of the narrow, enumerated
/// classified-unsupported residue or carries the dataset's own refusal, else `fallback` — each call
/// site's existing,
/// unclassified generic code (`"native-sparql-query-eval"` for a query,
/// `"native-sparql-update-eval"` for [`crate::update`]'s identical `WHERE`-clause
/// evaluation seam), preserved for ordinary `Data`, `Function`, or `Config`
/// failures. Invariant and resource refusals retain their distinct codes.
/// An unclassified `Unsupported` carries
/// [`crate::EvalError::UNSUPPORTED_CODE`], and each `SERVICE` outcome its own
/// `native-sparql-service-*` code. The
/// single chokepoint every `EvalError -> RdfDiagnostic` reduction in this crate
/// reads, so a caller further downstream (e.g. the golden-capture harness) can
/// always recover the typed classification from `RdfDiagnostic::code` without
/// scraping `Display` text.
pub(crate) fn eval_diagnostic_code<'e>(
    e: &'e crate::error::EvalError,
    fallback: &'static str,
) -> &'e str {
    if let crate::error::EvalError::FunctionAdmission(refusal) = e {
        refusal.observe();
    }
    e.code().unwrap_or(fallback)
}

/// Evaluate `prepared`, applying any pre-binding `substitutions` first.
///
/// When there are no substitutions the cached parse is evaluated directly (the hot
/// path). Otherwise the cached parse is **cloned** and rewritten — the substitution
/// must never poison the shared, un-substituted plan-cache entry.
/// The cloned query and its original native container grant are destroyed in
/// that order on success, rewrite refusal and evaluator failure.
fn runtime_substitution(
    query: &Query,
    substitutions: Prebindings<'_>,
    workspace: &crate::WorkspaceCapability,
) -> Result<crate::expr::AdmittedQuery, EvaluationFailure> {
    let mut frame = crate::workspace::LexicalFrame::new(workspace);
    let query = {
        let mut memory = purrdf_lex::allocation::Memory::new(&mut frame);
        let query = query.clone_with_memory(&mut memory).map_err(|error| {
            EvaluationFailure::Evaluation(
                memory
                    .admission_mut()
                    .storage_error(error, "request substitution AST"),
            )
        })?;
        crate::substitute::apply_shacl_prebinding_with_memory(query, substitutions, &mut memory)
            .map_err(EvaluationFailure::from)?
    };
    Ok(crate::expr::AdmittedQuery {
        query,
        _frame: frame,
    })
}

fn evaluate_with_substitutions<D: DatasetView + Sync>(
    prepared: &PreparedQuery,
    substitutions: Prebindings<'_>,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Outcome<D::Id>, EvaluationFailure> {
    let substituted = (!substitutions.is_empty())
        .then(|| runtime_substitution(&prepared.query, substitutions, &ctx.workspace.capability()))
        .transpose()?;
    let (query, plan) = substituted
        .as_ref()
        .map_or((&prepared.query, Some(&prepared.plan)), |substituted| {
            (&substituted.query, None)
        });
    let outcome = evaluate_query_over(query, plan, ctx).map_err(EvaluationFailure::Evaluation)?;
    prepared
        .restore_layout(outcome, &ctx.growth)
        .map_err(EvaluationFailure::Evaluation)
}

/// [`evaluate_with_substitutions`], on the trip-aware channel.
///
/// The one difference is the evaluator entry point: this one may answer "a governor
/// stopped here, and these rows are what it left", which the completion-only
/// [`crate::evaluate_query`] refuses by contract.
fn evaluate_governed_with_substitutions<D: DatasetView + Sync>(
    prepared: &PreparedQuery,
    substitutions: Prebindings<'_>,
    distinct_planning: DistinctPlanning,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<EvaluatedOutcome<D::Id>, EvaluationFailure> {
    let substituted = (!substitutions.is_empty())
        .then(|| runtime_substitution(&prepared.query, substitutions, &ctx.workspace.capability()))
        .transpose()?;
    let (query, plan) = substituted
        .as_ref()
        .map_or((&prepared.query, Some(&prepared.plan)), |substituted| {
            (&substituted.query, None)
        });
    let evaluated = evaluate_query_evaluated_over(query, plan, distinct_planning, ctx)
        .map_err(EvaluationFailure::Evaluation)?;
    prepared
        .restore_evaluated_layout(evaluated, &ctx.growth)
        .map_err(EvaluationFailure::Evaluation)
}

/// The pre-binding lane a request names, kept for API compatibility.
///
/// Every lane that binds variables before evaluation now takes ONE rewrite — a pre-bound
/// variable is one value for the whole evaluation, at every depth (SHACL 1.2 SPARQL
/// Extensions, Appendix A) — so both values evaluate identically: a prepared
/// execution's parameters, a request's substitutions, SHACL-SPARQL and every other
/// caller share one meaning, one admission and one answer.
#[allow(
    unknown_lints,
    clippy::deprecated_attributes_without_since,
    reason = "first publication version is unassigned; older Clippy lacks this metadata lint"
)]
#[deprecated(
    note = "every lane applies the SHACL pre-binding rewrite; both values evaluate identically"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShaclPrebinding {
    /// The SHACL pre-binding lane: `sh:sparql` constraint and component bodies,
    /// `sh:SPARQLRule`, and `sh:ask`/`sh:select` validators.
    Applied,
    /// Every other lane. Since the lanes share one rewrite, it evaluates exactly as
    /// [`Self::Applied`] does.
    None,
}

/// The per-call configuration every options-carrying query entry takes — governed
/// and ungoverned, SHACL-facing and not.
///
/// Bundles the independently optional pieces a query evaluation selects from: which
/// substitution rewrite to apply, whether a SHACL-AF function registry is in scope,
/// which extension environment (and so which **property-function registry**) the text
/// is read under, whether minted blank-node labels carry a deterministic
/// caller-supplied prefix (see
/// [`EvalCtx::with_bnode_mint_prefix`](crate::eval::EvalCtx::with_bnode_mint_prefix)),
/// and which host sources answer `SERVICE` and `LOAD` for this request.
///
/// # Why one struct on every entry rather than a registry-free sibling per lane
///
/// The property-function registry is not merely an evaluation-time table: it is
/// *parse* configuration — a registered IRI becomes a call node only because the
/// registry contributed it to
/// [`ParserOptions::property_fn_iris`](purrdf_sparql_algebra::ParserOptions). An entry that
/// cannot be handed one parses a registered relation's predicate as an ORDINARY
/// triple pattern, which matches no data and returns an empty bag — a wrong answer
/// with no diagnostic. Making the options a required parameter of every entry means
/// a host that registered relations cannot reach an entry that would silently drop
/// them: there is no registry-free overload to fall into. Callers with nothing to
/// configure pass [`QueryOptions::EMPTY`], which is exactly the behavior those
/// entries had before the seam existed.
///
/// `#[non_exhaustive]`: this struct has already grown fields once on this crate's
/// current major version (the `SERVICE`/`LOAD` sources below), and every prior field
/// arrived the same way. A struct-literal (`QueryOptions { .. }`, with or without
/// `..QueryOptions::EMPTY`) does not compile from another crate once a type is
/// `#[non_exhaustive]` — that restriction is the entire point, since a
/// functional-update base would otherwise make every future field invisible to a
/// caller who never named it, and the next field added here would silently break
/// every external construction site again. Inside this crate the fields stay
/// ordinary `pub` fields: they may be read, matched, and assigned on a `mut` value
/// exactly as before; only the struct-literal EXPRESSION is restricted, and only
/// for callers outside this crate.
///
/// # Building one from outside this crate
///
/// Construct with [`QueryOptions::new`] (equivalent to [`QueryOptions::EMPTY`] and
/// [`Default::default`]) and a `with_*` builder method per field — the door that
/// stays open:
///
/// ```
/// use purrdf_sparql_eval::{ExtensionEnv, QueryOptions};
///
/// let env = ExtensionEnv::empty();
/// let options = QueryOptions::new()
///     .with_env(env)
///     .with_declared_prebound(&["this"])
///     .with_call_depth(3);
/// assert_eq!(options.declared_prebound, ["this"]);
/// assert_eq!(options.call_depth, 3);
/// // Fields left unset keep `QueryOptions::EMPTY`'s values.
/// assert!(options.remote.is_none());
/// assert!(options.load.is_none());
/// ```
// The deprecated `prebinding` field stays for compatibility.
#[allow(deprecated)]
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct QueryOptions<'a, 'providers> {
    /// A caller-selected `NOW()` value. Missing input samples the host clock.
    /// Exact fractional seconds and the declared timezone are retained under
    /// the query's native admission before any context can share them.
    pub now: Option<&'a purrdf_xsd::temporal::DateTime>,
    /// A caller-selected seed for `RAND()`, `UUID()` and `STRUUID()`.
    /// Missing input samples the host entropy source once for this context.
    pub entropy_seed: Option<u64>,
    /// Observe original effective coordinates before execution begins.
    pub coordinate_observer: Option<&'a dyn ExecutionCoordinateObserver>,
    /// Caller-certified identity of external callback implementations and their
    /// captured sources. Without it opaque environments have no execution digest.
    pub implementation_identity: Option<&'a purrdf_hash::hex::Digest32>,
    /// Explicit hard membership constraints evaluated by each actual producer
    /// before its ranking depth. The borrowed caller is shared with nested
    /// invocations and workers; ordinary requests carry no callback.
    pub candidate_scope: Option<&'a dyn crate::CandidateScope>,
    /// The named-graph lifetime policy for this request's UPDATE branch.
    /// Queries read the existing graph registry independently of this policy.
    /// [`purrdf_core::GraphExistenceMode::RememberEmpty`] is the default;
    /// select [`purrdf_core::GraphExistenceMode::Implicit`] for row-driven lifetime.
    pub graph_existence: purrdf_core::GraphExistenceMode,
    /// The pre-binding lane the request names (see [`ShaclPrebinding`]); every lane
    /// takes the same rewrite.
    pub prebinding: ShaclPrebinding,
    /// The SHACL-AF function registry in scope.
    /// [`UserFunctionRegistry::EMPTY`](crate::user_fn::UserFunctionRegistry::EMPTY) —
    /// the default — behaves exactly like the registry-free entries; there is no
    /// separate "no registry" spelling to disagree with it.
    pub functions: &'a crate::user_fn::BoundFunctionRegistry,
    /// An explicit admission law for actual SPARQL-bodied function invocations.
    /// `None` preserves ordinary execution without callbacks or allocation.
    /// The borrowed owner is shared with child contexts and workers; a refusal
    /// retains its owner until the final diagnostic recovers the typed cause.
    pub user_function_admission: Option<&'a Arc<dyn crate::user_fn::UserFunctionAdmission>>,
    /// The extension environment this request is interpreted relative to: the base
    /// [`ParserOptions`], the property-function registry a lowered call resolves
    /// against, and the custom-aggregate registry a `Custom` call is admitted
    /// against.
    ///
    /// One field rather than three, and that is the point. Those three answers are
    /// what a query TEXT means — whether a predicate IRI is a data edge or a call,
    /// which table the call resolves in, which aggregate IRIs are admissible — so
    /// carrying them separately made "this door forgot one of them" a thing that
    /// could happen. It did: a SHACL-AF function body was parsed with none of them.
    ///
    /// [`ExtensionEnv::empty`](crate::extension_env::ExtensionEnv::empty) — the
    /// default — configures nothing and behaves exactly like the registry-free
    /// entries always did; there is no separate "no environment" spelling to
    /// disagree with it.
    // Provider captures outlive the temporary configuration borrow. Retained
    // native cursors preserve the former without retaining the latter.
    pub env: &'a crate::extension_env::ExtensionEnv<'providers>,
    /// A deterministic prefix for every blank-node label the evaluation mints;
    /// `None` (the pre-existing behavior) leaves minted labels unprefixed. The
    /// prefix is caller-supplied data — the SHACL rules engine passes a
    /// per-focus-node identity tag — and must never be derived from time, RNG,
    /// or iteration order.
    pub bnode_mint_prefix: Option<&'a str>,
    /// The frozen graph a dataset-aware (expression-bodied) user function's body is
    /// evaluated against — the `focusGraph` of SHACL 1.2 SPARQL Extensions §7.3
    /// "Evaluation of Custom SPARQL Functions".
    ///
    /// `None` — the default — means no such function can be called: the call is
    /// refused rather than answered from a graph it never read (see
    /// `user_fn::eval_expr_function`). Every other function kind is
    /// unaffected.
    ///
    /// Supplied per QUERY rather than captured once when the registry was built, and
    /// that is the whole point: a caller iterating a fixpoint rebuilds its graph every
    /// round and passes the round's graph here, so a function called during round *n*
    /// reads round *n*'s facts. A registry that had captured a graph at build time
    /// would read the round-zero graph forever.
    pub focus_graph: Option<&'a Arc<RdfDataset>>,
    /// The user-function call depth this evaluation starts at (see
    /// [`EvalCtx::with_call_depth`](crate::eval::EvalCtx::with_call_depth)).
    ///
    /// `0` — the default — is a top-level query. A caller that is itself running
    /// inside an expression-bodied function's body passes that function's
    /// [`ExprFnCall::depth`](crate::ExprFnCall::depth) here, so a recursion that
    /// leaves the evaluator and re-enters it through a fresh query is still bounded.
    pub call_depth: u32,
    /// Inclusive logical UDF depth ceiling. `None` removes this logical limit;
    /// physical host stack guards remain independent. [`Self::EMPTY`] selects 32.
    pub max_udf_depth: Option<u64>,
    /// The source this request's `SERVICE` clauses resolve through — in a query, and
    /// in an UPDATE's `WHERE` alike.
    ///
    /// `None` — the default — is the engine with no federation: a `SERVICE` fails
    /// with "no remote query source configured" ([`crate::EvalError::ServiceUnconfigured`]),
    /// and so does `SERVICE SILENT`, because no endpoint was contacted for `SILENT` to
    /// tolerate.
    ///
    /// Carried per request rather than installed on the engine because a source is
    /// the caller's relationship with the outside world for this one evaluation — its
    /// credentials, its routing, the host callbacks that answer it — and an engine is
    /// shared across requests that need not agree on any of that. Carried HERE rather
    /// than as a sibling `*_with_source` entry per lane because a lane without that
    /// sibling (an UPDATE, a prepared execution, a CONSTRUCT built into a view) would
    /// otherwise be a lane on which federation simply cannot be spelled. The
    /// `*_with_source` entries are this field set on the source-less entry, so the
    /// two spellings cannot answer differently.
    pub remote: Option<&'a (dyn crate::remote::ServiceResolver + Sync)>,
    /// The source this request's `LOAD` operations fetch through.
    ///
    /// `None` — the default — falls back to the engine's own resolver
    /// ([`NativeSparqlEngine::with_resolver`]), which is what every UPDATE did before
    /// this field existed; with neither, a `LOAD` fails (`native-sparql-load-no-resolver`)
    /// and a `LOAD SILENT` loads nothing. When set it wins over the engine's
    /// resolver for this request alone: the per-request source is the more specific
    /// statement of where this caller's documents come from, and a caller that went
    /// to the trouble of naming one did not mean "unless the engine already had one".
    ///
    /// `Sync` for the same reason [`Self::remote`] is: the options value is shared
    /// with whatever the evaluation fans out to, and a field that made it `!Sync`
    /// would silently narrow every entry that takes one.
    pub load: Option<&'a (dyn GraphResolver + Sync)>,
    /// The explicit dated pattern law for this request, overriding engine configuration.
    pub(crate) xpath_regex: Option<Selection>,
    /// The precision an `xsd:integer`/`xsd:decimal` quotient is formed at, for `/`
    /// and `AVG` alike ([`purrdf_xsd::exact::DivisionPolicy`]).
    ///
    /// The default, [`DivisionPolicy::xsd_default`](purrdf_xsd::exact::DivisionPolicy::xsd_default),
    /// returns terminating quotients exactly and rounds repeating ones to eighteen
    /// fractional digits, half to even, as XPath F&O 3.1 §4.2 leaves to the
    /// implementation. [`DivisionPolicy::Exact`](purrdf_xsd::exact::DivisionPolicy::Exact)
    /// returns every terminating quotient exactly; one with no finite decimal
    /// expansion is an expression error (unbound, `err:FOAR0002` in the governed
    /// evidence), as division by zero is.
    pub division: purrdf_xsd::exact::DivisionPolicy,
    /// Immutable geographic references, coordinate operations, units and execution policy.
    pub geo: &'a purrdf_geo_kernel::GeoProfile,
    /// Variables the caller binds before evaluation beyond the request's
    /// substitutions — names its context binds even where this request supplies no
    /// value for them (a SHACL node expression's scope variable whose argument
    /// produced nothing, say). Read only by the grouping check
    /// (`SparqlParser::with_prebound_variables`): a pre-bound variable is one value for
    /// the whole evaluation — unbound included — so reading it above a `GROUP BY` is
    /// well defined. Admission and the rewrite still follow the substitutions alone.
    /// Empty — the default — declares nothing beyond them.
    pub declared_prebound: &'a [&'a str],
    /// Whether `=` answers `false`, rather than a type error, when one operand is a
    /// language-tagged string and the other a literal whose value the engine does not
    /// know: one of a datatype it does not recognize (`"xyz"@en = "xyz"^^ex:unknown`)
    /// or an ill-typed one (`"xyz"@en = "xyz"^^xsd:integer`). `!=` is then `true`.
    ///
    /// `false` — the default — is SPARQL 1.2 `sameValue` (§17.4.2.2) as written:
    /// such a comparison is an error. `true` is an operator extension of the kind
    /// §17.3.1 permits, which may replace an error and nothing else, so a `FILTER`
    /// keeps every solution it kept before and possibly more. Its reading is that the
    /// language-tagged strings are the value space of `rdf:langString` and
    /// `rdf:dirLangString` alone, so no literal of another datatype can have one as its
    /// value. Every other comparison is unchanged: an ill-typed literal against a
    /// string, or two literals of unrecognized datatypes, is still an error. The W3C
    /// SPARQL test vocabulary names the feature `mf:KnownTypesDefault2Neq`.
    pub disjoint_language_strings: bool,
}

// The trait-object fields are not `Debug`, so derive cannot apply; they are reported by
// presence, the way `NativeSparqlEngine` reports its `LOAD` resolver.
impl std::fmt::Debug for QueryOptions<'_, '_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QueryOptions")
            .field("now", &self.now)
            .field("entropy_seed", &self.entropy_seed)
            .field("coordinate_observer", &self.coordinate_observer.is_some())
            .field("implementation_identity", &self.implementation_identity)
            .field("candidate_scope", &self.candidate_scope.is_some())
            .field("graph_existence", &self.graph_existence)
            .field("prebinding", &self.prebinding)
            .field("functions", &self.functions)
            .field(
                "user_function_admission",
                &self.user_function_admission.is_some(),
            )
            .field("env", &self.env)
            .field("bnode_mint_prefix", &self.bnode_mint_prefix)
            .field("focus_graph", &self.focus_graph)
            .field("call_depth", &self.call_depth)
            .field("max_udf_depth", &self.max_udf_depth)
            .field("remote", &self.remote.is_some())
            .field("load", &self.load.is_some())
            .field("xpath_regex", &self.xpath_regex)
            .field("division", &self.division)
            .field("geo", &self.geo)
            .field("declared_prebound", &self.declared_prebound)
            .field("disjoint_language_strings", &self.disjoint_language_strings)
            .finish()
    }
}

// An options value is handed to evaluations that fan out across workers, so it must stay
// shareable; a field that quietly made it `!Send`/`!Sync` is refused here, at the type.
const _: fn() = || {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<QueryOptions<'static, 'static>>();
};

impl<'a, 'providers> QueryOptions<'a, 'providers> {
    /// The property-function registry a lowered call resolves against — this
    /// request's environment's, because there is nowhere else it could come from.
    #[must_use]
    pub fn property_functions(
        &self,
    ) -> &'a crate::property_fn::PropertyFunctionRegistry<'providers> {
        self.env.relations()
    }

    /// The custom-aggregate registry a `Custom` call is admitted against.
    #[must_use]
    pub fn aggregates(&self) -> &'a crate::agg_fn::AggregateRegistry {
        self.env.aggregates()
    }
}

// `EMPTY` sets the deprecated `prebinding` field it still carries.
#[allow(deprecated)]
impl QueryOptions<'_, '_> {
    /// Configure nothing: no declared pre-bound names, every registry the
    /// canonical empty value, unprefixed blank mints, no focus graph, top-level call
    /// depth, no `SERVICE` source, and the engine's own `LOAD` resolver. What every
    /// entry did before it took options.
    /// UPDATE remembers empty named graphs; explicitly select
    /// [`purrdf_core::GraphExistenceMode::Implicit`] for row-driven lifetime.
    pub const EMPTY: Self = Self {
        now: None,
        entropy_seed: None,
        coordinate_observer: None,
        implementation_identity: None,
        candidate_scope: None,
        graph_existence: purrdf_core::GraphExistenceMode::RememberEmpty,
        prebinding: ShaclPrebinding::None,
        functions: &crate::user_fn::BoundFunctionRegistry::EMPTY,
        user_function_admission: None,
        env: crate::extension_env::ExtensionEnv::empty(),
        bnode_mint_prefix: None,
        focus_graph: None,
        call_depth: 0,
        max_udf_depth: Some(crate::eval::DEFAULT_UDF_DEPTH),
        remote: None,
        load: None,
        xpath_regex: None,
        division: purrdf_xsd::exact::DivisionPolicy::xsd_default(),
        geo: &purrdf_geo_kernel::binding::STANDARD_PROFILE,
        declared_prebound: &[],
        disjoint_language_strings: false,
    };

    /// Configure nothing — identical to [`Self::EMPTY`] and to
    /// [`Default::default`]. The construction path a caller outside this crate uses
    /// now that [`QueryOptions`] is `#[non_exhaustive]`: chain `with_*` methods onto
    /// this, e.g. `QueryOptions::new().with_env(&env)`.
    #[must_use]
    pub const fn new() -> Self {
        Self::EMPTY
    }
}

impl Default for QueryOptions<'_, '_> {
    fn default() -> Self {
        Self::EMPTY
    }
}

impl<'a, 'providers> QueryOptions<'a, 'providers> {
    /// Select an exact evaluation time without reading the host wall clock.
    #[must_use]
    pub const fn with_now(mut self, now: &'a purrdf_xsd::temporal::DateTime) -> Self {
        self.now = Some(now);
        self
    }

    /// Select reproducible random/UUID input without sampling host entropy.
    #[must_use]
    pub const fn with_entropy_seed(mut self, seed: u64) -> Self {
        self.entropy_seed = Some(seed);
        self
    }

    /// Retain each actual context receipt before any execution or random draw.
    #[must_use]
    pub const fn with_coordinate_observer(
        mut self,
        observer: &'a dyn ExecutionCoordinateObserver,
    ) -> Self {
        self.coordinate_observer = Some(observer);
        self
    }

    /// Certify external implementations and captured source snapshots for replay.
    ///
    /// The caller promises that this identity changes whenever a callback's
    /// behavior or captured data changes. It must cover native scalar bodies,
    /// producer/aggregate implementations, membership callbacks and remote inputs.
    /// A declaration fingerprint alone does not establish that promise.
    #[must_use]
    pub const fn with_implementation_identity(
        mut self,
        identity: &'a purrdf_hash::hex::Digest32,
    ) -> Self {
        self.implementation_identity = Some(identity);
        self
    }

    /// Select the dated native XPath law and finite limits for this request.
    ///
    /// This overrides the engine's selection across ordinary, prepared, governed
    /// and UPDATE execution. Unset options retain the engine's configuration.
    #[must_use]
    pub const fn with_xpath_regex(
        mut self,
        profile: purrdf_core::xsd_regex::xpath::Profile,
        limits: purrdf_core::xsd_regex::xpath::Limits,
    ) -> Self {
        self.xpath_regex = Some(Selection::new(profile, limits));
        self
    }

    /// The native pattern law explicitly selected for this request, if any.
    #[must_use]
    pub const fn xpath_regex(
        &self,
    ) -> Option<(
        purrdf_core::xsd_regex::xpath::Profile,
        purrdf_core::xsd_regex::xpath::Limits,
    )> {
        Selection::parts(self.xpath_regex)
    }

    /// Select the named-graph lifetime policy used by either UPDATE entry point.
    /// Frozen graph presence and ordinary query evaluation remain unchanged.
    /// [`Self::EMPTY`] selects [`purrdf_core::GraphExistenceMode::RememberEmpty`].
    /// Select [`purrdf_core::GraphExistenceMode::Implicit`] to opt out explicitly.
    #[must_use]
    pub const fn with_graph_existence(
        mut self,
        graph_existence: purrdf_core::GraphExistenceMode,
    ) -> Self {
        self.graph_existence = graph_existence;
        self
    }

    /// Set the pre-binding lane the request names (see [`ShaclPrebinding`]); every lane
    /// takes the same rewrite.
    #[deprecated(note = "every lane applies the SHACL pre-binding rewrite; the lane has no effect")]
    #[allow(
        deprecated,
        unknown_lints,
        clippy::deprecated_attributes_without_since,
        reason = "first publication version is unassigned; older Clippy lacks this metadata lint"
    )]
    #[must_use]
    pub const fn with_prebinding(mut self, prebinding: ShaclPrebinding) -> Self {
        self.prebinding = prebinding;
        self
    }

    /// Declare the variables the caller binds before evaluation beyond the request's
    /// substitutions (see [`Self::declared_prebound`]).
    #[must_use]
    pub const fn with_declared_prebound(mut self, names: &'a [&'a str]) -> Self {
        self.declared_prebound = names;
        self
    }

    /// Set the SHACL-AF function registry in scope.
    #[must_use]
    pub const fn with_functions(
        mut self,
        functions: &'a crate::user_fn::BoundFunctionRegistry,
    ) -> Self {
        self.functions = functions;
        self
    }

    /// Set the law applied only when a SPARQL-bodied function is invoked.
    /// The owner is borrowed on healthy execution and retained only on refusal.
    #[must_use]
    pub const fn with_user_function_admission(
        mut self,
        admission: &'a Arc<dyn crate::user_fn::UserFunctionAdmission>,
    ) -> Self {
        self.user_function_admission = Some(admission);
        self
    }

    /// Set the extension environment (base [`ParserOptions`], property-function
    /// registry, and custom-aggregate registry) this request is interpreted relative to.
    #[must_use]
    pub const fn with_env(
        mut self,
        env: &'a crate::extension_env::ExtensionEnv<'providers>,
    ) -> Self {
        self.env = env;
        self
    }

    /// Select the original pre-depth membership evaluator for this request.
    #[must_use]
    pub const fn with_candidate_scope(mut self, scope: &'a dyn crate::CandidateScope) -> Self {
        self.candidate_scope = Some(scope);
        self
    }

    /// Answer `=` with `false`, rather than a type error, for a language-tagged
    /// string against a literal whose value the engine does not know (see
    /// [`Self::disjoint_language_strings`]).
    #[must_use]
    pub const fn with_disjoint_language_strings(mut self, enabled: bool) -> Self {
        self.disjoint_language_strings = enabled;
        self
    }

    /// Set the deterministic prefix minted blank-node labels carry (`None` leaves
    /// them unprefixed).
    #[must_use]
    pub const fn with_bnode_mint_prefix(mut self, bnode_mint_prefix: Option<&'a str>) -> Self {
        self.bnode_mint_prefix = bnode_mint_prefix;
        self
    }

    /// Set the frozen graph a dataset-aware user function's body is evaluated
    /// against (`None` refuses such calls rather than answering from a graph never
    /// read).
    #[must_use]
    pub const fn with_focus_graph(mut self, focus_graph: Option<&'a Arc<RdfDataset>>) -> Self {
        self.focus_graph = focus_graph;
        self
    }

    /// Set the user-function call depth this evaluation starts at.
    #[must_use]
    pub const fn with_call_depth(mut self, call_depth: u32) -> Self {
        self.call_depth = call_depth;
        self
    }

    /// Set an inclusive logical UDF depth ceiling without enabling metering.
    #[must_use]
    pub const fn with_max_udf_depth(mut self, limit: u64) -> Self {
        self.max_udf_depth = Some(limit);
        self
    }

    /// Remove the logical UDF depth limit without disabling physical stack guards.
    #[must_use]
    pub const fn without_udf_depth_limit(mut self) -> Self {
        self.max_udf_depth = None;
        self
    }

    /// Set the source this request's `SERVICE` clauses resolve through (`None` is
    /// the engine with no federation).
    #[must_use]
    pub const fn with_remote(
        mut self,
        remote: Option<&'a (dyn crate::remote::ServiceResolver + Sync)>,
    ) -> Self {
        self.remote = remote;
        self
    }

    /// Set the precision an `xsd:integer`/`xsd:decimal` quotient is formed at (see
    /// [`Self::division`]).
    #[must_use]
    pub const fn with_division(mut self, division: purrdf_xsd::exact::DivisionPolicy) -> Self {
        self.division = division;
        self
    }

    /// Select explicit geographic bindings and independent numerical limits.
    /// `CRS84` remains the immutable `WGS84` longitude/latitude reference.
    #[must_use]
    pub const fn with_geo(mut self, profile: &'a purrdf_geo_kernel::GeoProfile) -> Self {
        self.geo = profile;
        self
    }

    /// Set the source this request's `LOAD` operations fetch through (`None` falls
    /// back to the engine's own resolver).
    #[must_use]
    pub const fn with_load(mut self, load: Option<&'a (dyn GraphResolver + Sync)>) -> Self {
        self.load = load;
        self
    }
}

/// The names a request pre-binds and the rewrite that binds them: what the request's
/// plan is admitted with ([`NativeSparqlEngine::prepare_request`]) and what its
/// admission is re-checked against ([`check_plan_matches_relations`]).
///
/// The names are sorted and free of repeats, the form the plan-cache key takes, so one
/// set of names reaches one entry whatever order the request spelled them in. Inline
/// storage for the handful of names a request binds, because this is built per
/// request and a SHACL validation sends one request per focus node.
struct RequestParameters<'a> {
    /// The pre-bound variable names, sorted and without repeats.
    names: purrdf_core::SmallVec<[&'a str; 8]>,
    /// The further names the caller declares pre-bound with no value supplied
    /// ([`QueryOptions::declared_prebound`]), sorted, without repeats and without any of
    /// [`Self::names`]: read by the grouping check alone.
    exempt: purrdf_core::SmallVec<[&'a str; 8]>,
    _allocations: [Option<crate::WorkspaceAllocation>; 2],
}

impl<'a> RequestParameters<'a> {
    /// The parameters of a request whose substitutions are `substitutions`, beside the
    /// further names `declared` pre-binds without a value.
    fn of(substitutions: Prebindings<'a>, declared: &'a [&'a str]) -> Self {
        Self::of_admitted(
            substitutions,
            declared,
            &crate::WorkspaceCapability::default(),
        )
        .expect("request parameter metadata allocation failed")
    }

    fn of_admitted(
        substitutions: Prebindings<'a>,
        declared: &'a [&'a str],
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Self, crate::EvalError> {
        let mut names = purrdf_core::SmallVec::<[&'a str; 8]>::new();
        let mut exempt = purrdf_core::SmallVec::<[&'a str; 8]>::new();
        let mut allocations = [None, None];
        for (index, count) in [substitutions.len(), declared.len()]
            .into_iter()
            .enumerate()
        {
            if count > 8 {
                let bytes = count
                    .checked_mul(size_of::<&str>())
                    .ok_or(crate::EvalError::WorkspaceBoundOverflow)?;
                allocations[index] = Some(workspace.charge(
                    u64::try_from(bytes).map_err(|_| crate::EvalError::WorkspaceBoundOverflow)?,
                )?);
            }
        }
        names.try_reserve_exact(substitutions.len()).map_err(|_| {
            crate::EvalError::AllocationFailed {
                construct: "request parameter names",
            }
        })?;
        exempt.try_reserve_exact(declared.len()).map_err(|_| {
            crate::EvalError::AllocationFailed {
                construct: "declared prebound names",
            }
        })?;
        names.extend((0..substitutions.len()).map(|index| substitutions.name(index)));
        names.sort_unstable();
        names.dedup();
        exempt.extend(
            declared
                .iter()
                .copied()
                .filter(|name| names.binary_search(name).is_err()),
        );
        exempt.sort_unstable();
        exempt.dedup();
        Ok(Self {
            names,
            exempt,
            _allocations: allocations,
        })
    }

    /// No parameters: what a plan prepared by [`NativeSparqlEngine::prepare_query`] or
    /// [`NativeSparqlEngine::prepare_query_with_options`] was admitted with.
    fn none() -> Self {
        Self {
            names: purrdf_core::SmallVec::new(),
            exempt: purrdf_core::SmallVec::new(),
            _allocations: [None, None],
        }
    }

    fn check_admitted(
        &self,
        prepared: &PreparedQuery,
        options: &QueryOptions<'_, '_>,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<(), EvaluationFailure> {
        let mut frame = crate::workspace::LexicalFrame::new(workspace);
        let mut memory = purrdf_lex::allocation::Memory::new(&mut frame);
        admit_structure_with_memory::<true>(&prepared.query, &mut memory)?;
        check_plan_matches_registries_with_memory(prepared, options, &self.names, &mut memory)
    }
}

/// A request's owned substitutions together with the parameters its plan was admitted
/// with — what a governed or fallible body needs to re-check the admission and then
/// apply the rewrite, carried as one value.
struct AdmittedSubstitutions<'a> {
    /// The substitutions, as the request spelled them.
    values: &'a [(String, TermValue)],
    /// The parameters the plan was admitted with.
    parameters: RequestParameters<'a>,
}

impl<'a> AdmittedSubstitutions<'a> {
    fn requested_admitted(
        values: &'a [(String, TermValue)],
        declared: &'a [&'a str],
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Self, crate::EvalError> {
        Ok(Self {
            values,
            parameters: RequestParameters::of_admitted(
                Prebindings::Owned(values),
                declared,
                workspace,
            )?,
        })
    }

    /// Substitutions handed to a plan the caller prepared, which was admitted with no
    /// parameters.
    fn prepared(values: &'a [(String, TermValue)]) -> Self {
        Self {
            values,
            parameters: RequestParameters::none(),
        }
    }
}

/// Refuse a plan that was prepared against a different property-function registry, OR a
/// different custom-aggregate registry, than the ones it is about to be evaluated under.
///
/// The last way to reach a silently-empty answer from a registered relation, closed. A
/// plan prepared with no registry lowered the relation's predicate to an ORDINARY triple
/// pattern; evaluating it with the registry attached would scan a dataset that holds no
/// such triple and answer the empty bag, with every governor reporting a clean complete
/// run. The plan carries the identity it was parsed under
/// ([`PreparedQuery::relations`]), so the disagreement is a fact rather than an
/// inference, and it is reported as a configuration error — which is what it is.
///
/// The identical hazard exists for a custom aggregate — admitted at prepare time (its
/// registration and arity checked, see `crate::property_fn_plan::plan_aggregate`) against
/// [`PreparedQuery::aggregates`] — but with a SHARPER failure mode than an unregistered
/// relation's: two DIFFERENT registries can both resolve the SAME IRI to two DIFFERENT
/// aggregates, so a plan admitted under registry A and evaluated under registry B would
/// not fail loudly at all — it would silently compute registry B's aggregate's answer
/// under a plan that was only ever checked against registry A's arity. Checking here
/// closes exactly that: a prepared plan is admitted under registry A is never silently
/// executed under registry B, for either registry.
///
/// The function-registry pair ([`QueryOptions::functions`]) is deliberately NOT checked
/// here, and the reason needs one distinction it did not used to need. This doc once
/// said `Function::Custom` is resolved dynamically at evaluation time and NEVER at
/// parse time; half of that is no longer true. A SPARQL-bodied function's body is now
/// parsed and feasibility-ordered against an extension environment BEFORE evaluation
/// begins, and the bound registry carries the identity of the environment it was bound
/// against — so that half is parse-time-bound and is checked there, per call, against
/// [`QueryOptions::env`].
///
/// What remains dynamic, and is what this paragraph is about, is
/// EXPRESSION-POSITION dispatch: a mismatched `UserFunctionRegistry` has no analogous
/// silent-wrong-answer channel because a call-position `Function::Custom` IRI is
/// looked up while an expression is being evaluated (unlike a property-function
/// predicate or a `Custom` aggregate's admission, both of which happen at parse
/// time), so an
/// IRI unknown to the supplied registry fails LOUDLY there (an XSD-cast attempt or a typed
/// "undefined function" error), and a resolved-but-different-under-registry-B function
/// call is exactly the risk every caller of [`QueryOptions`] already accepts by supplying
/// registries at every governed call rather than once at prepare time.
///
/// # Errors
///
/// An [`RdfDiagnostic`] (`native-sparql-property-function` or
/// `native-sparql-aggregate-function`) when either identity differs, or when a relation or
/// an aggregate panics while its declaration is read to compute the supplied registry's
/// fingerprint.
///
/// `parameters` is the set the plan was ADMITTED with — the declared parameters of a
/// [`PreparedExecution`], empty for every other plan. The replanning walk asks whether
/// the admitted algebra is still the algebra these registries produce, and it was
/// produced under that set; replanning without it would refuse a sound plan whose calls
/// were admitted on a parameter being bound, or order it differently and report the
/// difference as a plan that needs replanning.
#[cfg(test)]
fn check_plan_matches_relations(
    prepared: &PreparedQuery,
    options: &QueryOptions<'_, '_>,
    parameters: &crate::DetHashSet<Variable>,
) -> Result<(), RdfDiagnostic> {
    check_plan_soundness(prepared)?;
    check_plan_matches_registries(prepared, options, parameters)
}

/// A prepared execution's per-run admission check: the registries have not changed
/// since [`NativeSparqlEngine::prepare_execution`] admitted this plan against them.
///
/// # Why this is the whole check here, and would not be anywhere else
///
/// [`check_plan_matches_relations`] does three things: a soundness walk over the
/// algebra, a feasibility replanning walk, and a comparison of `options`' registry
/// fingerprints against the ones the prepared query carries. The first two allocate a
/// traversal stack each and
/// grow it with the query, and on a prepared execution they are pure waste — they
/// re-derive per run a fact that was established before the first run and cannot have
/// come undone. `prepare_execution` runs all three, once; a
/// [`PreparedExecution`] then holds that plan behind an `Arc<PreparedQuery>` it never
/// hands out mutably, so the algebra those walks were performed over is the algebra
/// every run evaluates.
///
/// What a run CAN change is its `options`, which arrive from the run rather than from
/// the preparation. So the fingerprints are compared every time, and a run that
/// supplies different registries is refused by name exactly as before. Fingerprint
/// equality is already this module's standard for "the same registry for planning
/// purposes" — it is the criterion [`check_plan_matches_relations`] itself ends with —
/// so equal fingerprints mean the admission that passed at preparation is the
/// admission this run needs.
///
/// **This reasoning is available here and nowhere else in this file.** It rests
/// entirely on `PreparedExecution`'s construction: its plan was parsed and admitted
/// under the fingerprints it carries, [`PreparedQuery::query`] cannot be replaced
/// afterwards (the field behind it is private — there is no setter), and
/// `PreparedExecution` itself hands its plan out only behind a shared reference. So
/// the fingerprints on the plan a run reaches are guaranteed to be the ones
/// `prepare_execution` admitted it under, and a run that finds them still equal to
/// `options`' fingerprints has re-derived exactly the fact `prepare_execution`
/// already established.
///
/// Every OTHER entry takes a bare `&PreparedQuery` with no such tie: the same
/// admitted plan is documented to be reusable across calls that name DIFFERENT
/// registries (see [`PreparedQuery::relations`]), which is a deliberately supported
/// pattern, not a hazard — a host that resolves its property functions once and
/// then queries under several registry configurations relies on it. A fingerprint
/// match at one of those calls says only that THIS call's registry happens to agree
/// with the one the plan was admitted under; it carries none of `PreparedExecution`'s
/// guarantee that no OTHER registry could have been supplied in between, because
/// nothing stops the very next call on the same `&PreparedQuery` from naming a third
/// registry entirely. So those entries must keep running the full check — the
/// soundness walk and the replanning walk, not just the fingerprint comparison —
/// and do.
///
/// # Errors
///
/// An ordinary property-function or aggregate diagnostic when either registry
/// differs from the one this plan was admitted against. A host failure while
/// reading declarations retains its own execution diagnostic.
fn check_prepared_registries_unchanged(
    prepared: &PreparedQuery,
    options: &QueryOptions<'_, '_>,
    workspace: &crate::WorkspaceCapability,
) -> Result<(), EvaluationFailure> {
    let mut frame = crate::workspace::LexicalFrame::new(workspace);
    let mut memory = purrdf_lex::allocation::Memory::new(&mut frame);
    check_prepared_registries_with_memory(prepared, options, &mut memory)
}

/// The **plan-only** half of [`check_plan_matches_relations`]: the structural
/// soundness walk over the algebra itself, which depends on nothing but the plan.
///
/// # The nesting guard that used to sit beside this walk is gone, not moved
///
/// [`crate::governor::soundness::validate_graph_pattern_depth`] ran here too, over
/// `prepared.query` — and then ran AGAIN, per evaluation, inside
/// [`crate::eval::prepare_query_context`]. Two walks of a tree whose answer cannot
/// differ between them, one of which allocated and grew a traversal stack on every
/// call of every `&PreparedQuery` entry.
///
/// Exactly one of the two could go, and it is this one, because the other is not a
/// duplicate of it: `prepare_query_context` walks the tree actually being
/// EVALUATED, which on a pre-binding run is the substituted tree — the admitted
/// plan plus a seed `VALUES` and the join onto it, deeper than what this ever saw.
/// Dropping THAT one would let an over-deep substituted tree reach the recursive
/// evaluator.
///
/// Acceptance is unchanged by the removal, which is the property that matters:
/// every entry that reached this walk goes on to evaluate, and evaluation still
/// refuses the same trees with the same diagnostic. It is refused once instead of
/// twice. It is deliberately NOT relocated to [`admit_algebra_with`] — see there for the
/// acceptance boundary that forbids it.
///
/// # Errors
///
/// An [`RdfDiagnostic`] if the algebra is invalid or too tall for the stack left (see
/// [`admit_structure`]).
#[cfg(test)]
fn check_plan_soundness(prepared: &PreparedQuery) -> Result<(), RdfDiagnostic> {
    admit_structure(&prepared.query)
}

/// The diagnostic for request text the parser refused: `code`, the query or update parse
/// code, with the parse error's typed presentation.
///
/// An IRI failure's presentation carries the `purrdf-iri` refusal as typed detail,
/// whose English the parse message already contains (its `reason`). The diagnostic's
/// human `detail` therefore stays empty: its rendering is the parse error's own words,
/// exactly, and the typed cause is read from the presentation.
fn parse_diagnostic(
    error: &purrdf_sparql_algebra::ParseError,
    code: &'static str,
) -> RdfDiagnostic {
    let mut diagnostic = RdfDiagnostic::error(code, "").with_presentation(error.presentation());
    diagnostic.detail = None;
    diagnostic
}

/// Admit `query`'s structure: its height against the stack left here, for the recursive
/// passes that walk it next ([`crate::stack::height::admit_query`]), then
/// [`purrdf_sparql_algebra::Query::validate`]'s invariants.
///
/// # Errors
///
/// A tree too tall for the stack left is the evaluation's own stack refusal
/// ([`crate::EvalError::STACK_EXHAUSTED_CODE`], which tells a host a larger stack answers
/// it), one past the `wasm32` host-stack bounds is
/// [`crate::EvalError::HOST_STACK_EXHAUSTED_CODE`], and every refusal of
/// [`purrdf_sparql_algebra::Query::validate`] is `native-sparql-algebra`.
fn admit_structure_with_memory<const CONTEXTUAL: bool>(
    query: &Query,
    memory: &mut purrdf_lex::allocation::Memory<'_, crate::workspace::LexicalFrame>,
) -> Result<(), EvaluationFailure> {
    crate::stack::height::admit_query_with_memory(query, memory)?;
    crate::user_fn::validate_standard_algebra_with_memory(query_pattern(query), memory)?;
    // The validation walk owns no part of the query. Its frame can move the
    // refusal's storage into the diagnostic without recharging or retaining
    // the caller's other allocations.
    let mut validation_frame =
        crate::workspace::LexicalFrame::new(memory.admission_mut().workspace());
    let validation = {
        let mut validation_memory = purrdf_lex::allocation::Memory::new(&mut validation_frame);
        if CONTEXTUAL {
            query.validate_with_memory(&mut validation_memory)
        } else {
            query.validate_ordinary_with_memory(&mut validation_memory)
        }
    };
    match validation {
        Ok(()) => Ok(()),
        Err(purrdf_sparql_algebra::ValidationError::Storage(error)) => Err(validation_frame
            .storage_error(error, "prepared algebra validation")
            .into()),
        Err(error) => {
            validation_frame.resize_live(error.owned_bytes())?;
            let diagnostic = crate::RetainedDiagnostic::from_native(
                error,
                |_| "native-sparql-algebra",
                validation_frame,
            )?;
            Err(EvaluationFailure::RetainedDiagnostic(diagnostic))
        }
    }
}

fn check_plan_matches_registries_with_memory(
    prepared: &PreparedQuery,
    options: &QueryOptions<'_, '_>,
    parameters: &[&str],
    memory: &mut purrdf_lex::allocation::Memory<'_, crate::workspace::LexicalFrame>,
) -> Result<(), EvaluationFailure> {
    let before = memory.admitted_bytes();
    let planned = crate::property_fn_plan::recheck_query_with_memory(
        &prepared.query,
        options.property_functions(),
        options.aggregates(),
        parameters,
        memory,
    )?;
    let equal = match &planned {
        Some(query) => query
            .eq_with_memory(&prepared.query, memory)
            .map_err(|error| {
                EvaluationFailure::Evaluation(
                    memory
                        .admission_mut()
                        .storage_error(error, "prepared algebra comparison"),
                )
            })?,
        None => true,
    };
    if !equal {
        return Err(EvaluationFailure::native_diagnostic(
            "native-sparql-algebra",
            &"prepared algebra requires feasibility replanning; prepare the changed algebra before execution",
            memory.admission_mut().workspace(),
        ));
    }
    let temporary = memory
        .admitted_bytes()
        .checked_sub(before)
        .ok_or(crate::EvalError::WorkspaceBoundOverflow)?;
    drop(planned);
    memory.release_bytes(temporary).map_err(|error| {
        EvaluationFailure::Evaluation(
            memory
                .admission_mut()
                .storage_error(error, "prepared recheck temporaries"),
        )
    })?;
    // These are live declaration reads, not a cached environment identity.
    check_prepared_registries_with_memory(prepared, options, memory)
}

fn check_prepared_registries_with_memory(
    prepared: &PreparedQuery,
    options: &QueryOptions<'_, '_>,
    memory: &mut purrdf_lex::allocation::Memory<'_, crate::workspace::LexicalFrame>,
) -> Result<(), EvaluationFailure> {
    options
        .functions
        .declarations()
        .validate_standard(memory.admission_mut().workspace())?;
    if prepared.geo != options.geo.query_identity() {
        return Err(EvaluationFailure::native_diagnostic(
            "native-sparql-geo-profile-mismatch",
            &"prepared geographic laws, carrier bindings or execution policy differ",
            memory.admission_mut().workspace(),
        ));
    }
    let supplied = crate::property_fn_plan::registry_fingerprint_with_memory(
        options.property_functions(),
        memory,
    )?;
    if supplied != prepared.relations {
        return Err(EvaluationFailure::native_diagnostic(
            "native-sparql-property-function",
            &"this plan was prepared against a different property-function registry than the one supplied for its evaluation; prepare it under the SAME QueryOptions, because the registry is what decides which predicates are calls",
            memory.admission_mut().workspace(),
        ));
    }
    let supplied_aggregates =
        crate::agg_fn::registry_fingerprint_with_memory(options.aggregates(), memory)?;
    if supplied_aggregates != prepared.aggregates {
        return Err(EvaluationFailure::native_diagnostic(
            "native-sparql-aggregate-function",
            &"this plan was prepared against a different custom-aggregate registry than the one supplied for its evaluation; prepare it under the SAME QueryOptions, because the registry is what a Custom aggregate IRI resolves against",
            memory.admission_mut().workspace(),
        ));
    }
    Ok(())
}

#[cfg(test)]
fn admit_structure(query: &Query) -> Result<(), RdfDiagnostic> {
    admit_structure_with::<true>(query)
}

fn admit_structure_with<const CONTEXTUAL: bool>(query: &Query) -> Result<(), RdfDiagnostic> {
    crate::stack::height::admit_query(query).map_err(|error| {
        let code = eval_diagnostic_code(&error, "native-sparql-algebra").to_owned();
        let message = error.to_string();
        RdfDiagnostic::from_native_error(code, message, error).unwrap_or_else(RdfDiagnostic::from)
    })?;
    (if CONTEXTUAL {
        query.validate()
    } else {
        query.validate_ordinary()
    })
    .map_err(|error| RdfDiagnostic::from_native_cause("native-sparql-algebra", error))
}

/// The **options-dependent** half of [`check_plan_matches_relations`]: the plan must
/// agree with the registries supplied for this evaluation.
///
/// This is the half a prepared execution must still run per call, because `options`
/// is supplied by the run rather than by the preparation — see
/// [`NativeSparqlEngine::execute`], which runs it once at PREPARATION and then only
/// confirms per run that the registries have not changed — see
/// [`check_prepared_registries_unchanged`].
///
/// # Errors
///
/// As [`check_plan_matches_relations`], for the registry half.
#[cfg(test)]
fn check_plan_matches_registries(
    prepared: &PreparedQuery,
    options: &QueryOptions<'_, '_>,
    parameters: &crate::DetHashSet<Variable>,
) -> Result<(), RdfDiagnostic> {
    let names: Vec<&str> = parameters.iter().map(Variable::as_str).collect();
    let workspace = crate::WorkspaceCapability::resident();
    let mut frame = crate::workspace::LexicalFrame::new(&workspace);
    let mut memory = purrdf_lex::allocation::Memory::new(&mut frame);
    check_plan_matches_registries_with_memory(prepared, options, &names, &mut memory)
        .map_err(EvaluationFailure::into_diagnostic)
}

/// A governed visitor result retaining its original registry identity buffers.
/// Native callers borrow the outcome; only legacy egress transfers caller storage.
pub struct AdmittedInternedGoverned<R> {
    outcome: InternedGoverned<R>,
    identity: crate::workspace::LexicalFrame,
}
purrdf_hash::debug_non_exhaustive!([R: std::fmt::Debug] AdmittedInternedGoverned<R> { outcome });
impl<R> AdmittedInternedGoverned<R> {
    /// Supplied coordinates captured from this execution's admitted context,
    /// before substitution, evaluation or the visitor. Clone this receipt before
    /// consuming the outcome to retain its original timestamp owner separately.
    pub const fn coordinates(&self) -> &QueryCoordinates {
        self.outcome.coordinates()
    }
    /// Inspect the receipt while its original identity admission remains live.
    pub const fn outcome(&self) -> &InternedGoverned<R> {
        &self.outcome
    }
    /// Consume the visitor's own value while borrowing the governed receipt.
    /// Identity buffers remain admitted until the selected callback returns.
    pub fn consume<T>(
        self,
        complete: impl FnOnce(R, &purrdf_core::GovernorEvidence, &RelationIdentity) -> T,
        exhausted: impl FnOnce(&BudgetExhausted) -> T,
    ) -> T {
        let Self { outcome, identity } = self;
        let result = match outcome {
            InternedGoverned::Complete {
                value,
                evidence,
                relations,
                coordinates,
            } => {
                let result = complete(value, &evidence, &relations);
                drop(coordinates);
                result
            }
            InternedGoverned::BudgetExhausted(value) => exhausted(&value),
        };
        drop(identity);
        result
    }
    fn into_caller(self) -> InternedGoverned<R> {
        // The actual outcome retains the original coordinate owner.
        self.outcome
    }
}

/// A private governed outcome keeps original registry buffers admitted until
/// the fallible publication boundary destroys them. Legacy owned APIs transfer
/// their already-built payload to caller storage explicitly.
struct AdmittedGovernedOutcome {
    outcome: GovernedOutcome,
    _identity: crate::workspace::LexicalFrame,
}

impl AdmittedGovernedOutcome {
    fn into_caller(self) -> GovernedOutcome {
        self.outcome
    }
}

struct AdmittedRelationIdentity {
    value: RelationIdentity,
    frame: crate::workspace::LexicalFrame,
}

/// The [`RelationIdentity`] a governed outcome carries: `prepared`'s already-computed
/// registry fingerprint — validated by the preparation and registry admission
/// checks before this runs, so it is safe to
/// reuse rather than re-derive — paired with the registered IRIs the fingerprint was
/// taken over, sorted.
///
/// Called once per governed execution rather than per outcome arm, so the refusal path
/// (`NativeSparqlEngine::admit_refusal`), the complete path, and the truncated path all carry
/// the SAME identity for the SAME execution — there is exactly one place this is computed
/// and every [`GovernedOutcome`] arm reads from it.
///
/// # Errors
///
/// The host's execution diagnostic if a registered relation's declaration
/// methods panic, or the original admission failure while retaining the identity.
fn relation_identity(
    prepared: &PreparedQuery,
    relations: &crate::property_fn::PropertyFunctionRegistry<'_>,
    workspace: &crate::WorkspaceCapability,
) -> Result<AdmittedRelationIdentity, EvaluationFailure> {
    let mut frame = crate::workspace::LexicalFrame::new(workspace);
    let mut memory = purrdf_lex::allocation::Memory::new(&mut frame);
    // Read the same live declarations as the original producer. Each
    // descriptor retains its original admission while its IRI is copied.
    let described = relations.describe_admitted(workspace)?;
    let mut iris = Vec::new();
    memory
        .reserve(&mut iris, described.len())
        .map_err(|error| {
            EvaluationFailure::Evaluation(
                memory
                    .admission_mut()
                    .storage_error(error, "governed registry IRI array"),
            )
        })?;
    for descriptor in described.iter() {
        let iri = memory.string(&descriptor.iri).map_err(|error| {
            EvaluationFailure::Evaluation(
                memory
                    .admission_mut()
                    .storage_error(error, "governed registry IRI"),
            )
        })?;
        memory.push(&mut iris, iri).map_err(|error| {
            EvaluationFailure::Evaluation(
                memory
                    .admission_mut()
                    .storage_error(error, "governed registry IRI array"),
            )
        })?;
    }
    drop(described);
    let fingerprint = memory.string(&prepared.relations).map_err(|error| {
        EvaluationFailure::Evaluation(
            memory
                .admission_mut()
                .storage_error(error, "governed registry fingerprint"),
        )
    })?;
    Ok(AdmittedRelationIdentity {
        value: RelationIdentity {
            fingerprint,
            iris,
            witness: crate::witness::RelationWitness::default(),
        },
        frame,
    })
}

/// Apply the [`QueryOptions`] pieces to a freshly built evaluation context: the
/// SHACL-AF function registry ([`EvalCtx::with_user_functions`]), the
/// property-function registry ([`EvalCtx::with_property_functions`]), the
/// custom-aggregate registry ([`EvalCtx::with_aggregates`]), the `SERVICE` source
/// ([`EvalCtx::with_remote`]), and the deterministic blank-mint prefix
/// ([`EvalCtx::with_bnode_mint_prefix`]) — the three registries unconditionally (each
/// is always a valid registry reference now, `EMPTY` standing in for "none" rather
/// than an `Option` this function would need to branch on).
///
/// The ONE application seam — every options-carrying entry, governed and ungoverned,
/// routes through here, so a future [`QueryOptions`] field is wired once instead of
/// at each call site. [`QueryOptions::prebinding`] is deliberately not applied here:
/// it selects an *evaluator entry point* rather than a context field, so it is read
/// at the two evaluation sites instead. [`QueryOptions::load`] is not a context field
/// either — `LOAD` is an UPDATE operation, not a pattern — so the two UPDATE seams read
/// it where they hand `eval_update` its resolver.
///
/// # Errors
///
/// Returns [`RdfDiagnostic`] when `options.bnode_mint_prefix` is not a legal
/// `BLANK_NODE_LABEL` prefix.
/// Whether an evaluation entry holds every fork site on its sequential implementation.
///
/// The fallible lazy-view entries evaluate sequentially: the view's page request order
/// and exact budget boundary are observable evidence, so no fork of that evaluation may
/// race requests. The decision is written into the evaluation context
/// (`EvalOptions::force_sequential`), never into per-thread state, so an evaluation
/// suspended on a thread and another run on it in the meantime never read each other's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Sequencing {
    /// Fork sites decide by size, as every infallible entry does.
    Free,
    /// Every fork site runs its sequential implementation.
    Sequential,
}

impl Sequencing {
    /// Select the read type's sequencing policy for typed ingress and raw fork
    /// sites, preserving resident parallel capability without a per-term branch.
    pub(crate) fn for_view<D: DatasetView>() -> Self {
        if std::any::TypeId::of::<D::ReadError>()
            == std::any::TypeId::of::<std::convert::Infallible>()
        {
            Self::Free
        } else {
            Self::Sequential
        }
    }
}

pub(crate) fn apply_query_options<'d, D: DatasetView + Sync>(
    mut ctx: EvalCtx<'d, D>,
    options: &QueryOptions<'d, 'd>,
) -> Result<EvalCtx<'d, D>, EvaluationFailure> {
    ctx.max_udf_depth = options.max_udf_depth;
    ctx.candidate_scope = options.candidate_scope;
    ctx.xpath_regex = options.xpath_regex.or(ctx.xpath_regex);
    ctx = ctx
        .with_user_functions(options.functions)
        .with_user_function_admission(options.user_function_admission)
        .with_property_functions(options.property_functions())
        .with_shapes(options.env.shapes())
        .with_aggregates(options.aggregates())
        .with_call_depth(options.call_depth)
        .with_division_policy(options.division)
        .with_geo_profile(options.geo)
        .with_disjoint_language_strings(options.disjoint_language_strings);
    if let Some(graph) = options.focus_graph {
        ctx = ctx.with_focus_graph(graph);
    }
    if let Some(source) = options.remote {
        ctx = ctx.with_remote(source);
    }
    if let Some(prefix) = options.bnode_mint_prefix {
        let workspace = ctx.growth.clone();
        ctx = ctx.with_bnode_mint_prefix(prefix).map_err(|error| {
            if !matches!(&error, crate::EvalError::NativeDiagnostic(value) if value.kind() == crate::error::NativeDiagnosticKind::Config) { error.into() } else {
                EvaluationFailure::native_diagnostic("native-sparql-bnode-mint-prefix", &error, &workspace)
            }
        })?;
    }
    Ok(ctx)
}

impl SparqlEngine for NativeSparqlEngine {
    type Dataset = Arc<RdfDataset>;

    fn query(
        &self,
        dataset: &Self::Dataset,
        request: SparqlRequest<'_>,
    ) -> Result<SparqlResult, RdfDiagnostic> {
        let prepared = self.prepare_query(request.query, request.base_iri)?;
        self.query_prepared(
            dataset,
            &prepared,
            request.substitutions,
            &QueryOptions::EMPTY,
        )
    }

    fn update(
        &self,
        dataset: &mut Self::Dataset,
        request: SparqlRequest<'_>,
    ) -> Result<(), RdfDiagnostic> {
        // The trait seam configures nothing: a caller who wants a property-function
        // registry (or any other `QueryOptions` piece) reachable from an UPDATE's
        // `WHERE` names it at `NativeSparqlEngine::update_with_options`.
        self.update_with_options(dataset, request, &QueryOptions::EMPTY)
    }
}

/// Lend an evaluation [`Outcome`] as an [`InternedOutcome`], without leaving the
/// interned id space.
///
/// The counterpart of [`materialize`], and the reason the interned egress is
/// additive rather than a second implementation: both take the very same
/// [`Outcome`] the evaluator produced, so the two doors cannot answer differently
/// about what a query returned — only about who owns it.
///
/// That covers the auxiliary graph of constructed list cells too, which is the one
/// part of a solution result that does not live in the [`Outcome`] but in the
/// context beside it. [`materialize`] attaches it here, eagerly, because the owned
/// result outlives the context and has no later chance to ask. A visitor is still
/// inside the evaluation, so the borrowed door reaches the identical graph through
/// [`InternedSolutions::constructed_dataset`] instead — on demand, because a query
/// that constructs nothing (every query SHACL runs) would otherwise be charged
/// here, per result, for an empty dataset no visitor reads.
///
/// Who that accessor is FOR, stated plainly so its call graph is not mistaken for
/// an oversight: nothing in this workspace calls it outside tests. The interned
/// door's only in-tree consumer is the SHACL egress, which runs on an engine with
/// no extension-function namespaces registered, so the list constructors that
/// build the auxiliary graph are unreachable from it — it never constructs, and
/// so never needs to ask. The accessor closes a gap on the PUBLIC door for
/// out-of-tree callers who do register those functions, and the agreement between
/// the two doors is proved by test rather than exercised by a shipped path.
fn borrow_outcome<'a, 'd, D: DatasetView + Sync>(
    outcome: &'a Outcome<D::Id>,
    ctx: &'a EvalCtx<'d, D>,
) -> InternedOutcome<'a, 'd, D> {
    match outcome {
        Outcome::Solutions(seq) => InternedOutcome::Solutions(InternedSolutions::new(seq, ctx)),
        Outcome::Graph(graph) => {
            InternedOutcome::Graph(crate::interned::InternedGraph::new(graph, &ctx.growth))
        }
        Outcome::Boolean(value) => InternedOutcome::Boolean(*value),
    }
}

/// Materialize an evaluation [`Outcome`] into the dataset-independent
/// `SparqlResult` egress model (the interned-id space ends here: every solution
/// cell becomes an owned [`TermValue`](purrdf_core::TermValue)).
fn materialize<D: DatasetView + Sync>(
    outcome: &Outcome<D::Id>,
    ctx: &EvalCtx<'_, D>,
) -> Result<SparqlResult, EvaluationFailure> {
    Ok(match outcome {
        Outcome::Solutions(seq) => {
            let (variables, rows) = crate::eval::materialize_solutions(seq, ctx)?;
            let aux = ctx.constructed_dataset(&rows)?;
            SparqlResult::Solutions {
                variables,
                rows,
                aux,
            }
        }
        Outcome::Graph(graph) => SparqlResult::Graph(graph.clone()),
        Outcome::Boolean(value) => SparqlResult::Boolean(*value),
    })
}

/// Produce the empty lower bound under the execution's original account.
fn empty_result_for(
    query: &Query,
    workspace: &crate::WorkspaceCapability,
) -> Result<SparqlResult, crate::EvalError> {
    Ok(match query {
        Query::Select { .. } => SparqlResult::Solutions {
            variables: Vec::new(),
            rows: Vec::new(),
            aux: crate::eval::freeze_constructed(&[], &[], workspace)?,
        },
        Query::Ask { .. } => SparqlResult::Boolean(false),
        Query::Construct { .. } | Query::Describe { .. } => {
            SparqlResult::Graph(crate::eval::freeze_constructed(&[], &[], workspace)?)
        }
    })
}

/// Restate a certified lower bound without forging a settled `ASK false` answer.
///
/// Row and graph results have a useful empty lower bound. A boolean result does not expose
/// the witness rows that make that interpretation possible: `false` is the complete
/// negative answer in [`SparqlResult`], so emitting it under [`PartialAnswers::Certain`]
/// would let a stopped search deny an answer it had not reached. `ASK true` remains a
/// certain lower bound because one reached witness settles the boolean positively.
fn certain_partial(result: SparqlResult, positional_prefix: bool) -> PartialAnswers {
    if matches!(result, SparqlResult::Boolean(false)) {
        PartialAnswers::Unknown(NonMonotoneBarrier::named("ask-unsettled"))
    } else {
        PartialAnswers::Certain(PartialSparqlResult::new(result, positional_prefix))
    }
}

/// Materialize a trip-aware [`EvaluatedOutcome`] into the public [`GovernedOutcome`].
///
/// This is the boundary the whole governed surface is built around. Two things happen here
/// and nowhere else:
///
/// 1. **The rows are materialized while `ctx` is still alive.** A partial row may bind a
///    term minted into this execution's scratch arena, which dies with the context, so the
///    partial answers are turned into owned [`TermValue`]s here through the very same
///    [`materialize`] a complete result goes through. Nothing dataset-dependent crosses.
/// 2. **The certificate is restated in the egress vocabulary.** The evaluator's internal
///    three-way classification maps one-for-one onto [`PartialAnswers`], so the public
///    claim is the analysis's claim rather than a second, hand-maintained reading of it.
/// 3. **The relation witness is moved off the context onto the receipt.** It is per-run
///    evidence accumulated during evaluation and it dies with `ctx`, exactly as the rows
///    do, so it crosses here or not at all. Moved rather than cloned: there is one
///    witness for one execution and two copies of it could only ever disagree.
///
/// No governed entry point is added for it, and that is the point: a witness is evidence
/// ABOUT an outcome, not an outcome. The governed receipt is already where per-run
/// evidence rides — [`GovernorEvidence`] is the precedent — so a caller reads it from
/// the place it already looks for what this execution did.
fn materialize_governed<D: DatasetView + Sync>(
    evaluated: EvaluatedOutcome<D::Id>,
    ctx: &mut EvalCtx<'_, D>,
    state: &GovernorState,
    relations: &mut RelationIdentity,
    coordinates: QueryCoordinates,
) -> Result<GovernedOutcome, EvaluationFailure> {
    Ok(
        match resolve_governed(evaluated, ctx, state, relations, coordinates)? {
            GovernedResolution::Complete {
                outcome,
                evidence,
                relations,
                coordinates,
            } => {
                let result = match materialize(&outcome, ctx) {
                    Ok(result) => result,
                    Err(EvaluationFailure::Evaluation(crate::EvalError::WorkspaceStopped)) => {
                        let Some(tripped) = state.record_live_denial() else {
                            return Err(crate::EvalError::WorkspaceStopped.into());
                        };
                        return Ok(GovernedOutcome::BudgetExhausted(live_select_budget(
                            state,
                            tripped,
                            coordinates,
                            relations,
                        )));
                    }
                    Err(error) => return Err(error),
                };
                let evidence = if state.is_engaged_in(purrdf_core::ResourceDimension::LiveBytes) {
                    state.evidence()
                } else {
                    evidence
                };
                GovernedOutcome::Complete {
                    result,
                    evidence,
                    relations,
                    coordinates,
                }
            }
            GovernedResolution::Exhausted(exhausted) => GovernedOutcome::BudgetExhausted(exhausted),
        },
    )
}

/// [`materialize_governed`], stopped one step short of the egress model.
///
/// The verdict — completed under budget, or stopped — is decided here, and the
/// exhausted arm is resolved all the way (its certified partials ARE materialized,
/// because a trip is a cold terminal path whose actionable half is those rows).
/// What the complete arm hands back is the still-interned [`Outcome`], so the two
/// egresses that follow — [`materialize_governed`]'s owned [`SparqlResult`] and
/// [`NativeSparqlEngine::query_governed_interned_in_operation`]'s borrowed visit —
/// share one reading of the evidence rather than each making their own.
///
/// One reading matters: `state` is shared across an operation's workers, so two
/// `state.evidence()` calls can legitimately disagree, and a verdict derived from
/// one and reported with the other would be self-contradictory.
///
/// The relation witness is taken out of the context here, for the same reason: it
/// is the record of what every relation this execution invoked attested, both
/// egresses report it on the same `relations` slot, and a second place that read it
/// would be a second chance to hand one of them an empty ledger for a run that
/// invoked relations.
enum GovernedResolution<I: purrdf_core::ViewTermId> {
    /// The execution completed and no governor had tripped when it did.
    Complete {
        /// The evaluator's own result, not yet crossed into the egress model.
        outcome: Outcome<I>,
        /// This execution's resource receipt, read exactly once.
        evidence: purrdf_core::GovernorEvidence,
        /// The registry identity the plan was admitted under, carrying the witness
        /// this execution's relations wrote.
        relations: RelationIdentity,
        coordinates: QueryCoordinates,
    },
    /// A governor stopped the execution; the partial answers are already resolved.
    Exhausted(BudgetExhausted),
}

/// Decide a governed execution's verdict, materializing only a trip's partials, and
/// move the context's relation witness onto the receipt.
fn resolve_governed<D: DatasetView + Sync>(
    evaluated: EvaluatedOutcome<D::Id>,
    ctx: &mut EvalCtx<'_, D>,
    state: &GovernorState,
    relations: &mut RelationIdentity,
    coordinates: QueryCoordinates,
) -> Result<GovernedResolution<D::Id>, EvaluationFailure> {
    resolve_governed_with_prefix(
        evaluated,
        ctx,
        state,
        relations,
        coordinates,
        |_, _, _, _| Ok(None::<()>),
    )
    .map(|(resolution, _)| resolution)
}

/// Settle the public bound before borrowing evidence from an eligible trip.
/// Ordinary governed entries use a no-op hook, with no extra row ownership.
fn resolve_governed_with_prefix<D: DatasetView + Sync, R>(
    evaluated: EvaluatedOutcome<D::Id>,
    ctx: &mut EvalCtx<'_, D>,
    state: &GovernorState,
    relations: &mut RelationIdentity,
    coordinates: QueryCoordinates,
    prefix: impl FnOnce(
        purrdf_core::TrippedGovernor,
        &Outcome<D::Id>,
        Option<&crate::governor::lift::Truncation<D::Id>>,
        &EvalCtx<'_, D>,
    ) -> Result<Option<R>, EvaluationFailure>,
) -> Result<(GovernedResolution<D::Id>, Option<R>), EvaluationFailure> {
    relations.witness = core::mem::take(&mut ctx.witness);
    let ctx = &*ctx;
    let (outcome, certificate, tripped, evidence, partial) = match evaluated {
        EvaluatedOutcome::Complete(outcome) => {
            let evidence = state.evidence();
            let Some(tripped) = evidence.tripped else {
                return Ok((
                    GovernedResolution::Complete {
                        outcome,
                        evidence,
                        relations: core::mem::take(relations),
                        coordinates,
                    },
                    None,
                ));
            };
            let partial = certain_partial(materialize(&outcome, ctx)?, true);
            (outcome, None, tripped, evidence, partial)
        }
        EvaluatedOutcome::Truncated {
            outcome,
            certificate,
        } => {
            let partial = match certificate.bound() {
                // No bound survived, so no row may cross and there is nothing to
                // materialize: the actionable half is the operator that withheld them. A
                // collapsed bound is only ever reached through the ascent that records
                // that operator at the same moment it collapses the class, so the two are
                // one fact and cannot disagree.
                SpineClass::Unknown => PartialAnswers::Unknown(
                    certificate
                        .barrier()
                        .expect("a collapsed bound names the operator that collapsed it"),
                ),
                bound => {
                    let result = materialize(&outcome, ctx)?;
                    if bound == SpineClass::Certain {
                        certain_partial(result, certificate.is_positional_prefix())
                    } else {
                        PartialAnswers::AtMost(PartialSparqlResult::new(
                            result,
                            certificate.is_positional_prefix(),
                        ))
                    }
                }
            };
            let tripped = certificate.tripped();
            (
                outcome,
                Some(certificate),
                tripped,
                state.evidence(),
                partial,
            )
        }
    };
    let value = if matches!(tripped, purrdf_core::TrippedGovernor::Budget { .. })
        && matches!(partial, PartialAnswers::Certain(_))
    {
        prefix(tripped, &outcome, certificate.as_ref(), ctx)?
    } else {
        None
    };
    Ok((
        GovernedResolution::Exhausted(BudgetExhausted {
            coordinates,
            tripped,
            evidence,
            relations: core::mem::take(relations),
            partial,
        }),
        value,
    ))
}

impl purrdf_hash::error::StructuredError for EvaluationFailure {
    purrdf_hash::error_visit! {
        Diagnostic(cause) => "evaluation-failure-diagnostic" { "cause" => Cause(cause) },
        RetainedDiagnostic(cause) => "evaluation-failure-retained-diagnostic" { "cause" => Cause(cause) },
        Evaluation(cause) => "evaluation-failure-evaluation" { "cause" => Cause(cause) },
    }
}

#[cfg(test)]
// The compatibility tests still name both `ShaclPrebinding` values.
#[allow(deprecated)]
mod tests {
    #[test]
    fn only_explain_survey_retains_statistical_evidence() {
        let mut builder = RdfDatasetBuilder::new();
        let [subject, predicate, object] = ["s", "p", "o"].map(|name| {
            builder
                .intern_iri(&format!("http://example.org/{name}"))
                .unwrap()
        });
        builder.push_quad(subject, predicate, object, None).unwrap();
        let dataset = builder.freeze().unwrap();
        let engine = NativeSparqlEngine::new();
        let prepared = engine
            .prepare_query("SELECT ?s WHERE { ?s <http://example.org/p> ?o }", None)
            .unwrap();
        let workspace = crate::workspace::QueryWorkspace::resident();
        let admission = engine
            .survey_plan_admitted(
                dataset.as_ref(),
                &prepared.query,
                PlanSurveyContext::new(&QueryOptions::EMPTY, false, false),
                crate::bgp::Estimates::Exact,
                PlanSurveyMode::Admission,
                &workspace,
            )
            .unwrap();
        let explanation = engine
            .survey_plan_admitted(
                dataset.as_ref(),
                &prepared.query,
                PlanSurveyContext::new(&QueryOptions::EMPTY, false, false),
                crate::bgp::Estimates::Exact,
                PlanSurveyMode::Explain,
                &workspace,
            )
            .unwrap();
        assert!(admission.statistics.is_empty());
        assert!(!explanation.statistics.is_empty());
        assert_eq!(admission.peak_cells(), explanation.peak_cells());
    }

    #[test]
    fn public_cursor_refuses_contextual_application_and_accepts_ordinary_call() {
        use crate::property_fn::{MemoryRelation, PropertyFunctionRegistry};
        use std::sync::Arc;
        let iri = "http://example.org/relation";
        let mut registry = PropertyFunctionRegistry::new();
        registry.register(
            iri,
            Arc::new(
                MemoryRelation::new(
                    1,
                    1,
                    vec![vec![
                        purrdf_core::TermValue::iri("http://example.org/a"),
                        purrdf_core::TermValue::iri("http://example.org/b"),
                    ]],
                )
                .unwrap(),
            ),
        );
        let env = crate::extension_env::ExtensionEnv::over_relations(registry).unwrap();
        let options = QueryOptions::EMPTY.with_env(&env);
        let engine = NativeSparqlEngine::new();
        let query = format!("SELECT ?s ?o WHERE {{ ?s <{iri}> ?o }}");
        let ordinary = engine
            .prepare_query_with_options(&query, None, &options)
            .unwrap();
        assert!(engine.open_call_cursor(&ordinary, &options).is_ok());
        for query in [
            query,
            format!("SELECT ?s ?o WHERE {{ OPTIONAL {{ ?s <{iri}> ?o }} }}"),
        ] {
            let contextual = engine
                .prepare_rdflib_query(&query, None, &[], &options)
                .unwrap();
            let Err(error) = engine.open_call_cursor(&contextual.prepared, &options) else {
                panic!("contextual cursor is refused")
            };
            assert!(error.message.contains("contextual application"), "{error}");
        }
    }
    use super::*;
    use purrdf_core::{BlankScope, RdfDatasetBuilder, RdfLiteral, TermValue};
    use purrdf_sparql_algebra::Child;
    use purrdf_sparql_algebra::GraphPattern;

    /// A plan-cache key's bytes, written out by hand: the base-IRI presence
    /// byte follows the resident/native ownership byte, every text field has
    /// its length in eight little-endian bytes then
    /// its UTF-8, each option list and the parameter list as their counts in
    /// eight little-endian bytes then their members framed the same way, and
    /// the exempt list likewise. Two keys can only compare equal when every field
    /// does, whatever separators a caller's configuration holds.
    #[test]
    fn a_plan_cache_key_is_every_field_length_framed() {
        fn framed(out: &mut Vec<u8>, text: &str) {
            out.extend_from_slice(&(text.len() as u64).to_le_bytes());
            out.extend_from_slice(text.as_bytes());
        }
        let options = ParserOptions {
            extension_fn_namespaces: vec!["http://example.org/fn#".to_owned()],
            property_fn_namespaces: Vec::new(),
            property_fn_iris: vec!["http://example.org/p".to_owned(), "\u{0}".to_owned()],
        };
        let parameters = ["?a", "?b"];
        let mut key = PlanKeyScratch::default();
        PlanCacheKey {
            geo: purrdf_geo_kernel::binding::STANDARD_PROFILE.query_identity(),
            query: "SELECT * WHERE { ?s ?p ?o }",
            base_iri: Some("http://example.org/base/"),
            options: &options,
            relations: "relations",
            aggregates: "",
            parameters: &parameters,
            exempt: &["?c"],
        }
        .write_into(&mut key, &crate::WorkspaceCapability::resident())
        .expect("resident key framing");

        let mut expected = vec![0, 1];
        framed(&mut expected, "http://example.org/base/");
        for list in [
            &options.extension_fn_namespaces,
            &options.property_fn_namespaces,
            &options.property_fn_iris,
        ] {
            expected.extend_from_slice(&(list.len() as u64).to_le_bytes());
            for member in list {
                framed(&mut expected, member);
            }
        }
        expected.extend_from_slice(&2u64.to_le_bytes());
        framed(&mut expected, "?a");
        framed(&mut expected, "?b");
        expected.extend_from_slice(&1u64.to_le_bytes());
        framed(&mut expected, "?c");
        for field in ["relations", "", "SELECT * WHERE { ?s ?p ?o }"] {
            framed(&mut expected, field);
        }
        purrdf_geo_kernel::binding::STANDARD_PROFILE
            .query_identity()
            .append_to(&mut expected);
        assert_eq!(key.bytes, expected);
    }

    /// Regression: `=` is RDFterm-equality, so `?a != ?b` over two *distinct IRIs*
    /// must be `true` (the row survives), NOT a type error. Routing `=` through the
    /// ordering comparator made every distinct-IRI `!=` evaluate to an error and drop
    /// the row, so this triangle+FILTER query (the LOGIC `non-entailment-counterpart`
    /// verify) wrongly returned 0 rows. See `expr::equal`.
    #[test]
    fn neq_on_distinct_iris_is_true_not_error() {
        // A→B→C plus the forbidden transitive A→C, all purrdf:counterpartOf.
        let mut b = RdfDatasetBuilder::new();
        let cp = b.intern_iri("http://ex/cp").unwrap();
        let a = b.intern_iri("http://ex/a").unwrap();
        let bn = b.intern_iri("http://ex/b").unwrap();
        let c = b.intern_iri("http://ex/c").unwrap();
        b.push_quad(a, cp, bn, None).unwrap();
        b.push_quad(bn, cp, c, None).unwrap();
        b.push_quad(a, cp, c, None).unwrap();
        let ds = b.freeze().expect("freeze");
        let q = "PREFIX ex: <http://ex/>\n\
                 SELECT ?a ?b ?c WHERE {\n\
                   ?a ex:cp ?b . ?b ex:cp ?c . ?a ex:cp ?c .\n\
                   FILTER(?a != ?b && ?b != ?c && ?a != ?c)\n\
                 } ORDER BY ?a ?b ?c";
        match run_on(&ds, q) {
            SparqlResult::Solutions { rows, .. } => {
                // The forbidden transitive triangle (a,b,c) is the one violating row.
                assert_eq!(rows.len(), 1, "expected exactly the A,B,C row: {rows:?}");
            }
            other => panic!("expected solutions, got {other:?}"),
        }
        // Direct check: `!=` on two distinct IRIs is TRUE, not an error → the row survives.
        match run_on(
            &ds,
            "PREFIX ex: <http://ex/>\n\
             SELECT ?a ?b WHERE { ?a ex:cp ?b . FILTER(?a != ?b) }",
        ) {
            SparqlResult::Solutions { rows, .. } => {
                assert_eq!(
                    rows.len(),
                    3,
                    "all three distinct-IRI edges survive `!=`: {rows:?}"
                );
            }
            other => panic!("expected solutions, got {other:?}"),
        }
    }

    fn social() -> Arc<RdfDataset> {
        // :a :knows :b ; :a :name "Ann" .
        let mut b = RdfDatasetBuilder::new();
        let knows = b.intern_iri("http://ex/knows").unwrap();
        let name = b.intern_iri("http://ex/name").unwrap();
        let a = b.intern_iri("http://ex/a").unwrap();
        let bb = b.intern_iri("http://ex/b").unwrap();
        let ann = b.intern_literal(RdfLiteral::simple("Ann")).unwrap();
        b.push_quad(a, knows, bb, None).unwrap();
        b.push_quad(a, name, ann, None).unwrap();
        b.freeze().expect("freeze")
    }

    fn run(query: &str) -> SparqlResult {
        let ds = social();
        let engine = NativeSparqlEngine::new();
        engine
            .query(
                &ds,
                SparqlRequest {
                    query,
                    base_iri: None,
                    substitutions: &[],
                },
            )
            .expect("query")
    }

    // ── substitution / pre-binding ─────────────────────────────────────────

    /// A dataset for substitution tests:
    ///   :a   :p  :x    (IRI subject)
    ///   :b   :p  :y
    ///   _:bn :p  :z    (blank-node subject — a SHACL blank focus)
    fn subst_ds() -> Arc<RdfDataset> {
        let mut b = RdfDatasetBuilder::new();
        let p = b.intern_iri("http://ex/p").unwrap();
        let a = b.intern_iri("http://ex/a").unwrap();
        let bb = b.intern_iri("http://ex/b").unwrap();
        let x = b.intern_iri("http://ex/x").unwrap();
        let y = b.intern_iri("http://ex/y").unwrap();
        let z = b.intern_iri("http://ex/z").unwrap();
        let bn = b.intern_blank("bn", BlankScope::DEFAULT).unwrap();
        b.push_quad(a, p, x, None).unwrap();
        b.push_quad(bb, p, y, None).unwrap();
        b.push_quad(bn, p, z, None).unwrap();
        b.freeze().expect("freeze")
    }

    /// Run `query` with `substitutions` and return the sorted first-column debug
    /// strings of the SELECT result.
    fn run_subst(query: &str, substitutions: &[(String, TermValue)]) -> Vec<String> {
        let ds = subst_ds();
        let engine = NativeSparqlEngine::new();
        let result = engine
            .query(
                &ds,
                SparqlRequest {
                    query,
                    base_iri: None,
                    substitutions,
                },
            )
            .expect("query");
        col0(result)
    }

    #[test]
    fn substitute_iri_focus_constrains_the_subject() {
        // `$this :p ?o` with $this := :a must bind ?o to ONLY :x (not :y/:z).
        let got = run_subst(
            "SELECT ?o WHERE { ?this <http://ex/p> ?o }",
            &[("this".to_owned(), TermValue::Iri("http://ex/a".to_owned()))],
        );
        assert_eq!(got.len(), 1, "exactly one row for the :a focus: {got:?}");
        assert!(got[0].contains("http://ex/x"), "?o = :x : {got:?}");
    }

    #[test]
    fn substitute_keeps_the_focus_var_projectable() {
        // `SELECT ?this ?o`: the substituted var must still appear in the result
        // (the seed join is below the projection, not a drop of ?this).
        let ds = subst_ds();
        let engine = NativeSparqlEngine::new();
        let result = engine
            .query(
                &ds,
                SparqlRequest {
                    query: "SELECT ?this ?o WHERE { ?this <http://ex/p> ?o }",
                    base_iri: None,
                    substitutions: &[("this".to_owned(), TermValue::Iri("http://ex/a".to_owned()))],
                },
            )
            .expect("query");
        let SparqlResult::Solutions {
            variables, rows, ..
        } = result
        else {
            panic!("expected solutions");
        };
        assert_eq!(variables, vec!["this".to_owned(), "o".to_owned()]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][0], Some(TermValue::Iri("http://ex/a".to_owned())));
        assert_eq!(rows[0][1], Some(TermValue::Iri("http://ex/x".to_owned())));
    }

    #[test]
    fn substitute_blank_focus_constrains_the_subject() {
        // A blank-node focus (`_:bn`) must pre-bind through the injection-only blank
        // VALUES seed and select ONLY its object (:z).
        let got = run_subst(
            "SELECT ?o WHERE { ?this <http://ex/p> ?o }",
            &[(
                "this".to_owned(),
                TermValue::Blank {
                    label: "bn".to_owned(),
                    scope: BlankScope::DEFAULT,
                },
            )],
        );
        assert_eq!(got.len(), 1, "exactly one row for the blank focus: {got:?}");
        assert!(got[0].contains("http://ex/z"), "?o = :z : {got:?}");
    }

    // ── a pre-bound variable is one value at every depth ──────────────────────
    //
    // Every lane binds through the one pre-binding rewrite (SHACL 1.2 SPARQL
    // Extensions, Appendix A): the variable means the bound term everywhere in the
    // query, an `OPTIONAL`'s and a `MINUS`'s right arm included — exactly as if the
    // term had been written in its place. These two read the answers that law gives,
    // on queries where reading the arm's own data binding would answer differently.

    #[test]
    fn prebinding_reaches_an_optional_right_arm() {
        // `?s :p ?o OPTIONAL { ?s :p ?this }` with $this := :x is
        // `?s :p ?o OPTIONAL { ?s :p :x }`: `a` matches the arm, `b` and `bn` do not and
        // are kept null-padded — three rows. Reading `?this` from the arm's data and
        // joining the binding afterwards would keep only `a`.
        let got = run_subst(
            "SELECT ?s WHERE { ?s <http://ex/p> ?o OPTIONAL { ?s <http://ex/p> ?this } }",
            &[("this".to_owned(), TermValue::Iri("http://ex/x".to_owned()))],
        );
        assert_eq!(
            got.len(),
            3,
            "every left row survives the OPTIONAL: {got:?}"
        );
    }

    #[test]
    fn prebinding_reaches_a_minus_right_arm() {
        // `?s :p ?o MINUS { ?s :p ?this }` with $this := :x is
        // `?s :p ?o MINUS { ?s :p :x }`: only `a` has a compatible right row, so `b` and
        // `bn` survive. Reading `?this` from the arm's data would remove every row.
        let got = run_subst(
            "SELECT ?s WHERE { ?s <http://ex/p> ?o MINUS { ?s <http://ex/p> ?this } }",
            &[("this".to_owned(), TermValue::Iri("http://ex/x".to_owned()))],
        );
        assert_eq!(got.len(), 2, "MINUS removes only :a: {got:?}");
        assert!(
            got.iter().all(|row| !row.contains("http://ex/a")),
            "the subject whose object is :x is the one removed: {got:?}"
        );
    }

    #[test]
    fn prebinding_pushdown_keeps_the_variable_bound_for_an_inner_filter() {
        // Two UNION arms, each a BGP on ?this guarded by a FILTER that reads ?this.
        //
        // The arms are BELOW the core pattern the seed joins onto, so the seed's
        // binding is not in scope while they are evaluated. Writing the constant into
        // their triple patterns removes ?this from their schema — which is exactly
        // what the pushdown does — so each rewritten leaf carries its own single-row
        // VALUES restoring the column. Without that restore both FILTERs would be
        // comparing an UNBOUND ?this and the answer would be empty rather than the
        // one row the first arm's guard admits.
        let got = run_subst(
            "SELECT ?o WHERE { \
             { ?this <http://ex/p> ?o FILTER(?this = <http://ex/a>) } UNION \
             { ?this <http://ex/p> ?o FILTER(?this = <http://ex/b>) } }",
            &[("this".to_owned(), TermValue::Iri("http://ex/a".to_owned()))],
        );
        assert_eq!(
            got.len(),
            1,
            "the :a arm's guard holds and the :b arm's does not; an EMPTY answer means \
             the inner FILTERs saw ?this unbound, so a rewritten leaf lost its binding \
             instead of restoring it: {got:?}"
        );
        assert!(got[0].contains("http://ex/x"), "?o = :x : {got:?}");
    }

    // ── the repeated-variable fallback ────────────────────────────────────────
    //
    // `apply_probes` carries every pre-binding on ONE seed row, which two
    // bindings of the SAME variable cannot spell: a single `Values` row has one cell
    // per variable. That case keeps the original per-variable path — one
    // `substitute_variable` per pre-binding, each its own single-row `Values` join —
    // and the two tests below are its pair. The first is the shape the combined seed
    // cannot represent; the second is its NEIGHBOUR, a repeat that is satisfiable,
    // and it is here because "the repeated-variable branch works" and "the
    // repeated-variable branch refuses everything" are indistinguishable from the
    // first test alone.

    #[test]
    fn prebinding_repeats_a_variable_incompatibly_and_yields_nothing() {
        // $this pre-bound to :a AND to :b. Two single-row `Values` joins binding one
        // variable to two different terms are incompatible, so the join is empty and
        // so is the answer.
        let got = run_subst(
            "SELECT ?o WHERE { ?this <http://ex/p> ?o }",
            &[
                ("this".to_owned(), TermValue::Iri("http://ex/a".to_owned())),
                ("this".to_owned(), TermValue::Iri("http://ex/b".to_owned())),
            ],
        );
        assert!(
            got.is_empty(),
            "binding one variable to two distinct terms is unsatisfiable; a non-empty \
             answer means one of the two pre-bindings was dropped rather than joined: \
             {got:?}"
        );
    }

    #[test]
    fn prebinding_repeats_a_variable_compatibly_and_still_matches() {
        // The neighbour of the case above: the SAME variable twice, to the SAME term.
        // This still takes the repeated-variable path — `has_repeated_variable` looks
        // at names, not values — and the two seeds are compatible, so the row
        // survives and carries :a's object.
        //
        // :x is the control that makes this test able to fail for its stated reason.
        // The other two subjects' objects are :y and :z, so an answer of :x cannot
        // have come from a dropped pre-binding widening the match.
        let got = run_subst(
            "SELECT ?o WHERE { ?this <http://ex/p> ?o }",
            &[
                ("this".to_owned(), TermValue::Iri("http://ex/a".to_owned())),
                ("this".to_owned(), TermValue::Iri("http://ex/a".to_owned())),
            ],
        );
        assert_eq!(
            got.len(),
            1,
            "a variable repeated to the SAME term is satisfiable, so the repeated-\
             variable path must still answer: {got:?}"
        );
        assert!(
            got[0].contains("http://ex/x"),
            "?o = :x, :a's object — :y or :z would mean the pre-binding stopped \
             narrowing: {got:?}"
        );
    }

    // ── the rewrite's STRUCTURE, asserted directly ────────────────────────────
    //
    // The boundary tests above read the rewrite through its ANSWER, which is the
    // right instrument where the two sides of the boundary disagree about what the
    // answer IS. Two clauses of the envelope do not have that property. A `LATERAL`
    // is an INNER correlated join, so restricting its right arm and filtering above
    // it agree on the bag; and once both the pushdown and the seed have run, the
    // ORDER they ran in is invisible in the result. An answer-shaped test for either
    // would pass whether or not the rule held — which is a test that cannot fail for
    // the reason it states — so both are asserted against the algebra the rewrite
    // actually produces.

    /// Parse `query`, run the pre-binding rewrite over it, and return the rewritten
    /// root pattern.
    fn prebound_pattern(query: &str, substitutions: &[(String, TermValue)]) -> GraphPattern {
        let parsed = SparqlParser::new()
            .parse_query(query)
            .expect("the fixture query must parse");
        let rewritten =
            crate::substitute::apply_shacl_prebinding(parsed, Prebindings::Owned(substitutions))
                .expect("the fixture's pre-bindings must be groundable");
        match rewritten {
            Query::Select { pattern, .. } => pattern,
            other => panic!("the fixture is a SELECT, got {other:?}"),
        }
    }

    /// The first `Lateral` node at or below `pattern`, as `(left, right)`.
    fn find_lateral(pattern: &GraphPattern) -> Option<(&GraphPattern, &GraphPattern)> {
        match pattern {
            GraphPattern::Lateral { left, right } => Some((left, right)),
            GraphPattern::Project { inner, .. }
            | GraphPattern::Distinct { inner }
            | GraphPattern::Reduced { inner } => find_lateral(inner),
            GraphPattern::Filter { inner, .. } | GraphPattern::Graph { inner, .. } => {
                find_lateral(inner)
            }
            GraphPattern::Join { left, right } => {
                find_lateral(left).or_else(|| find_lateral(right))
            }
            GraphPattern::Union { arms } => arms.iter().find_map(find_lateral),
            _ => None,
        }
    }

    #[test]
    fn prebinding_is_pushed_into_a_lateral_right_arm() {
        // `?this :p ?o LATERAL { ?this :p ?v }` with $this := :a.
        //
        // A `LATERAL` is an inner join whose right arm is re-evaluated once per left
        // row, so restricting a leaf inside that arm to the pre-bound constant
        // restricts the node exactly as restricting a `Join` operand does — every row
        // it removes binds $this to another term, and the seed would have dropped it
        // (see `crate::substitute::push_probe_constants`). The pushdown therefore
        // writes the constant into the right arm's triple pattern, and restores the
        // column there with a one-row `VALUES`, so the arm's schema is unchanged.
        const QUERY: &str =
            "SELECT ?o WHERE { ?this <http://ex/p> ?o LATERAL { ?this <http://ex/p> ?v } }";
        let subs = [("this".to_owned(), TermValue::Iri("http://ex/a".to_owned()))];

        let rewritten = prebound_pattern(QUERY, &subs);
        let (rewritten_left, rewritten_right) =
            find_lateral(&rewritten).expect("the rewrite must not remove the LATERAL");

        let written = |pattern: &GraphPattern| {
            let GraphPattern::Bgp { patterns } = pattern else {
                return false;
            };
            patterns.iter().all(|triple| {
                matches!(&triple.subject, purrdf_sparql_algebra::TermPattern::NamedNode(node) if node.as_str() == "http://ex/a")
            })
        };
        let GraphPattern::Join { left, right } = rewritten_right else {
            panic!("the right arm is restored with a one-row VALUES: {rewritten_right:?}");
        };
        assert!(
            written(left),
            "the right arm's pattern carries the constant: {left:?}"
        );
        assert!(
            matches!(&**right, GraphPattern::Values { variables, bindings }
                if variables.len() == 1 && variables[0].as_str() == "this" && bindings.len() == 1),
            "the right arm's $this column is restored: {right:?}"
        );
        let GraphPattern::Join {
            left: left_leaf, ..
        } = rewritten_left
        else {
            panic!("the left arm is restored the same way: {rewritten_left:?}");
        };
        assert!(written(left_leaf), "the left arm carries the constant too");
    }

    #[test]
    fn prebinding_pushdown_runs_before_the_seed() {
        // `SELECT ?o WHERE { ?this :p ?o }` with $this := :a lowers to
        // `Project(Bgp)`, and `map_core_pattern` hands the `Bgp` to the rewrite as
        // the core root.
        //
        // Pushdown FIRST, seed second, produces:
        //     Project(Join { left: Values{$this = :a}, right: Bgp(<a> :p ?o) })
        // The right arm is a BARE `Bgp`: `at_core_root` is true for the node the seed
        // is about to wrap, so the leaf needs no restoring `Values` of its own.
        //
        // Seed first, pushdown second, would produce:
        //     Project(Join { left: Values, right: Join { Bgp(<a> :p ?o), Values } })
        // because the pushdown would then meet a `Join` rather than the core root,
        // descend with `at_core_root = false`, and emit the restoring `Values` the
        // peephole exists to suppress. The presence of that second `Values` is the
        // observable difference between the two orderings.
        let pattern = prebound_pattern(
            "SELECT ?o WHERE { ?this <http://ex/p> ?o }",
            &[("this".to_owned(), TermValue::Iri("http://ex/a".to_owned()))],
        );
        let GraphPattern::Project { inner, .. } = &pattern else {
            panic!("a SELECT lowers to a Project, got {pattern:?}");
        };
        let GraphPattern::Join { left, right } = inner.as_ref() else {
            panic!("the seed joins a Values onto the core, got {inner:?}");
        };
        assert!(
            matches!(left.as_ref(), GraphPattern::Values { .. }),
            "the seed is the Join's LEFT operand, got {left:?}"
        );
        assert!(
            matches!(right.as_ref(), GraphPattern::Bgp { .. }),
            "the seeded core must be a BARE Bgp. A `Join {{ Bgp, Values }}` here means \
             the seed was built before the pushdown descended, so the pushdown saw a \
             Join instead of the core root and emitted the restoring Values that \
             `at_core_root` exists to suppress: {right:?}"
        );
        // And the constant really is in the leaf — otherwise "bare Bgp" would be
        // satisfied by a rewrite that pushed nothing.
        let GraphPattern::Bgp { patterns } = right.as_ref() else {
            unreachable!("asserted above");
        };
        assert_eq!(patterns.len(), 1, "one triple pattern: {patterns:?}");
        assert!(
            format!("{:?}", patterns[0].subject).contains("http://ex/a"),
            "the pushdown must have written :a into the subject position: {:?}",
            patterns[0]
        );
    }

    /// Build a graph through the CONSTRUCT staging path with `substitutions` applied
    /// on `prebinding`'s lane, and return its quad count.
    fn construct_subst_quads(prebinding: ShaclPrebinding, focus: &str) -> usize {
        let ds = subst_ds();
        let engine = NativeSparqlEngine::new();
        let result = engine
            .query_with_options_view(
                &*ds,
                SparqlRequest {
                    query: "CONSTRUCT { ?this <http://ex/derived> ?o } \
                            WHERE { ?this <http://ex/p> ?o }",
                    base_iri: None,
                    substitutions: &[("this".to_owned(), TermValue::Iri(focus.to_owned()))],
                },
                &QueryOptions {
                    prebinding,
                    ..QueryOptions::EMPTY
                },
            )
            .expect("construct");
        let SparqlResult::Graph(graph) = result else {
            panic!("CONSTRUCT must return a graph");
        };
        graph.quad_count()
    }

    #[test]
    fn construct_staging_pre_binds_on_both_lanes() {
        // `stage_construct` takes `Cow::Borrowed(&prepared.query)` when there are no
        // substitutions and only clones-and-rewrites when there are, so every
        // CONSTRUCT test that passes an empty substitution list leaves the rewriting
        // branch — both of its lanes — unexercised. This drives it.
        //
        // The fixture's three subjects each have one `:p` object, so an un-narrowed
        // CONSTRUCT emits three quads. Pre-binding $this to :a must emit exactly one.
        // Three is the control: it is what this test sees if the substitution is
        // dropped on the floor, and it is distinguishable from the one quad a working
        // pre-binding produces.
        for lane in [ShaclPrebinding::None, ShaclPrebinding::Applied] {
            assert_eq!(
                construct_subst_quads(lane, "http://ex/a"),
                1,
                "{lane:?}: pre-binding $this := :a must narrow the template to :a's \
                 one row; three quads would mean the CONSTRUCT staging path ignored \
                 the substitutions"
            );
        }
    }

    #[test]
    fn construct_staging_pre_binding_selects_the_named_focus() {
        // The neighbour of the count assertion: a DIFFERENT focus must produce a
        // different quad, so "one quad" cannot be satisfied by a rewrite that narrows
        // to a fixed row regardless of which focus was supplied.
        let ds = subst_ds();
        let engine = NativeSparqlEngine::new();
        let object_for = |focus: &str| -> String {
            let result = engine
                .query_with_options_view(
                    &*ds,
                    SparqlRequest {
                        query: "CONSTRUCT { ?this <http://ex/derived> ?o } \
                                WHERE { ?this <http://ex/p> ?o }",
                        base_iri: None,
                        substitutions: &[("this".to_owned(), TermValue::Iri(focus.to_owned()))],
                    },
                    &QueryOptions {
                        prebinding: ShaclPrebinding::Applied,
                        ..QueryOptions::EMPTY
                    },
                )
                .expect("construct");
            let SparqlResult::Graph(graph) = result else {
                panic!("CONSTRUCT must return a graph");
            };
            let quad = graph.quads().next().expect("exactly one quad");
            format!("{:?}", graph.as_ref().resolve(quad.o))
        };
        assert!(object_for("http://ex/a").contains("http://ex/x"), ":a → :x");
        assert!(object_for("http://ex/b").contains("http://ex/y"), ":b → :y");
    }

    #[test]
    fn substitute_ask_is_pre_binding() {
        // ASK over the blank focus: true (it has a :p edge); a focus absent from the
        // data is false. Proves pre-binding flows into the boolean form too.
        let ds = subst_ds();
        let engine = NativeSparqlEngine::new();
        let ask = |focus: TermValue| -> bool {
            let r = engine
                .query(
                    &ds,
                    SparqlRequest {
                        query: "ASK { ?this <http://ex/p> ?o }",
                        base_iri: None,
                        substitutions: &[("this".to_owned(), focus)],
                    },
                )
                .expect("ask");
            matches!(r, SparqlResult::Boolean(true))
        };
        assert!(ask(TermValue::Blank {
            label: "bn".to_owned(),
            scope: BlankScope::DEFAULT,
        }));
        assert!(!ask(TermValue::Iri("http://ex/absent".to_owned())));
    }

    #[test]
    fn substitution_does_not_poison_the_plan_cache() {
        // Two queries with the SAME text but different focus nodes must each return
        // their own focus's row — proving the cached parse is cloned per call and the
        // substitution is not baked into the shared cache entry.
        let ds = subst_ds();
        let engine = NativeSparqlEngine::new();
        let q = "SELECT ?o WHERE { ?this <http://ex/p> ?o }";
        let run = |focus: &str| {
            let r = engine
                .query(
                    &ds,
                    SparqlRequest {
                        query: q,
                        base_iri: None,
                        substitutions: &[("this".to_owned(), TermValue::Iri(focus.to_owned()))],
                    },
                )
                .expect("query");
            col0(r)
        };
        assert!(run("http://ex/a")[0].contains("http://ex/x"));
        assert!(run("http://ex/b")[0].contains("http://ex/y"));
        // And an un-substituted run still sees all three rows.
        let all = engine
            .query(
                &ds,
                SparqlRequest {
                    query: q,
                    base_iri: None,
                    substitutions: &[],
                },
            )
            .expect("query");
        assert_eq!(col0(all).len(), 3, "the cached parse is unmodified");
    }

    // ── SHACL-SPARQL pre-binding ─────────────────────────────────────────────

    /// Run a SELECT query through the SHACL pre-binding path and return the
    /// sorted first-column debug strings.
    fn run_shacl_subst(query: &str, substitutions: &[(String, TermValue)]) -> Vec<String> {
        let ds = subst_ds();
        let engine = NativeSparqlEngine::new();
        let result = engine
            .query_with_options_view(
                &*ds,
                SparqlRequest {
                    query,
                    base_iri: None,
                    substitutions,
                },
                &QueryOptions {
                    prebinding: ShaclPrebinding::Applied,
                    ..QueryOptions::EMPTY
                },
            )
            .expect("shacl prebinding query");
        col0(result)
    }

    #[test]
    fn shacl_prebinding_bound_in_filter_only_group() {
        // SHACL pre-binding-005 shape: a FILTER-only group that checks bound($this).
        let got = run_shacl_subst(
            "SELECT ?this WHERE { { FILTER(bound(?this)) } ?this <http://ex/p> ?o }",
            &[("this".to_owned(), TermValue::Iri("http://ex/a".to_owned()))],
        );
        assert_eq!(
            got.len(),
            1,
            "FILTER(bound($this)) must see the pre-bound focus"
        );
        assert!(got[0].contains("http://ex/a"), "{got:?}");
    }

    #[test]
    fn shacl_prebinding_union_filter_only_branch() {
        // SHACL pre-binding-002 shape: $this referenced only inside a FILTER-only
        // UNION branch must be substituted, so the equality test succeeds.
        let got = run_shacl_subst(
            "SELECT ?this WHERE { \
             { FILTER(false) } \
             UNION \
             { FILTER(?this = <http://ex/a>) } \
             }",
            &[("this".to_owned(), TermValue::Iri("http://ex/a".to_owned()))],
        );
        assert_eq!(
            got.len(),
            1,
            "the UNION branch with FILTER($this = :a) must match"
        );
        assert!(got[0].contains("http://ex/a"), "{got:?}");
    }

    // ── the `GRAPH` name is the narrowest refusal, so it gets the pair ──

    /// Two NAMED graphs on one predicate with DIFFERENT objects, and nothing in the
    /// default graph.
    ///
    /// Different objects are what let a `GRAPH ?g` answer name which graph it came
    /// from, so the tests below read a term rather than a row count.
    fn graph_name_ds() -> Arc<RdfDataset> {
        let mut b = RdfDatasetBuilder::new();
        let g1 = b.intern_iri("http://ex/g1").unwrap();
        let g2 = b.intern_iri("http://ex/g2").unwrap();
        let s = b.intern_iri("http://ex/s").unwrap();
        let p = b.intern_iri("http://ex/p").unwrap();
        let x = b.intern_iri("http://ex/x").unwrap();
        let y = b.intern_iri("http://ex/y").unwrap();
        let q = b.intern_iri("http://ex/q").unwrap();
        b.push_quad(s, p, x, Some(g1)).unwrap();
        b.push_quad(s, p, y, Some(g2)).unwrap();
        // One quad in the DEFAULT graph, so the query below can put a second
        // operand beside its sub-`SELECT` — see [`GRAPH_NAME_QUERY`] for why that
        // matters. Exactly one, so it multiplies the inner answer by one and the
        // row count below reads the sub-`SELECT` alone.
        b.push_quad(s, q, x, None).unwrap();
        b.freeze().expect("freeze")
    }

    /// The `GRAPH ?g` is inside a sub-`SELECT` that does NOT project `?g`, and the
    /// sub-`SELECT` sits BESIDE another operand.
    ///
    /// Both halves of that shape are load-bearing, and together they are what makes
    /// the graph-name rewrite observable in the ANSWER rather than merely present in
    /// the tree.
    ///
    /// The sub-`SELECT` is a separate scope, so the single-row `VALUES` seed the
    /// rewrite also injects cannot correlate with the inner `?g`: it binds an outer
    /// variable of the same name, compatible with every inner row. Only the SHACL
    /// lane's full walk reaches inside, replacing an IRI graph name or restricting
    /// an unwritable name with a local `VALUES` join.
    ///
    /// The second operand is what keeps the seed OUTSIDE. `map_core_pattern`
    /// descends every single-child solution modifier, `Project` included, so a query
    /// whose whole body is one sub-`SELECT` has its seed injected INSIDE it, where
    /// the seed alone narrows the answer and this test would pass with the
    /// substitution removed. A `Join` is a multi-child node and is therefore the
    /// core: the seed wraps it, and `push_probes` does not descend a `Project`, so
    /// nothing else reaches the inner scope either.
    const GRAPH_NAME_QUERY: &str = "SELECT ?o WHERE { ?a <http://ex/q> ?b . \
         { SELECT ?o WHERE { GRAPH ?g { ?s <http://ex/p> ?o } } } }";

    /// [`GRAPH_NAME_QUERY`] with `?g` pre-bound to `value` on the requested lane.
    /// Ordinary bindings stop at the sub-`SELECT`'s hidden column; SHACL bindings
    /// constrain the inner `GRAPH` too.
    fn graph_name_answer(value: TermValue, prebinding: ShaclPrebinding) -> Vec<String> {
        let ds = graph_name_ds();
        let engine = NativeSparqlEngine::new();
        let result = engine
            .query_with_options_view(
                &*ds,
                SparqlRequest {
                    query: GRAPH_NAME_QUERY,
                    base_iri: None,
                    substitutions: &[("g".to_owned(), value)],
                },
                &QueryOptions {
                    prebinding,
                    ..QueryOptions::EMPTY
                },
            )
            .expect("the pre-binding must be groundable");
        col0(result)
    }

    /// **A `GRAPH` name still takes an IRI, and still answers that graph.**
    ///
    /// The ACCEPTED half of the pair. `substitute_in_named_node_pattern` is the
    /// narrowest of the four positions the pushability classifier serves — an IRI
    /// and nothing else — which makes it the one where a refactor of the decision is
    /// most likely to over-refuse, and over-refusal is invisible: the query simply
    /// answers less, and nothing looks broken.
    ///
    /// So this reads the REAL ANSWER rather than merely asserting the rewrite fired.
    /// The two graphs carry different objects, so `:x` could only have come from
    /// `:g1` — an empty answer would mean the IRI stopped being substituted, and
    /// `:y` would mean it was substituted with the wrong graph.
    #[test]
    fn a_graph_name_pre_bound_to_an_iri_is_substituted_and_answers_that_graph() {
        let got = graph_name_answer(
            TermValue::Iri("http://ex/g1".to_owned()),
            ShaclPrebinding::Applied,
        );
        assert_eq!(
            got.len(),
            1,
            "the substituted name pins the sub-SELECT to :g1, which holds one quad. \
             TWO rows means the IRI was refused from a position that admits it, so \
             the inner GRAPH stayed a variable and enumerated both graphs: {got:?}"
        );
        assert!(
            got[0].contains("http://ex/x"),
            "?o = :x, which only :g1 holds — :y would mean the wrong graph was named: \
             {got:?}"
        );
    }

    /// **A literal is never converted to an IRI graph name by its lexical form.**
    ///
    /// The REFUSED half of the same pair. A literal names no graph, and the binding
    /// reaches the inner `GRAPH` on every lane, where its local `VALUES` restriction is
    /// incompatible with every graph name, so the answer is empty.
    ///
    /// The literal's lexical form is deliberately `:g2`'s IRI, which is what makes
    /// this test able to fail for the reason it states. Had the refusal been widened
    /// to admit a literal by its lexical form, the query would name `:g2` and answer
    /// `:y`, instead of its empty answer.
    #[test]
    fn a_graph_name_pre_bound_to_a_literal_is_still_refused() {
        let value =
            TermValue::typed_literal("http://ex/g2", "http://www.w3.org/2001/XMLSchema#string");
        for lane in [ShaclPrebinding::None, ShaclPrebinding::Applied] {
            let got = graph_name_answer(value.clone(), lane);
            assert!(
                got.is_empty(),
                "{lane:?}: the binding reaches the inner GRAPH, where a literal names no \
                 graph: {got:?}"
            );
        }
    }

    // ── the id door and the value door are the same binding ────────────

    /// **Binding a parameter by the dataset's own term id substitutes the
    /// IDENTICAL plan as binding the same term by value — for every term kind, on
    /// both lanes.**
    ///
    /// The id door exists to skip a round trip, not to take a different route, so
    /// "identical" is the whole claim and it is proved rather than asserted: two
    /// handles over one query, one bound through each door, and their SUBSTITUTED
    /// ALGEBRA compared node for node. Comparing answers would be far weaker — two
    /// different trees can answer the same rows.
    ///
    /// Five term kinds because the two doors reach the algebra by different code:
    /// the value door grounds a `TermValue`, the id door resolves a `TermRef`, and
    /// they must agree on a blank node's scope qualification, on a literal's
    /// datatype-id expansion, on a language tag, and on a quoted triple's recursion
    /// — each of which is a separate arm in each of the two functions.
    #[test]
    fn the_id_door_and_the_value_door_substitute_the_identical_plan() {
        let mut b = RdfDatasetBuilder::new();
        let p = b.intern_iri("http://ex/p").unwrap();
        let iri = b.intern_iri("http://ex/a").unwrap();
        let blank = b.intern_blank("bn", BlankScope::DEFAULT).unwrap();
        let plain = b
            .intern_literal(RdfLiteral::typed(
                "hello",
                "http://www.w3.org/2001/XMLSchema#string",
            ))
            .unwrap();
        let tagged = b
            .intern_literal(RdfLiteral::language_tagged("bonjour", "fr"))
            .unwrap();
        let quoted = b.intern_triple(iri, p, plain).unwrap();
        b.push_quad(iri, p, plain, None).unwrap();
        b.push_quad(blank, p, tagged, None).unwrap();
        // A quoted triple is an OBJECT: an asserted statement cannot have one as
        // its subject, and the id only has to exist for the doors to resolve it.
        b.push_quad(blank, p, quoted, None).unwrap();
        let ds = b.freeze().expect("freeze");

        let engine = NativeSparqlEngine::new();
        // A body that exercises every position the rewrite writes into: a matched
        // triple-pattern position, an expression, a `BOUND()`, and — on the SHACL
        // lane — a nested sub-SELECT the seed alone could not reach.
        const QUERY: &str = "SELECT ?o WHERE { ?this <http://ex/p> ?o \
                             FILTER(bound(?this) && ?this = ?this) }";

        for (kind, id) in [
            ("iri", iri),
            ("blank", blank),
            ("plain literal", plain),
            ("language-tagged literal", tagged),
            ("quoted triple", quoted),
        ] {
            let value = crate::scratch::term_id_to_value(&*ds, id);
            let mut by_value = engine
                .prepare_execution(QUERY, None, &["this"], &QueryOptions::EMPTY)
                .expect("prepare");
            let mut by_id = engine
                .prepare_execution(QUERY, None, &["this"], &QueryOptions::EMPTY)
                .expect("prepare");
            by_value.bind(0, value).expect("the value door");
            by_id.bind_id(0, &*ds, id).expect("the id door");

            let from_value = by_value
                .substituted()
                .expect("the value door grounds")
                .query()
                .clone();
            let from_id = by_id
                .substituted()
                .expect("the id door grounds")
                .query()
                .clone();
            assert_eq!(
                from_value, from_id,
                "the id door and the value door must substitute the identical plan for a {kind}"
            );

            // Non-vacuity: the substituted plan is not the admitted plan, so the
            // equality above is comparing two REWRITES rather than two copies of a
            // tree neither door touched.
            let rewritten = by_id
                .substituted()
                .expect("the id door grounds")
                .query()
                .clone();
            assert_ne!(
                &rewritten,
                by_id.prepared.query(),
                "a {kind} pre-binding must actually rewrite the admitted plan"
            );
        }
    }

    /// **The two doors also answer the same rows, over a dataset where a wrong
    /// binding would answer different ones.**
    ///
    /// The tree comparison above is the strong claim; this is the one that says the
    /// tree is evaluated. Three subjects with three distinct objects, so a door that
    /// resolved an id to the wrong term answers a neighbour's object rather than
    /// failing.
    #[test]
    fn the_id_door_and_the_value_door_answer_the_same_rows() {
        let ds = subst_ds();
        let engine = NativeSparqlEngine::new();
        const QUERY: &str = "SELECT ?o WHERE { ?this <http://ex/p> ?o }";

        for (kind, value) in [
            ("iri", TermValue::Iri("http://ex/a".to_owned())),
            ("blank", TermValue::blank("bn")),
        ] {
            let id = ds
                .as_ref()
                .term_id_by_value(&value)
                .expect("the fixture interns this term");
            let answer = |bind: &dyn Fn(&mut PreparedExecution) -> Result<(), RdfDiagnostic>| {
                let mut execution = engine
                    .prepare_execution(QUERY, None, &["this"], &QueryOptions::EMPTY)
                    .expect("prepare");
                bind(&mut execution).expect("bind");
                engine
                    .execute(&mut execution, &*ds, &QueryOptions::EMPTY, |outcome| {
                        let InternedOutcome::Solutions(solutions) = outcome else {
                            panic!("expected solutions");
                        };
                        solutions
                            .rows()
                            .iter()
                            .map(|row| format!("{:?}", solutions.cell(row, 0)))
                            .collect::<Vec<_>>()
                    })
                    .expect("execute")
            };
            let from_value = answer(&|execution| execution.bind(0, value.clone()));
            let from_id = answer(&|execution| execution.bind_id(0, &*ds, id));
            assert_eq!(
                from_value, from_id,
                "the two doors must answer identically for a {kind}"
            );
            assert_eq!(
                from_value.len(),
                1,
                "each fixture subject carries exactly one object, so an answer of any \
                 other size means the pre-binding stopped narrowing ({kind})"
            );
        }
    }

    #[test]
    fn shacl_prebinding_does_not_change_normal_query_path() {
        // The same query on the generic `query` path with no substitutions must
        // still evaluate normally (here it returns all three :p rows).
        let q = "SELECT ?this ?o WHERE { ?this <http://ex/p> ?o }";
        let ds = subst_ds();
        let engine = NativeSparqlEngine::new();
        let normal = engine
            .query(
                &ds,
                SparqlRequest {
                    query: q,
                    base_iri: None,
                    substitutions: &[],
                },
            )
            .expect("normal query");
        let SparqlResult::Solutions { rows, .. } = normal else {
            panic!("expected solutions");
        };
        assert_eq!(rows.len(), 3, "normal path must see all three subjects");
    }

    #[test]
    fn shacl_query_options_mint_prefix_prefixes_construct_blanks() {
        // The public plumbing test for the deterministic blank-mint prefix: the
        // options-driven SHACL entry must install the prefix on the evaluation so
        // a CONSTRUCT template blank mints `{prefix}c{n}` — the seam the SHACL
        // rules engine uses to give each focus node its own mint identity.
        let ds = subst_ds();
        let engine = NativeSparqlEngine::new();
        let result = engine
            .query_with_options_view(
                &*ds,
                SparqlRequest {
                    query: "CONSTRUCT { ?s <http://ex/derived> _:b } WHERE { ?s <http://ex/p> <http://ex/x> }",
                    base_iri: None,
                    substitutions: &[],
                },
                &QueryOptions {
                    prebinding: ShaclPrebinding::Applied,
                    bnode_mint_prefix: Some("fTag_"),
                    ..QueryOptions::EMPTY
                },
            )
            .expect("construct");
        let SparqlResult::Graph(graph) = result else {
            panic!("CONSTRUCT must return a graph");
        };
        assert_eq!(graph.quad_count(), 1);
        let quad = graph.quads().next().expect("one quad");
        let purrdf_core::TermRef::Blank { label, .. } = graph.as_ref().resolve(quad.o) else {
            panic!("the object must be the minted blank");
        };
        assert_eq!(
            label, "fTag_c1",
            "minted labels must carry the caller-supplied prefix"
        );
    }

    /// An EMPTY property-function registry is indistinguishable from none: the same
    /// query over the same data returns byte-identical results through
    /// [`NativeSparqlEngine::query_with_options_view`] and through the plain
    /// registry-free entry.
    ///
    /// This pins the equivalence the registry's `None` handling rests on. Without it,
    /// "no registry configured" and "a registry with nothing in it" could drift into
    /// two different evaluation paths, and a host that wires an empty table — the
    /// normal state of a host that has declared no relation yet — would silently get a
    /// different engine from one that wires none.
    #[test]
    fn an_empty_property_function_registry_is_indistinguishable_from_none() {
        let ds = subst_ds();
        let engine = NativeSparqlEngine::new();
        let query = "SELECT ?s ?o WHERE { ?s <http://ex/p> ?o } ORDER BY ?s ?o";
        let request = || SparqlRequest {
            query,
            base_iri: None,
            substitutions: &[],
        };

        let without = engine.query(&ds, request()).expect("registry-free query");
        let registry = crate::property_fn::PropertyFunctionRegistry::new();
        assert!(registry.is_empty());
        let with_empty = engine
            .query_with_options_view(
                &*ds,
                request(),
                &QueryOptions {
                    env: &crate::extension_env::ExtensionEnv::over_relations(registry)
                        .expect("the fixture declarations read cleanly"),
                    ..QueryOptions::EMPTY
                },
            )
            .expect("empty-registry query");

        let (
            SparqlResult::Solutions {
                variables: without_vars,
                rows: without_rows,
                ..
            },
            SparqlResult::Solutions {
                variables: with_vars,
                rows: with_rows,
                ..
            },
        ) = (without, with_empty)
        else {
            panic!("both queries must return solutions");
        };
        assert_eq!(without_vars, with_vars);
        assert_eq!(
            without_rows, with_rows,
            "an empty registry must not change a single row"
        );
    }

    /// The explain receipt NAMES the relations that were in scope, sorted, so two runs
    /// of the same query text over the same dataset under two different registries are
    /// two distinguishable receipts.
    ///
    /// The rows a relation emits are host code's, not the dataset's: without the list, a
    /// receipt would attribute an answer to a query and a dataset that between them do
    /// not determine it.
    #[test]
    fn the_explain_receipt_names_the_registered_relations() {
        let ds = subst_ds();
        let engine = NativeSparqlEngine::new();
        let query = "SELECT ?s ?o WHERE { ?s <http://ex/p> ?o } ORDER BY ?s ?o";
        let table = || {
            Arc::new(
                crate::property_fn::MemoryRelation::new(
                    1,
                    1,
                    vec![vec![
                        TermValue::iri("http://example.org/a"),
                        TermValue::iri("http://example.org/1"),
                    ]],
                )
                .expect("a one-row two-column table"),
            )
        };

        // Registered in the reverse of their sorted order, so a receipt that echoed
        // registration order would disagree with one that sorted.
        let mut left = crate::property_fn::PropertyFunctionRegistry::new();
        left.register("http://example.org/rel/second", table());
        left.register("http://example.org/rel/first", table());
        let mut right = crate::property_fn::PropertyFunctionRegistry::new();
        right.register("http://example.org/rel/first", table());

        let explain = |registry: &crate::property_fn::PropertyFunctionRegistry<'_>| {
            engine
                .explain_query_with_options(
                    &ds,
                    query,
                    None,
                    &QueryOptions {
                        env: &crate::extension_env::ExtensionEnv::over_relations(registry.clone())
                            .expect("the fixture declarations read cleanly"),
                        ..QueryOptions::EMPTY
                    },
                )
                .expect("explain")
        };
        let left_receipt = explain(&left);
        let right_receipt = explain(&right);

        let left_iris: Vec<&str> = left_receipt
            .relations()
            .iter()
            .map(|descriptor| descriptor.iri.as_str())
            .collect();
        assert_eq!(
            left_iris,
            [
                "http://example.org/rel/first",
                "http://example.org/rel/second"
            ],
            "the receipt lists every registered IRI, sorted"
        );
        let right_iris: Vec<&str> = right_receipt
            .relations()
            .iter()
            .map(|descriptor| descriptor.iri.as_str())
            .collect();
        assert_eq!(right_iris, ["http://example.org/rel/first"]);

        // The receipt is more than the bare IRI: arity, volatility, and declared modes
        // all ride along, because two impls sharing an IRI can disagree on any of them.
        let first = &left_receipt.relations()[0];
        assert_eq!(first.subject_arity, 1);
        assert_eq!(first.object_arity, 1);
        assert_eq!(first.volatility, crate::Volatility::Stable);
        assert_ne!(first.modes, [] as [_; 0]);

        assert_ne!(
            left_receipt.render(),
            right_receipt.render(),
            "two registries must not render as the same receipt"
        );
        assert!(
            left_receipt
                .render()
                .contains("http://example.org/rel/first arity=1,1 volatility=stable"),
            "the rendering names them, with arity and volatility: {}",
            left_receipt.render()
        );

        // With no registry EITHER block is present and empty — "nothing was in scope",
        // not "this build does not report what was".
        let bare = engine.explain_query(&ds, query, None).expect("explain");
        assert_eq!(bare.relations(), []);
        assert_eq!(bare.aggregates(), []);
        assert!(bare.render().contains("relations\naggregates\njoin-orders"));
    }

    /// A minimal `Commutative` `SUM`-alike over a single `xsd:integer`-lexical argument,
    /// for [`the_explain_receipt_names_the_registered_aggregates`] alone. Merges through
    /// `other.finish()` because the running total already IS the accumulator's whole
    /// mergeable state (see [`crate::agg_fn::AggregateAccumulator::combine`]'s doc
    /// comment on when that shortcut is sound).
    struct ExplainTestSumAccumulator {
        total: i64,
    }

    impl crate::agg_fn::AggregateAccumulator for ExplainTestSumAccumulator {
        fn step(&mut self, args: &[TermValue]) -> Result<(), crate::error::EvalError> {
            if let Some(TermValue::Literal { lexical_form, .. }) = args.first()
                && let Ok(n) = lexical_form.parse::<i64>()
            {
                self.total += n;
            }
            Ok(())
        }

        fn combine(
            &mut self,
            other: Box<dyn crate::agg_fn::AggregateAccumulator>,
        ) -> Result<(), crate::error::EvalError> {
            if let Some(TermValue::Literal { lexical_form, .. }) = other.finish()?
                && let Ok(n) = lexical_form.parse::<i64>()
            {
                self.total += n;
            }
            Ok(())
        }

        fn into_any(self: Box<Self>) -> Box<dyn std::any::Any + Send> {
            self
        }

        fn finish(self: Box<Self>) -> Result<Option<TermValue>, crate::error::EvalError> {
            Ok(Some(TermValue::typed_literal(
                self.total.to_string(),
                "http://www.w3.org/2001/XMLSchema#integer",
            )))
        }
    }

    struct ExplainTestSumAggregate;

    impl crate::agg_fn::CustomAggregate for ExplainTestSumAggregate {
        fn arity(&self) -> crate::user_fn::Arity {
            crate::user_fn::Arity::Exact(1)
        }
        fn volatility(&self) -> crate::user_fn::Volatility {
            crate::user_fn::Volatility::Stable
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
            Box::new(ExplainTestSumAccumulator { total: 0 })
        }
    }

    /// The exact twin of [`the_explain_receipt_names_the_registered_relations`], for the
    /// custom-aggregate registry [`NativeSparqlEngine::explain_query_with_options`]
    /// takes: [`QueryExplanation::aggregates`] lists every registered IRI, IRI-sorted
    /// rather than registration-ordered, with its full declaration (arity, volatility,
    /// algebraic class, state bound, scalarvals) riding along.
    #[test]
    fn the_explain_receipt_names_the_registered_aggregates() {
        let ds = subst_ds();
        let engine = NativeSparqlEngine::new();
        let query = "SELECT (AGG(<http://example.org/agg/first>, ?o) AS ?f) \
                     WHERE { ?s <http://ex/p> ?o }";

        // Registered in the reverse of their sorted order, so a receipt that echoed
        // registration order would disagree with one that sorted.
        let mut registry = crate::agg_fn::AggregateRegistry::default();
        registry.register(
            "http://example.org/agg/second",
            Arc::new(ExplainTestSumAggregate),
        );
        registry.register(
            "http://example.org/agg/first",
            Arc::new(ExplainTestSumAggregate),
        );

        let receipt = engine
            .explain_query_with_options(
                &ds,
                query,
                None,
                &QueryOptions {
                    env: &crate::extension_env::ExtensionEnv::over_aggregates(registry.clone())
                        .expect("the fixture declarations read cleanly"),
                    ..QueryOptions::EMPTY
                },
            )
            .expect("explain");
        let iris: Vec<&str> = receipt
            .aggregates()
            .iter()
            .map(|descriptor| descriptor.iri.as_str())
            .collect();
        assert_eq!(
            iris,
            [
                "http://example.org/agg/first",
                "http://example.org/agg/second"
            ],
            "the receipt lists every registered IRI, sorted"
        );
        assert!(
            receipt.render().contains("http://example.org/agg/first"),
            "the rendering names the registered aggregate: {}",
            receipt.render()
        );
        // The `relations` block is unaffected — this seam is aggregates-only.
        assert_eq!(receipt.relations(), []);
    }

    /// A query that needs BOTH a registered relation and a registered custom aggregate
    /// at once — the shape that under-declaring either registry answers wrong for
    /// rather than refuses. This fixture's `parser_options` declares the relation's
    /// namespace once (see
    /// [`purrdf_sparql_algebra::ParserOptions::property_fn_namespaces`]'s own
    /// documentation on why: "so that spelling one is a hard error rather than a
    /// silent data triple"), folded into every call's [`crate::extension_env::ExtensionEnv`]
    /// so the predicate is recognized as a call REGARDLESS of
    /// which registries a given [`QueryOptions`] value carries — the one variable
    /// across [`explain_query_with_options_reports_a_correct_receipt_for_a_query_needing_both_registries`]
    /// and its refusal siblings below.
    fn dual_registry_explain_fixture() -> (
        Arc<RdfDataset>,
        NativeSparqlEngine,
        ParserOptions,
        &'static str,
        crate::property_fn::PropertyFunctionRegistry<'static>,
        crate::agg_fn::AggregateRegistry,
    ) {
        const REL_NS: &str = "https://example.org/dual-registry-explain/rel/";
        let ds = subst_ds();
        let engine = NativeSparqlEngine::new();
        let parser_options = ParserOptions {
            property_fn_namespaces: vec![REL_NS.to_owned()],
            ..ParserOptions::default()
        };
        let query = "SELECT (AGG(<http://example.org/agg/dual>, ?v) AS ?s) \
                     WHERE { ?x <https://example.org/dual-registry-explain/rel/emit> ?v }";
        let mut relations = crate::property_fn::PropertyFunctionRegistry::new();
        relations.register(
            format!("{REL_NS}emit"),
            Arc::new(
                crate::property_fn::MemoryRelation::new(
                    1,
                    1,
                    vec![vec![
                        TermValue::iri("http://example.org/a"),
                        TermValue::typed_literal("5", "http://www.w3.org/2001/XMLSchema#integer"),
                    ]],
                )
                .expect("a one-row two-column table"),
            ),
        );
        let mut aggregates = crate::agg_fn::AggregateRegistry::default();
        aggregates.register(
            "http://example.org/agg/dual",
            Arc::new(ExplainTestSumAggregate),
        );
        (ds, engine, parser_options, query, relations, aggregates)
    }

    /// The dual-registry entry gives a CORRECT receipt for a query that needs
    /// both a registered relation and a registered custom aggregate — populated
    /// `relations` and `aggregates` blocks, and the actual row the relation fires
    /// materializes (matching what [`SparqlEngine::query`]/`query_with_options` would
    /// return for the same query under the same two registries).
    #[test]
    fn fallible_explain_preserves_both_registries_and_inert_option_semantics() {
        let (ds, engine, parser, query, relations, aggregates) = dual_registry_explain_fixture();
        let env = crate::extension_env::ExtensionEnv::new(parser, relations, aggregates)
            .expect("fixture declarations");
        let options = QueryOptions::EMPTY.with_env(&env);
        let resident = engine
            .explain_query_with_options(&ds, query, None, &options)
            .expect("resident explanation");
        let inert = QueryOptions {
            prebinding: ShaclPrebinding::Applied,
            ..options
                .with_bnode_mint_prefix(Some("unused"))
                .with_focus_graph(Some(&ds))
                .with_call_depth(3)
        };
        for _ in 0..2 {
            let (typed, ()) = engine
                .explain_query_with_options_fallible_view(&*ds, query, None, &inert)
                .expect("typed explanation with both registries");
            assert_eq!(typed.render(), resident.render());
            assert_eq!(typed.relations().len(), 1);
            assert_eq!(typed.aggregates().len(), 1);
        }
    }

    #[test]
    fn explain_query_with_options_reports_a_correct_receipt_for_a_query_needing_both_registries() {
        let (ds, engine, parser_options, query, relations, aggregates) =
            dual_registry_explain_fixture();
        let receipt = engine
            .explain_query_with_options(
                &ds,
                query,
                None,
                &QueryOptions {
                    env: &crate::extension_env::ExtensionEnv::new(
                        parser_options.clone(),
                        relations.clone(),
                        aggregates.clone(),
                    )
                    .expect("the fixture declarations read cleanly"),
                    ..QueryOptions::EMPTY
                },
            )
            .expect("a query naming both registries at the combined entry must explain");
        assert_eq!(
            receipt
                .relations()
                .iter()
                .map(|d| d.iri.as_str())
                .collect::<Vec<_>>(),
            ["https://example.org/dual-registry-explain/rel/emit"],
            "the relation actually in scope is named"
        );
        assert_eq!(
            receipt
                .aggregates()
                .iter()
                .map(|d| d.iri.as_str())
                .collect::<Vec<_>>(),
            ["http://example.org/agg/dual"],
            "the aggregate actually in scope is named"
        );
        let rendered = receipt.render();
        assert!(
            rendered.contains("property-function-invocation"),
            "the relation's charge point fired at least once, proving the row-producing \
             call actually ran rather than being silently dropped: {rendered}"
        );
        // Cross-check against the real, non-explain evaluation of the identical query
        // under the identical two registries: the explain receipt and the query it
        // describes must agree on the row count the relation actually produced.
        let real = engine
            .query_with_options_view(
                &*ds,
                SparqlRequest {
                    query,
                    base_iri: None,
                    substitutions: &[],
                },
                &QueryOptions {
                    env: &crate::extension_env::ExtensionEnv::new(
                        parser_options,
                        relations,
                        aggregates,
                    )
                    .expect("the fixture declarations read cleanly"),
                    ..QueryOptions::EMPTY
                },
            )
            .expect("the same query, evaluated directly under the same two registries");
        let SparqlResult::Solutions { rows, .. } = real else {
            panic!("a SELECT evaluates to Solutions");
        };
        assert_eq!(
            rows.len(),
            1,
            "the relation fires exactly once, so AGG sees exactly one input row"
        );
    }

    /// A [`QueryOptions`] value that carries the aggregate registry but leaves
    /// `property_functions` at its `EMPTY` default REFUSES the dual-need query rather
    /// than silently answering a receipt for the narrower query "no relation fired".
    /// The predicate is recognized as a call (the engine declared the namespace), so
    /// admission finds nothing in the EMPTY relations registry to resolve it against
    /// and reports that as an error, exactly the outcome [`crate::property_fn_plan`]'s
    /// `resolve` documents: "a call with nothing to resolve against is a host
    /// configuration that names a relation it never supplied — never a silently empty
    /// one."
    #[test]
    fn explain_query_with_options_refuses_a_query_that_also_needs_a_relation() {
        let (ds, engine, parser_options, query, _relations, aggregates) =
            dual_registry_explain_fixture();
        let err = engine
            .explain_query_with_options(
                &ds,
                query,
                None,
                &QueryOptions {
                    env: &crate::extension_env::ExtensionEnv::new(
                        parser_options,
                        crate::property_fn::PropertyFunctionRegistry::EMPTY,
                        aggregates,
                    )
                    .expect("the fixture declarations read cleanly"),
                    ..QueryOptions::EMPTY
                },
            )
            .expect_err(
                "options that omit the property-function registry must refuse rather than \
                 report a receipt for a query with its relation silently dropped",
            );
        let message = err.to_string();
        assert!(
            message.contains("no property function is registered")
                || message.contains("property-function"),
            "the refusal must name the property-function seam as the cause: {message}"
        );
    }

    /// The exact symmetric case: a [`QueryOptions`] value that carries the
    /// property-function registry but leaves `aggregates` at its `EMPTY` default also
    /// refuses the SAME dual-need query, because `AGG(<iri>, …)` is fixed syntax
    /// admitted against the aggregate registry at prepare time regardless of which
    /// registry is empty. Asserted here, on the identical fixture, so the two refusal
    /// paths are proven symmetric rather than merely asserted so in prose.
    #[test]
    fn explain_query_with_options_refuses_a_query_that_also_needs_an_aggregate() {
        let (ds, engine, parser_options, query, relations, _aggregates) =
            dual_registry_explain_fixture();
        let err = engine
            .explain_query_with_options(
                &ds,
                query,
                None,
                &QueryOptions {
                    env: &crate::extension_env::ExtensionEnv::new(
                        parser_options,
                        relations,
                        crate::agg_fn::AggregateRegistry::EMPTY,
                    )
                    .expect("the fixture declarations read cleanly"),
                    ..QueryOptions::EMPTY
                },
            )
            .expect_err(
                "options that omit the aggregate registry must refuse rather than report a \
                 receipt for a query with its aggregate silently dropped",
            );
        let message = err.to_string();
        assert!(
            message.contains("aggregate") || message.contains("unregistered"),
            "the refusal must name the aggregate seam as the cause: {message}"
        );
    }

    #[test]
    fn shacl_query_options_without_prefix_mint_exact_c_labels() {
        // `bnode_mint_prefix: None` must be byte-identical to the pre-options
        // entries: the first minted template blank is exactly `c1`.
        let ds = subst_ds();
        let engine = NativeSparqlEngine::new();
        let result = engine
            .query_with_options_view(
                &*ds,
                SparqlRequest {
                    query: "CONSTRUCT { ?s <http://ex/derived> _:b } WHERE { ?s <http://ex/p> <http://ex/x> }",
                    base_iri: None,
                    substitutions: &[],
                },
                &QueryOptions {
                    prebinding: ShaclPrebinding::Applied,
                    ..QueryOptions::EMPTY
                },
            )
            .expect("construct");
        let SparqlResult::Graph(graph) = result else {
            panic!("CONSTRUCT must return a graph");
        };
        let quad = graph.quads().next().expect("one quad");
        let purrdf_core::TermRef::Blank { label, .. } = graph.as_ref().resolve(quad.o) else {
            panic!("the object must be the minted blank");
        };
        assert_eq!(label, "c1", "no prefix ⇒ byte-identical mint labels");
    }

    #[test]
    fn substitute_visible_inside_filter_exists_disjunction() {
        // SHACL ExpectedCell uses this shape: a focus is invalid iff it has both
        // value properties or neither. The pre-bound focus must be visible inside
        // FILTER/EXISTS; otherwise the EXISTS probes become whole-dataset globals.
        let mut b = RdfDatasetBuilder::new();
        let iri_prop = b.intern_iri("http://ex/cellValueIri").unwrap();
        let lit_prop = b.intern_iri("http://ex/cellValueLiteral").unwrap();
        let one = b.intern_iri("http://ex/one").unwrap();
        let both = b.intern_iri("http://ex/both").unwrap();
        let value = b.intern_iri("http://ex/value").unwrap();
        let lit = b.intern_literal(RdfLiteral::simple("literal")).unwrap();
        b.push_quad(one, iri_prop, value, None).unwrap();
        b.push_quad(both, iri_prop, value, None).unwrap();
        b.push_quad(both, lit_prop, lit, None).unwrap();
        let ds = Arc::new(b.freeze().expect("freeze"));
        let engine = NativeSparqlEngine::new();
        let q = "SELECT ?this WHERE { \
                 FILTER( \
                   (EXISTS { ?this <http://ex/cellValueIri> ?i } && EXISTS { ?this <http://ex/cellValueLiteral> ?l }) || \
                   (!EXISTS { ?this <http://ex/cellValueIri> ?i } && !EXISTS { ?this <http://ex/cellValueLiteral> ?l }) \
                 ) \
               }";
        let run = |focus: &str| {
            let r = engine
                .query(
                    &ds,
                    SparqlRequest {
                        query: q,
                        base_iri: None,
                        substitutions: &[("this".to_owned(), TermValue::Iri(focus.to_owned()))],
                    },
                )
                .expect("query");
            col0(r)
        };

        assert!(
            run("http://ex/one").is_empty(),
            "a cell with exactly one value property must conform"
        );
        assert_eq!(run("http://ex/both").len(), 1);
        assert_eq!(run("http://ex/neither").len(), 1);
    }

    #[test]
    fn filter_not_exists_antijoin_returns_correct_rows() {
        // The class-without-stereotype anti-join shape end-to-end through the parser: FILTER NOT EXISTS whose inner
        // references the outer var only in a triple position. In `social()`, :a knows
        // :b and has a name; :b has neither. The anti-join keeps subjects that are a
        // knows-subject but have NO name → none here (:a has a name), so zero rows;
        // flip to a name-less subject to confirm a positive row.
        let ds = social();
        // Subjects with a name: only :a. NOT EXISTS { ?s :name ?n } over knows-subjects
        // ({:a}) → :a is excluded → empty.
        let empty = run_on(
            &ds,
            "SELECT ?s WHERE { ?s <http://ex/knows> ?o \
             FILTER NOT EXISTS { ?s <http://ex/name> ?n } }",
        );
        assert!(
            col0(empty).is_empty(),
            ":a has a name, so the anti-join is empty"
        );

        // EXISTS (the positive form): knows-subjects that DO have a name → :a.
        let got = col0(run_on(
            &ds,
            "SELECT ?s WHERE { ?s <http://ex/knows> ?o \
             FILTER EXISTS { ?s <http://ex/name> ?n } }",
        ));
        assert_eq!(got.len(), 1);
        assert!(got[0].contains("http://ex/a"));
    }

    #[test]
    fn select_returns_solutions() {
        let result = run("SELECT ?o WHERE { <http://ex/a> <http://ex/knows> ?o }");
        match result {
            SparqlResult::Solutions {
                variables, rows, ..
            } => {
                assert_eq!(variables, vec!["o".to_owned()]);
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0][0], Some(TermValue::Iri("http://ex/b".to_owned())));
            }
            other => panic!("expected solutions, got {other:?}"),
        }
    }

    /// A dataset with a default graph plus two named graphs that share a triple.
    ///   default: (a,p,dflt)
    ///   ex:g1:   (a,p,x), (a,p,shared)
    ///   ex:g2:   (a,p,y), (a,p,shared)
    fn multigraph() -> Arc<RdfDataset> {
        let mut b = RdfDatasetBuilder::new();
        let p = b.intern_iri("http://ex/p").unwrap();
        let a = b.intern_iri("http://ex/a").unwrap();
        let dflt = b.intern_iri("http://ex/dflt").unwrap();
        let x = b.intern_iri("http://ex/x").unwrap();
        let y = b.intern_iri("http://ex/y").unwrap();
        let shared = b.intern_iri("http://ex/shared").unwrap();
        let g1 = b.intern_iri("http://ex/g1").unwrap();
        let g2 = b.intern_iri("http://ex/g2").unwrap();
        b.push_quad(a, p, dflt, None).unwrap();
        b.push_quad(a, p, x, Some(g1)).unwrap();
        b.push_quad(a, p, shared, Some(g1)).unwrap();
        b.push_quad(a, p, y, Some(g2)).unwrap();
        b.push_quad(a, p, shared, Some(g2)).unwrap();
        b.freeze().expect("freeze")
    }

    fn run_on(ds: &Arc<RdfDataset>, query: &str) -> SparqlResult {
        NativeSparqlEngine::new()
            .query(
                ds,
                SparqlRequest {
                    query,
                    base_iri: None,
                    substitutions: &[],
                },
            )
            .expect("query")
    }

    /// `ORDER BY ADJUST(?dt, timezone)` orders by the ADJUSTed *value* (the
    /// underlying instant), proving `ADJUST` reached `is_builtin_function`'s
    /// `ORDER BY` lookahead (`order_key_ahead`) and evaluates without hitting
    /// the `Unsupported` fallback. Three same-local-clock-reading dateTimes at
    /// three different offsets denote three different UTC instants; ordering
    /// them normalizes every row to a fixed offset first, so the visible
    /// order is exactly the instant order, not the lexical order.
    #[test]
    fn order_by_adjust_orders_by_the_adjusted_instant() {
        let mut b = RdfDatasetBuilder::new();
        let dt = b.intern_iri("http://ex/dt").unwrap();
        let a = b.intern_iri("http://ex/a").unwrap(); // 09:00-05:00 = 14:00Z (latest)
        let bb = b.intern_iri("http://ex/b").unwrap(); // 09:00+05:00 = 04:00Z (earliest)
        let c = b.intern_iri("http://ex/c").unwrap(); // 09:00Z (middle)
        let xsd_datetime = "http://www.w3.org/2001/XMLSchema#dateTime";
        let a_dt = b
            .intern_literal(RdfLiteral::typed("2024-01-01T09:00:00-05:00", xsd_datetime))
            .unwrap();
        let b_dt = b
            .intern_literal(RdfLiteral::typed("2024-01-01T09:00:00+05:00", xsd_datetime))
            .unwrap();
        let c_dt = b
            .intern_literal(RdfLiteral::typed("2024-01-01T09:00:00Z", xsd_datetime))
            .unwrap();
        b.push_quad(a, dt, a_dt, None).unwrap();
        b.push_quad(bb, dt, b_dt, None).unwrap();
        b.push_quad(c, dt, c_dt, None).unwrap();
        let ds = b.freeze().expect("freeze");
        let query = "SELECT ?s WHERE { ?s <http://ex/dt> ?dt } \
                     ORDER BY ADJUST(?dt, \"PT0H\"^^<http://www.w3.org/2001/XMLSchema#dayTimeDuration>)";
        let SparqlResult::Solutions { rows, .. } = run_on(&ds, query) else {
            panic!("expected solutions");
        };
        let subjects: Vec<String> = rows
            .iter()
            .map(|r| match &r[0] {
                Some(TermValue::Iri(s)) => s.clone(),
                other => panic!("expected an IRI, got {other:?}"),
            })
            .collect();
        assert_eq!(
            subjects,
            vec![
                "http://ex/b".to_owned(),
                "http://ex/c".to_owned(),
                "http://ex/a".to_owned(),
            ],
            "earliest-to-latest UTC instant order, not lexical order"
        );
    }

    /// The first-column values of a solutions result, as sorted debug strings.
    fn col0(result: SparqlResult) -> Vec<String> {
        match result {
            SparqlResult::Solutions { rows, .. } => {
                let mut v: Vec<String> = rows.iter().map(|r| format!("{:?}", r[0])).collect();
                v.sort();
                v
            }
            other => panic!("expected solutions, got {other:?}"),
        }
    }

    #[test]
    fn from_merges_named_graphs_into_default_excluding_store_default() {
        let ds = multigraph();
        // FROM g1 FROM g2 → active default = RDF-merge(g1, g2); the store default graph
        // (dflt) is excluded; the shared triple is unioned to a single solution.
        let got = col0(run_on(
            &ds,
            "SELECT ?o FROM <http://ex/g1> FROM <http://ex/g2> \
             WHERE { <http://ex/a> <http://ex/p> ?o }",
        ));
        assert_eq!(got.len(), 3, "x, y, shared (deduped), NOT dflt: {got:?}");
        assert!(
            !got.iter().any(|s| s.contains("dflt")),
            "store default excluded: {got:?}"
        );
        assert_eq!(
            got.iter().filter(|s| s.contains("shared")).count(),
            1,
            "RDF-merge unions the shared triple to one solution"
        );
    }

    #[test]
    fn no_from_clause_uses_store_default_graph() {
        let ds = multigraph();
        let got = col0(run_on(
            &ds,
            "SELECT ?o WHERE { <http://ex/a> <http://ex/p> ?o }",
        ));
        assert_eq!(got.len(), 1, "only the store default graph: {got:?}");
        assert!(got[0].contains("dflt"));
    }

    #[test]
    fn from_named_restricts_graph_var() {
        let ds = multigraph();
        // FROM NAMED g1 → GRAPH ?g binds only to g1 (g2 not addressable); the default
        // graph is empty (no plain FROM).
        let got = col0(run_on(
            &ds,
            "SELECT ?g FROM NAMED <http://ex/g1> \
             WHERE { GRAPH ?g { <http://ex/a> <http://ex/p> ?o } }",
        ));
        assert!(!got.is_empty(), "g1 IS addressable");
        assert!(got.iter().all(|s| s.contains("g1")), "only g1: {got:?}");
        assert!(
            !got.iter().any(|s| s.contains("g2")),
            "g2 not in FROM NAMED"
        );
    }

    #[test]
    fn from_nonexistent_graph_is_empty_not_error() {
        let ds = multigraph();
        let got = col0(run_on(
            &ds,
            "SELECT ?o FROM <http://ex/absent> WHERE { <http://ex/a> <http://ex/p> ?o }",
        ));
        assert!(
            got.is_empty(),
            "absent FROM graph → empty default → no rows"
        );
    }

    /// A named graph `<g>` holding one triple `a p 1`, a reifier `r` over that triple,
    /// and an annotation `r since 2020`. Every statement is asserted in `<g>`; the
    /// default graph is empty.
    fn named_graph_with_statement_layer() -> Arc<RdfDataset> {
        let mut b = RdfDatasetBuilder::new();
        let a = b.intern_iri("http://ex/a").unwrap();
        let p = b.intern_iri("http://ex/p").unwrap();
        let r = b.intern_iri("http://ex/r").unwrap();
        let since = b.intern_iri("http://ex/since").unwrap();
        let g = b.intern_iri("http://ex/g").unwrap();
        let xsd_integer = "http://www.w3.org/2001/XMLSchema#integer";
        let one = b
            .intern_literal(RdfLiteral::typed("1", xsd_integer))
            .unwrap();
        let year = b
            .intern_literal(RdfLiteral::typed("2020", xsd_integer))
            .unwrap();
        let claim = b.intern_triple(a, p, one).unwrap();
        b.push_quad(a, p, one, Some(g)).unwrap();
        b.push_reifier_in_graph(r, claim, Some(g)).unwrap();
        b.push_annotation_in_graph(r, since, year, Some(g)).unwrap();
        b.freeze().expect("freeze")
    }

    /// `FROM <g>` merges the complete graph into the default graph: its reifiers and
    /// their annotations are matched, not only its ordinary triples. The ordinary
    /// triple is the neighbouring valid case that already succeeds and must still do so.
    #[test]
    fn from_merges_reifiers_and_annotations_of_named_graphs() {
        let ds = named_graph_with_statement_layer();
        let ordinary = col0(run_on(
            &ds,
            "SELECT ?o FROM <http://ex/g> WHERE { <http://ex/a> <http://ex/p> ?o }",
        ));
        assert_eq!(ordinary.len(), 1, "ordinary triple of g: {ordinary:?}");
        let reifiers = col0(run_on(
            &ds,
            "SELECT ?r FROM <http://ex/g> \
             WHERE { ?r <http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies> ?t }",
        ));
        assert_eq!(reifiers.len(), 1, "rdf:reifies row of g: {reifiers:?}");
        let annotations = col0(run_on(
            &ds,
            "SELECT ?o FROM <http://ex/g> WHERE { <http://ex/r> <http://ex/since> ?o }",
        ));
        assert_eq!(annotations.len(), 1, "annotation of g: {annotations:?}");
    }

    #[test]
    fn ask_returns_boolean() {
        let yes = run("ASK { <http://ex/a> <http://ex/knows> <http://ex/b> }");
        assert!(matches!(yes, SparqlResult::Boolean(true)));
        let no = run("ASK { <http://ex/a> <http://ex/knows> <http://ex/nobody> }");
        assert!(matches!(no, SparqlResult::Boolean(false)));
    }

    #[test]
    fn construct_returns_graph() {
        let result =
            run("CONSTRUCT { ?s <http://ex/related> ?o } WHERE { ?s <http://ex/knows> ?o }");
        match result {
            SparqlResult::Graph(g) => assert_eq!(g.quad_count(), 1),
            other => panic!("expected graph, got {other:?}"),
        }
    }

    /// The quad-producing `CONSTRUCT`, end to end from QUERY TEXT: a `GRAPH ?g`
    /// block inside the template routes each row by its `?g` binding, and a
    /// second, differently-named block in the SAME template writes elsewhere.
    #[test]
    fn construct_template_graph_blocks_route_end_to_end() {
        let ds = multigraph();
        let SparqlResult::Graph(out) = run_on(
            &ds,
            "CONSTRUCT { GRAPH ?g { ?s <http://ex/seen> ?o } \
             GRAPH <http://ex/audit> { ?s <http://ex/from> ?g } } \
             WHERE { GRAPH ?g { ?s <http://ex/p> ?o } }",
        ) else {
            panic!("a CONSTRUCT returns a graph");
        };
        assert_eq!(
            purrdf_core::try_canonicalize(
                &out,
                &mut purrdf_core::CanonicalizationControl::new(
                    purrdf_core::CANON_CORPUS_POLICY,
                    None,
                ),
            )
            .unwrap()
            .nquads(),
            "<http://ex/a> <http://ex/from> <http://ex/g1> <http://ex/audit> .\n\
             <http://ex/a> <http://ex/from> <http://ex/g2> <http://ex/audit> .\n\
             <http://ex/a> <http://ex/seen> <http://ex/x> <http://ex/g1> .\n\
             <http://ex/a> <http://ex/seen> <http://ex/y> <http://ex/g2> .\n\
             <http://ex/a> <http://ex/seen> <http://ex/shared> <http://ex/g1> .\n\
             <http://ex/a> <http://ex/seen> <http://ex/shared> <http://ex/g2> .\n"
        );
    }

    /// The RDF 1.2 statement layer, end to end from QUERY TEXT: a `~ ?r` reifier
    /// and a `{| … |}` annotation written INSIDE a `GRAPH <g>` block must put the
    /// reifier binding, the `rdf:reifies` edge AND the annotations in `<g>` —
    /// asserted through BOTH statement-layer views, because they are two
    /// separate emission paths and either one could silently keep the default
    /// graph on its own.
    #[test]
    fn construct_annotation_template_in_a_graph_block_lands_wholly_in_that_graph() {
        let ds = social();
        let SparqlResult::Graph(out) = run_on(
            &ds,
            "CONSTRUCT { GRAPH <http://ex/g> { \
               ?s <http://ex/related> ?o \
               {| <http://ex/note> \"n\" ; <http://ex/rank> \"1\" |} } } \
             WHERE { ?s <http://ex/knows> ?o }",
        ) else {
            panic!("a CONSTRUCT returns a graph");
        };

        let named = |g: Option<purrdf_core::TermId>| -> Option<String> {
            g.map(|g| match out.as_ref().resolve(g) {
                purrdf_core::TermRef::Iri(iri) => iri.to_owned(),
                other => panic!("a graph term must be an IRI, got {other:?}"),
            })
        };

        let reifier_graphs: Vec<Option<String>> = out
            .reifiers_with_graph()
            .map(|(_, _, g)| named(g))
            .collect();
        assert_eq!(
            reifier_graphs,
            vec![Some("http://ex/g".to_owned())],
            "the reifier binding must be in the GRAPH block's graph"
        );

        let annotation_graphs: Vec<Option<String>> = out
            .annotations_with_graph()
            .map(|(_, _, _, g)| named(g))
            .collect();
        assert_eq!(
            annotation_graphs.len(),
            2,
            "both annotations must be emitted, got {annotation_graphs:?}"
        );
        assert!(
            annotation_graphs
                .iter()
                .all(|g| g.as_deref() == Some("http://ex/g")),
            "an annotation escaped the GRAPH block: {annotation_graphs:?}"
        );
        assert_eq!(
            out.quads().filter(|q| q.g.is_none()).count(),
            0,
            "nothing may be left behind in the default graph"
        );
    }

    #[test]
    fn plan_cache_memoizes_parse() {
        let mut cache = PlanCache::new();
        let q = "SELECT ?x WHERE { ?x ?p ?o }";
        let a = cache.prepare(q, None).expect("first");
        let b = cache.prepare(q, None).expect("second");
        // Same text → the same cached Arc.
        assert!(Arc::ptr_eq(&a, &b));
    }

    #[test]
    fn parse_error_becomes_diagnostic() {
        let ds = social();
        let engine = NativeSparqlEngine::new();
        let err = engine
            .query(
                &ds,
                SparqlRequest {
                    query: "this is not sparql",
                    base_iri: None,
                    substitutions: &[],
                },
            )
            .unwrap_err();
        assert_eq!(err.code, "native-sparql-query-parse");
    }

    // ── UPDATE seam (engine end-to-end) ────────────────────────────────────────

    /// A test-only resolver returning a fixed one-quad dataset for any LOAD source.
    struct TestResolver {
        ds: Arc<RdfDataset>,
    }
    impl GraphResolver for TestResolver {
        fn resolve(
            &self,
            _request: crate::update::GraphResolveRequest<'_>,
        ) -> Result<Arc<RdfDataset>, crate::update::LoadError> {
            Ok(self.ds.clone())
        }
    }

    fn loadable() -> Arc<RdfDataset> {
        // :loaded :p "v" .
        let mut b = RdfDatasetBuilder::new();
        let s = b.intern_iri("http://ex/loaded").unwrap();
        let p = b.intern_iri("http://ex/p").unwrap();
        let o = b.intern_literal(RdfLiteral::simple("v")).unwrap();
        b.push_quad(s, p, o, None).unwrap();
        b.freeze().expect("freeze loadable")
    }

    /// An empty default-graph dataset.
    fn empty() -> Arc<RdfDataset> {
        RdfDatasetBuilder::new().freeze().expect("freeze empty")
    }

    fn update(engine: &NativeSparqlEngine, ds: &mut Arc<RdfDataset>, query: &str) {
        engine
            .update(
                ds,
                SparqlRequest {
                    query,
                    base_iri: None,
                    substitutions: &[],
                },
            )
            .expect("update applies");
    }

    /// The effective quads as a comparable set of value tuples.
    fn quad_set(ds: &RdfDataset) -> std::collections::BTreeSet<String> {
        ds.quads()
            .map(|q| {
                format!(
                    "{:?}|{:?}|{:?}|{:?}",
                    ds.resolve(q.s),
                    ds.resolve(q.p),
                    ds.resolve(q.o),
                    q.g.map(|g| format!("{:?}", ds.resolve(g)))
                )
            })
            .collect()
    }

    #[test]
    fn insert_data_adds_quad() {
        let engine = NativeSparqlEngine::new();
        let mut ds = empty();
        update(
            &engine,
            &mut ds,
            "INSERT DATA { <http://ex/a> <http://ex/p> <http://ex/b> }",
        );
        assert_eq!(ds.quad_count(), 1);
        assert!(
            ds.as_ref()
                .term_id_by_value(&TermValue::Iri("http://ex/a".to_owned()))
                .is_some()
        );
    }

    #[test]
    fn delete_data_removes_quad() {
        let engine = NativeSparqlEngine::new();
        let mut ds = social();
        update(
            &engine,
            &mut ds,
            "DELETE DATA { <http://ex/a> <http://ex/knows> <http://ex/b> }",
        );
        // The :knows quad is gone; the :name quad survives.
        assert_eq!(ds.quad_count(), 1);
        assert!(
            ds.as_ref()
                .term_id_by_value(&TermValue::Iri("http://ex/knows".to_owned()))
                .is_none()
        );
    }

    #[test]
    fn delete_insert_where_rewrites() {
        let engine = NativeSparqlEngine::new();
        let mut ds = social();
        update(
            &engine,
            &mut ds,
            "DELETE { ?s <http://ex/knows> ?o } INSERT { ?s <http://ex/met> ?o } \
             WHERE { ?s <http://ex/knows> ?o }",
        );
        // :knows replaced by :met; :name untouched.
        assert!(
            ds.as_ref()
                .term_id_by_value(&TermValue::Iri("http://ex/knows".to_owned()))
                .is_none()
        );
        assert!(
            ds.as_ref()
                .term_id_by_value(&TermValue::Iri("http://ex/met".to_owned()))
                .is_some()
        );
        assert_eq!(ds.quad_count(), 2);
    }

    #[test]
    fn clear_default_empties_target() {
        let engine = NativeSparqlEngine::new();
        let mut ds = social();
        update(&engine, &mut ds, "CLEAR DEFAULT");
        assert_eq!(ds.quad_count(), 0);
    }

    #[test]
    fn load_with_resolver_inserts_resolved_quads() {
        let engine =
            NativeSparqlEngine::new().with_resolver(Arc::new(TestResolver { ds: loadable() }));
        let mut ds = empty();
        update(&engine, &mut ds, "LOAD <http://ex/doc>");
        assert_eq!(ds.quad_count(), 1);
        assert!(
            ds.as_ref()
                .term_id_by_value(&TermValue::Iri("http://ex/loaded".to_owned()))
                .is_some()
        );
    }

    #[test]
    fn load_without_resolver_is_a_hard_error() {
        let engine = NativeSparqlEngine::new();
        let mut ds = empty();
        let err = engine
            .update(
                &mut ds,
                SparqlRequest {
                    query: "LOAD <http://ex/doc>",
                    base_iri: None,
                    substitutions: &[],
                },
            )
            .unwrap_err();
        assert_eq!(err.code, "native-sparql-load-no-resolver");
    }

    #[test]
    fn load_silent_without_resolver_is_a_noop_ok() {
        let engine = NativeSparqlEngine::new();
        let mut ds = social();
        let before = ds.quad_count();
        update(&engine, &mut ds, "LOAD SILENT <http://example.org/doc>");
        assert_eq!(ds.quad_count(), before, "silent load no-ops");
    }

    /// `SILENT` swallows a source that fails — a resolver that cannot reach the
    /// document — as the no-op the standard gives it, while the same failure without
    /// `SILENT` fails the request.
    #[test]
    fn load_silent_with_a_failing_resolver_is_a_noop_ok() {
        struct Unreachable;
        impl GraphResolver for Unreachable {
            fn resolve(
                &self,
                request: crate::update::GraphResolveRequest<'_>,
            ) -> Result<Arc<RdfDataset>, crate::update::LoadError> {
                Err(crate::update::LoadError::Transport(format!(
                    "<{}> is unreachable",
                    request.iri
                )))
            }
        }
        let engine = NativeSparqlEngine::new().with_resolver(Arc::new(Unreachable));
        let mut ds = social();
        let before = quad_set(&ds);
        update(&engine, &mut ds, "LOAD SILENT <http://example.org/doc>");
        assert_eq!(quad_set(&ds), before, "silent load no-ops");
        let err = engine
            .update(
                &mut ds,
                SparqlRequest {
                    query: "LOAD <http://example.org/doc>",
                    base_iri: None,
                    substitutions: &[],
                },
            )
            .unwrap_err();
        assert!(err.message.contains("is unreachable"), "{}", err.message);
    }

    #[test]
    fn update_is_atomic_on_a_later_op_failure() {
        // A two-operation request whose FIRST op would insert and whose SECOND op
        // hard-fails (LOAD with no resolver). Branch-then-freeze atomicity
        // requires the whole request to roll back: the dataset must be byte-identical
        // (same quad set) to before, with the first op's INSERT NOT leaked.
        let engine = NativeSparqlEngine::new();
        let mut ds = social();
        let before = quad_set(&ds);

        let err = engine
            .update(
                &mut ds,
                SparqlRequest {
                    query: "INSERT DATA { <http://ex/x> <http://ex/y> <http://ex/z> } ; \
                            LOAD <http://ex/doc>",
                    base_iri: None,
                    substitutions: &[],
                },
            )
            .unwrap_err();
        assert_eq!(err.code, "native-sparql-load-no-resolver");

        let after = quad_set(&ds);
        assert_eq!(
            after, before,
            "the failed request left the dataset untouched"
        );
    }

    /// Regression guard: the UPDATE path must thread the SAME `EvalCtx` wiring the
    /// query path uses, so a `NOW()` bound inside a `DELETE/INSERT … WHERE` is the
    /// live wall clock — not some frozen/epoch default — mirroring
    /// `default_engine_now_is_current_wall_clock` but through `engine.update`.
    #[test]
    fn now_is_live_in_update_where() {
        let engine = NativeSparqlEngine::new();
        let mut ds = empty();
        update(
            &engine,
            &mut ds,
            "INSERT { <http://ex/s> <http://ex/p> ?n } WHERE { BIND(NOW() AS ?n) }",
        );
        let r = engine
            .query(
                &ds,
                SparqlRequest {
                    query: "SELECT (YEAR(?o) AS ?y) WHERE { <http://ex/s> <http://ex/p> ?o }",
                    base_iri: None,
                    substitutions: &[],
                },
            )
            .expect("query");
        match r {
            SparqlResult::Solutions { rows, .. } => {
                assert_eq!(rows.len(), 1);
                let year: i64 = render_cell(rows[0][0].as_ref())
                    .parse()
                    .expect("YEAR(?o) must render as an integer");
                assert!(
                    year >= 2025,
                    "NOW() inside an UPDATE WHERE must be the live wall clock, got year {year}"
                );
            }
            other => panic!("expected solutions, got {other:?}"),
        }
    }

    /// Regression guard: `heldIn` inside an UPDATE `WHERE` must see the engine's
    /// configured [`StandpointPredicates`] table, the same as the query path
    /// (`gmeow_namespace_and_predicate_table_flow_through_configuration`). If
    /// `engine::update` ever drops the table on the floor again, any `heldIn` in a
    /// `DELETE/INSERT … WHERE` hard-errors even on a standpoint-configured engine.
    #[test]
    fn heldin_in_update_where_uses_configured_standpoint_predicates() {
        let ds = gmeow_standpoint_ds();
        let configured_env = crate::extension_env::ExtensionEnv::over_options(ParserOptions {
            extension_fn_namespaces: vec![GMEOW_NS.to_owned()],
            property_fn_namespaces: Vec::new(),
            property_fn_iris: Vec::new(),
        })
        .expect("environment over declared parser options");
        let configured =
            NativeSparqlEngine::new().with_standpoint_predicates(StandpointPredicates::new(
                format!("{GMEOW_NS}accordingTo"),
                format!("{GMEOW_NS}sharpens"),
            ));
        let q = format!(
            "PREFIX gmeow: <{GMEOW_NS}>\n\
             INSERT {{ <http://ex/hit> <http://ex/in> <http://ex/T1> }} \
             WHERE {{ FILTER( gmeow:heldIn(<http://ex/r>, <http://ex/T1>) ) }}"
        );
        let mut configured_ds = Arc::clone(&ds);
        configured
            .update_with_options(
                &mut configured_ds,
                SparqlRequest {
                    query: &q,
                    base_iri: None,
                    substitutions: &[],
                },
                &QueryOptions {
                    env: &configured_env,
                    ..QueryOptions::EMPTY
                },
            )
            .expect("heldIn in an UPDATE WHERE must see the configured standpoint table");
        assert!(
            configured_ds
                .as_ref()
                .term_id_by_value(&TermValue::Iri("http://ex/hit".to_owned()))
                .is_some(),
            "the WHERE matched and the INSERT landed"
        );

        // Same UPDATE, unconfigured engine: heldIn hard-errors (never a silent default).
        let unconfigured = NativeSparqlEngine::new();
        let mut unconfigured_ds = Arc::clone(&ds);
        let err = unconfigured
            .update_with_options(
                &mut unconfigured_ds,
                SparqlRequest {
                    query: &q,
                    base_iri: None,
                    substitutions: &[],
                },
                &QueryOptions {
                    env: &configured_env,
                    ..QueryOptions::EMPTY
                },
            )
            .unwrap_err();
        assert_eq!(err.code, "native-sparql-heldin-unconfigured");
        assert!(
            err.message
                .contains("requires a standpoint predicate configuration"),
            "got: {}",
            err.message
        );
    }

    #[test]
    fn update_is_atomic_on_a_where_eval_failure() {
        // A second atomicity proof through a different failure mode: a modify whose
        // WHERE hits a SERVICE with no source (`native-sparql-service-unconfigured`)
        // after a successful INSERT. The INSERT must not leak.
        let engine = NativeSparqlEngine::new();
        let mut ds = empty();
        let before = quad_set(&ds);

        let err = engine
            .update(
                &mut ds,
                SparqlRequest {
                    query: "INSERT DATA { <http://ex/x> <http://ex/y> <http://ex/z> } ; \
                            DELETE { ?s <http://ex/p> ?o } \
                            WHERE { SERVICE <http://ex/svc> { ?s <http://ex/p> ?o } }",
                    base_iri: None,
                    substitutions: &[],
                },
            )
            .unwrap_err();
        assert_eq!(err.code, "native-sparql-service-unconfigured");
        assert_eq!(
            quad_set(&ds),
            before,
            "INSERT must not leak past the failure"
        );
    }

    #[test]
    fn update_parse_error_becomes_diagnostic() {
        let engine = NativeSparqlEngine::new();
        let mut ds = empty();
        let err = engine
            .update(
                &mut ds,
                SparqlRequest {
                    query: "this is not an update",
                    base_iri: None,
                    substitutions: &[],
                },
            )
            .unwrap_err();
        assert_eq!(err.code, "native-sparql-update-parse");
    }

    #[test]
    fn update_unrecognized_version_refused_and_applies_nothing() {
        // The mutating counterpart of the query-side admission refusal
        // (`crate::eval::tests`, or the query test just above): an UPDATE whose
        // prologue declares a `VERSION` this evaluator does not recognize must be
        // refused through the SAME `native-sparql-unsupported` diagnostic code the
        // query-side refusal uses, and — the load-bearing half — must
        // leave the dataset byte-for-byte unchanged. `Arc::ptr_eq` proves the handle
        // was never even re-frozen to an equal value.
        let engine = NativeSparqlEngine::new();
        let mut ds = empty();
        let before = Arc::clone(&ds);
        let before_quads = quad_set(&ds);
        let err = engine
            .update(
                &mut ds,
                SparqlRequest {
                    query: "VERSION \"9.9\" INSERT DATA { <http://ex/x> <http://ex/y> <http://ex/z> }",
                    base_iri: None,
                    substitutions: &[],
                },
            )
            .unwrap_err();
        assert_eq!(err.code, "native-sparql-unsupported");
        assert!(err.message.contains("VERSION \"9.9\""));
        assert!(
            Arc::ptr_eq(&before, &ds),
            "an unrecognized VERSION must not even re-freeze the dataset"
        );
        assert_eq!(quad_set(&ds), before_quads, "no mutation applied");
    }

    #[test]
    fn update_governed_unrecognized_version_refused_and_applies_nothing() {
        // The governed sibling: `update_governed` reports the SAME admission
        // refusal as an `Err`, not as a `GovernedUpdateOutcome::BudgetExhausted` —
        // an unrecognized `VERSION` is a request the evaluator does not know how to
        // honor at all, never a resource ceiling.
        let engine = NativeSparqlEngine::new();
        let mut ds = empty();
        let before = Arc::clone(&ds);
        let before_quads = quad_set(&ds);
        let err = engine
            .update_governed(
                &mut ds,
                SparqlRequest {
                    query: "VERSION \"9.9\" INSERT DATA { <http://ex/x> <http://ex/y> <http://ex/z> }",
                    base_iri: None,
                    substitutions: &[],
                },
                &QueryOptions::EMPTY,
                &QueryGovernors::UNBOUNDED,
            )
            .unwrap_err();
        assert_eq!(err.code, "native-sparql-unsupported");
        assert!(err.message.contains("VERSION \"9.9\""));
        assert!(
            Arc::ptr_eq(&before, &ds),
            "an unrecognized VERSION must not even re-freeze the dataset"
        );
        assert_eq!(quad_set(&ds), before_quads, "no mutation applied");
    }

    #[test]
    fn update_recognized_versions_still_execute() {
        // Both spellings this evaluator recognizes must run exactly as an
        // undeclared-version UPDATE would — admission only refuses `Other`.
        for version in ["1.2", "1.2-basic"] {
            let engine = NativeSparqlEngine::new();
            let mut ds = empty();
            update(
                &engine,
                &mut ds,
                &format!(
                    "VERSION \"{version}\" INSERT DATA {{ <http://ex/x> <http://ex/y> <http://ex/z> }}"
                ),
            );
            assert_eq!(
                ds.quad_count(),
                1,
                "VERSION {version:?} must evaluate the update normally"
            );
        }
    }

    #[test]
    fn engine_has_no_resolver_by_default() {
        assert!(NativeSparqlEngine::new().resolver.is_none());
        assert!(NativeSparqlEngine::default().resolver.is_none());
    }

    // ── configurable extension namespace + standpoint predicate table ─────────

    /// The gmeow ontology namespace — a deployment alias for the same closed
    /// extension-function set, with its own domain standpoint predicates.
    const GMEOW_NS: &str = "http://example.org/ns/gmeow/";

    /// A standpoint dataset in the GMEOW vocabulary: reifier `:r` held in `:T1`
    /// (via `gmeow:accordingTo`), and `:T1 gmeow:sharpens :T2`.
    fn gmeow_standpoint_ds() -> Arc<RdfDataset> {
        let mut b = RdfDatasetBuilder::new();
        let r = b.intern_iri("http://ex/r").unwrap();
        let s = b.intern_iri("http://ex/s").unwrap();
        let p = b.intern_iri("http://ex/p").unwrap();
        let o = b.intern_iri("http://ex/o").unwrap();
        let t1 = b.intern_iri("http://ex/T1").unwrap();
        let t2 = b.intern_iri("http://ex/T2").unwrap();
        let according_to = b.intern_iri(&format!("{GMEOW_NS}accordingTo")).unwrap();
        let sharpens = b.intern_iri(&format!("{GMEOW_NS}sharpens")).unwrap();
        let triple = b.intern_triple(s, p, o).unwrap();
        b.push_reifier(r, triple).unwrap();
        b.push_annotation(r, according_to, t1).unwrap();
        b.push_quad(t1, sharpens, t2, None).unwrap();
        b.freeze().expect("freeze")
    }

    /// The gmeow migration path end-to-end: the namespace alias flows through
    /// [`ParserOptions`] (so `gmeow:heldIn(...)` still parses) and the domain
    /// predicates flow through [`StandpointPredicates`] (so the evaluator reads
    /// `gmeow:accordingTo`/`gmeow:sharpens` from the data) — no engine constants.
    #[test]
    fn gmeow_namespace_and_predicate_table_flow_through_configuration() {
        let ds = gmeow_standpoint_ds();
        let env = crate::extension_env::ExtensionEnv::over_options(ParserOptions {
            extension_fn_namespaces: vec![GMEOW_NS.to_owned()],
            property_fn_namespaces: Vec::new(),
            property_fn_iris: Vec::new(),
        })
        .expect("environment over declared parser options");
        let engine =
            NativeSparqlEngine::new().with_standpoint_predicates(StandpointPredicates::new(
                format!("{GMEOW_NS}accordingTo"),
                format!("{GMEOW_NS}sharpens"),
            ));
        let ask = |standpoint: &str| {
            let q = format!(
                "PREFIX gmeow: <{GMEOW_NS}>\n\
                 ASK {{ FILTER( gmeow:heldIn(<http://ex/r>, <http://ex/{standpoint}>) ) }}"
            );
            let r = engine
                .query_with_options_view(
                    &ds,
                    SparqlRequest {
                        query: &q,
                        base_iri: None,
                        substitutions: &[],
                    },
                    &QueryOptions {
                        env: &env,
                        ..QueryOptions::EMPTY
                    },
                )
                .expect("query");
            matches!(r, SparqlResult::Boolean(true))
        };
        assert!(ask("T1"), "held directly in its vantage standpoint");
        assert!(ask("T2"), "held via the direct gmeow:sharpens edge");
        assert!(!ask("T9"), "not held in an unrelated standpoint");
    }

    #[test]
    fn held_in_without_a_predicate_table_is_a_hard_diagnostic() {
        // heldIn parses under a caller-configured namespace, but evaluation must
        // hard-fail when no standpoint predicate table is configured — never
        // guess a default.
        let ds = gmeow_standpoint_ds();
        let env = crate::extension_env::ExtensionEnv::over_options(ParserOptions {
            extension_fn_namespaces: vec![GMEOW_NS.to_owned()],
            property_fn_namespaces: Vec::new(),
            property_fn_iris: Vec::new(),
        })
        .expect("environment over declared parser options");
        let engine = NativeSparqlEngine::new();
        let q = format!(
            "PREFIX gmeow: <{GMEOW_NS}>\n\
             ASK {{ FILTER( gmeow:heldIn(<http://ex/r>, <http://ex/T1>) ) }}"
        );
        let err = engine
            .query_with_options_view(
                &ds,
                SparqlRequest {
                    query: &q,
                    base_iri: None,
                    substitutions: &[],
                },
                &QueryOptions {
                    env: &env,
                    ..QueryOptions::EMPTY
                },
            )
            .unwrap_err();
        assert_eq!(err.code, "native-sparql-heldin-unconfigured");
        assert!(
            err.message
                .contains("requires a standpoint predicate configuration"),
            "got: {}",
            err.message
        );
    }

    #[test]
    fn plan_cache_keys_on_the_extension_namespace_set() {
        // The SAME text under two namespace configurations must be two cache
        // entries — a gmeow-alias parse must not be served to a default parse.
        let mut cache = PlanCache::new();
        let q = format!(
            "PREFIX gmeow: <{GMEOW_NS}>\nSELECT (gmeow:listLength(?l) AS ?n) WHERE {{ ?s ?p ?l }}"
        );
        let with_alias = ParserOptions {
            extension_fn_namespaces: vec![GMEOW_NS.to_owned()],
            property_fn_namespaces: Vec::new(),
            property_fn_iris: Vec::new(),
        };
        let a = cache
            .prepare_with(&q, None, &with_alias)
            .expect("parse with the alias configured");
        // Under the DEFAULT options the gmeow IRI is a plain custom function.
        let b = cache
            .prepare_with(&q, None, &ParserOptions::default())
            .expect("parse without the alias");
        assert!(
            !Arc::ptr_eq(&a, &b),
            "different namespace configurations must not share a cache entry"
        );
    }

    #[test]
    fn plan_cache_keys_on_the_property_function_exact_iri_set() {
        // Two configurations that agree on everything else — same text, same base,
        // same extension/namespace sets, same registry — but differ only in
        // `property_fn_iris` must not share a cache entry: one recognizes the
        // predicate as a call (and resolves/feasibility-orders it against the
        // registry), the other reads the very same text as an ordinary triple
        // pattern. Sharing a plan would hand one host's algebra to the other.
        let mut cache = PlanCache::new();
        let iri = format!("{GMEOW_NS}rel");
        let q = format!("SELECT ?s ?o WHERE {{ ?s <{iri}> ?o }}");

        let mut registry = crate::property_fn::PropertyFunctionRegistry::new();
        registry.register(
            iri.clone(),
            Arc::new(
                crate::property_fn::MemoryRelation::new(1, 1, vec![])
                    .expect("an empty table is a valid one-in-one-out relation"),
            ),
        );

        let with_exact_iri = ParserOptions {
            extension_fn_namespaces: Vec::new(),
            property_fn_namespaces: Vec::new(),
            property_fn_iris: vec![iri],
        };
        let a = cache
            .prepare_with_relations(
                &q,
                None,
                &with_exact_iri,
                &registry,
                &crate::agg_fn::AggregateRegistry::EMPTY,
            )
            .expect("parse with the exact IRI recognized and resolved against the registry");
        // Under the DEFAULT options the same predicate is an ordinary triple.
        let b = cache
            .prepare_with_relations(
                &q,
                None,
                &ParserOptions::default(),
                &registry,
                &crate::agg_fn::AggregateRegistry::EMPTY,
            )
            .expect("parse without the exact IRI configured");
        assert!(
            !Arc::ptr_eq(&a, &b),
            "different property_fn_iris configurations must not share a cache entry"
        );
        let Query::Select {
            pattern: b_pattern, ..
        } = &b.query
        else {
            panic!("a SELECT's algebra root is a Select, got {:?}", b.query);
        };
        let GraphPattern::Project { inner: b_inner, .. } = b_pattern else {
            panic!("a SELECT's algebra root is a Project, got {b_pattern:?}");
        };
        assert!(
            matches!(&**b_inner, GraphPattern::Bgp { .. }),
            "without property_fn_iris the predicate stays an ordinary BGP triple: {b_inner:?}"
        );
        let Query::Select {
            pattern: a_pattern, ..
        } = &a.query
        else {
            panic!("a SELECT's algebra root is a Select, got {:?}", a.query);
        };
        let GraphPattern::Project { inner: a_inner, .. } = a_pattern else {
            panic!("a SELECT's algebra root is a Project, got {a_pattern:?}");
        };
        assert!(
            matches!(&**a_inner, GraphPattern::PropertyFunction(_)),
            "with property_fn_iris configured the predicate becomes a call: {a_inner:?}"
        );
    }

    /// Pins that `QueryOptions`'s three registries being non-optional
    /// (`&Registry`, `AggregateRegistry::EMPTY`/`PropertyFunctionRegistry::EMPTY`
    /// standing in for an absent registry) does not weaken
    /// [`check_plan_matches_relations`]'s plan-identity guard. Three cases:
    ///
    /// 1. A plan prepared under no registry at all, evaluated under
    ///    [`QueryOptions::EMPTY`] (the canonical empty registries): must MATCH —
    ///    this is the ordinary registry-free path every query has always taken.
    /// 2. The SAME plan, evaluated under INDEPENDENTLY constructed, still-empty
    ///    registries (a different instance than the `EMPTY` constant): must ALSO
    ///    match — an empty registry resolves no IRI regardless of which instance
    ///    is asked, so no plan's admitted behavior can depend on which one it was
    ///    prepared against (see [`crate::registry_id::RegistryId::EMPTY`]'s docs).
    /// 3. The SAME plan, evaluated under a REGISTERED (non-empty) relation: must
    ///    be REFUSED — sharing `EMPTY`'s reserved instance id across every empty
    ///    registry must never let a genuinely different, non-empty registry be
    ///    mistaken for it.
    #[test]
    fn h12_empty_registries_are_interchangeable_but_a_real_one_is_still_distinct() {
        let query = "SELECT ?s WHERE { ?s <http://example.org/p> ?o }";
        let mut cache = PlanCache::new();
        let prepared = cache
            .prepare_with(query, None, &ParserOptions::default())
            .expect("parses under no registry at all");

        assert!(
            check_plan_matches_relations(
                &prepared,
                &QueryOptions::EMPTY,
                &crate::DetHashSet::default()
            )
            .is_ok(),
            "a plan prepared registry-free must match QueryOptions::EMPTY"
        );

        let fresh_relations = crate::property_fn::PropertyFunctionRegistry::new();
        let fresh_aggregates = crate::agg_fn::AggregateRegistry::default();
        assert!(
            check_plan_matches_relations(
                &prepared,
                &QueryOptions {
                    env: &crate::extension_env::ExtensionEnv::new(
                        ParserOptions::default(),
                        fresh_relations,
                        fresh_aggregates,
                    )
                    .expect("the fixture declarations read cleanly"),
                    ..QueryOptions::EMPTY
                },
                &crate::DetHashSet::default()
            )
            .is_ok(),
            "an independently constructed EMPTY registry must be interchangeable with EMPTY"
        );

        let mut real_relations = crate::property_fn::PropertyFunctionRegistry::new();
        real_relations.register(
            "http://example.org/rel",
            Arc::new(
                crate::property_fn::MemoryRelation::new(1, 1, vec![])
                    .expect("an empty table is a valid one-in-one-out relation"),
            ),
        );
        assert!(
            check_plan_matches_relations(
                &prepared,
                &QueryOptions {
                    env: &crate::extension_env::ExtensionEnv::over_relations(
                        real_relations.clone()
                    )
                    .expect("the fixture declarations read cleanly"),
                    ..QueryOptions::EMPTY
                },
                &crate::DetHashSet::default()
            )
            .is_err(),
            "plan identity must still refuse a genuinely different, non-empty registry"
        );
    }

    /// `SELECT ?o WHERE { <http://ex/a> `predicate` ?o }` as caller-built algebra,
    /// with `predicate` spelled verbatim and NOT checked on the way in.
    ///
    /// `NamedNode::new_unchecked` is the point: an algebra assembled by a compiler
    /// rather than by the parser is exactly the input
    /// [`purrdf_sparql_algebra::Query::validate`] exists to admit or refuse, so the
    /// fixture has to be able to spell a predicate the parser could never produce.
    fn select_over_predicate(predicate: &str) -> Query {
        use purrdf_sparql_algebra::{
            NamedNode, NamedNodePattern, QueryDataset, TermPattern, TriplePattern, Variable,
        };
        let object = Variable::new("o");
        Query::Select {
            pattern: GraphPattern::Project {
                inner: Child::new(GraphPattern::Bgp {
                    patterns: vec![TriplePattern {
                        subject: TermPattern::NamedNode(NamedNode::new_unchecked("http://ex/a")),
                        predicate: NamedNodePattern::NamedNode(NamedNode::new_unchecked(predicate)),
                        object: TermPattern::Variable(object.clone()),
                    }],
                }),
                variables: vec![object],
            },
            dataset: QueryDataset::default(),
            base_iri: None,
            version: None,
        }
    }

    /// **The IRI admission in `Query::validate` still refuses what it refused and
    /// still accepts what it accepted — and the accepted one still answers.**
    ///
    /// `validate`'s IRI check stopped building an owned `purrdf_iri::Iri` per IRI in
    /// the query and now asks `purrdf_iri::is_absolute`, which runs the identical
    /// grammar over a borrow. That is an ALLOCATION change, and the way an
    /// allocation change goes wrong is by quietly becoming a VALIDATION change — a
    /// refusal that looks like strictness and is a bug. A test that only drove the
    /// rejected case would pass just as happily if the new path refused everything.
    ///
    /// So three cases, and the middle one is the one that matters:
    ///
    /// 1. a **relative** predicate IRI — must still be refused, by name;
    /// 2. the **neighbouring absolute** one, differing only by its scheme and
    ///    authority — must still be admitted, and the admitted plan is then
    ///    EVALUATED and its row inspected, so "admitted" cannot stand in for
    ///    "admitted and then silently answered nothing";
    /// 3. a **malformed** absolute one (`<` is not legal in a path) — must still be
    ///    refused by the grammar rather than waved through, since a scan that
    ///    stopped at the scheme would accept it.
    #[test]
    fn the_borrowed_iri_scan_refuses_and_accepts_exactly_what_the_owned_one_did() {
        let relative =
            PreparedQuery::rewritten(select_over_predicate("knows"), &QueryOptions::EMPTY)
                .expect_err("a relative predicate IRI is not evaluable algebra");
        assert!(
            relative
                .to_string()
                .contains("relative IRI in query algebra"),
            "the relative case must still be refused BY NAME, not by some other \
             failure that happens to be an error: {relative}"
        );

        let malformed = PreparedQuery::rewritten(
            select_over_predicate("http://ex/<bad>"),
            &QueryOptions::EMPTY,
        )
        .expect_err("`<` is not a legal path character, scheme or no scheme");

        // The neighbour that must still work, and must still ANSWER. The fixture's
        // `:a :knows :b` is the row; a validator that had started over-refusing
        // would fail at `expect`, and one that had started admitting-but-dropping
        // would fail on the row.
        let prepared = PreparedQuery::rewritten(
            select_over_predicate("http://ex/knows"),
            &QueryOptions::EMPTY,
        )
        .unwrap_or_else(|e| {
            panic!(
                "the absolute neighbour of the refused predicate must still be \
                 admitted — over-refusal is the mirror of the silent drop, and the \
                 malformed case above ({malformed}) proves nothing on its own: {e}"
            )
        });
        let answer = NativeSparqlEngine::new()
            .query_prepared(&social(), &prepared, &[], &QueryOptions::EMPTY)
            .expect("the admitted plan evaluates");
        let SparqlResult::Solutions { rows, .. } = answer else {
            panic!("a SELECT answers with solutions, got {answer:?}");
        };
        assert_eq!(
            rows.len(),
            1,
            "the accepted query must still produce its real answer — one `:a :knows :b` \
             row — rather than merely being accepted: {rows:?}"
        );
    }

    /// Prepared algebra revalidation publishes the IRI refusal and keeps its
    /// grant with the diagnostic after all validation scratch has been dropped.
    #[test]
    fn revalidation_retains_the_iri_refusal_under_its_original_grant() {
        use crate::workspace::{LexicalFrame, owned_row_regressions::account};
        use purrdf_lex::allocation::Memory;
        use purrdf_sparql_algebra::ValidationError;
        use std::sync::atomic::Ordering;

        let (workspace, ledger, base) = account(65_536);
        let capability = workspace.capability();
        let mut frame = LexicalFrame::new(&capability);
        let mut memory = Memory::new(&mut frame);
        let valid = select_over_predicate("http://ex/knows");
        admit_structure_with_memory::<true>(&valid, &mut memory).expect("absolute predicate");

        let invalid = select_over_predicate("http://ex/<bad>");
        let admitted = memory.admitted_bytes();
        let failure = admit_structure_with_memory::<true>(&invalid, &mut memory)
            .expect_err("malformed predicate");
        let validation = std::error::Error::source(&failure)
            .and_then(std::error::Error::source)
            .and_then(<dyn std::error::Error>::downcast_ref::<ValidationError>);
        assert!(matches!(validation, Some(ValidationError::Iri(_))));
        let EvaluationFailure::RetainedDiagnostic(report) = failure else {
            panic!("validation failure must retain its diagnostic");
        };
        assert_eq!(report.code, "native-sparql-algebra");
        assert_eq!(memory.admitted_bytes(), admitted);
        assert!(ledger.live.load(Ordering::Relaxed) > base);
        drop(report);
        drop(frame);
        assert_eq!(ledger.live.load(Ordering::Relaxed), base);
    }

    /// **The evaluation's depth guard measures the stack the evaluation runs on: a plan
    /// admitted on one thread answers on a thread with room for it, and the same plan
    /// is the typed stack refusal on a thread without.**
    ///
    /// [`check_plan_soundness`] used to run
    /// [`crate::governor::soundness::validate_graph_pattern_depth`] on every
    /// evaluation of a `&PreparedQuery`, and [`crate::eval::prepare_query_context`]
    /// ran it again inside that same evaluation. One of the two went, and the survivor
    /// is the one inside the evaluation, which is the only place the stack the plan is
    /// walked on can be measured. Relocating the walk to [`admit_algebra_with`] once turned
    /// PREPARING a flat `OPTIONAL {} OPTIONAL {} …` spine into a refusal —
    /// `prepared_admission.rs` states that spine as an acceptance the crate keeps. So
    /// this test drives the boundary through the door that decides it, EVALUATION, on
    /// two threads, and the admitted side is checked for its answer rather than for
    /// merely not erroring.
    #[test]
    fn the_evaluation_measures_the_stack_it_runs_on() {
        use purrdf_sparql_algebra::{
            NamedNode, NamedNodePattern, QueryDataset, TermPattern, TriplePattern, Variable,
        };
        /// `depth` nested `Project`s over `:a :knows ?o`, projecting `?o` throughout.
        fn nested(depth: usize) -> Query {
            let object = Variable::new("o");
            let mut pattern = GraphPattern::Bgp {
                patterns: vec![TriplePattern {
                    subject: TermPattern::NamedNode(NamedNode::new_unchecked("http://ex/a")),
                    predicate: NamedNodePattern::NamedNode(NamedNode::new_unchecked(
                        "http://ex/knows",
                    )),
                    object: TermPattern::Variable(object.clone()),
                }],
            };
            for _ in 1..depth {
                pattern = GraphPattern::Project {
                    inner: Child::new(pattern),
                    variables: vec![object.clone()],
                };
            }
            Query::Select {
                pattern,
                dataset: QueryDataset::default(),
                base_iri: None,
                version: None,
            }
        }

        purrdf_stack::on_stack(256 * 1024 * 1024, || {
            let engine = NativeSparqlEngine::new();
            // A thousand levels, eight times the count the evaluator used to
            // refuse past, prepare and ANSWER where the stack holds them.
            let admitted = PreparedQuery::rewritten(nested(1_000), &QueryOptions::EMPTY)
                .expect("a thousand nested levels prepare");
            let answer = engine
                .query_prepared(&social(), &admitted, &[], &QueryOptions::EMPTY)
                .expect("a thousand nested levels evaluate");
            let SparqlResult::Solutions { rows, .. } = answer else {
                panic!("a SELECT answers with solutions, got {answer:?}");
            };
            assert_eq!(
                rows.len(),
                1,
                "the admitted plan produces its real `:a :knows :b` row: {rows:?}"
            );

            // Ten thousand levels prepare here too — admission is this thread's
            // measure — but their walks need 5 MB at the admission's 512-byte charge,
            // more than the C library hands a 256 KiB request, so the same plan
            // evaluated there is the evaluation's own typed stack refusal. The
            // plan is built and dropped here, where its drop fits.
            let tall = PreparedQuery::rewritten(nested(10_000), &QueryOptions::EMPTY)
                .expect("ten thousand nested levels prepare on a large stack");
            let refused = purrdf_stack::on_stack_scoped(256 * 1024, || {
                NativeSparqlEngine::new().query_prepared(
                    &social(),
                    &tall,
                    &[],
                    &QueryOptions::EMPTY,
                )
            })
            .expect("the small stack runs the evaluation")
            .expect_err("a plan too tall for the evaluating thread's stack is refused");
            assert_eq!(
                refused.code,
                crate::EvalError::STACK_EXHAUSTED_CODE,
                "the refusal is the evaluation's stack refusal: {refused}"
            );
        })
        .expect("spawn");
    }

    /// A one-in-one-out relation whose declared [`Volatility`](crate::Volatility) is the
    /// only thing the constructor varies — built to prove that the registry fingerprint
    /// (and therefore the plan cache, and the governed receipt) is sensitive to
    /// volatility rather than only to arity and declared modes.
    #[derive(Debug)]
    struct FixedVolatilityRelation {
        volatility: crate::Volatility,
        modes: [crate::BindingPattern; 1],
    }

    impl FixedVolatilityRelation {
        fn new(volatility: crate::Volatility) -> Self {
            let arity = crate::PfArity::new(1, 1);
            Self {
                volatility,
                modes: [arity.all_free_mode()],
            }
        }
    }

    /// The empty cursor `FixedVolatilityRelation::open` hands out: these fixtures exist
    /// to be registered and described, never dispatched.
    struct EmptyCursor;

    impl crate::PfCursor for EmptyCursor {
        fn next(&mut self) -> Result<Option<crate::property_fn::PfRow>, crate::EvalError> {
            Ok(None)
        }
    }

    impl crate::property_fn::PropertyFunction for FixedVolatilityRelation {
        fn volatility(&self) -> crate::Volatility {
            self.volatility
        }

        fn arity(&self) -> crate::PfArity {
            crate::PfArity::new(1, 1)
        }

        fn modes(&self) -> &[crate::BindingPattern] {
            &self.modes
        }

        fn rows_per_invocation(&self, _mode: crate::BindingPattern) -> u64 {
            0
        }

        fn open<'cursor>(
            &self,
            _args: &crate::PfArgs<'_>,
            _ceiling: Option<u64>,
        ) -> Result<Box<dyn crate::PfCursor + 'cursor>, crate::EvalError>
        where
            Self: 'cursor,
        {
            Ok(Box::new(EmptyCursor))
        }
    }

    /// Registry fingerprint: two registries that agree on IRI, arity, and every
    /// declared mode — differing ONLY in volatility — must not share a plan-cache entry.
    ///
    /// Volatility is not read by the feasibility-ordering pass at all (it decides
    /// whether a call may run on a fork-join worker, an EVALUATION-time question), so
    /// before this fingerprint carried it, two such registries planned identically AND
    /// shared a cache slot — silently handing one registry's plan to a call the other
    /// registry declared unsafe to parallelize.
    #[test]
    fn plan_cache_keys_on_registry_volatility() {
        let mut cache = PlanCache::new();
        let iri = format!("{GMEOW_NS}rel");
        let q = format!("SELECT ?s ?o WHERE {{ ?s <{iri}> ?o }}");
        let options = ParserOptions {
            extension_fn_namespaces: Vec::new(),
            property_fn_namespaces: Vec::new(),
            property_fn_iris: vec![iri.clone()],
        };

        let mut stable = crate::property_fn::PropertyFunctionRegistry::new();
        stable.register(
            iri.clone(),
            Arc::new(FixedVolatilityRelation::new(crate::Volatility::Stable)),
        );
        let mut volatile = crate::property_fn::PropertyFunctionRegistry::new();
        volatile.register(
            iri,
            Arc::new(FixedVolatilityRelation::new(crate::Volatility::Volatile)),
        );

        assert_ne!(
            crate::property_fn_plan::registry_fingerprint(&stable).expect("no panic"),
            crate::property_fn_plan::registry_fingerprint(&volatile).expect("no panic"),
            "the fingerprint itself must be sensitive to volatility"
        );

        let a = cache
            .prepare_with_relations(
                &q,
                None,
                &options,
                &stable,
                &crate::agg_fn::AggregateRegistry::EMPTY,
            )
            .expect("the stable registry admits and plans the call");
        let b = cache
            .prepare_with_relations(
                &q,
                None,
                &options,
                &volatile,
                &crate::agg_fn::AggregateRegistry::EMPTY,
            )
            .expect("the volatile registry admits and plans the call");
        assert!(
            !Arc::ptr_eq(&a, &b),
            "registries differing only in declared volatility must not share a cache entry"
        );
    }

    /// Governed receipt: two relation implementations registered under the SAME
    /// IRI, differing only in declared volatility, must produce DISTINGUISHABLE governed
    /// receipts and distinguishable explanations — never bytes that could be mistaken for
    /// the same execution.
    #[test]
    fn same_iri_different_volatility_produces_distinguishable_governed_receipts() {
        let ds = subst_ds();
        let engine = NativeSparqlEngine::new();
        let iri = "http://example.org/rel/shared";
        let query = format!("SELECT ?s ?o WHERE {{ ?s <{iri}> ?o }}");

        let mut stable = crate::property_fn::PropertyFunctionRegistry::new();
        stable.register(
            iri,
            Arc::new(FixedVolatilityRelation::new(crate::Volatility::Stable)),
        );
        let mut volatile = crate::property_fn::PropertyFunctionRegistry::new();
        volatile.register(
            iri,
            Arc::new(FixedVolatilityRelation::new(crate::Volatility::Volatile)),
        );

        let request = || SparqlRequest {
            query: query.as_str(),
            base_iri: None,
            substitutions: &[],
        };
        let run = |registry: &crate::property_fn::PropertyFunctionRegistry<'_>| {
            engine
                .query_governed(
                    &ds,
                    request(),
                    &QueryOptions {
                        env: &crate::extension_env::ExtensionEnv::over_relations(registry.clone())
                            .expect("the fixture declarations read cleanly"),
                        ..QueryOptions::EMPTY
                    },
                    &QueryGovernors::METERED,
                )
                .expect("METERED bounds nothing, so both registries must admit and complete")
        };
        let stable_outcome = run(&stable);
        let volatile_outcome = run(&volatile);

        assert_ne!(
            stable_outcome.relations().fingerprint,
            volatile_outcome.relations().fingerprint,
            "two registries differing only in volatility must not carry the same \
             governed-receipt identity"
        );
        assert_eq!(
            stable_outcome.relations().iris,
            volatile_outcome.relations().iris,
            "the IRI list itself is identical — only the fingerprint tells them apart"
        );

        // The explain surface must disagree the same way.
        let explain = |registry: &crate::property_fn::PropertyFunctionRegistry<'_>| {
            engine
                .explain_query_with_options(
                    &ds,
                    &query,
                    None,
                    &QueryOptions {
                        env: &crate::extension_env::ExtensionEnv::over_relations(registry.clone())
                            .expect("the fixture declarations read cleanly"),
                        ..QueryOptions::EMPTY
                    },
                )
                .expect("explain")
        };
        assert_ne!(
            explain(&stable).render(),
            explain(&volatile).render(),
            "two relation impls sharing an IRI must not render as the same explanation"
        );
    }

    // ── exotic aggregation ────────────────────────────────────────────────────

    use purrdf_xsd::datatype::XSD_INTEGER as XSD_INT;

    /// A dataset for grouping/aggregation:
    /// `:r1 :a 1 ; :b 2`, `:r2 :a 1 ; :b 2`, `:r3 :a 2 ; :b 3`.
    fn numbers() -> Arc<RdfDataset> {
        let mut b = RdfDatasetBuilder::new();
        let pa = b.intern_iri("http://ex/a").unwrap();
        let pb = b.intern_iri("http://ex/b").unwrap();
        let int = |b: &mut RdfDatasetBuilder, n: &str| {
            b.intern_literal(RdfLiteral::typed(n.to_owned(), XSD_INT.to_owned()))
                .unwrap()
        };
        for (subj, a, bv) in [("r1", "1", "2"), ("r2", "1", "2"), ("r3", "2", "3")] {
            let s = b.intern_iri(&format!("http://ex/{subj}")).unwrap();
            let av = int(&mut b, a);
            b.push_quad(s, pa, av, None).unwrap();
            let bvv = int(&mut b, bv);
            b.push_quad(s, pb, bvv, None).unwrap();
        }
        b.freeze().expect("freeze")
    }

    /// Render a result's rows as a sorted `Vec<Vec<String>>` for stable multiset
    /// comparison (IRIs as `<iri>`, literals as their lexical form).
    fn sorted_rows(result: SparqlResult) -> Vec<Vec<String>> {
        match result {
            SparqlResult::Solutions { rows, .. } => {
                let mut out: Vec<Vec<String>> = rows
                    .iter()
                    .map(|r| r.iter().map(|c| render_cell(c.as_ref())).collect())
                    .collect();
                out.sort();
                out
            }
            other => panic!("expected solutions, got {other:?}"),
        }
    }

    fn render_cell(cell: Option<&TermValue>) -> String {
        match cell {
            None => "UNBOUND".to_owned(),
            Some(TermValue::Iri(i)) => format!("<{i}>"),
            Some(TermValue::Literal { lexical_form, .. }) => lexical_form.clone(),
            Some(TermValue::Blank { label, .. }) => format!("_:{label}"),
            Some(TermValue::Triple { .. }) => "<<triple>>".to_owned(),
        }
    }

    #[test]
    fn group_by_expression_with_as_binding() {
        // ?a+?b ∈ {3 (×2), 5 (×1)} → two groups counted.
        let r = run_on(
            &numbers(),
            "SELECT ?z (COUNT(*) AS ?c) WHERE { ?r <http://ex/a> ?a . ?r <http://ex/b> ?b } \
             GROUP BY (?a + ?b AS ?z)",
        );
        assert_eq!(sorted_rows(r), vec![vec!["3", "2"], vec!["5", "1"]]);
    }

    #[test]
    fn group_by_expression_without_projecting_the_synthetic_var() {
        // Selecting ONLY the aggregate must not leak the grouping column.
        let r = run_on(
            &numbers(),
            "SELECT (COUNT(*) AS ?c) WHERE { ?r <http://ex/a> ?a . ?r <http://ex/b> ?b } \
             GROUP BY (?a + ?b AS ?z)",
        );
        // Two groups → two count rows, single column each.
        assert_eq!(sorted_rows(r), vec![vec!["1"], vec!["2"]]);
    }

    #[test]
    fn group_by_bare_builtin_expression() {
        // `GROUP BY STR(?a)` (no AS → anonymous key) groups by the string form of
        // ?a ∈ {"1","1","2"} → two groups of sizes 2 and 1. The key is not
        // user-visible, so only the aggregate is projected.
        let r = run_on(
            &numbers(),
            "SELECT (COUNT(*) AS ?c) WHERE { ?r <http://ex/a> ?a } GROUP BY STR(?a)",
        );
        assert_eq!(sorted_rows(r), vec![vec!["1"], vec!["2"]]);
    }

    /// GROUP_CONCAT's deterministic reading (see `crate::modifier`'s "Aggregate
    /// semantics" docs): concatenation follows INPUT ROW ORDER, not "some
    /// order" — `numbers()` pushes `r1`(?a=1), `r2`(?a=1), `r3`(?a=2), in that
    /// order, and a single-pattern BGP scan visits them in insertion order, so
    /// the exact result is pinned to `"1|1|2"`.
    #[test]
    fn group_concat_with_separator() {
        let r = run_on(
            &numbers(),
            "SELECT (GROUP_CONCAT(?a; SEPARATOR=\"|\") AS ?g) \
             WHERE { ?r <http://ex/a> ?a }",
        );
        match r {
            SparqlResult::Solutions { rows, .. } => {
                assert_eq!(rows.len(), 1);
                let Some(TermValue::Literal { lexical_form, .. }) = &rows[0][0] else {
                    panic!("expected a literal");
                };
                assert_eq!(lexical_form, "1|1|2", "input-row-order concatenation");
            }
            other => panic!("expected solutions, got {other:?}"),
        }
    }

    /// `DISTINCT` keeps the FIRST occurrence in row order (§18.6.1's `Dedup`):
    /// `numbers()`'s ?a sequence is `1, 1, 2` — the duplicate second `1` is
    /// dropped, leaving `"1|2"`, never `"2|1"`.
    #[test]
    fn group_concat_distinct_keeps_first_occurrence_in_row_order() {
        let r = run_on(
            &numbers(),
            "SELECT (GROUP_CONCAT(DISTINCT ?a; SEPARATOR=\"|\") AS ?g) \
             WHERE { ?r <http://ex/a> ?a }",
        );
        match r {
            SparqlResult::Solutions { rows, .. } => {
                assert_eq!(rows.len(), 1);
                let Some(TermValue::Literal { lexical_form, .. }) = &rows[0][0] else {
                    panic!("expected a literal");
                };
                assert_eq!(lexical_form, "1|2", "first occurrence per distinct value");
            }
            other => panic!("expected solutions, got {other:?}"),
        }
    }

    /// Multi-group exact-string pin: two categories, each with its own row
    /// order, each group's GROUP_CONCAT concatenates ONLY its own rows in
    /// THEIR first-seen/inner-operator order — groups themselves in
    /// first-seen order (`cat/A` before `cat/B`, since `A`'s first row
    /// precedes `B`'s first row in the insertion order below).
    #[test]
    fn group_concat_multi_group_exact_order() {
        use purrdf_core::{RdfDatasetBuilder, RdfLiteral};
        let mut b = RdfDatasetBuilder::new();
        let cat = b.intern_iri("http://ex/cat").unwrap();
        let item = b.intern_iri("http://ex/item").unwrap();
        let a = b.intern_iri("http://ex/A").unwrap();
        let bb = b.intern_iri("http://ex/B").unwrap();
        // Row order: (A,"x"),(B,"p"),(A,"y"),(B,"q"),(A,"z").
        for (subj, catv, val) in [
            ("s1", a, "x"),
            ("s2", bb, "p"),
            ("s3", a, "y"),
            ("s4", bb, "q"),
            ("s5", a, "z"),
        ] {
            let s = b.intern_iri(&format!("http://ex/{subj}")).unwrap();
            b.push_quad(s, cat, catv, None).unwrap();
            let v = b.intern_literal(RdfLiteral::simple(val)).unwrap();
            b.push_quad(s, item, v, None).unwrap();
        }
        let ds = b.freeze().expect("freeze");
        let r = run_on(
            &ds,
            "SELECT ?c (GROUP_CONCAT(?v; SEPARATOR=\",\") AS ?g) \
             WHERE { ?s <http://ex/cat> ?c . ?s <http://ex/item> ?v } \
             GROUP BY ?c",
        );
        match r {
            SparqlResult::Solutions { rows, .. } => {
                assert_eq!(rows.len(), 2);
                let render = |cell: &Option<TermValue>| match cell {
                    Some(TermValue::Iri(iri)) => iri.clone(),
                    Some(TermValue::Literal { lexical_form, .. }) => lexical_form.clone(),
                    other => format!("{other:?}"),
                };
                let mut got: Vec<(String, String)> = rows
                    .iter()
                    .map(|r| (render(&r[0]), render(&r[1])))
                    .collect();
                got.sort();
                assert_eq!(
                    got,
                    vec![
                        ("http://ex/A".to_owned(), "x,y,z".to_owned()),
                        ("http://ex/B".to_owned(), "p,q".to_owned()),
                    ]
                );
            }
            other => panic!("expected solutions, got {other:?}"),
        }
    }

    /// A group containing a blank node poisons GROUP_CONCAT to unbound — a
    /// blank node has no lexical form, and `STR()` of one is a SPARQL type
    /// error, so this crate's owned reading treats it like SUM/AVG's poison-
    /// on-non-numeric rather than silently dropping the value (see
    /// `crate::modifier::lexical_of`'s docs). No W3C conformance case exercises
    /// GROUP_CONCAT over a blank node (verified against the frozen corpus), so
    /// this decision has no upstream evidence to reconcile against.
    #[test]
    fn group_concat_over_blank_node_poisons_to_unbound() {
        use purrdf_core::{BlankScope, RdfDatasetBuilder, RdfLiteral};
        let mut b = RdfDatasetBuilder::new();
        let item = b.intern_iri("http://ex/item").unwrap();
        let s = b.intern_iri("http://ex/s").unwrap();
        let lit = b.intern_literal(RdfLiteral::simple("lit1")).unwrap();
        let bn = b.intern_blank("bn", BlankScope::DEFAULT).unwrap();
        b.push_quad(s, item, lit, None).unwrap();
        b.push_quad(s, item, bn, None).unwrap();
        let ds = b.freeze().expect("freeze");
        let r = run_on(
            &ds,
            "SELECT (GROUP_CONCAT(?v; SEPARATOR=\"|\") AS ?g) WHERE { <http://ex/s> <http://ex/item> ?v }",
        );
        match r {
            SparqlResult::Solutions { rows, .. } => {
                assert_eq!(rows.len(), 1);
                assert!(
                    rows[0][0].is_none(),
                    "GROUP_CONCAT over a blank node must be unbound, got {:?}",
                    rows[0][0]
                );
            }
            other => panic!("expected solutions, got {other:?}"),
        }
    }

    /// A group containing an RDF-star triple term likewise poisons
    /// GROUP_CONCAT to unbound — same reasoning as the blank-node case above.
    #[test]
    fn group_concat_over_triple_term_poisons_to_unbound() {
        let ds = numbers();
        let r = run_on(
            &ds,
            "PREFIX ex: <http://ex/> \
             SELECT (GROUP_CONCAT(?v; SEPARATOR=\"|\") AS ?g) WHERE { \
               VALUES ?v { \"lit1\" <<ex:s ex:p ex:o>> } \
             }",
        );
        match r {
            SparqlResult::Solutions { rows, .. } => {
                assert_eq!(rows.len(), 1);
                assert!(
                    rows[0][0].is_none(),
                    "GROUP_CONCAT over a triple term must be unbound, got {:?}",
                    rows[0][0]
                );
            }
            other => panic!("expected solutions, got {other:?}"),
        }
    }

    /// `MIN`/`MAX` over a group mixing every term kind — a plain literal, an
    /// `xsd:integer`, an IRI, and an RDF-star triple term — order per the
    /// SPARQL `ORDER BY` total order (§15.1), exactly as SPARQL 1.2 §18.6.1.5
    /// (`Min`) / §18.6.1.6 (`Max`) define them ("ordered as per the ORDER BY
    /// ASC/DESC clause" then take the first element): kind rank blank < IRI <
    /// literal < triple, so `MIN` (ascending) picks the IRI (the lowest-ranked
    /// bound kind present) and `MAX` (descending) picks the triple term (the
    /// highest-ranked). See `crate::modifier`'s "Aggregate semantics" docs,
    /// `MIN`/`MAX` section, for the spec citation and why this crate's
    /// `project`/`total_order` pair needs no change to match it.
    #[test]
    fn min_max_over_mixed_kind_group_follow_order_by_total_order() {
        let ds = numbers();
        let r = run_on(
            &ds,
            "PREFIX ex: <http://ex/> \
             SELECT (MIN(?v) AS ?mn) (MAX(?v) AS ?mx) WHERE { \
               VALUES ?v { \"plain\" 5 ex:iri <<ex:s ex:p ex:o>> } \
             }",
        );
        match r {
            SparqlResult::Solutions { rows, .. } => {
                assert_eq!(rows.len(), 1);
                match &rows[0][0] {
                    Some(TermValue::Iri(iri)) => assert_eq!(iri, "http://ex/iri"),
                    other => panic!("MIN over a mixed-kind group must be the IRI, got {other:?}"),
                }
                match &rows[0][1] {
                    Some(TermValue::Triple { .. }) => {}
                    other => {
                        panic!("MAX over a mixed-kind group must be the triple term, got {other:?}")
                    }
                }
            }
            other => panic!("expected solutions, got {other:?}"),
        }
    }

    #[test]
    fn sample_returns_a_group_member() {
        let r = run_on(
            &numbers(),
            "SELECT (SAMPLE(?a) AS ?s) WHERE { ?r <http://ex/a> ?a }",
        );
        let rows = sorted_rows(r);
        assert_eq!(rows.len(), 1);
        assert!(
            rows[0][0] == "1" || rows[0][0] == "2",
            "got {:?}",
            rows[0][0]
        );
    }

    #[test]
    fn sum_of_expression_inside_aggregate() {
        // SUM(?a + ?b) over the three rows = (1+2)+(1+2)+(2+3) = 11.
        let r = run_on(
            &numbers(),
            "SELECT (SUM(?a + ?b) AS ?t) WHERE { ?r <http://ex/a> ?a . ?r <http://ex/b> ?b }",
        );
        assert_eq!(sorted_rows(r), vec![vec!["11"]]);
    }

    #[test]
    fn arithmetic_across_aggregate_results() {
        // (SUM(?a) / COUNT(?a)) = (1+1+2)/3 — exercises an Extend over two
        // aggregate-result variables. Assert it produces a single bound row.
        let r = run_on(
            &numbers(),
            "SELECT (SUM(?a) AS ?s) (COUNT(?a) AS ?n) ((SUM(?a)/COUNT(?a)) AS ?avg) \
             WHERE { ?r <http://ex/a> ?a }",
        );
        match r {
            SparqlResult::Solutions { rows, .. } => {
                assert_eq!(rows.len(), 1);
                assert_eq!(render_cell(rows[0][0].as_ref()), "4"); // SUM = 1+1+2
                assert_eq!(render_cell(rows[0][1].as_ref()), "3"); // COUNT = 3
                assert!(rows[0][2].is_some(), "the ratio must be bound");
            }
            other => panic!("expected solutions, got {other:?}"),
        }
    }

    #[test]
    fn having_over_an_aggregate_not_in_select() {
        // Group ?a; keep only groups whose SUM(?b) exceeds 3. Group ?a=1 has
        // rows r1,r2 (?b=2 each) → SUM=4 > 3 (kept); group ?a=2 has r3 (?b=3) →
        // SUM=3, not > 3 (dropped).
        let r = run_on(
            &numbers(),
            "SELECT ?a WHERE { ?r <http://ex/a> ?a . ?r <http://ex/b> ?b } \
             GROUP BY ?a HAVING (SUM(?b) > 3)",
        );
        assert_eq!(sorted_rows(r), vec![vec!["1"]]);
    }

    #[test]
    fn complex_having_conjunction() {
        // COUNT(*) > 1 && AVG(?b) < 5 — only the ?a=1 group (count 2, avg 2).
        let r = run_on(
            &numbers(),
            "SELECT ?a WHERE { ?r <http://ex/a> ?a . ?r <http://ex/b> ?b } \
             GROUP BY ?a HAVING (COUNT(*) > 1 && AVG(?b) < 5)",
        );
        assert_eq!(sorted_rows(r), vec![vec!["1"]]);
    }

    // ── dataset-aware BGP order cache ──────────────────────────────────────────

    /// social() plus an extra `:a :knows :c` edge — same predicates, a different quad
    /// count (3 vs 2) so a different `stats_fingerprint`.
    fn social_plus() -> Arc<RdfDataset> {
        let mut b = RdfDatasetBuilder::new();
        let knows = b.intern_iri("http://ex/knows").unwrap();
        let name = b.intern_iri("http://ex/name").unwrap();
        let a = b.intern_iri("http://ex/a").unwrap();
        let bb = b.intern_iri("http://ex/b").unwrap();
        let c = b.intern_iri("http://ex/c").unwrap();
        let ann = b.intern_literal(RdfLiteral::simple("Ann")).unwrap();
        b.push_quad(a, knows, bb, None).unwrap();
        b.push_quad(a, knows, c, None).unwrap();
        b.push_quad(a, name, ann, None).unwrap();
        b.freeze().expect("freeze")
    }

    const TWO_PATTERN_BGP: &str = "SELECT ?o ?n WHERE { \
         <http://ex/a> <http://ex/knows> ?o . <http://ex/a> <http://ex/name> ?n }";

    /// A repeated query reuses its join-order entry without another planning miss.
    #[test]
    fn order_cache_populates_and_reuses() {
        let ds = social();
        let engine = NativeSparqlEngine::new();
        let req = || SparqlRequest {
            query: TWO_PATTERN_BGP,
            base_iri: None,
            substitutions: &[],
        };
        engine.query(&ds, req()).expect("first query");
        let first = engine.order_cache_stats();
        assert_eq!((first.entries, first.hits, first.misses), (1, 0, 1));
        engine.query(&ds, req()).expect("second query");
        let second = engine.order_cache_stats();
        assert_eq!((second.entries, second.hits, second.misses), (1, 1, 1));
        assert_eq!(first.bytes, second.bytes);
    }

    /// The same query text against two datasets with different stats fingerprints keys
    /// to two distinct cache entries (a cost-based order is dataset-specific), and both
    /// runs return correct results.
    #[test]
    fn order_cache_misses_on_a_different_dataset() {
        let engine = NativeSparqlEngine::new();
        let req = || SparqlRequest {
            query: TWO_PATTERN_BGP,
            base_iri: None,
            substitutions: &[],
        };

        let small = social(); // 2 quads → :a knows {:b}; :a name "Ann"  ⇒ 1 row.
        let r1 = engine.query(&small, req()).expect("small query");
        let SparqlResult::Solutions { rows, .. } = r1 else {
            panic!("expected solutions");
        };
        assert_eq!(rows.len(), 1);

        let big = social_plus(); // 3 quads → :a knows {:b,:c} ⇒ 2 rows.
        let r2 = engine.query(&big, req()).expect("big query");
        let SparqlResult::Solutions { rows, .. } = r2 else {
            panic!("expected solutions");
        };
        assert_eq!(rows.len(), 2);

        assert_eq!(
            engine.order_cache_stats().entries,
            2,
            "distinct datasets ⇒ distinct fingerprints ⇒ two cache entries"
        );
    }

    /// `NativeSparqlEngine::new()` needs no injected clock: `NOW()` reads the real
    /// host wall clock by construction (`EvalCtx::new` → `crate::clock::wall_clock_now`).
    #[test]
    fn default_engine_now_is_current_wall_clock() {
        let r = run_on(&social(), "SELECT (YEAR(NOW()) AS ?y) WHERE {}");
        match r {
            SparqlResult::Solutions { rows, .. } => {
                assert_eq!(rows.len(), 1);
                let year: i64 = render_cell(rows[0][0].as_ref())
                    .parse()
                    .expect("YEAR(NOW()) must render as an integer");
                assert!(year >= 2025, "expected a current year, got {year}");
            }
            other => panic!("expected solutions, got {other:?}"),
        }
    }

    /// All `NOW()` call sites within a single query observe the same instant
    /// (SPARQL 1.1 §17.4.5.1): `EvalCtx::new` samples the wall clock exactly once
    /// per query, not once per `NOW()` call site.
    #[test]
    fn now_is_constant_within_one_query() {
        let r = run_on(&social(), "SELECT (NOW() AS ?a) (NOW() AS ?b) WHERE {}");
        match r {
            SparqlResult::Solutions { rows, .. } => {
                assert_eq!(rows.len(), 1);
                assert_eq!(
                    render_cell(rows[0][0].as_ref()),
                    render_cell(rows[0][1].as_ref()),
                    "?a and ?b must see the same sampled instant: {rows:?}"
                );
            }
            other => panic!("expected solutions, got {other:?}"),
        }
    }

    /// The `explain_query` API returns a non-empty ordered list of triple-pattern
    /// strings for a multi-pattern BGP, proving the planner chose an order and that
    /// the introspection path does not leak internal types.
    #[test]
    fn explain_query_returns_non_empty_order_for_multi_pattern_bgp() {
        let ds = social();
        let engine = NativeSparqlEngine::new();
        let explanation = engine
            .explain_query(
                &ds,
                "SELECT ?o ?n WHERE { \
                 <http://ex/a> <http://ex/knows> ?o . \
                 <http://ex/a> <http://ex/name> ?n }",
                None,
            )
            .expect("explain");
        let plan = explanation.join_orders();
        assert!(
            plan.len() >= 2,
            "expected at least two triple-pattern strings, got {plan:?}"
        );
        // Both patterns are present (order may vary with cardinality, but both IRIs
        // are constants so the planner still has to schedule both).
        let has_knows = plan.iter().any(|s| s.contains("<http://ex/knows>"));
        let has_name = plan.iter().any(|s| s.contains("<http://ex/name>"));
        assert!(has_knows, "explain output missing knows pattern: {plan:?}");
        assert!(has_name, "explain output missing name pattern: {plan:?}");
    }

    /// A stop signal attached to an explain is polled by the measuring run: one that has
    /// fired is reported on the explanation's evidence as the stop it was, and one that
    /// never fires leaves the explanation byte-identical to the unsignalled one.
    #[test]
    fn explain_query_with_stop_signal_reports_a_fired_signal_and_is_inert_otherwise() {
        let ds = social();
        let engine = NativeSparqlEngine::new();
        let query = "SELECT ?o ?n WHERE { \
                     <http://ex/a> <http://ex/knows> ?o . \
                     <http://ex/a> <http://ex/name> ?n }";
        let plain = engine.explain_query(&ds, query, None).expect("explain");
        assert_eq!(plain.evidence().tripped, None);

        let quiet = crate::governor::CancellationFlag::new();
        let unfired = engine
            .explain_query_with_stop_signal(&ds, query, None, &QueryOptions::EMPTY, Arc::new(quiet))
            .expect("explain under an unfired signal");
        assert_eq!(unfired.evidence().tripped, None);
        assert_eq!(unfired.render(), plain.render());

        let fired = crate::governor::CancellationFlag::new();
        fired.cancel();
        let stopped = engine
            .explain_query_with_stop_signal(&ds, query, None, &QueryOptions::EMPTY, Arc::new(fired))
            .expect("a stop is reported on the explanation, not as an error");
        assert_eq!(
            stopped.evidence().tripped,
            Some(purrdf_core::TrippedGovernor::Stopped {
                cause: purrdf_core::StopCause::Cancelled,
            })
        );
    }

    /// `explain_query` errors cleanly on malformed SPARQL.
    #[test]
    fn explain_query_rejects_malformed_sparql() {
        let ds = social();
        let engine = NativeSparqlEngine::new();
        let err = engine.explain_query(&ds, "SELECT ?x WHERE { not sparql }", None);
        assert!(err.is_err(), "malformed query must produce a diagnostic");
    }

    /// `RAND()`/`UUID()`/`STRUUID()` are seeded from live OS entropy, not a fixed
    /// default: fresh engines across repeated runs must not all agree. A single pair
    /// differing is overwhelmingly likely but not guaranteed, so run a handful of
    /// times and require not-all-identical.
    #[test]
    fn rand_is_live_across_queries() {
        let values: Vec<String> = (0..4)
            .map(|_| {
                let r = run_on(&social(), "SELECT (STRUUID() AS ?u) WHERE {}");
                match r {
                    SparqlResult::Solutions { rows, .. } => {
                        assert_eq!(rows.len(), 1);
                        render_cell(rows[0][0].as_ref())
                    }
                    other => panic!("expected solutions, got {other:?}"),
                }
            })
            .collect();
        assert!(
            values.windows(2).any(|w| w[0] != w[1]),
            "expected live entropy to vary across queries, got identical values: {values:?}"
        );
    }

    // ── QueryOptions builder ────────────────────────────────────────────────────

    /// A cheap, `PartialEq`-able fingerprint of every [`QueryOptions`] field: the
    /// scalar/`Option<&str>` fields by value, everything else (registries, the focus
    /// graph, the trait-object sources) by address. Good enough — and only used — to
    /// answer "did touching field X leave every OTHER field bit-for-bit alone".
    type QueryOptionsSignature<'a> = (
        ShaclPrebinding,
        *const crate::user_fn::BoundFunctionRegistry,
        *const (),
        Option<&'a str>,
        Option<*const RdfDataset>,
        u32,
        Option<*const ()>,
        Option<*const ()>,
        Option<*const ()>,
        purrdf_xsd::exact::DivisionPolicy,
    );

    fn query_options_signature<'a>(options: &QueryOptions<'a, 'a>) -> QueryOptionsSignature<'a> {
        (
            options.prebinding,
            std::ptr::from_ref(options.functions),
            std::ptr::from_ref(options.env).cast::<()>(),
            options.bnode_mint_prefix,
            options.focus_graph.map(Arc::as_ptr),
            options.call_depth,
            options.remote.map(|r| std::ptr::from_ref(r).cast::<()>()),
            options.load.map(|l| std::ptr::from_ref(l).cast::<()>()),
            options
                .user_function_admission
                .map(|a| Arc::as_ptr(a).cast::<()>()),
            options.division,
        )
    }

    /// A `ServiceResolver` that is never actually called: [`QueryOptions::with_remote`]
    /// only needs a valid trait-object reference to prove the field was set to it.
    struct NeverCalledRemote;
    impl crate::remote::ServiceResolver for NeverCalledRemote {
        fn resolve(
            &self,
            _request: crate::remote::ServiceRequest<'_>,
        ) -> Result<crate::remote::ResolvedBindings, crate::remote::RemoteError> {
            unimplemented!("this stub only proves `with_remote` set the field")
        }
    }

    /// [`QueryOptions::with_load`]'s twin of [`NeverCalledRemote`].
    struct NeverCalledLoad;
    impl GraphResolver for NeverCalledLoad {
        fn resolve(
            &self,
            _request: crate::update::GraphResolveRequest<'_>,
        ) -> Result<Arc<RdfDataset>, crate::update::LoadError> {
            unimplemented!("this stub only proves `with_load` set the field")
        }
    }

    /// Every `with_*` builder method changes the ONE field it names and leaves the
    /// other fields exactly as [`QueryOptions::EMPTY`] carries them — the property a
    /// builder chain relies on (`QueryOptions::new().with_a(..).with_b(..)` must not
    /// have `with_b` clobber what `with_a` set).
    #[test]
    fn with_methods_set_exactly_their_field() {
        let base = QueryOptions::EMPTY;
        let base_signature = query_options_signature(&base);

        // `with_prebinding`
        {
            let owned = base.with_prebinding(ShaclPrebinding::Applied);
            assert_eq!(owned.prebinding, ShaclPrebinding::Applied);
            let mut expected = base_signature;
            expected.0 = ShaclPrebinding::Applied;
            assert_eq!(query_options_signature(&owned), expected);
        }

        // `with_functions`
        {
            let owned_functions = crate::user_fn::BoundFunctionRegistry::EMPTY;
            let owned = base.with_functions(&owned_functions);
            assert!(std::ptr::eq(
                owned.functions,
                std::ptr::from_ref(&owned_functions)
            ));
            let mut expected = base_signature;
            expected.1 = std::ptr::from_ref(&owned_functions);
            assert_eq!(query_options_signature(&owned), expected);
        }

        // `with_env`
        {
            let owned_env = crate::extension_env::ExtensionEnv::over_relations(
                crate::property_fn::PropertyFunctionRegistry::new(),
            )
            .expect("an empty relation registry declares without panicking");
            let owned = base.with_env(&owned_env);
            assert!(std::ptr::eq(owned.env, std::ptr::from_ref(&owned_env)));
            let mut expected = base_signature;
            expected.2 = std::ptr::from_ref(&owned_env).cast::<()>();
            assert_eq!(query_options_signature(&owned), expected);
        }

        // `with_bnode_mint_prefix`
        {
            let owned = base.with_bnode_mint_prefix(Some("tag"));
            assert_eq!(owned.bnode_mint_prefix, Some("tag"));
            let mut expected = base_signature;
            expected.3 = Some("tag");
            assert_eq!(query_options_signature(&owned), expected);
        }

        // `with_focus_graph`
        {
            let dataset = Arc::new(
                RdfDatasetBuilder::new()
                    .freeze()
                    .expect("an empty default graph is structurally valid"),
            );
            let owned = base.with_focus_graph(Some(&dataset));
            assert!(owned.focus_graph.is_some_and(|g| Arc::ptr_eq(g, &dataset)));
            let mut expected = base_signature;
            expected.4 = Some(Arc::as_ptr(&dataset));
            assert_eq!(query_options_signature(&owned), expected);
        }

        // `with_call_depth`
        {
            let owned = base.with_call_depth(7);
            assert_eq!(owned.call_depth, 7);
            let mut expected = base_signature;
            expected.5 = 7;
            assert_eq!(query_options_signature(&owned), expected);
        }

        // `with_remote`
        {
            let remote = NeverCalledRemote;
            let owned = base.with_remote(Some(&remote));
            let expected_ptr = std::ptr::from_ref(&remote).cast::<()>();
            assert_eq!(
                owned.remote.map(|r| std::ptr::from_ref(r).cast::<()>()),
                Some(expected_ptr)
            );
            let mut expected = base_signature;
            expected.6 = Some(expected_ptr);
            assert_eq!(query_options_signature(&owned), expected);
        }

        // `with_load`
        {
            let load = NeverCalledLoad;
            let owned = base.with_load(Some(&load));
            let expected_ptr = std::ptr::from_ref(&load).cast::<()>();
            assert_eq!(
                owned.load.map(|l| std::ptr::from_ref(l).cast::<()>()),
                Some(expected_ptr)
            );
            let mut expected = base_signature;
            expected.7 = Some(expected_ptr);
            assert_eq!(query_options_signature(&owned), expected);
        }
    }
}
