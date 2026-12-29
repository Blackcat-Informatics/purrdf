// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Native, RDF-1.2-first **multiset SPARQL evaluator**.
//!
//! This crate is the evaluation runtime that consumes the
//! [`purrdf_sparql_algebra`] front-end and evaluates it over the
//! [`purrdf_core`] IR's [`DatasetView`](purrdf_core::DatasetView) read trait
//! **entirely in interned [`TermId`](purrdf_core::TermId) space**. It is the
//! query-path engine and the single required impl of the
//! [`SparqlEngine`](purrdf_core::SparqlEngine) seam.
//!
//! ## Design pillars
//!
//! - **TermId hot path.** Basic-graph-pattern matching and joins never leave
//!   interned-id space: constants resolve to a dataset
//!   [`purrdf_core::TermId`] once (via `term_id_by_value`) and
//!   solutions carry [`SolutionTerm`]s that are a single integer compare apart.
//!   Computed terms (FILTER/BIND results not already in the dataset) are interned
//!   in a per-query scratch table — but a computed value that *does* exist in the
//!   dataset is **promoted** to [`SolutionTerm::Existing`] at mint time, so
//!   cross-case join keys are unequal purely by construction (no structural
//!   fallback at join time). See
//!   [`scratch`].
//! - **Multiset (bag) semantics.** Solutions are a bag, preserved until
//!   `DISTINCT`/`REDUCED`. See [`solution`].
//! - **Property paths in-engine.** The `Path` graph pattern is evaluated
//!   over the same indexed surface, wasm-safe, covering the full algebra
//!   (`* + ? / | ^ !()` and the PurRDF `{n,m}` / `<any>` extensions) — see the
//!   `path` module.
//! - **Hard-fail, no degraded fallback.** `SERVICE` federation ([`remote`],
//!   [`remote_http`]), `LATERAL` (`binop`), host-injected **property-function**
//!   relations ([`property_fn`], `property_fn_plan`, `property_fn_eval`) and
//!   **custom aggregates** ([`agg_fn`], including the closed, ten-member
//!   first-party statistical set in [`stat_agg`] — `MEDIAN`/`PERCENTILE`/
//!   `STDDEV`/`VARIANCE`-family/`MODE`/`FIRST`/`LAST`/`TOPK`, reachable under a
//!   caller-supplied namespace via one
//!   [`agg_fn::AggregateRegistry::register_statistical_aggregates`] call), and
//!   SPARQL `UPDATE` ([`update`]) are all
//!   evaluated in-engine — none of them is out of scope. What remains a typed
//!   [`EvalError::Unsupported`] is a narrow, enumerated residue: a variable-bound
//!   quoted-triple-term component in a BGP or property-path pattern (`convert`), an
//!   unresolved custom SPARQL function IRI (`expr`), and `heldIn` called without a
//!   caller-supplied standpoint-predicate configuration. A call into a relation, or an `AGG(<iri>, …)` custom
//!   aggregate, the host did not register — or one no declared access pattern
//!   admits, for a relation — is not in that residue either: it is a typed
//!   [`EvalError::Function`], because the construct is supported and the host's
//!   table is what does not answer it. Never a wrong answer, and never a partial
//!   one *offered as complete* (the project `no-optionality` doctrine).
//! - **Governed execution, when a caller asks for it.** A caller may attach ceilings
//!   and a stop signal ([`governor::QueryGovernors`]) and run
//!   [`NativeSparqlEngine::query_governed`], which either completes or returns
//!   [`GovernedOutcome::BudgetExhausted`] — the rows already reached, plus a
//!   machine-checked [`PartialAnswers`] certificate saying whether they are a lower
//!   bound, an upper bound, or neither. This does not soften the pillar above; it is
//!   what lets the pillar stay absolute. A ceiling changes only the **outcome**, never
//!   the query's complete answer: different ceilings may expose different sides of that
//!   interval, but none labels an uncertified row as an answer. And a truncation is
//!   unrepresentable in the shape of a complete result — it is a distinct type, reachable
//!   only while carrying its certificate — so the engine still never hands anyone a
//!   partial answer they could mistake for the whole one. An ungoverned query takes the
//!   direct evaluator path before any governor charge, ledger, or stop probe. See
//!   [`governor`] and `docs/SPARQL-GOVERNOR-PROFILE.md`.
//!
//! The crate builds for `wasm32-unknown-unknown` (the wasm query path).
//!
//! Optimization guide: <https://blackcat-informatics.github.io/purrdf/guides/crates/sparql-eval.html>

// The typed query continuation owns nested expression and evidence frames.
// Checking their derived Send bounds needs more compiler traversal depth;
// this changes no runtime recursion or stack budget.
#![recursion_limit = "256"]
#![doc(
    html_logo_url = "https://raw.githubusercontent.com/Blackcat-Informatics/purrdf/main/docs/purrdf-logo.svg"
)]
#![doc(
    html_favicon_url = "https://raw.githubusercontent.com/Blackcat-Informatics/purrdf/main/docs/purrdf-logo.svg"
)]
// Only the wasm host-import macro expansion needs unsafe code. Keep all native
// builds forbidden and deny new wasm unsafe outside that one import module.
#![cfg_attr(not(target_arch = "wasm32"), forbid(unsafe_code))]
#![cfg_attr(target_arch = "wasm32", deny(unsafe_code))]

pub mod agg_fn;
mod basic_profile;
mod bgp;
mod binop;
mod blank_scope;
mod cdt_agg;
mod cdt_fn;
mod cdt_unfold;
mod clock;
mod composite_value;
#[cfg(test)]
mod constant_operand_parse;
mod construct;
mod contain;
pub mod convert;
mod dataset_spec;
mod deferred_exists;
mod describe_query;
mod enf;
pub mod engine;
pub mod error;
pub mod eval;
#[cfg(test)]
mod exists_admission_gate;
mod expr;
pub mod extension_env;
mod fallible;
/// Standard GeoSPARQL scalar and property-function adapters over the shared kernel.
pub mod geo;
mod governed;
pub mod governor;
// The host clock and entropy, read through a source the embedder installs. This
// crate declares no host import of its own.
pub mod host_source;
pub mod interned;
mod join_plan;
/// Nearest-neighbour retrieval over a PURREMB embedding space, reachable from SPARQL
/// through the property-function seam under caller-supplied IRIs.
pub mod knn;
mod list_fn;
mod modifier;
mod native_numeric;
#[cfg(test)]
mod nested_exists_gate;
#[cfg(test)]
mod nested_lateral_gate;
#[cfg(test)]
mod op_count;
pub(crate) mod parallel;
mod parsed_value;
#[cfg(test)]
mod row_loop_accounting;
mod xpath_regex;
pub use parallel::chunk_len_for_threads;
#[cfg(test)]
mod parallel_determinism_gate;
mod path;
pub mod path_relation;
mod plan;
mod plan_cache;
mod plan_memory;
mod prebind_memo;
pub mod predicate_use;
pub mod property_fn;
mod property_fn_eval;
mod property_fn_plan;
mod rdflib;
pub use rdflib::select_query_dataset;
mod registry_id;
mod retained;
pub use retained::{
    RetainedDiagnostic, RetainedDrainStartError, RetainedEvidence, RetainedGraph,
    RetainedPartialSparqlResult, RetainedQueryExplanation, RetainedSolutions,
    RetainedSolutionsDrain, RetainedSparqlResult,
};
// The SPARQL 1.1 Protocol request surface: HTTP request → operation, dataset
// parameters applied as text, and response-format negotiation. No I/O.
pub mod protocol;
pub mod remote;
#[cfg(target_arch = "wasm32")]
#[doc(hidden)]
pub mod wasm_host;
// HTTP-shaped SERVICE source. The actual POST transport is host-injected so this
// crate stays wasm-portable.
pub mod remote_http;
mod row_checkpoint;
#[cfg(test)]
mod row_checkpoint_gate;
mod row_ingest;
#[cfg(test)]
mod row_path_parity;
pub mod scratch;
// Per-service context for the SERVICE seam: the capability/credential/header policy a
// host attaches to individual endpoints, and the two resolvers built on it.
mod candidate_scope;
pub mod evidence_exec;
pub use candidate_scope::{CandidateConstraint, NativeCandidateScope};
pub use evidence_exec::{
    AcceptedPayloadRows, EvidenceScope, EvidenceSource, QueryEvidence, RowEvidence,
};
pub mod execution;
#[doc(hidden)]
pub mod fixture;
pub mod service;
mod service_endpoints;
pub mod shapes;
pub mod solution;
// The guard every recursive evaluator entry passes through, over `purrdf-stack`'s
// measurement (a host that switches the stack pointer onto a stack of its own installs
// that stack's floor there, not here).
mod stack;
pub mod stat_agg;
mod statement_layer;
mod substitute;
mod template;
pub mod update;
pub mod user_fn;
mod vm;
mod workspace;
pub use workspace::{
    AdmittedHeap, AdmittedMap, AdmittedOrderedMap, AdmittedOrderedSet, AdmittedVec,
    AdmittedVecIntoIter, OwnedIri, WorkspaceAllocation, WorkspaceArray, WorkspaceBox,
    WorkspaceCapability, WorkspaceInteger, WorkspaceIri, WorkspaceTerm,
};
// The per-query record of what the relations a query invoked attested about the
// indexes behind them — which generation answered, and whether it was whole.
pub mod witness;

// The custom-aggregate seam: the fold-algebra trait a host implements, the
// accumulator trait its `init` hands out, and the registry `AGG(<iri>, …)`
// resolves an IRI against. Re-exported so a host wires an aggregate into the
// engine without naming the module path — the aggregate twin of `property_fn`'s
// re-export block.
pub use agg_fn::{
    AggDescriptor, AggregateAccumulator, AggregateRegistry, AlgebraicClass, CustomAggregate,
    ScalarvalKind, ScalarvalSpec,
};
// Re-exported for compatibility; deprecated at its definition.
#[allow(deprecated)]
pub use engine::ShaclPrebinding;
pub use engine::{
    FallibleGraphBuildResult, GraphBuildError, GraphBuildStats, NativeSparqlEngine, PlanCache,
    PreparedQuery, PreparedRdflibQuery, QueryOptions,
};
pub use error::{EvalError, EvaluatorInvariant, StackExpectation, UnsupportedKind};
pub use eval::{
    EvalCtx, EvalOptions, LanguageStringEquality, LossVocabulary, Outcome, StandpointPredicates,
    eval, evaluate_query,
};
pub use execution::PreparedExecution;
pub use expr::{ValueComparison, compare_authored_values, compare_native_values, equal_values};
// The debug-only escape hatch from `PreparedExecution`'s memo differential oracle,
// re-exported at the crate root beside the handle it instruments. See
// [`execution::set_memo_verification_enabled`] for why it exists and how narrow its
// scope is; `crates/shapes/tests/sparql_path_alloc.rs` is its one caller.
#[cfg(debug_assertions)]
pub use execution::set_memo_verification_enabled;
pub use extension_env::ExtensionEnv;
pub use fallible::{
    CompleteSparqlResult, FallibleScopedResult, FallibleSparqlError, FallibleSparqlResult,
    GovernedFallibleOutcome, GovernedFallibleSparqlResult, QueryControlFailure,
};
pub use governed::{
    BudgetExhausted, GovernedEvidence, GovernedOutcome, GovernedUpdateOutcome, PartialAnswers,
    PartialSparqlResult, RelationIdentity,
};
pub use governor::{
    CHARGE_SCHEDULE, CancellationFlag, CertifiedQueryExplanation, ChargePoint,
    GOVERNOR_CORPUS_DIGEST, GOVERNOR_PROFILE_DIGEST, GOVERNOR_PROFILE_ID, GOVERNOR_PROFILE_VERSION,
    GovernorState, HostStopWatch, ItemCharge, NodeCharges, NonMonotoneBarrier, PlanEstimate,
    ProfileIdentity, QueryExplanation, QueryGovernors, STOP_POLL_FUEL, StopSignal, WallDeadline,
    resolve_precedence,
};
// The interned query egress: a result visited inside its own evaluation, so a
// caller that reads two columns of a wide row does not pay for the other twenty.
// Additive beside `SparqlResult`, never a replacement for it.
pub use interned::{
    EvidenceBudgetExhausted, GovernedEvidenceAnswer, GovernedEvidenceView, InternedGoverned,
    InternedGraph, InternedOutcome, InternedRequest, InternedSolutions, PointReadError, Prebinding,
};
pub use plan_cache::{CacheLimits, CacheStats};
pub use plan_memory::{PlanMemoryObserver, PlanMemoryStats};
pub use predicate_use::{PredicateUse, predicate_use};
// The value-level entry points to the ORDER BY comparator and the built-in
// aggregate accumulators, for a host that holds a bag of `TermValue`s (SHACL-AF's
// `sh:min`/`sh:max`/`sh:sum`/`sh:orderby` node expressions are the motivating
// caller) and must get exactly the answer a query would have computed.
pub use modifier::{
    ValueAggregate, compare_values, fold_values, fold_values_with_division,
    order_value_permutation, order_values,
};
// The kernel's governor vocabulary, re-exported so a host that governs queries through
// this crate can NAME what it gets back — the ceilings it set, what was spent, and which
// governor stopped the execution — without also depending on `purrdf-core` directly. A
// governed surface whose outcome types are unnameable from the crate that produces them
// is one no consumer can match on.
pub use purrdf_core::{
    GovernorEvidence, ResourceDimension, SilencedInvocation, SilencedKind, SilencedTarget,
    StopCause, TrippedGovernor,
};
// The adornment lattice, re-exported for the same reason: it appears in
// [`PropertyFunction`]'s own signature (`modes`, `rows_per_invocation`, `admits`), so a
// host implementing the trait cannot write the impl without naming it.
pub use purrdf_core::binding_pattern::BindingPattern;
// Re-exported so engine hosts can declare the extension-function namespace set
// (see `ExtensionEnv::over_options` / `ExtensionEnv::new`, which is where parse
// configuration lives -- the engine holds none) without depending on the front-end
// crate directly.
pub use purrdf_sparql_algebra::ParserOptions;
/// The precision policy of an `xsd:integer`/`xsd:decimal` quotient
/// ([`QueryOptions::division`]), and its rounding directions.
pub use purrdf_xsd::exact::{DivisionPolicy, Rounding};
// The property-function seam: the relation trait a host implements, the argument /
// row / arity types its calls speak in, the registry evaluation resolves a predicate
// IRI against, and the in-memory reference relation. Re-exported so a host wires a
// relation into the engine without naming the module path.
pub use knn::{EmbeddingKnnRelation, EmbeddingSpace, Kernel, KnnGuard, KnnObservations, Ranked};
pub use property_fn::{
    AcceptedTerm, AdmittedPfRow, CandidateDomains, CandidateMembership, CandidateScope,
    Completeness, DeclaredArithmetic, DepthPlacement, DomainTag, DuplicatePolicy, ExclusionBasis,
    IndexGeneration, MemoryRelation, OrderFidelity, PfArgs, PfArity, PfAttestation, PfCursor,
    PfDescriptor, PfMode, PfRow, PropertyFunction, PropertyFunctionRegistry, RankArithmetic,
    RankFidelity, RankLaw, RankSource, RankedDeclaration, RequestFacet, ServiceLevel, TermKind,
    TermPattern, TermPlacement, WorkspaceCursor, composed_order_fidelity, generation_contained,
    service_level_contained,
};
// The property-function registry's CONTENT-only identity. It lives in the private
// planning module beside the instance-bearing fingerprint, which renders it rather
// than re-walking the declarations: one fold means the durable identity and the
// plan-cache key can never come to disagree about which declared fields matter. A
// caller binding a persisted artifact to the registries it requires needs to reach
// the digest itself, so it is re-exported here under a name that says which registry
// kind it covers. Its two siblings need no re-export: `agg_fn` and `user_fn` are
// already public modules.
pub use property_fn_plan::content_fingerprint as property_function_content_fingerprint;
// The on-demand read of one property-function call, returned by
// `NativeSparqlEngine::open_call_cursor`: a composition layer that stops reading a
// ranked relation as soon as it has what it needs holds one of these.
pub use engine::{
    AdmittedInternedGoverned, EvaluationFailure, ExecutionCoordinateObserver, ExecutionSources,
    QueryCoordinates, ReadOperation, ReceiptError, SuppliedQueryCoordinates, with_fallible_read,
};
pub use property_fn_eval::{AdmittedPropertyRow, CallCursor, EvidencedPropertyRow};
pub use workspace::SharedWorkspace;
// The one shape description behind every question asked of a query's calls: which
// of them each projected column's values come from, and whether the query is one call
// read on demand. Returned by
// `PreparedQuery::call_read_shape`, and asked of raw algebra by a layer that must tell
// what a caller's text is drawn from before any registry is in hand.
pub use property_fn_eval::{CallReadRefusal, CallReadShape, ColumnSource};
// The registry instance identity, re-exported alongside the registry that mints
// it: a composition layer must be able to tell two independently built registries
// apart even when they declare identically (`PropertyFunctionRegistry::instance_id`),
// and `content_fingerprint`'s exclusion of this id only makes sense if the id is
// nameable on its own.
pub use registry_id::RegistryId;
// The path-witness seam: the step definition and traversal envelope a host configures, the
// frozen snapshot they are compiled into, and the two relations that bind walks over it —
// every derivation, or one shortest witness per endpoint. Re-exported for the same reason
// the `property_fn` block above is: a host wires these into a
// [`PropertyFunctionRegistry`] as ordinary relations, and should not have to name a module
// path to build the values it registers.
pub use path_relation::{
    PathDirection, PathGraph, PathLimits, PathSnapshotFingerprint, PathStep, PathWitnessRelation,
    ShortestPathWitnessRelation,
};
pub use purrdf_http::{
    HttpBodyError, HttpExchange, HttpExchangeRequest, HttpFailure, HttpMethod, HttpOutcome,
    HttpResponse, HttpStatus, HttpStop,
};
pub use remote::{
    AdmittedRemoteError, AdmittedResolvedBindings, RemoteError, ResolvedBindings,
    ResultsDecodeCause, RetainedServiceFailure, ServiceBuildError, ServiceRequest,
    ServiceResolutionError, ServiceResolver, ServiceWorkspaceCertificate,
};
pub use remote_http::{
    DocumentDecoder, HttpGraphResolver, HttpRemoteQuerySource, SECURE_HOST_NETWORK_PROFILE_V1,
    SecureHostNetworkProfileV1,
};
// The per-service policy surface: what a resolver may do for one endpoint, what it
// sends, and the two resolvers that consume it. Re-exported so a host configures
// federation without naming the module path.
pub use scratch::{ScratchId, ScratchInterner, SolutionTerm};
pub use service::{
    InProcessServiceResolver, ServiceCapabilities, ServiceCapability, ServiceCatalog,
    ServiceCredential, ServiceDenial, ServiceProfile, ServiceRouter,
};
pub use solution::{
    RetainedRow, RowBag, RowBagIntoIter, SharedSchema, Solution, SolutionSeq, VarSchema, compatible,
};
pub use update::{FetchAdmission, GraphResolveRequest, GraphResolver, LoadError};
pub use user_fn::{
    AdmittedExprFnBody, AdmittedNativeFnBody, Arity, BoundFunctionRegistry, ExprFnBody, ExprFnCall,
    ExprFunction, MeteredNativeFnBody, NativeFnBody, NativeFnCall, NativeFnContext, NativeFunction,
    NodeKind, TypeConstraint, UserFnBody, UserFnParam, UserFunction, UserFunctionAdmission,
    UserFunctionRefusal, UserFunctionRegistry, Volatility,
};
// The evidence channel the relation seam feeds: what each invoked relation attested,
// carried out on the governed receipt's `RelationIdentity`. Re-exported beside the
// receipt itself, because a field a caller cannot name is a field it cannot read.
pub use witness::{RelationAttestations, RelationWitness, WitnessSet, WitnessSetIter};

/// A deterministic, seed-free hasher builder: the workspace's fixed-key `FixedHasher`.
///
/// Used for every internal map/set whose construction order or membership could
/// otherwise depend on a per-process random seed. Two reasons:
///
/// 1. **Determinism.** SPARQL multiset output must be reproducible; a randomly
///    seeded hasher could reorder hash-iteration-driven steps and leak into the
///    result. We always drive *output* order from `Vec`s, but fixed-key hashing
///    removes the hazard entirely (cf. the repo `mappings-determinism` lesson).
/// 2. **wasm-cleanliness.** `std`'s default random hasher state would pull a random
///    source; the fixed-key `FixedHasher` needs none, keeping the crate clean on
///    `wasm32-unknown-unknown`.
///
/// This mirrors `purrdf-core`'s own fixed-key value-index hashing.
pub(crate) type DetHasher = purrdf_hash::fixed::FixedState;

/// A deterministic, seed-free [`HashMap`](std::collections::HashMap). See [`DetHasher`].
pub(crate) type DetHashMap<K, V> = std::collections::HashMap<K, V, DetHasher>;

/// A deterministic, seed-free [`HashSet`](std::collections::HashSet). See [`DetHasher`].
pub(crate) type DetHashSet<K> = std::collections::HashSet<K, DetHasher>;

/// Immutable admission-carrying native producer diagnostics.
pub use error::{NativeDiagnostic, NativeDiagnosticKind, RetainedNativeFailure};
mod temporal_order;
pub use temporal_order::{
    CivilPrecision, TemporalDirection, TemporalOperand, TemporalOrderPredicate,
};
